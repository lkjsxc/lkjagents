#!/usr/bin/env python3
"""Pinned native transport inside an owned Rust session unit.

The core owns admission and receipts. This process holds the native connection,
binds actual tool calls, and exposes metadata through the holder's correlated pipe.
It never opens the crew database or prints a payload outside the addressed tool.
"""
import contextlib
import hashlib
import importlib.util
import json
import os
import select
import shlex
import signal
import socket
import stat
import struct
import subprocess
import sys
import threading
import time
import tomllib
import uuid
from pathlib import Path

signal.signal(signal.SIGCHLD, signal.SIG_DFL)
LIMIT = 4 * 1024 * 1024
CODEX_USAGE_TAIL = 2 * LIMIT
CODEX_USAGE_FIELDS = ("input_tokens", "cached_input_tokens", "output_tokens",
                      "reasoning_output_tokens", "total_tokens")
CLAUDE_USAGE_FIELDS = ("input_tokens", "output_tokens", "cache_read_input_tokens",
                       "cache_creation_input_tokens")
WAKE = "[crew] mail waiting: run crew inbox"

CODEX_AUTH_EXPIRED = "codex_auth_expired"
CODEX_AUTH_REFUSAL = {"outcome": "refused", "reason": CODEX_AUTH_EXPIRED}
REFRESH_MESSAGES = frozenset({
    "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
    "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
    "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.",
})


def codex_auth_expired(error, *, turn=False):
    # Codex 0.171.0 exposes this diagnostic on account/read and failed turns.
    return (isinstance(error, dict) and error.get("message") in REFRESH_MESSAGES
            and (not turn or error.get("codexErrorInfo") == "unauthorized"))


class NativeMethodRefused(RuntimeError):
    def __init__(self, method, diagnostic):
        super().__init__("native_method_refused:" + method)
        self.diagnostic = diagnostic


class NativeStartupRefused(RuntimeError):
    pass


class CodexAuthExpired(RuntimeError):
    pass


def encoded(value):
    return (json.dumps(value, ensure_ascii=False, separators=(",", ":")) + "\n").encode()

def atomic(path, value):
    data = encoded(value)
    temporary = path.with_name(path.name + ".tmp-" + uuid.uuid4().hex)
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as out:
        out.write(data)
        out.flush()
        os.fsync(out.fileno())
    os.replace(temporary, path)
    directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)

def records(root):
    answer = []
    paths = sorted(root.rglob("*.jsonl"))
    if len(paths) > 4096:
        raise RuntimeError("native_inventory_limit")
    total = 0
    for path in paths:
        if path.is_symlink() or not path.is_file():
            raise RuntimeError("native_inventory_path")
        data = path.read_bytes()
        total += len(data)
        if total > 256 * 1024 * 1024:
            raise RuntimeError("native_inventory_limit")
        # A writer can be between bytes. A partial final row is never positive proof.
        for raw in data.splitlines(keepends=True):
            if not raw.endswith(b"\n"):
                continue
            if len(raw) > LIMIT:
                raise RuntimeError("native_record_limit")
            answer.append((path, json.loads(raw)))
    return answer


def bounded_usage(counters, fields, required):
    if not isinstance(counters, dict) or not all(key in counters for key in required):
        return None
    usage = {key: counters[key] for key in fields if key in counters}
    if all(type(value) is int and 0 <= value < 2**63 for value in usage.values()):
        return usage
    return None


def codex_owned_rollout(root, native):
    # The App Server reports its namespace's ~/.codex path. The receipt root
    # uses the private bind source; those absolute paths need not share a prefix.
    # The display journal already discovers the owned parent. For a short first
    # turn before that discovery, locate the pinned CLI's filename in our root.
    found = None
    for index, path in enumerate(root.rglob("rollout-*.jsonl")):
        if index >= 4096:
            return None
        if path.name.endswith("-" + native + ".jsonl"):
            if found is not None:
                return None
            found = path
    return found


def codex_turn_usage(path, root, native, turn):
    """Return whether the terminal record is visible, and its observed usage."""
    if not path or not path.is_absolute() or not path.resolve().is_relative_to(root.resolve()):
        return False, None
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            return False, None
        header = stream.readline(LIMIT + 1)
        if len(header) > LIMIT or not header.endswith(b"\n"):
            return False, None
        owner = json.loads(header)
        identity = owner.get("payload", {})
        if (owner.get("type") != "session_meta" or identity.get("id") != native
                or not isinstance(identity.get("source"), str)):
            return False, None
        start = max(0, info.st_size - CODEX_USAGE_TAIL)
        stream.seek(start)
        # Drop the possibly split first row and any unflushed final row.
        lines = stream.read(info.st_size - start).split(b"\n")
    terminal = False
    first = 1 if start else 0
    for raw in reversed(lines[first:-1]):
        if len(raw) > LIMIT:
            return terminal, None
        row = json.loads(raw)
        payload = row.get("payload")
        if not isinstance(payload, dict) or payload.get("turn_id") != turn:
            continue
        if row.get("type") == "event_msg":
            if payload.get("type") in ("task_complete", "turn_aborted"):
                terminal = True
            elif terminal and payload.get("type") == "task_started":
                break
        elif terminal and row.get("type") == "token_usage_record":
            if (payload.get("thread_id") != native or payload.get("session_id") != native
                    or payload.get("root_turn_id") != turn):
                continue
            return True, bounded_usage(payload.get("turn_token_usage"), CODEX_USAGE_FIELDS,
                                       ("input_tokens", "output_tokens", "total_tokens"))
    return terminal, None


class CodexRPC:
    def __init__(self, endpoint, receive):
        import websocket
        connection = socket.socket(socket.AF_UNIX)
        connection.connect(endpoint)
        self.socket = websocket.create_connection("ws://localhost/", socket=connection,
            timeout=2, suppress_origin=True, enable_multithread=True)
        self.receive = receive
        self.pending = {}
        self.lock = threading.Lock()
        self.send_lock = threading.Lock()
        self.sequence = 0
        self.closed = False
        threading.Thread(target=self.read, daemon=True).start()

    def send(self, value):
        with self.send_lock:
            self.socket.send(json.dumps(value, ensure_ascii=False))

    def request(self, method, params):
        with self.lock:
            self.sequence += 1
            number = self.sequence
            done = threading.Event()
            slot = [done, None]
            self.pending[number] = slot
        self.send({"id": number, "method": method, "params": params})
        if not done.wait(20):
            raise RuntimeError("native_request_timeout")
        with self.lock:
            self.pending.pop(number, None)
        response = slot[1]
        if not response or "error" in response:
            raise NativeMethodRefused(method, response.get("error") if response else None)
        return response["result"]

    def read(self):
        import websocket
        try:
            while not self.closed:
                try:
                    message = json.loads(self.socket.recv())
                except websocket.WebSocketTimeoutException:
                    continue
                if "id" in message and "method" not in message:
                    with self.lock:
                        slot = self.pending.get(message["id"])
                        if slot:
                            slot[1] = message
                            slot[0].set()
                else:
                    self.receive(message)
        except Exception:
            self.closed = True
            with self.lock:
                for slot in self.pending.values():
                    slot[0].set()

