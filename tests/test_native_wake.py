"""Native wake fences survive a lost reply and an interrupted first write."""
import importlib.util
import hashlib
import io
import json
import os
import socket
from datetime import datetime, timezone
from pathlib import Path
import signal
import subprocess
from tempfile import TemporaryDirectory
import threading
from types import SimpleNamespace
import unittest

from tests.m3.claude_fixture import UsageFixture
from tests.m3.support import BINARY, Resident

ROOT = Path(__file__).resolve().parents[1]
loader = importlib.util.spec_from_file_location("owned_native_wake", ROOT / "bin/crew_native.py")
native = importlib.util.module_from_spec(loader)
loader.loader.exec_module(native)


def bridge(path):
    value = native.Bridge.__new__(native.Bridge)
    value.auth_expired = False
    value.native_id = "00000000-0000-4000-8000-000000000034"
    value.vendor = "claude"
    value.claude_login = None
    value.native = SimpleNamespace(stdin=io.BytesIO(), poll=lambda: None)
    value.view = SimpleNamespace(discover=lambda **_: None)
    value.forked = value.ending = value.active = False
    value.lock = threading.RLock()
    value.write_lock = threading.Lock()
    value.wakes_path = path / "wakes.json"
    value.wakes = json.loads(value.wakes_path.read_text()) if value.wakes_path.exists() else {}
    return value


