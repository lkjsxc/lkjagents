#!/usr/bin/env python3
"""Manage one token-connected Playwright MCP session on remote."""
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import sys
import threading
import time

CLOSE_TIMEOUT = 12
INTERNAL = "crew-edge-cleanup:"
CLAIM, RELEASE, DISCONNECT = (INTERNAL + verb for verb in ("claim", "release", "disconnect"))
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
IDLE_REQUIRED = "Edge example-project opener requires confirmed owner input inactivity"
OPENS_PAUSED = "Crew Edge opening paused. Use the local browser."
ATTACH_PENDING = "Edge example-project has a pending tab lease. Use the local browser."
ATTACH_FAILED = "Edge extension did not attach one fresh example-project tab. Cleanup was not confirmed."
CLEANUP_FAILED = "Edge tab close was not confirmed"


def input_idle():
    check = os.environ.get("CREW_EDGE_INPUT_IDLE_CHECK")
    if not check:
        return True
    try:
        result = subprocess.run([check], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL, timeout=18)
        return result.returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def forward(command):
    state = Path.home() / ".local/state/edge-mcp"
    pause = state / "crew-opens-paused"
    pending = state / "crew-attach-pending"
    child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, start_new_session=True)
    replies = queue.Queue()
    claimed = False
    refusal = None
    cleanup_failed = False
    in_request = False
    stopping = False

    def reserve_attach():
        if pause.exists():
            return OPENS_PAUSED
        if pending.exists():
            return ATTACH_PENDING
        if not input_idle():
            return IDLE_REQUIRED
        if pause.exists():
            return OPENS_PAUSED
        # Keep this reservation across broker exits until the claimed tab is confirmed closed.
        try:
            os.close(os.open(pending, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
        except FileExistsError:
            return ATTACH_PENDING
        except OSError:
            return "Could not reserve an Edge example-project tab lease. Use the local browser."
        return None

    def send(message):
        child.stdin.write(json.dumps(message).encode() + b"\n")
        child.stdin.flush()

    def reply(line):
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()

    def read_replies():
        try:
            for line in child.stdout:
                try:
                    message = json.loads(line)
                except ValueError:
                    continue
                if message.get("id") in (CLAIM, RELEASE, DISCONNECT):
                    replies.put(message)
                else:
                    try:
                        reply(line)
                    except BrokenPipeError:
                        pass
        finally:
            replies.put(None)

    def call(request_id, name, arguments, timeout):
        nonlocal in_request
        in_request = True
        try:
            send({"jsonrpc": "2.0", "id": request_id, "method": "tools/call",
                  "params": {"name": name, "arguments": arguments}})
            deadline = time.monotonic() + timeout
            while True:
                response = replies.get(timeout=max(0, deadline - time.monotonic()))
                if response is None:
                    return False
                if response.get("id") == request_id:
                    return "result" in response and not response["result"].get("isError")
        except (BrokenPipeError, queue.Empty):
            return False
        finally:
            in_request = False

    def close_session():
        nonlocal claimed, cleanup_failed, refusal
        if not claimed:
            return
        claimed = False
        # Unlike run_code, tabs close never launches a page when the current one is gone.
        removed = call(RELEASE, "browser_tabs", {"action": "close", "index": 0}, CLOSE_TIMEOUT)
        disconnected = call(DISCONNECT, "browser_close", {}, 8)
        cleanup_failed |= not (removed and disconnected)
        if not cleanup_failed:
            try:
                pending.unlink()
            except OSError:
                cleanup_failed = True
        if cleanup_failed:
            refusal = CLEANUP_FAILED

    def interrupted(*_):
        nonlocal stopping
        stopping = True
        # An attach already sent can still succeed. Read its result before cleanup.
        if not in_request:
            raise InterruptedError

    for sig in SIGNALS:
        signal.signal(sig, interrupted)
    reader = threading.Thread(target=read_replies, daemon=True)
    reader.start()

    def local_reply(message, error=None):
        if "id" not in message:
            return
        response = {"jsonrpc": "2.0", "id": message["id"]}
        if error:
            response["error"] = {"code": -32000, "message": error}
        else:
            response["result"] = {"content": []}
        reply(json.dumps(response).encode() + b"\n")

    try:
        for line in sys.stdin.buffer:
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("id") in (CLAIM, RELEASE, DISCONNECT):
                continue
            params = message.get("params", {})
            name = params.get("name", "") if message.get("method") == "tools/call" else ""
            if name == "browser_tabs" and params.get("arguments", {}).get("action") != "list":
                local_reply(message, "Reuse the one example-project session tab")
            elif name == "browser_close":
                close_session()
                if stopping:
                    break
                local_reply(message, CLEANUP_FAILED if cleanup_failed else None)
            else:
                if name.startswith("browser_") and not claimed:
                    if refusal is None:
                        refusal = reserve_attach()
                    if refusal is None:
                        # A token-connected session adopts its newly opened connection tab as about:blank.
                        claimed = call(CLAIM, "browser_run_code_unsafe", {"code": """async page => {
                            if (page.url() !== 'about:blank' || page.context().pages().length !== 1)
                                throw new Error('Expected one fresh session tab');
                        }"""}, 34)
                        if not claimed:
                            # Ownership is unknown. Keep the reservation and leave the tab untouched.
                            cleanup_failed = True
                            refusal = ATTACH_FAILED
                    if stopping:
                        break
                    if refusal:
                        local_reply(message, refusal)
                        continue
                send(message)
    except (InterruptedError, BrokenPipeError):
        pass
    finally:
        for sig in SIGNALS:
            signal.signal(sig, signal.SIG_IGN)
        close_session()
        if cleanup_failed:
            print(CLEANUP_FAILED, file=sys.stderr)
        child.stdin.close()
        try:
            child.wait(timeout=8)
        except subprocess.TimeoutExpired:
            for sig, wait in ((signal.SIGTERM, 5), (signal.SIGKILL, None)):
                try:
                    os.killpg(child.pid, sig)
                except ProcessLookupError:
                    pass
                try:
                    child.wait(timeout=wait)
                    break
                except subprocess.TimeoutExpired:
                    continue
        reader.join(timeout=2)
    return child.returncode or int(cleanup_failed)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit("missing Playwright broker command")
    raise SystemExit(forward(sys.argv[1:]))