class Bridge:
    def __init__(self, config):
        self.config = config
        self.vendor = config["provider"]
        self.root = Path(config["record_root"])
        self.control = Path(config["control_dir"])
        self.control.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.native_id = config.get("native_id")
        self.runtime_instance = os.environ.get("CREW_NATIVE_LAUNCH_INSTANCE") or uuid.uuid4().hex
        self.forked = False
        self.ending = False
        self.pending = {}
        self.codex_mcp_calls = {}
        self.mcp_peer = None
        self.lock = threading.RLock()
        self.write_lock = threading.Lock()
        self.effective = None
        self.readback_verified = False
        self.notification_shapes = {}
        self.active = False
        self.active_turn = None
        self.interrupted = False
        self.native = None
        self.rpc = None
        self.started = time.time()
        self.journal_path = self.control / "delivery.json"
        self.sent = json.loads(self.journal_path.read_text()) if self.journal_path.exists() else {}
        self.wakes_path = self.control / "wakes.json"
        self.wakes = json.loads(self.wakes_path.read_text()) if self.wakes_path.exists() else {}
        if not isinstance(self.wakes, dict):
            raise RuntimeError("native_wake_journal")
        self.events_path = self.control / "events.jsonl"
        if self.events_path.exists() and self.events_path.stat().st_size > 32 * 1024 * 1024:
            raise RuntimeError("native_event_limit")
        self.events = [json.loads(line) for line in self.events_path.read_text().splitlines()] if self.events_path.exists() else []
        self.terminal_turns = {row["turn_id"] for row in self.events if row["kind"] == "turn"}
        self.seat_events_path = self.control / "seat-events.jsonl"
        if self.seat_events_path.exists() and self.seat_events_path.stat().st_size > 32 * 1024 * 1024:
            raise RuntimeError("native_seat_event_limit")
        self.seat_events = ([json.loads(line) for line in self.seat_events_path.read_text().splitlines()]
                            if self.seat_events_path.exists() else [])
        self.raw_path = self.control / "raw.jsonl"
        self.raw_seq = 0
        self.server = None
        self.view = None
        self.transport_error = None
        self.auth_expired = False
        self.claude_recycling = False
        self.claude_launch_cwd = None
        if self.vendor not in ("codex", "claude"):
            raise RuntimeError("native_provider")
        from crew_seat import NativeSeat
        self.claude_api = config.get("claude_api") is True
        if self.claude_api and (self.vendor != "claude" or config["included"] is not False):
            raise RuntimeError("claude_api_launch")
        self.claude_login = None
        if self.vendor == "claude" and config["included"]:
            from crew_claude_login import projected_login
            self.claude_login = projected_login()
        self.seat = NativeSeat(self.control, "claude-api" if self.claude_api else self.vendor,
                               config["model"], claude_identity=self.claude_login[0] if self.claude_login else None)
        self.active_prompt = None
        self.auth_path = self.control / "auth-state.json"
        self.auth_state = json.loads(self.auth_path.read_text()) if self.auth_path.exists() else None
        if self.auth_state is not None and (
                (self.native_id and self.auth_state.get("native_id") != self.native_id)
                or self.auth_state.get("generation") != config["generation"]
                or self.auth_state.get("provider") != self.vendor):
            raise RuntimeError("native_auth_binding")
        executable = Path(config["runtime"])
        try:
            runtime_matches = executable.is_absolute() and hashlib.sha256(executable.read_bytes()).hexdigest() == config["runtime_sha256"]
        except FileNotFoundError as error:
            raise NativeStartupRefused("native_runtime_missing") from error
        except OSError as error:
            raise NativeStartupRefused("native_runtime_unreadable") from error
        if not runtime_matches:
            raise NativeStartupRefused("native_runtime_changed")
        output_path = Path(__file__).resolve().with_name("crew_output.py")
        if hashlib.sha256(output_path.read_bytes()).hexdigest() != config["output_sha256"]:
            raise RuntimeError("native_output_changed")
        loader = importlib.util.spec_from_file_location("crew_native_output", output_path)
        self.output = importlib.util.module_from_spec(loader)
        loader.loader.exec_module(self.output)
        try:
            version = subprocess.check_output([str(executable), "--version"], timeout=8, text=True)
        except FileNotFoundError as error:
            raise NativeStartupRefused("native_runtime_missing") from error
        except (OSError, subprocess.SubprocessError, UnicodeError) as error:
            raise NativeStartupRefused("native_version") from error
        pin = "0.171.0" if self.vendor == "codex" else "2.1.330"
        if pin not in version:
            raise NativeStartupRefused("native_version")
        if config["included"] and any(os.environ.get(name) for name in
                ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN")):
            raise RuntimeError("included_plan_required")
        try:
            if self.vendor == "codex":
                self.start_codex()
            else:
                self.start_claude()
            if self.auth_state is not None and self.auth_state["native_id"] != self.native_id:
                raise RuntimeError("native_auth_binding")
            self.view = self.output.Journal(self.root,self.control,self.vendor,self.native_id,self.event)
            self.view.discover(force=True)
            self.seat.deliver(tuple(self.seat_events), self.native_id)
        except BaseException:
            self.close()
            raise

    def event(self, kind, **fields):
        with self.lock:
            # Core treats unknown receipt-lane kinds as receipt alarms.
            advisory = kind in ("quota_limit", "seat_handoff", "claude_auth_local")
            journal = self.seat_events if advisory else self.events
            path = self.seat_events_path if advisory else self.events_path
            if kind == "session_forked":
                self.forked = True
                self.transport_error = "session_forked"
            if len(journal) >= 100_000:
                self.transport_error = "native_event_limit"
                raise RuntimeError(self.transport_error)
            value = {"seq": len(journal) + 1, "native_id": self.native_id,
                     "kind": kind, "runtime_instance":self.runtime_instance,
                     "at_ms": int(time.time() * 1000), **fields}
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            with os.fdopen(fd, "ab") as out:
                out.write(encoded(value))
                out.flush()
                os.fsync(out.fileno())
            journal.append(value)
            if kind == "turn":
                turn = fields["turn_id"]
                self.terminal_turns.add(turn)
                for key in [key for key, call in self.pending.items() if call["turn_id"] == turn]:
                    call = self.pending.pop(key)
                    call["result"] = {"isError": True, "text": "Crew pull refused: native turn ended."}
                    call["done"].set()
                for key in [key for key, owner in self.codex_mcp_calls.items() if owner == turn]:
                    self.codex_mcp_calls.pop(key)

    def raw(self, value):
        # This bounded display lane never holds the input lease or proves a receipt.
        self.output.output(self.raw_path, value.get("text", ""), turn_id=value.get("turn_id"))

    def spawn(self, argv, pipe=False, extra=None, *, capture_stderr=False):
        env = dict(os.environ)
        env.pop("CREW_NATIVE_CONFIG", None)
        env.update(extra or {})
        env.update(self.seat.paths)
        stderr = subprocess.PIPE if capture_stderr else open(self.control / "native.stderr", "ab", buffering=0)
        stdout = subprocess.PIPE if pipe else open(self.control / "native.stdout", "ab", buffering=0)
        self.native = subprocess.Popen(argv, cwd=self.config["cwd"], env=env,
            stdin=subprocess.PIPE if pipe else subprocess.DEVNULL,
            stdout=stdout, stderr=stderr, start_new_session=True)

    def start_codex(self):
        endpoint = self.control / "runtime.sock"
        with contextlib.suppress(FileNotFoundError):
            endpoint.unlink()
        # Only the explicitly pinned PreToolUse declaration may wrap commands.
        if self.config.get("codex_exec") != "pre-tool-hook":
            raise RuntimeError("native_output_mode")
        callback = self.start_mcp()
        overrides = {"command": "/usr/bin/python3",
            "args": [str(Path(__file__).resolve()), "mcp", str(callback)],
            "startup_timeout_sec": 10, "tool_timeout_sec": 185}
        arguments = [self.config["runtime"], "app-server", "--listen", "unix://" + str(endpoint)]
        for key, value in overrides.items():
            arguments.extend(["-c", "mcp_servers.crew_fixture." + key + "=" + json.dumps(value)])
        self.spawn(arguments)
        end = time.monotonic() + 15
        while not endpoint.exists() and time.monotonic() < end:
            if self.native.poll() is not None:
                raise RuntimeError("native_start")
            time.sleep(.05)
        self.rpc = CodexRPC(str(endpoint), self.codex_event)
        self.rpc.request("initialize", {"clientInfo": {"name": "crew-native", "version": "1"},
                         "capabilities": {"experimentalApi": True}})
        self.rpc.send({"method": "initialized"})
        if self.config["included"]:
            try:
                account = self.rpc.request("account/read", {"refreshToken": False})
            except NativeMethodRefused as error:
                if codex_auth_expired(error.diagnostic):
                    raise CodexAuthExpired from None
                raise
            # After the background discovery has exhausted the refresh, 0.171.0
            # can report a required account explicitly missing on this connection.
            if account.get("requiresOpenaiAuth") is True and "account" in account and account["account"] is None:
                raise CodexAuthExpired
            if (account.get("account") or {}).get("type") != "chatgpt":
                raise RuntimeError("included_plan_required")
        hook = self.trust_codex_output_hook()
        options = {"cwd": self.config["cwd"], "model": self.config["model"],
            "approvalPolicy": "never", "sandbox": "danger-full-access",
            "developerInstructions": self.config["instructions"], "ephemeral": False}
        if not self.config["included"]:
            options["modelProvider"] = "fixture"
        if self.native_id:
            result = self.rpc.request("thread/resume", {"threadId": self.native_id, **options})
        else:
            result = self.rpc.request("thread/start", options)
            self.native_id = result["thread"]["id"]
        if result["thread"]["id"] != self.native_id:
            raise RuntimeError("session_forked")
        hooks = self.rpc.request("hooks/list", {"threadId":self.native_id,"cwds":[]})
        matches = [h for row in hooks.get("data",[]) for h in row.get("hooks",[])
            if h.get("key") == hook["key"] and h.get("currentHash") == hook["currentHash"]
            and h.get("enabled") and h.get("trustStatus") == "trusted"]
        if len(matches) != 1:
            raise RuntimeError("native_output_hook_untrusted")
        atomic(self.control / "hook-owner.json", {"native_id":self.native_id,
            "raw":str(self.raw_path),"output":str(Path(__file__).resolve().with_name("crew_output.py")),
            "output_sha256":self.config["output_sha256"]})
        atomic(self.control / "output-hook.json", matches[0])
        self.effective = {"provider": "codex", "model": result.get("model"),
            "mode": "never/danger-full-access" if result.get("approvalPolicy") == "never"
                and result.get("sandbox", {}).get("type") == "dangerFullAccess" else "unknown",
            "cwd": result.get("cwd"), "native_id": self.native_id}
        if not self.verified():
            raise RuntimeError("effective_mode")
        # A newly allocated thread has no rollout turns yet. Its ID and effective
        # launch reply are persisted before a wake; history capability is checked
        # at the first actual native pull, before any body can be returned.
        if self.config.get("native_id"):
            self.verify_codex_readback()

    def trust_codex_output_hook(self):
        # This is a new owned runtime home, never the incumbent's config. Approve
        # only our complete hash-pinned declaration via the runtime's normal API.
        path = self.root.parent / "config.toml"
        command = shlex.join(["/usr/bin/python3",str(Path(__file__).resolve()),"codex-hook",str(self.control)])
        expected = [{"matcher":"Bash","hooks":[{"type":"command","command":command,"timeout":5}]}]
        config = tomllib.loads(path.read_text())
        if config.get("hooks",{}).get("PreToolUse") != expected:
            raise RuntimeError("native_output_hook_config")
        result = self.rpc.request("hooks/list", {"cwds":[self.config["cwd"]]})
        rows = [h for row in result.get("data",[]) for h in row.get("hooks",[])
            if h.get("eventName") == "preToolUse" and h.get("matcher") == "Bash"
            and h.get("source") == "user" and Path(h["sourcePath"]).samefile(path)]
        if len(rows) != 1:
            raise RuntimeError("native_output_hook_missing")
        hook = rows[0]
        if not hook.get("enabled") or hook.get("trustStatus") != "trusted":
            self.rpc.request("config/batchWrite", {"filePath":hook["sourcePath"],"reloadUserConfig":True,
                "edits":[{"keyPath":"hooks.state","mergeStrategy":"upsert",
                    "value":{hook["key"]:{"enabled":True,"trusted_hash":hook["currentHash"]}}}]})
        return hook

    def verify_codex_readback(self):
        read = self.rpc.request("thread/read", {"threadId": self.native_id, "includeTurns": False})
        if read.get("thread", {}).get("id") != self.native_id:
            raise RuntimeError("native_readback_identity")
        self.rpc.request("thread/turns/list", {"threadId": self.native_id, "itemsView": "full", "limit": 20})
        self.readback_verified = True

    def read_codex_usage(self, turn):
        # Codex can publish turn/completed just before flushing its rollout.
        until = time.monotonic() + 0.5
        while True:
            with contextlib.suppress(OSError, ValueError, AttributeError, RecursionError):
                view = getattr(self, "view", None)
                if self.forked or (view is not None and view.forked):
                    return None
                # Do not force Journal.discover while holding the bridge lock:
                # its alarm callback can acquire that lock from another thread.
                path = view.parent if view is not None else None
                if path is None or not path.is_file():
                    path = codex_owned_rollout(self.root, self.native_id)
                ready, usage = codex_turn_usage(path, self.root, self.native_id, turn)
                if ready:
                    return usage
            if time.monotonic() >= until:
                return None
            time.sleep(.05)

    def codex_event(self, value):
        method, params = value.get("method"), value.get("params", {})
        item = params.get("item") or {}
        shape_key = str(method) + ":" + str(item.get("type", ""))
        if shape_key not in self.notification_shapes and len(self.notification_shapes) < 128:
            self.notification_shapes[shape_key] = {"keys":sorted(params), "item_keys":sorted(item),
                "initial_output_bytes":len(item.get("aggregatedOutput") or ""),
                "parent_matches":params.get("threadId")==self.native_id}
            atomic(self.control/"notification-shapes.json",self.notification_shapes)
        if method == "hook/completed" and params.get("threadId") == self.native_id:
            run = params.get("run",{})
            atomic(self.control/"hook-last.json",{"keys":sorted(run),"status":run.get("status")})
            if run.get("status") in ("failed","blocked"):
                self.output.append(self.raw_path,{"type":"crew_view_gap","timestamp":self.output.stamp(),
                    "reason":"native_output_hook_refused"},self.output.RAW_LIMIT)
                self.event("view_error",reason="native_output_hook_refused")
        elif method == "turn/started" and params.get("threadId") == self.native_id:
            with self.lock:
                self.active = True
                self.active_turn = params["turn"]["id"]
        elif method == "turn/completed" and params.get("threadId") == self.native_id:
            turn = params["turn"]
            with self.lock:
                owned = self.active and turn["id"] == self.active_turn
                status = "interrupted" if self.interrupted or self.ending else turn.get("status","unknown")
                usage = self.read_codex_usage(turn["id"])
                self.event("turn", turn_id=turn["id"], status=status, native_status=turn.get("status"),
                           **({"usage": usage} if usage is not None else {}))
                if (self.config["included"] and status == "failed" and turn["id"] == self.active_turn
                        and codex_auth_expired(turn.get("error"), turn=True)):
                    self.auth_expired = True
                self.active = False
                self.active_turn = None
                self.active_prompt = None
                self.interrupted = False
                self.seat.observe({"type": "turn.failed", "error": turn.get("error")})
                # The pinned refresh-token exit already has a durable Core
                # notice. Other terminal authorization refusals use this lane.
                if owned and not self.auth_expired:
                    self.record_auth(turn["id"], status)
                self.seat.finish(self.native_id, turn["id"], status, self.event)
        elif (method in ("thread/tokenUsage/updated", "error") and params.get("threadId") == self.native_id):
            with self.lock:
                if self.active and params.get("turnId") == self.active_turn:
                    if method == "error" and not params.get("willRetry"):
                        self.seat.observe({"type": "error", "error": params.get("error")})
                    elif method == "thread/tokenUsage/updated":
                        self.seat.observe(value)
        elif (method == "item/started" and item.get("type") == "mcpToolCall"
                and params.get("threadId") == self.native_id
                and item.get("server") == "crew_fixture" and item.get("tool") == "inbox"
                and item.get("arguments") == {}):
            with self.lock:
                if self.active and params.get("turnId") == self.active_turn:
                    self.codex_mcp_calls[item["id"]] = params["turnId"]
        elif method == "item/tool/call" and "id" in value:
            # Historical threads can still advertise their old dynamic declaration.
            # Current input authority uses MCP for both fresh and resumed threads.
            self.event("caller_refused", reason="native_caller_binding")
            self.rpc.send({"id": value["id"], "result": {"success": False,
                "contentItems": [{"type": "inputText", "text": "Crew pull refused: use the native MCP inbox."}]}})
        elif method in ("item/commandExecution/requestApproval", "item/fileChange/requestApproval"):
            self.event("dialog", reason="native_approval_request")
            if "id" in value:
                self.rpc.send({"id": value["id"], "result": {"decision": "decline"}})

    def start_mcp(self):
        callback = self.control / "inbox.sock"
        with contextlib.suppress(FileNotFoundError):
            callback.unlink()
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(str(callback))
        os.chmod(callback, 0o600)
        self.server.listen(8)
        threading.Thread(target=self.mcp_accept, daemon=True).start()
        return callback

    def start_claude(self):
        if not self.native_id:
            self.native_id = str(uuid.uuid4())
        callback = self.start_mcp()
        mcp = {"mcpServers": {"crew_fixture": {"command": "/usr/bin/python3",
            "args": [str(Path(__file__).resolve()), "mcp", str(callback)]}}}
        resumed = any(row.get("sessionId") == self.native_id for _, row in records(self.root))
        args = [self.config["runtime"], "--print", "--input-format", "stream-json",
            "--output-format", "stream-json", "--verbose", "--replay-user-messages",
            "--model", self.config["model"], "--permission-prompts", "none", "--setting-sources", "", "--strict-mcp-config",
            "--mcp-config", json.dumps(mcp), "--resume" if resumed else "--session-id", self.native_id,
            "--append-system-prompt", self.config["instructions"]]
        extra = {}
        if self.claude_api:
            from crew_seat import CLAUDE_API_TOOLS, claude_api_environment
            args += ["--permission-mode", "default", "--add-dir", self.config["workspace"],
                     "--allowedTools", *CLAUDE_API_TOOLS]
            try:
                extra = claude_api_environment()
            except OSError:
                if self.seat.cooldowns:
                    self.seat.cooldowns.record(self.seat.model, 1800, authentication=True)
                raise RuntimeError("claude_api_key_unavailable") from None
        else:
            args.append("--dangerously-skip-permissions")
        if self.config.get("shell_prefix"):
            extra["CLAUDE_CODE_SHELL_PREFIX"] = self.config["shell_prefix"]
            extra["CREW_RAW_OUTPUT"] = str(self.raw_path)
        self.spawn(args, pipe=True, extra=extra, capture_stderr=self.claude_api)
        if self.claude_api:
            threading.Thread(target=self.claude_api_stderr, daemon=True).start()
        threading.Thread(target=self.claude_read, daemon=True).start()
        self.claude_write({"type": "control_request", "request_id": "crew-initialize",
                          "request": {"subtype": "initialize", "hooks": {}}})

    def claude_write(self, value):
        with self.write_lock:
            self.native.stdin.write(encoded(value))
            self.native.stdin.flush()

    def recycle_claude(self):
        # Let health observe the actual provider exit. The holder then exits and
        # systemd starts its saved native identity in a fresh mount namespace.
        self.claude_recycling = True
        with contextlib.suppress(ProcessLookupError):
            self.native.terminate()

    def record_auth(self, boundary, status):
        """Persist availability independently of receipt and process lifetime."""
        failure = self.seat.diagnostic
        previous = getattr(self, "auth_state", None)
        if failure and failure.auth_reason and status != "completed":
            identity = list(self.claude_login[0]) if self.claude_login else None
            if previous and previous.get("state") == "failed":
                if previous.get("credential_identity") == identity:
                    return
                # A replacement credential was also refused. Keep the episode
                # ID so the lead receives one notice, but fence the new login.
                state = dict(previous, credential_identity=identity,
                             reason=failure.auth_reason or "provider_authentication_failed")
            else:
                state = {"native_id": self.native_id, "generation": self.config["generation"],
                     "provider": self.vendor, "boundary": boundary, "state": "failed",
                     "reason": failure.auth_reason or "provider_authentication_failed",
                     "at_ms": int(time.time() * 1000),
                     "credential_identity": identity}
        elif status == "completed" and previous and previous.get("state") == "failed":
            state = dict(previous, state="recovered", recovered_at_ms=int(time.time() * 1000))
        else:
            return
        atomic(self.auth_path, state)
        self.auth_state = state

    def auth_blocked(self):
        previous = getattr(self, "auth_state", None)
        return bool(previous and previous.get("state") == "failed" and
                    (not self.claude_login or
                     previous.get("credential_identity") == list(self.claude_login[0])))

    def finish_claude(self, boundary, status):
        self.record_auth(boundary, status)
        failure = self.seat.finish(self.native_id, boundary, status, self.event)
        if not (failure and self.config["included"]):
            return
        if not self.claude_login:
            return
        identity, _ = self.claude_login
        marker = self.control / "claude-auth-recycled.json"
        if not marker.exists() or json.loads(marker.read_text()) != identity:
            atomic(marker, identity)
            self.recycle_claude()

    def claude_api_stderr(self):
        from crew_seat import provider_failure
        with self.native.stderr as stream:
            for raw in stream:
                failure = provider_failure(raw.decode(errors="replace"), backend="claude-api")
                if failure is not None:
                    with self.lock:
                        if self.active:
                            self.seat.diagnostic = max(self.seat.diagnostic or failure, failure)
                        if failure.account_wide and self.seat.cooldowns:
                            self.seat.cooldowns.record(self.seat.model, failure.delay, authentication=True)

    def claude_read(self):
        try:
            for raw in self.native.stdout:
                if len(raw) > LIMIT:
                    raise RuntimeError("native_frame")
                value = json.loads(raw)
                # The native record remains the receipt source; this is runtime metadata only.
                if value.get("type") == "system" and value.get("subtype") == "init":
                    with self.lock:
                        first = self.effective is None
                        cwd = value.get("cwd")
                        # Claude emits init for later turns with its current shell cwd.
                        # Only the first verified init attests the pinned launch cwd.
                        if not first:
                            cwd = self.claude_launch_cwd if isinstance(cwd, str) and os.path.isabs(cwd) else None
                        self.effective = {"provider": "claude", "model": value.get("model"),
                            "mode": value.get("permissionMode"), "cwd": cwd,
                            "native_id": value.get("session_id")}
                        self.api_key_source = value.get("apiKeySource")
                        if not self.verified():
                            self.event("settings_refused", reason="effective_mode")
                        elif first:
                            self.claude_launch_cwd = cwd
                elif value.get("session_id") == self.native_id and not value.get("parent_tool_use_id"):
                    with self.lock:
                        if self.active:
                            self.seat.observe(value)
                            # A structured API error assistant message can be
                            # the last provider record even without a result
                            # or EOF. It proves refusal, not receipt completion.
                            if (value.get("type") == "assistant"
                                    and (value.get("error") or value.get("isApiErrorMessage") is True)
                                    and self.seat.diagnostic and self.seat.diagnostic.auth_reason
                                    and (boundary := self.active_turn or self.active_prompt)):
                                self.record_auth(boundary, "failed")
                        if value.get("type") == "result":
                            turn, boundary = self.active_turn, self.active_turn or self.active_prompt
                            status = "interrupted" if self.interrupted or self.ending else (
                                "failed" if value.get("is_error") or value.get("subtype") != "success" else "completed")
                            if self.seat.diagnostic and self.seat.diagnostic.auth_reason:
                                status = "failed"
                            if self.claude_api and boundary:
                                from crew_seat import claude_api_usage
                                usage = claude_api_usage(value, self.config["model"])
                                if usage is not None:
                                    self.event("claude_api_usage", boundary=boundary, turn_id=turn, usage=usage)
                            self.active = False
                            self.active_turn = None
                            self.active_prompt = None
                            self.interrupted = False
                            if turn:
                                # A receipt-bound native turn can carry the same
                                # result counters as the API route, without cost
                                # estimates or copying the result's text.
                                usage = None if self.claude_api else bounded_usage(
                                    value.get("usage"), CLAUDE_USAGE_FIELDS, ("input_tokens", "output_tokens"))
                                self.event("turn", turn_id=turn, status=status, native_status=value.get("subtype"),
                                           **({"usage": usage} if usage is not None else {}))
                            if boundary:
                                self.finish_claude(boundary, status)
                elif value.get("type") == "control_request":
                    self.event("dialog", reason="native_control_request")
        except Exception:
            self.transport_error = "native_frame"
            self.event("readback_unknown", reason="native_frame")
        finally:
            # A provider refusal can precede EOF. It supplies cooldown evidence,
            # while the receipt lane still lacks a terminal turn.
            with self.lock:
                if self.seat.delay is not None and (boundary := self.active_turn or self.active_prompt):
                    self.finish_claude(boundary, "interrupted")

    def mcp_accept(self):
        while True:
            try:
                connection, _ = self.server.accept()
            except OSError:
                return
            threading.Thread(target=self.mcp_call, args=(connection,), daemon=True).start()

    def mcp_call(self, connection):
        with connection:
            stream = connection.makefile("rwb")
            try:
                raw = stream.readline(LIMIT + 1)
                query = json.loads(raw)
                if len(raw) <= LIMIT and query == {"op": "peer"}:
                    # Initialization proves only the infrastructure process, not
                    # a native caller or receipt. A worker may park before its
                    # first inbox call, and Claude may replace its stdio worker.
                    try:
                        peer = self.native_mcp_peer(connection)
                    except (OSError, RuntimeError, ValueError, IndexError):
                        peer = None
                    if peer:
                        with self.lock:
                            self.mcp_peer = peer
                    stream.write(encoded({"registered": peer is not None}))
                    stream.flush()
                    return
                if len(raw) > LIMIT or query.get("name") != "inbox" or query.get("arguments") != {}:
                    raise RuntimeError("native_caller_binding")
                with self.lock:
                    prompt = self.active_prompt
                call_id, turn_id = (self.bind_codex_mcp(query) if self.vendor == "codex"
                                    else self.bind_claude_mcp(query))
                if self.vendor == "codex":
                    peer = self.native_mcp_peer(connection)
                else:
                    # Claude's receipt authority remains its transcript binding.
                    # A missing infrastructure witness must block retirement,
                    # not turn a valid inbox call into an uncertain receipt.
                    try:
                        peer = self.native_mcp_peer(connection)
                    except (OSError, RuntimeError, ValueError, IndexError):
                        peer = None
                slot = {"provider_id": call_id, "turn_id": turn_id,
                        "done": threading.Event(), "result": None}
                with self.lock:
                    if (not self.verified() or self.ending or self.seat.handoff_ready
                            or not self.active or prompt != self.active_prompt or turn_id in self.terminal_turns
                            or call_id in self.pending or call_id in self.sent
                            or self.vendor == "codex" and turn_id != self.active_turn):
                        raise RuntimeError("native_caller_binding")
                    self.active_turn = slot["turn_id"]
                    self.pending[call_id] = slot
                    if peer:
                        self.mcp_peer = peer
                if not slot["done"].wait(180):
                    raise RuntimeError("native_pull_timeout")
                stream.write(encoded(slot["result"]))
                stream.flush()
            except Exception:
                self.event("caller_refused", reason="native_caller_binding")
                with contextlib.suppress(Exception):
                    stream.write(encoded({"isError": True, "text": "Crew pull refused: caller binding."}))
                    stream.flush()

    def native_mcp_peer(self, connection):
        pid, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        expected = [b"/usr/bin/python3", os.fsencode(Path(__file__).resolve()), b"mcp",
                    os.fsencode(self.control / "inbox.sock")]
        argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        if (uid != os.getuid() or self.native is None or int(fields[1]) != self.native.pid
                or argv != expected + [b""]):
            raise RuntimeError("native_mcp_peer")
        return {"pid": pid, "start": fields[19]}

    def bind_codex_mcp(self, query):
        meta = query.get("meta") or {}
        turn = meta.get("x-codex-turn-metadata") or {}
        call_id, turn_id = meta.get("callId"), turn.get("turn_id")
        if (not isinstance(call_id, str) or not call_id or not isinstance(turn_id, str) or not turn_id
                or meta.get("threadId") != self.native_id or meta.get("sessionId") != self.native_id
                or turn.get("thread_id") != self.native_id or turn.get("session_id") != self.native_id
                or turn.get("codex_version") != "0.171.0"
                or turn.get("model") != self.config["model"] or turn.get("sandbox_mode") != "danger-full-access"):
            raise RuntimeError("native_caller_binding")
        end = time.monotonic() + 8
        while time.monotonic() < end:
            inventory = records(self.root)
            found = [(path, row["payload"]) for path, row in inventory
                if row.get("type") == "response_item" and (
                    row.get("payload", {}).get("type") == "function_call" and row["payload"].get("call_id") == call_id
                    or row.get("payload", {}).get("type") == "custom_tool_call"
                    and row["payload"].get("id") == meta.get("itemId"))]
            with self.lock:
                witnessed = self.codex_mcp_calls.get(call_id)
            if found and witnessed:
                break
            time.sleep(.05)
        if len(found) != 1 or witnessed != turn_id:
            raise RuntimeError("native_caller_binding")
        path, item = found[0]
        owners = [row["payload"] for source, row in inventory if source == path and row.get("type") == "session_meta"]
        if (len(owners) != 1 or owners[0].get("id") != self.native_id
                or owners[0].get("cli_version") != "0.171.0" or not isinstance(owners[0].get("source"), str)
                or item.get("id") != meta.get("itemId")
                or item.get("internal_chat_message_metadata_passthrough", {}).get("turn_id") != turn_id):
            raise RuntimeError("native_caller_binding")
        if item.get("type") == "function_call":
            if (item.get("name") != "inbox" or item.get("namespace") != "mcp__crew_fixture"
                    or json.loads(item.get("arguments", "null")) != {}):
                raise RuntimeError("native_caller_binding")
        else:
            active = {}
            for source, row in inventory:
                if source != path or row.get("type") != "response_item":
                    continue
                enclosing = row.get("payload", {})
                if enclosing.get("type") == "custom_tool_call" and enclosing.get("name") == "exec":
                    active[enclosing.get("call_id")] = enclosing
                elif enclosing.get("type") == "custom_tool_call_output":
                    active.pop(enclosing.get("call_id"), None)
            parents = [value for value in active.values()
                       if value.get("internal_chat_message_metadata_passthrough", {}).get("turn_id") == turn_id]
            if (len(parents) != 1 or parents[0] != item or item.get("name") != "exec"
                    or item.get("status") != "completed" or not isinstance(item.get("input"), str)
                    or not item.get("call_id") or not call_id.startswith("exec-")
                    or str(uuid.UUID(call_id[5:])) != call_id[5:]):
                raise RuntimeError("native_caller_binding")
        return call_id, turn_id

    def bind_claude_mcp(self, query):
        call_id = query.get("tool_use_id")
        if not isinstance(call_id, str) or not call_id:
            raise RuntimeError("native_caller_binding")
        end = time.monotonic() + 8
        found = []
        while time.monotonic() < end:
            inventory = records(self.root)
            # API request diagnostics can echo the same block. Only assistant
            # rows own tool calls. Count those across the entire native inventory.
            found = [(path, row, block) for path, row in inventory
                if row.get("type") == "assistant"
                for block in row.get("message", {}).get("content", [])
                if isinstance(block, dict) and block.get("type") == "tool_use" and block.get("id") == call_id]
            if found:
                break
            time.sleep(.05)
        if len(found) != 1 or not self.verified():
            raise RuntimeError("native_caller_binding")
        path, row, block = found[0]
        if (row.get("sessionId") != self.native_id or row.get("isSidechain") is not False
                or block.get("name") != "mcp__crew_fixture__inbox"):
            raise RuntimeError("native_caller_binding")
        chain = {item["uuid"]: item for source, item in inventory if source == path and item.get("uuid")}
        ancestor, seen = row, set()
        while not ancestor.get("promptId"):
            if ancestor.get("uuid") in seen:
                raise RuntimeError("native_chain")
            seen.add(ancestor.get("uuid"))
            ancestor = chain[ancestor["parentUuid"]]
        if ancestor.get("sessionId") != self.native_id or ancestor.get("isSidechain") is not False:
            raise RuntimeError("native_caller_binding")
        return call_id, ancestor["promptId"]

    def verified(self):
        value = self.effective
        return bool(not self.forked and value and value["native_id"] == self.native_id
            and value["provider"] == self.vendor and value["model"] == self.config["model"]
            and value["mode"] == self.config["mode"] and value["cwd"] == self.config["cwd"]
            and (not self.claude_api or self.api_key_source == "ANTHROPIC_API_KEY"))

    def startup_health(self, code, error):
        with self.lock:
            ready = code is None and error is None and not self.ending and self.verified()
            if code is not None:
                phase = "exited"
            elif error in ("native_frame", "native_closed"):
                phase = "stalled"
            elif ready:
                phase = "working" if self.active else "idle"
            elif self.effective is not None and not self.verified():
                phase = "refused"
            else:
                phase = "starting"
            return {"native_id": self.native_id, "generation": self.config["generation"],
                    "runtime_instance": self.runtime_instance, "runtime_alive": code is None,
                    "provider_ready": ready, "phase": phase, "progress_seq": len(self.events)}

    def reply_tool(self, provider_id, payload, empty=False):
        with self.lock:
            call = self.pending.get(provider_id)
            if not call or not self.verified():
                return {"outcome": "refused", "reason": "native_caller_binding"}
            if len(self.sent) >= 100_000:
                self.transport_error = "native_delivery_limit"
                return {"outcome":"refused","reason":self.transport_error}
            if provider_id in self.sent:
                return {"outcome": "refused", "reason": "delivery_fenced"}
            self.sent[provider_id] = {"state": "attempted",
                "sha256": hashlib.sha256(encoded(payload)).hexdigest()}
            atomic(self.journal_path, self.sent)
            envelope = {"empty": True} if empty else {"crew_mail": payload}
            envelope["seat"] = self.seat.metadata()
            call["result"] = {"isError": False, "text": json.dumps(envelope, ensure_ascii=False)}
            call["done"].set()
            self.pending.pop(provider_id, None)
            self.codex_mcp_calls.pop(provider_id, None)
        return {"outcome": "effect_recorded"}

    def readback(self):
        for path, row in records(self.root):
            if ((self.vendor == "codex" and row.get("type") == "session_meta"
                    and row.get("payload", {}).get("id") == self.native_id)
                or (self.vendor == "claude" and row.get("sessionId") == self.native_id
                    and row.get("isSidechain") is False)):
                return {"outcome": "receipt", "source": {"vendor": self.vendor,
                    "root": str(self.root), "record": str(path.relative_to(self.root))}}
        return {"outcome": "missing"}

    def command(self, query):
        op = query.get("op")
        if self.auth_expired:
            return CODEX_AUTH_REFUSAL
        code = self.native.poll()
        if op in ("wake","prepare_pull","payload","empty"):
            self.view.discover(force=True)
            if self.forked or self.ending:
                return {"outcome":"refused","reason":"session_forked" if self.forked else "native_ending"}
        if op == "health":
            error = self.transport_error or ("native_closed" if self.rpc and self.rpc.closed else None)
            startup = self.startup_health(code, error)
            return ({"outcome": "alive", "native_id": self.native_id, "input_ready": error is None,
                     "input_reason":error, "busy":bool(self.active), "turn_id":self.active_turn,
                     "native_pid": self.native.pid, "runtime_instance":self.runtime_instance,
                     "effective_verified": self.verified(), "mcp_worker": self.mcp_peer,
                     "startup": startup if error is None or startup["phase"] == "stalled" else None}
                    if code is None else {"outcome": "exited", "code": code if code >= 0 else None,
                        "runtime_instance":self.runtime_instance,"status":"interrupted",
                        "exit_reason":"native_eof" if self.ending and self.vendor=="claude" else "native_exit",
                        "signal": -code if code < 0 else None, "startup": startup})
        if op == "events":
            after = query.get("after", 0)
            with self.lock:
                return {"outcome": "events", "events": self.events[after:after + 256]}
        if op == "readback":
            return self.readback()
        if op == "pending_calls":
            with self.lock:
                if self.seat.handoff_ready:
                    return {"outcome": "calls", "calls": []}
                return {"outcome": "calls", "calls": [{"provider_id": key, "turn_id": value["turn_id"]}
                    for key, value in self.pending.items() if key not in self.sent]}
        if op == "prepare_pull":
            if self.vendor == "codex" and not self.readback_verified:
                self.verify_codex_readback()
            with self.lock:
                if self.seat.handoff_ready:
                    return {"outcome": "refused", "reason": "native_handoff_ready"}
                call = next((value for key, value in self.pending.items() if key not in self.sent), None)
            if not call or not self.verified():
                return {"outcome": "refused", "reason": "native_unverified"}
            return {"outcome": "native_call", "native_id": self.native_id, "provider": self.vendor,
                    "provider_id": call["provider_id"], "turn_id": call["turn_id"], "effective": self.effective}
        if op in ("payload", "empty"):
            return self.reply_tool(query.get("provider_id"), query.get("payload"), empty=op == "empty")
        if op == "wake":
            if query.get("text") != WAKE:
                raise RuntimeError("wake_payload")
            identity = query.get("wake_id")
            if not isinstance(identity, str) or not identity or len(identity) > 512 or any(ord(c)<32 for c in identity):
                return {"outcome": "refused", "reason": "wake_identity"}
            with self.lock:
                previous = self.wakes.get(identity)
                if previous is not None:
                    if previous.get("native_id") != self.native_id or previous.get("text_sha256") != hashlib.sha256(WAKE.encode()).hexdigest():
                        return {"outcome": "refused", "reason": "wake_identity"}
                    if previous.get("stage") == "delivered":
                        return {"outcome": "effect_recorded", "replay": True}
                    return {"outcome": "refused", "reason": "wake_unknown"}
                if self.active:
                    return {"outcome": "refused", "reason": "native_busy"}
                if self.claude_login:
                    from crew_claude_login import INPUT_MARGIN_MS
                    origin, expires = self.claude_login
                    host = query.get("claude_credential_identity")
                    if self.claude_recycling or self.native.poll() is not None or not host:
                        return {"outcome": "refused", "reason": "native_busy"}
                    if host != origin:
                        self.recycle_claude()
                        return {"outcome": "refused", "reason": "native_busy",
                                "input_reason": "claude_credentials_rotated"}
                    if expires - time.time_ns() // 1_000_000 <= INPUT_MARGIN_MS:
                        return {"outcome": "refused", "reason": "native_busy",
                                "input_reason": "claude_login_expiring"}
                if self.auth_blocked():
                    return {"outcome": "refused", "reason": "native_busy", "input_reason": "native_auth_failed"}
                seat = getattr(self, "seat", None)
                if seat and seat.handoff_ready:
                    return {"outcome": "refused", "reason": "native_busy", "input_reason": "native_handoff_ready"}
                if seat and (until := seat.until()) > time.time():
                    # Core already handles busy as a known pre-input refusal.
                    return {"outcome": "refused", "reason": "native_busy",
                            "input_reason": "native_quota_cooldown", "cooldown_until": until}
                fence = {"native_id": self.native_id, "text_sha256": hashlib.sha256(WAKE.encode()).hexdigest(),
                         "stage": "dispatched", "prompt_uuid": str(uuid.uuid4())}
                self.wakes[identity] = fence
                atomic(self.wakes_path, self.wakes)
                self.active = True
                if seat:
                    self.active_prompt = fence["prompt_uuid"]
                    metadata = seat.begin()
            if self.vendor == "codex":
                try:
                    result = self.rpc.request("turn/start", {"threadId": self.native_id,
                        "input": [{"type": "text", "text": WAKE, "text_elements": []}]})
                except NativeMethodRefused as error:
                    with self.lock:
                        if self.config["included"] and codex_auth_expired(error.diagnostic):
                            self.auth_expired = True
                            return CODEX_AUTH_REFUSAL
                        self.seat.observe({"type": "error", "error": error.diagnostic})
                        if self.seat.delay is not None:
                            self.record_auth(fence["prompt_uuid"], "failed")
                            self.seat.finish(self.native_id, fence["prompt_uuid"], "failed", self.event)
                            self.active = False
                            self.active_prompt = None
                    raise
                with self.lock:
                    if self.active and self.active_prompt == fence["prompt_uuid"]:
                        self.active_turn = result["turn"]["id"]
            else:
                self.claude_write({"type": "user", "session_id": self.native_id, "uuid": fence["prompt_uuid"],
                    "message": {"role": "user", "content": WAKE}})
            with self.lock:
                fence["stage"] = "delivered"
                atomic(self.wakes_path, self.wakes)
            return {"outcome": "effect_recorded", **({"seat": metadata} if seat else {})}
        if op == "end":
            # Explicit input closure is an interruption even if the CLI reports
            # a successful result while draining EOF. Keep its raw code separate.
            self.interrupted = True
            self.ending = True
            if self.vendor == "claude":
                with self.write_lock:
                    self.native.stdin.close()
            else:
                self.native.terminate()
            return {"outcome":"native_end_requested"}
        if op == "interrupt":
            self.interrupted = True
            if self.vendor == "codex" and self.active_turn:
                self.rpc.request("turn/interrupt", {"threadId": self.native_id, "turnId": self.active_turn})
            elif self.vendor == "claude":
                self.claude_write({"type": "control_request", "request_id": "crew-interrupt-" + uuid.uuid4().hex,
                                  "request": {"subtype": "interrupt"}})
            return {"outcome": "interrupt_requested"}
        return {"outcome": "refused", "reason": "native_operation"}

    def close(self):
        self.seat.stop.set()
        if self.view:
            self.view.close()
        if self.rpc:
            self.rpc.closed = True
            with contextlib.suppress(Exception):
                self.rpc.socket.close()
        if self.native and self.native.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.native.pid, signal.SIGTERM)
            try:
                self.native.wait(timeout=5)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(self.native.pid, signal.SIGKILL)
                self.native.wait(timeout=5)
        if self.server:
            self.server.close()