class NativeWakeFence(unittest.TestCase):
    def test_terminal_turn_retires_only_its_pending_inbox_calls(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            holder = bridge(path)
            holder.vendor = "codex"
            holder.active = True
            holder.active_turn = "old-turn"
            holder.runtime_instance = "fixture"
            holder.notification_shapes = {}
            holder.control = path
            holder.events_path = path / "events.jsonl"
            holder.events = []
            holder.seat_events = []
            holder.seat_events_path = path / "seat-events.jsonl"
            holder.config = {"included": False}
            holder.interrupted = False
            holder.read_codex_usage = lambda _: None
            holder.record_auth = lambda *_: None
            holder.seat = SimpleNamespace(handoff_ready=False, observe=lambda _: None, finish=lambda *_: None)
            holder.sent = {}
            holder.terminal_turns = set()
            holder.pending = {
                call: {"provider_id": call, "turn_id": turn, "done": threading.Event(), "result": None}
                for call, turn in [("old-call", "old-turn"), ("new-call", "new-turn")]
            }
            holder.codex_mcp_calls = {"old-call": "old-turn", "old-unbound": "old-turn", "new-call": "new-turn"}
            old = holder.pending["old-call"]

            holder.codex_event({"method": "turn/completed", "params": {
                "threadId": holder.native_id, "turn": {"id": "old-turn", "status": "completed"},
            }})

            self.assertEqual(holder.command({"op": "pending_calls"}), {
                "outcome": "calls", "calls": [{"provider_id": "new-call", "turn_id": "new-turn"}],
            })
            self.assertTrue(old["done"].is_set())
            self.assertTrue(old["result"]["isError"])
            self.assertEqual(holder.codex_mcp_calls, {"new-call": "new-turn"})
            self.assertEqual(holder.sent, {})
            self.assertEqual(holder.command({"op": "payload", "provider_id": "old-call"}), {
                "outcome": "refused", "reason": "native_caller_binding",
            })

    def test_auth_expiry_requires_the_pinned_diagnostic(self):
        message = ("Your access token could not be refreshed because your refresh token was already used. "
                   "Please log out and sign in again.")
        self.assertTrue(native.codex_auth_expired({"message": message}))
        self.assertTrue(native.codex_auth_expired({"message": message, "codexErrorInfo": "unauthorized"}, turn=True))
        self.assertFalse(native.codex_auth_expired({"message": "HTTP 401 Unauthorized"}))
        self.assertFalse(native.codex_auth_expired({"message": message, "codexErrorInfo": "other"}, turn=True))

    def test_claude_stdio_peer_is_witnessed_before_first_inbox_and_replaced(self):
        with TemporaryDirectory() as directory:
            holder = bridge(Path(directory))
            holder.control = Path(directory)
            holder.native.pid = os.getpid()  # This fixture owns the direct stdio children.
            holder.mcp_peer = None
            path = holder.start_mcp()
            self.addCleanup(holder.server.close)
            def initialize():
                child = subprocess.Popen(["/usr/bin/python3", str(ROOT / "bin/crew_native.py"),
                                          "mcp", str(path)], stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, text=True)
                try:
                    child.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 1,
                                                  "method": "initialize"}) + "\n")
                    child.stdin.flush()
                    self.assertEqual(json.loads(child.stdout.readline())["result"]["serverInfo"]["name"], "crew")
                    start = Path(f"/proc/{child.pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
                    self.assertEqual(holder.mcp_peer, {"pid": child.pid, "start": start})
                    return holder.mcp_peer.copy()
                finally:
                    child.stdin.close()
                    child.wait(timeout=5)
                    child.stdout.close()
            first = initialize()
            # A same-user process that isn't the owned stdio worker cannot
            # overwrite the witness, even when it knows the socket path.
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(str(path))
                with client.makefile("rwb") as stream:
                    stream.write(native.encoded({"op": "peer"}))
                    stream.flush()
                    self.assertEqual(json.loads(stream.readline()), {"registered": False})
            self.assertEqual(holder.mcp_peer, first)
            self.assertNotEqual(initialize(), first)

    def test_lost_ack_and_new_bridge_replay_write_only_one_prompt(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            first = bridge(path)
            request = {"op": "wake", "wake_id": "wake:owned", "text": native.WAKE}
            self.assertEqual(first.command(request)["outcome"], "effect_recorded")
            # Discard the response, then retry while the native turn is busy.
            self.assertTrue(first.command(request)["replay"])
            rows = first.native.stdin.getvalue().splitlines()
            self.assertEqual(len(rows), 1)
            self.assertEqual(json.loads(rows[0])["message"]["content"], native.WAKE)
            restarted = bridge(path)
            self.assertTrue(restarted.command(request)["replay"])
            self.assertEqual(restarted.native.stdin.getvalue(), b"")

    def test_crash_after_fence_never_uses_missing_input_as_resend_permission(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            first = bridge(path)
            def crash(_):
                raise RuntimeError("owned crash after durable fence")
            first.claude_write = crash
            request = {"op": "wake", "wake_id": "wake:uncertain", "text": native.WAKE}
            with self.assertRaisesRegex(RuntimeError, "owned crash"):
                first.command(request)
            restarted = bridge(path)
            self.assertEqual(restarted.command(request), {"outcome": "refused", "reason": "wake_unknown"})
            self.assertEqual(restarted.native.stdin.getvalue(), b"")
            self.assertEqual(json.loads((path / "wakes.json").read_text())["wake:uncertain"]["stage"], "dispatched")

    def test_known_busy_is_zero_input_and_can_be_admitted_later(self):
        with TemporaryDirectory() as directory:
            value = bridge(Path(directory))
            value.active = True
            request = {"op": "wake", "wake_id": "wake:busy", "text": native.WAKE}
            self.assertEqual(value.command(request), {"outcome": "refused", "reason": "native_busy"})
            self.assertFalse(value.wakes_path.exists())
            value.active = False
            self.assertEqual(value.command(request)["outcome"], "effect_recorded")
            self.assertEqual(len(value.native.stdin.getvalue().splitlines()), 1)


CLAUDE = r'''#!/usr/bin/python3
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

if sys.argv[1:] == ["--version"]:
    print("2.1.330 synthetic Claude")
    raise SystemExit

def argument(name):
    return sys.argv[sys.argv.index(name) + 1]

native = argument("--resume" if "--resume" in sys.argv else "--session-id")
control = Path(os.environ["SYNTHETIC_CONTROL"])
store = Path(os.environ["CREW_STATE"]) / "crew.db"
inbox_case = os.environ.get("SYNTHETIC_INBOX_CASE")

def init(cwd, mode="bypassPermissions"):
    print(json.dumps(dict(type="system", subtype="init", model=argument("--model"),
                          permissionMode=mode, cwd=str(cwd), session_id=native)), flush=True)

def inbox(prompt, mid):
    second = mid.endswith("-beta")
    cwd = Path.cwd()
    if second and inbox_case != "diagnostic":
        cwd /= "web"
        init(cwd, "default" if inbox_case == "wrong-mode" else "bypassPermissions")
    slot = "2" if second else "1"
    turn = "native-prompt-" + slot
    caller = "toolu_fixture_" + slot
    assistant_uuid = "assistant-" + slot
    owner = dict(sessionId=native, isSidechain=False, version="2.1.330", cwd=str(cwd))
    path = control.parent / "records" / (native + ".jsonl")

    def append(*rows, path=path):
        with path.open("a") as out:
            for row in rows:
                print(json.dumps(row), file=out)

    block = dict(type="tool_use", id=caller, name="mcp__crew_fixture__inbox", input={})
    message = dict(role="assistant", content=[block])
    assistant = dict(type="assistant", uuid=assistant_uuid, parentUuid=prompt["uuid"],
                     message=message, **owner)
    append(dict(type="user", uuid=prompt["uuid"], promptId=turn, message=prompt["message"], **owner))
    if second and inbox_case == "child":
        append({**assistant, "isSidechain": True}, path=path.with_name("child.jsonl"))
    else:
        append(assistant)
        if second and inbox_case in ("diagnostic", "both"):
            append(dict(type="api-request-blob", message=message))
        if second and inbox_case == "ambiguous":
            append({**assistant, "uuid": "other-assistant"}, path=path.with_name("other.jsonl"))

    mcp = json.loads(argument("--mcp-config"))["mcpServers"]["crew_fixture"]
    call = dict(jsonrpc="2.0", id=1, method="tools/call",
                params=dict(name="inbox", arguments={}, _meta={"claudecode/toolUseId": caller}))
    proc = subprocess.run([mcp["command"], *mcp["args"]], input=json.dumps(call) + "\n",
                          text=True, capture_output=True, timeout=15, check=True)
    result = json.loads(proc.stdout)["result"]
    if not result["isError"]:
        with sqlite3.connect(store.as_uri() + "?mode=ro", uri=True) as db:
            assert db.execute("SELECT native_id,turn_id,provider_id,state FROM attempts WHERE mail_id=?",
                              (mid,)).fetchall() == [(native, turn, caller, "attempted")]
        payload = json.loads(result["content"][0]["text"])["crew_mail"]
        assert payload["mail_id"] == mid and payload["body"] == "Synthetic mail"
        append(dict(type="user", uuid="result-" + slot, parentUuid=assistant_uuid,
                    sourceToolAssistantUUID=assistant_uuid, promptId=turn, **owner,
                    message=dict(role="user", content=[dict(type="tool_result", tool_use_id=caller,
                                                           content=result["content"])])))
    marker = control / "inbox-result.new"
    marker.write_text(json.dumps({"isError": result["isError"]}))
    marker.replace(control / ("inbox-" + mid + ".json"))


def record(**fields):
    with (control.parent / "records" / "parent.jsonl").open("a") as out:
        print(json.dumps(dict(sessionId=native, isSidechain=False, version="2.1.330", **fields)), file=out)

def drain(prompt_id):
    mcp = json.loads(argument("--mcp-config"))["mcpServers"]["crew_fixture"]
    parent = prompt_id
    record(type="user", uuid=prompt_id, promptId=prompt_id, message=dict(role="user", content="fixture"))
    for i in range(4):
        call = f"{prompt_id}-call-{i}"
        record(type="assistant", uuid=call, parentUuid=parent, message=dict(content=[
            dict(type="tool_use", name="mcp__crew_fixture__inbox", id=call, input={})]))
        query = dict(jsonrpc="2.0", id=i, method="tools/call", params=dict(
            name="inbox", arguments={}, _meta={"claudecode/toolUseId": call}))
        response = subprocess.check_output([mcp["command"], *mcp["args"]],
                                           input=json.dumps(query)+"\n", text=True, timeout=20)
        result = json.loads(response)["result"]
        assert result["isError"] is False
        text = result["content"][0]["text"]
        payload = json.loads(text)
        if payload.get("empty"):
            break
        mail = payload["crew_mail"]
        with sqlite3.connect(store.as_uri() + "?mode=ro", uri=True) as db:
            binding = db.execute("SELECT native_id,turn_id,provider_id,body_hash FROM attempts WHERE mail_id=?",
                                 (mail["mail_id"],)).fetchone()
            assert binding == (native, prompt_id, call, mail["body_hash"])
        parent = f"{call}-result"
        record(type="user", uuid=parent, parentUuid=call, sourceToolAssistantUUID=call, promptId=prompt_id,
               message=dict(role="user", content=[dict(type="tool_result", tool_use_id=call, content=text)]))
        with (control / "reads.jsonl").open("a") as out:
            print(json.dumps([mail["mail_id"], prompt_id]), file=out)

init(os.getcwd())
for line in sys.stdin:
    prompt = json.loads(line)
    if prompt["type"] != "user":
        continue
    assert prompt["message"]["content"] == "[crew] mail waiting: run crew inbox"
    journal = json.loads((control / "wakes.json").read_text())
    wid, = [wid for wid, row in journal.items() if row["prompt_uuid"] == prompt["uuid"]]
    with sqlite3.connect(store.as_uri() + "?mode=ro", uri=True) as db:
        owner, endpoint = db.execute("SELECT native_id,endpoint FROM wakes WHERE id=?", (wid,)).fetchone()
        assert (owner, endpoint) == (native, str(control / "input.sock"))
    with (control / "prompts.jsonl").open("a") as out:
        print(json.dumps(dict(wid=wid, uuid=prompt["uuid"], pid=os.getpid())), file=out)
    release = control / prompt["uuid"]
    while not release.exists():
        time.sleep(.02)
    if inbox_case:
        inbox(prompt, wid.removeprefix("wake:"))
    elif release.read_text() in ("handoff", "pull-handoff"):
        if release.read_text() == "pull-handoff":
            drain(prompt["uuid"])
        Path(os.environ["CREW_NOTES_PATH"]).write_text("Fixture progress.\n")
        Path(os.environ["CREW_HANDOFF_MARKER"]).touch()
    elif release.read_text() in ("pull", "pull-hold"):
        drain(prompt["uuid"])
        if release.read_text() == "pull-hold":
            (control / "drained").touch()
            while not (control / "finish-turn").exists():
                time.sleep(.02)
    print(json.dumps(dict(type="result", subtype="success", session_id=native)), flush=True)
'''


class NativeWakeScheduling(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory(prefix="crew-wake-")))
        self.state = self.root / "store"
        self.runtime = self.root / "claude"
        self.runtime.write_text(CLAUDE)
        self.runtime.chmod(0o700)
        self.usage = UsageFixture(self.root / "adapters")

    def holder(self, name, *, uncertain=None, inbox_case=None, lifetime=None, generation="g1"):
        home = self.root / (lifetime or name)
        home.mkdir(mode=0o700)
        for path in (record := home / "records", control := home / "control"):
            path.mkdir(mode=0o700)
        identity = f"native-{lifetime or name}"
        if uncertain:
            (control / "wakes.json").write_text(json.dumps({f"wake:{uncertain}": {
                "native_id": identity, "text_sha256": hashlib.sha256(native.WAKE.encode()).hexdigest(),
                "stage": "dispatched", "prompt_uuid": "uncertain-input",
            }}))
        def digest(path):
            return hashlib.sha256(path.read_bytes()).hexdigest()

        config = dict(provider="claude", model="claude-mythos-5-2", mode="bypassPermissions", generation=generation,
                      native_id=identity, cwd=str(home), record_root=str(record), control_dir=str(control),
                      runtime=str(self.runtime), runtime_sha256=digest(self.runtime), included=False,
                      output_sha256=digest(ROOT / "bin/crew_output.py"), instructions="Synthetic wake fixture.")
        spec = {key: config[key] for key in ("provider", "model", "mode", "generation", "native_id", "cwd", "record_root")}
        spec.update(recipient=name, endpoint=str(control / "input.sock"), unit=f"owned-{name}",
                    executable="/usr/bin/python3", argv=[str(ROOT / "bin/crew_native.py")],
                    environment={"PATH": "/usr/bin:/bin", "HOME": str(home), "CREW_STATE": str(self.state),
                                 "CREW_NAME": name, "CREW_NATIVE_CONFIG": json.dumps(config),
                                 "CREW_NATIVE_ADAPTER_SHA256": digest(ROOT / "bin/crew_native.py"),
                                 "SYNTHETIC_CONTROL": str(control)})
        if inbox_case:
            spec["environment"]["SYNTHETIC_INBOX_CASE"] = inbox_case
        template = home / "spec.json"
        template.write_text(json.dumps(spec))
        log = self.enterContext((home / "holder.log").open("w+"))
        process = subprocess.Popen([BINARY, "session", "--spec", template], stdout=log, stderr=log, start_new_session=True)

        def cleanup():
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                process.wait(timeout=8)
        self.addCleanup(cleanup)
        return SimpleNamespace(spec=record / "launch-spec.json", control=control, identity=identity, name=name,
                               endpoint=spec["endpoint"], process=process, record=record)

    def start(self, *holders):
        automation = dict(enabled=True, workspace_open=True, adapter_root=str(self.usage.root),
                          storage_pool=str(self.root))
        core = self.enterContext(Resident(self.state, adapter_root=self.usage.root, automation=automation,
                                          sessions=[holder.spec for holder in holders]))
        core.wait(lambda: len(core.sql("SELECT native_id FROM sessions")) == len(holders))
        return core

    def send(self, core, holder, mid):
        self.assertEqual(core.run("send", holder.name, "Synthetic mail", "--from", "lead", "--id", mid)["outcome"], "admitted")

    def prompts(self, holder):
        path = holder.control / "prompts.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def wake(self, core, mid):
        return core.sql("SELECT native_id,delivered_at IS NOT NULL FROM wakes WHERE id=?", (f"wake:{mid}",))

    def delivered(self, core, holder, mid):
        core.wait(lambda: self.wake(core, mid) == [(holder.identity, 1)], seconds=12)
        return core.wait(lambda: next((row for row in self.prompts(holder) if row["wid"] == f"wake:{mid}"), None))

    def release(self, holder, prompt):
        (holder.control / prompt["uuid"]).touch()

    def check_inbox_after_first_turn(self, inbox_case, *, refused=False):
        holder = self.holder("worker", inbox_case=inbox_case)
        core = self.start(holder)
        core.seed_meta("snapshot:agents.json", {"worker": {"kind": "claude", "status": "running"}})
        self.send(core, holder, "owned-inbox-mail-alpha")
        first = self.delivered(core, holder, "owned-inbox-mail-alpha")
        self.release(holder, first)
        core.wait(lambda: core.sql("SELECT state FROM attempts WHERE mail_id='owned-inbox-mail-alpha'") ==
                  [("consumed",)])
        before = json.loads((holder.record / "holder.json").read_text())
        self.send(core, holder, "owned-inbox-mail-beta")
        pending = core.run("done", "--from", "worker", "Synthetic completion", ok=False)
        self.assertEqual(json.loads(pending.stdout)["reason"], "unread_parent_mail")
        second = self.delivered(core, holder, "owned-inbox-mail-beta")
        self.assertEqual(second["pid"], first["pid"])
        self.release(holder, second)
        response = holder.control / "inbox-owned-inbox-mail-beta.json"
        core.wait(response.exists)
        self.assertEqual(json.loads(response.read_text()), {"isError": refused})
        after = json.loads((holder.record / "holder.json").read_text())
        self.assertEqual(after["runtime_instance"], before["runtime_instance"])
        if refused:
            self.assertEqual(core.sql("SELECT read_at FROM mail WHERE id='owned-inbox-mail-beta'"), [(None,)])
            self.assertEqual(core.sql("SELECT state FROM attempts WHERE mail_id='owned-inbox-mail-beta'"), [])
            core.wait(lambda: core.sql(
                "SELECT 1 FROM events WHERE kind='receipt_alarm' "
                "AND json_extract(metadata,'$.reason')='native_caller_binding'") == [(1,)])
        else:
            core.wait(lambda: core.sql("SELECT state FROM attempts WHERE mail_id='owned-inbox-mail-beta'") ==
                      [("consumed",)])
            self.assertEqual(core.run("done", "--from", "worker", "Synthetic completion")["outcome"], "done")

    def test_inbox_after_claude_changes_working_directory(self):
        self.check_inbox_after_first_turn("cwd")

    def test_inbox_with_a_diagnostic_copy_of_its_call(self):
        self.check_inbox_after_first_turn("diagnostic")

    def test_inbox_and_done_with_both_live_refusal_conditions(self):
        self.check_inbox_after_first_turn("both")

    def test_inbox_refuses_changed_permission_mode(self):
        self.check_inbox_after_first_turn("wrong-mode", refused=True)

    def test_inbox_refuses_a_child_tool_call(self):
        self.check_inbox_after_first_turn("child", refused=True)

    def test_inbox_refuses_two_native_assistant_records_for_one_call(self):
        self.check_inbox_after_first_turn("ambiguous", refused=True)

    def test_pending_during_claude_turn_survives_restart_and_pacing_change(self):
        holder = self.holder("parent")
        core = self.start(holder)
        self.send(core, holder, "first")
        first = self.delivered(core, holder, "first")
        self.usage.set(fable=23, case="pace-switch")  # Opus is now recommended. Mythos still has allowance.
        self.send(core, holder, "mid-turn")
        core.wait(lambda: self.wake(core, "mid-turn") == [(holder.identity, 0)], seconds=12)
        with core.stopped():
            self.assertEqual(self.prompts(holder), [first])
            self.assertEqual(self.wake(core, "mid-turn"), [(holder.identity, 0)])
        self.assertEqual(self.prompts(holder), [first])
        self.release(holder, first)
        second = self.delivered(core, holder, "mid-turn")
        self.assertEqual(second["pid"], first["pid"])
        self.assertEqual([row["wid"] for row in self.prompts(holder)], ["wake:first", "wake:mid-turn"])

    def test_later_mail_wakes_after_an_uncertain_head(self):
        holder = self.holder("parent", uncertain="stuck")
        core = self.start(holder)
        self.send(core, holder, "stuck")
        core.wait(lambda: self.wake(core, "stuck") == [(holder.identity, 0)])
        self.send(core, holder, "later")
        self.delivered(core, holder, "later")
        self.assertEqual(self.wake(core, "stuck"), [(holder.identity, 0)])
        self.assertEqual([row["wid"] for row in self.prompts(holder)], ["wake:later"])

    def test_handoff_rewakes_unpulled_mail_on_the_successor_in_fifo_order(self):
        old = self.holder("worker", lifetime="outgoing")
        core = self.start(old)
        self.send(core, old, "z-before-handoff")
        first = self.delivered(core, old, "z-before-handoff")
        self.send(core, old, "a-before-handoff")
        core.wait(lambda: self.wake(core, "a-before-handoff") == [(old.identity, 0)])
        (old.control / first["uuid"]).write_text("handoff")
        events = old.control / "seat-events.jsonl"
        core.wait(lambda: events.exists() and '"kind":"seat_handoff"' in events.read_text())
        self.send(core, old, "late-after-handoff")
        core.wait(lambda: bool(self.wake(core, "late-after-handoff")))
        self.assertEqual(self.prompts(old), [first])
        self.assertEqual(core.sql("SELECT id FROM attempts"), [])

        with core.stopped():
            old.process.terminate()
            old.process.wait(timeout=8)
            # The disposable supervisor supplies the closed-generation outcome of crew close.
            core.sql("UPDATE sessions SET state='closed' WHERE native_id=?", (old.identity,), write=True)
            core.sql("UPDATE principals SET state='closed' WHERE name=?", (old.name,), write=True)
            new = self.holder("worker", lifetime="successor")
            config = json.loads(core.config.read_text())
            core.config.write_text(json.dumps({**config, "sessions": [str(new.spec)]}))

        wake = self.delivered(core, new, "z-before-handoff")
        self.assertEqual(self.prompts(new), [wake])
        notes = (old.control.parent / "handoff-notes.md").read_text()
        self.assertIn('["z-before-handoff", "a-before-handoff"]', notes)
        self.assertTrue(notes.startswith("Fixture progress.\n"))
        # Allow the queued admissions to claim before draining in the first wake turn.
        core.wait(lambda: self.wake(core, "late-after-handoff") == [(new.identity, 0)])
        (new.control / wake["uuid"]).write_text("pull")
        ids = ["z-before-handoff", "a-before-handoff", "late-after-handoff"]
        query = "SELECT id,delivery,consuming_native_id FROM mail WHERE recipient='worker' ORDER BY rowid"
        expected = [(mid, "consumed", new.identity) for mid in ids]
        core.wait(lambda: core.sql(query) == expected, seconds=15)
        with core.stopped():
            pass
        self.assertEqual(core.sql(query), expected)
        reads = (new.control / "reads.jsonl").read_text().splitlines()
        self.assertEqual([json.loads(row) for row in reads], [[mid, wake["uuid"]] for mid in ids])
        self.assertEqual(self.prompts(new), [wake])
        self.assertEqual(core.sql("SELECT count(*) FROM attempts"), [(3,)])
        archived = [json.loads(row) for row, in core.sql("SELECT value FROM meta WHERE key GLOB 'retired-wake:*'")]
        self.assertEqual({row["native_id"] for row in archived}, {old.identity})
        self.assertTrue(next(row for row in archived if row["id"] == "wake:z-before-handoff")["delivered_at"])

    def test_parked_claude_successor_reads_bootstrap_and_trigger_in_one_turn(self):
        old = self.holder("worker", lifetime="parked")
        core = self.start(old)
        core.seed_meta("snapshot:agents.json", {"worker": {"kind": "claude", "status": "running", "parent": "lead"}})
        self.send(core, old, "initial")
        first = self.delivered(core, old, "initial")
        (old.control / first["uuid"]).write_text("pull-handoff")
        core.wait(lambda: core.sql("SELECT delivery FROM mail WHERE id='initial'") == [("consumed",)])
        events = old.control / "seat-events.jsonl"
        core.wait(lambda: events.exists() and '"kind":"seat_handoff"' in events.read_text())
        self.assertEqual(core.run("send", old.name, "FYI only", "--from", "lead", "--kind", "fyi",
                                  "--id", "passive")["outcome"], "admitted")
        self.assertEqual(self.wake(core, "passive"), [])
        self.send(core, old, "trigger")
        core.wait(lambda: bool(self.wake(core, "trigger")))
        self.assertEqual(self.prompts(old), [first])

        # The disposable supervisor supplies the publication/registration boundary
        # (the Rust refresh test exercises publish_successor and its replay).
        # No systemd or incumbent state is needed for this real MCP receipt test.
        with core.stopped():
            old.process.terminate()
            old.process.wait(timeout=8)
            core.sql("UPDATE sessions SET state='closed' WHERE native_id=?", (old.identity,), write=True)
            core.sql("UPDATE principals SET state='admitted' WHERE name=?", (old.name,), write=True)
            new = self.holder("worker", lifetime="resumed", generation="g-next")
            config = json.loads(core.config.read_text())
            core.config.write_text(json.dumps({**config, "sessions": [str(new.spec)]}))
            core.seed_meta("snapshot:agents.json", {"worker": {"kind": "claude", "status": "running",
                "parent": "lead", "native_id": new.identity, "generation": "g-next", "spawn_request": "next"}})
            plan = {"native_id": old.identity, "recipient": "worker", "state": "launching",
                    "park_mail": "trigger", "bootstrap_id": "next:bootstrap", "next_generation": "g-next",
                    "spawn_request": "next"}
            core.seed_meta("native-policy:refresh:" + hashlib.sha256(old.identity.encode()).hexdigest(), plan)
            body = "Resume the assignment and pull the pending parent mail."
            row = {"id": "next:bootstrap", "from": "crew-core", "to": "worker", "text": body,
                   "admitted_at": datetime.now(timezone.utc).isoformat()}
            core.sql("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?,'admitted')",
                     (row["id"], row["to"], json.dumps(row), hashlib.sha256(body.encode()).hexdigest()), write=True)

        pending = core.run("done", "--from", "worker", "Not yet", ok=False)
        self.assertEqual(json.loads(pending.stdout)["reason"], "unread_parent_mail")
        wake = core.wait(lambda: next(iter(self.prompts(new)), None), seconds=12)
        self.assertEqual(wake["wid"], "wake:trigger")
        core.wait(lambda: self.wake(core, "trigger") == [(new.identity, 1)])
        self.assertEqual(self.wake(core, "next:bootstrap"), [])
        (new.control / wake["uuid"]).write_text("pull-hold")
        core.wait((new.control / "drained").exists, seconds=20)
        query = "SELECT mail_id,state,native_id,turn_id FROM attempts WHERE mail_id IN ('next:bootstrap','trigger') ORDER BY mail_id"
        expected = [(mid, "accepted", new.identity, wake["uuid"]) for mid in ("next:bootstrap", "trigger")]
        core.wait(lambda: core.sql(query) == expected, seconds=10)
        claims = [json.loads(value) for value, in core.sql(
            "SELECT value FROM meta WHERE key GLOB 'claude-wake:*' AND json_extract(value,'$.native_id')=?",
            (new.identity,))]
        self.assertEqual([(row["mail_id"], row["stage"]) for row in claims], [("trigger", "claimed")])
        reads = lambda holder: [json.loads(row) for row in (holder.control / "reads.jsonl").read_text().splitlines()]
        self.assertEqual(reads(old), [["initial", first["uuid"]]])
        self.assertEqual(reads(new), [[mid, wake["uuid"]] for mid in ("next:bootstrap", "trigger", "passive")])
        self.assertEqual(core.run("done", "--from", "worker", "Synthetic completion")["outcome"], "done")

        # Reattach in the same active turn; accepted attempts remain fenced.
        with core.stopped():
            pass
        self.assertEqual(core.sql(query), expected)
        (new.control / "finish-turn").touch()
        consumed = [(mid, "consumed", native_id, turn) for mid, _, native_id, turn in expected]
        core.wait(lambda: core.sql(query) == consumed, seconds=10)
        self.assertEqual(self.prompts(new), [wake])
        self.assertEqual(reads(new), [[mid, wake["uuid"]] for mid in ("next:bootstrap", "trigger", "passive")])
        self.assertEqual(core.sql("SELECT count(*) FROM attempts WHERE mail_id='trigger'"), [(1,)])
        self.assertEqual(core.sql("SELECT consuming_native_id FROM mail WHERE id='trigger'"), [(new.identity,)])

    def test_closed_generation_rebinds_and_conflicting_seat_does_not_stall_other_wakes(self):
        bad = self.holder("bad")
        successor = self.holder("successor")
        other = self.holder("other")
        core = self.start(bad, successor, other)
        with core.stopped():
            self.send(core, bad, "conflict")
            self.send(core, successor, "closed-owner")
            self.send(core, other, "unrelated")
            core.sql("INSERT INTO sessions(native_id,spec,state,recipient,endpoint) VALUES(?,?,'closed',?,?)",
                     ("old-native", "{}", "successor", "/old-endpoint"), write=True)
            core.sql("INSERT INTO wakes VALUES('wake:conflict','bad','unproven','/unknown','fixture-time',NULL),"
                     "('wake:closed-owner','successor','old-native','/old-endpoint','fixture-time',NULL)", write=True)
        self.delivered(core, successor, "closed-owner")
        self.delivered(core, other, "unrelated")
        self.assertEqual(self.prompts(bad), [])
        self.assertEqual(self.wake(core, "conflict"), [("unproven", 0)])
        self.assertEqual([json.loads(row) for row, in core.sql("SELECT value FROM meta WHERE key GLOB 'retired-wake:*'")],
                         [dict(id="wake:closed-owner", recipient="successor", native_id="old-native",
                               endpoint="/old-endpoint", created_at="fixture-time", delivered_at=None)])

    def test_child_job_and_research_completions_wake_their_native_parent(self):
        parent = self.holder("parent")
        core = self.start(parent)
        url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
        core.seed_streams({"research": {"url": url, "mode": "xhigh", "state": "working", "tracking_id": "owned",
                                        "browser": "local", "parent": "parent"}})
        with core.stopped():
            core.seed_meta("snapshot:agents.json", {"child": {"parent": "parent", "status": "running"}})
        result = core.run("done", "Synthetic child completion", "--from", "child")
        self.assertEqual(result["parent"], "parent")
        first = self.delivered(core, parent, result["mail_id"])
        self.release(parent, first)

        with core.stopped():
            config = json.loads(core.config.read_text())
            core.config.write_text(json.dumps({**config, "detached_jobs": True}))
            job_id = hashlib.sha256(b"owned-detached-job").hexdigest()
            job = self.state / "jobs" / job_id
            job.mkdir(parents=True)
            (job / "exit.json").write_text(json.dumps(dict(result="success", exit_code=0)))
            core.seed_meta("detached-job:parent:example", dict(
                id=job_id, owner="parent", name="example", unit=f"crew-job-{job_id}.service",
                worktree=str(self.root), log_path=str(job / "output.log"), argv=["/usr/bin/true"], phase="running",
                stop_requested=False, admitted_at=datetime.now(timezone.utc).isoformat(), boot=None))
        second = self.delivered(core, parent, f"job:{job_id}")
        self.release(parent, second)

        result = core.callback("stream-observe", {"name": "research", "tracking_id": "owned", "observation": {
            "url": url, "ok": True, "state": "stopped", "turn_state": "complete", "research_complete": True,
        }})
        self.assertTrue(result["settled"])
        (mid,), = core.sql("SELECT id FROM mail WHERE recipient='parent' AND id GLOB 'research-complete-*'")
        self.delivered(core, parent, mid)
        self.assertEqual(core.sql("SELECT delivery FROM mail WHERE recipient='parent'"), [("admitted",)] * 3)
        self.assertEqual(len(self.prompts(parent)), 3)


if __name__ == "__main__":
    unittest.main()