def mcp(path):
    registered = False
    for raw in sys.stdin.buffer:
        query = json.loads(raw)
        if "id" not in query:
            continue
        method = query.get("method")
        if method in ("initialize", "tools/list") and not registered:
            # Best-effort process witness for Core's retirement gate. This has
            # no mail effects and does not authorize any subsequent tool call.
            with contextlib.suppress(OSError, ValueError):
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.settimeout(1)
                    connection.connect(path)
                    with connection.makefile("rwb") as stream:
                        stream.write(encoded({"op": "peer"}))
                        stream.flush()
                        registered = json.loads(stream.readline(LIMIT + 1)).get("registered") is True
        if method == "initialize":
            result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
                      "serverInfo": {"name": "crew", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "inbox", "description": "Pull one addressed crew message.",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False}}]}
        elif method == "tools/call":
            params = query.get("params", {})
            connection = socket.socket(socket.AF_UNIX)
            connection.settimeout(185)
            try:
                connection.connect(path)
                with connection.makefile("rwb") as stream:
                    stream.write(encoded({"tool_use_id": params.get("_meta", {}).get("claudecode/toolUseId"),
                        "meta": params.get("_meta", {}), "name": params.get("name"), "arguments": params.get("arguments")}))
                    stream.flush()
                    answer = json.loads(stream.readline(LIMIT + 1))
                result = {"isError": answer["isError"],
                          "content": [{"type": "text", "text": answer["text"]}]}
            finally:
                connection.close()
        else:
            result = {}
        sys.stdout.buffer.write(encoded({"jsonrpc": "2.0", "id": query["id"], "result": result}))
        sys.stdout.buffer.flush()

def codex_hook(control):
    raw = sys.stdin.buffer.read(LIMIT + 1)
    if len(raw) > LIMIT:
        raise RuntimeError("hook_input_limit")
    query = json.loads(raw)
    owner = json.loads((Path(control) / "hook-owner.json").read_text())
    atomic(Path(control) / "hook-call-shape.json", {"keys":sorted(query),
        "tool_name":query.get("tool_name"),"parent_matches":query.get("session_id")==owner["native_id"],
        "input_keys":sorted(query.get("tool_input",{}))})
    # The pinned runtime reports Bash in the PreToolUse input.
    if query.get("session_id") != owner["native_id"] or query.get("tool_name") != "Bash":
        raise RuntimeError("hook_parent_binding")
    output = Path(owner["output"])
    if hashlib.sha256(output.read_bytes()).hexdigest() != owner["output_sha256"]:
        raise RuntimeError("native_output_changed")
    command = query.get("tool_input",{}).get("command")
    if not isinstance(command,str):
        raise RuntimeError("hook_command")
    tee = shlex.join(["/usr/bin/python3",str(output),"tee",owner["raw"]])
    prefix = ("# crew-output-v1\n" +
        '[ -n "${BASH_VERSION:-}${ZSH_VERSION:-}" ] || { printf "crew_output_shell\n" >&2; exit 125; }\n' +
        "exec > >("+tee+" stdout) 2> >("+tee+" stderr >&2)\n")
    updated = command if command.startswith(prefix) else prefix + command
    # 0.171.0 requires allow together with updatedInput; the admitted session
    # already has the verified never/danger-full-access launch policy.
    sys.stdout.buffer.write(encoded({"hookSpecificOutput":{"hookEventName":"PreToolUse",
        "permissionDecision":"allow","updatedInput":{"command":updated}}}))
    sys.stdout.buffer.flush()

def main():
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == "mcp":
        return mcp(sys.argv[2])
    if len(sys.argv) == 3 and sys.argv[1] == "codex-hook":
        try:
            return codex_hook(sys.argv[2])
        except Exception:
            # Native hooks use exit 2 to block, so capture failure cannot quietly
            # run an unobserved command through the known-loss output lane.
            print("crew_output_hook_refused",file=sys.stderr)
            raise SystemExit(2)
    config = json.loads(os.environ["CREW_NATIVE_CONFIG"])
    bridge = None
    def stopped(number, frame):
        raise SystemExit(128 + number)
    for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(number, stopped)
    try:
        try:
            bridge = Bridge(config)
        except NativeStartupRefused as error:
            sys.stdout.buffer.write(encoded({"outcome": "startup_refused", "reason": str(error)}))
            sys.stdout.buffer.flush()
            return
        except CodexAuthExpired:
            sys.stdout.buffer.write(encoded(CODEX_AUTH_REFUSAL))
            sys.stdout.buffer.flush()
            return
        hello = {"native_id": bridge.native_id, "generation": config["generation"],
            "provider": bridge.vendor, "model": config["model"],
            "mode": config["mode"] if bridge.verified() else "pending",
            "effective_verified": bridge.verified(), "native_pid": bridge.native.pid,
            "runtime_instance":bridge.runtime_instance,
            "startup":bridge.command({"op":"health"})["startup"]}
        sys.stdout.buffer.write(encoded(hello))
        sys.stdout.buffer.flush()
        for raw in sys.stdin.buffer:
            if len(raw) > LIMIT:
                raise RuntimeError("native_frame")
            query = json.loads(raw)
            try:
                answer = bridge.command(query["body"])
            except Exception:
                answer = {"outcome": "refused", "reason": "native_runtime_unknown"}
            sys.stdout.buffer.write(encoded({"request_id": query["request_id"], "body": answer}))
            sys.stdout.buffer.flush()
    finally:
        if bridge:
            bridge.close()

if __name__ == "__main__":
    main()
