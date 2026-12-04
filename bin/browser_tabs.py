"""Track and close only CDP targets opened for local browser sessions."""
import argparse
import json
import re
import sys
import time
import uuid

from websocket import WebSocketException, WebSocketTimeoutException, create_connection

from browser_runtime import BASE, INSTANCE, LOGIN, atomic_write, browser_ready, locked, private_dir
from crew_private import write_artifact

LEASES = BASE / "tabs"
MAX_TABS = 10  # maximum owned windows per profile
MAX_STUDIO_TABS = 3


def process_start(pid):
    try:
        with open(f"/proc/{pid}/stat") as stream:
            fields = stream.read().rsplit(")", 1)[1].split()
        return fields[19] if fields[0] != "Z" else None
    except (FileNotFoundError, ProcessLookupError):
        return None


class CDP:
    def __init__(self, ready, *, watch=()):
        self.ready = ready
        self.endpoint = f"http://127.0.0.1:{ready['cdp_port']}"
        self.serial = 0
        self.watch = watch
        self.events = {}

    def __enter__(self):
        self.socket = create_connection(
            f"ws://127.0.0.1:{self.ready['cdp_port']}{self.ready['cdp_path']}",
            timeout=3, suppress_origin=True, http_no_proxy=["127.0.0.1"])
        return self

    def __exit__(self, *exc):
        self.socket.shutdown()

    def _receive(self, deadline):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise WebSocketTimeoutException("CDP receive timed out")
        self.socket.settimeout(remaining)
        message = json.loads(self.socket.recv())
        if message.get("method") in self.watch:
            self.events.setdefault((message["method"], message.get("sessionId")), message["params"])
        return message

    def call(self, method, *, session=None, **params):
        self.serial += 1
        request = {"id": self.serial, "method": method, "params": params}
        if session is not None:
            request["sessionId"] = session
        self.socket.settimeout(3)
        self.socket.send(json.dumps(request))
        deadline = time.monotonic() + 3
        while True:
            response = self._receive(deadline)
            if response.get("id") == self.serial:
                if "error" in response:
                    raise RuntimeError(f"CDP {method} failed ({response['error']['code']})")
                return response["result"]

    def wait_event(self, method, session, timeout):
        key = (method, session)
        deadline = time.monotonic() + timeout
        while key not in self.events:
            try:
                self._receive(deadline)
            except WebSocketTimeoutException:
                return None
        return self.events.pop(key)

    def targets(self):
        return {item["targetId"]: item for item in self.call("Target.getTargets")["targetInfos"]
                if item["type"] == "page"}


def close_record(cdp, path, lease, targets):
    if lease["instance"] == cdp.ready["cdp_path"]:
        target = lease.get("target")
        # A crash during allocation can leave only the unique initial URL.
        if not target:
            target = next((key for key, item in targets.items() if item["url"] == lease["url"]), None)
        pending = [target] if target else []
        while pending:
            key = pending.pop()
            pending.extend(page_id for page_id, item in targets.items() if item.get("openerId") == key)
            if key in targets:
                try:
                    cdp.call("Target.closeTarget", targetId=key)
                except RuntimeError:
                    if key in cdp.targets():
                        raise
    path.unlink(missing_ok=True)


def records(cdp):
    private_dir(LEASES)
    live = []
    paths = list(LEASES.glob("*.json"))
    targets = cdp.targets() if paths else {}
    for path in paths:
        lease = json.loads(path.read_text())
        target_exists = lease["instance"] == cdp.ready["cdp_path"] and lease.get("target") in targets
        if lease.get("preserved"):
            if target_exists:
                live.append(lease)
            else:
                path.unlink(missing_ok=True)
        elif target_exists and process_start(lease["pid"]) == lease["start"]:
            live.append(lease)
        else:
            close_record(cdp, path, lease, targets)
    return live


def web_slot_preserved(directory, slot):
    from browser_extension import web_window_preserved

    if web_window_preserved(directory, slot):
        return True
    # The caller already holds this Web slot across instances. Lease replacement is atomic,
    # and a concurrent sweep may remove an already-closed target.
    matching = []
    for path in (directory / "tabs").glob("*.json"):
        try:
            lease = json.loads(path.read_text())
        except FileNotFoundError:
            continue
        if lease.get("preserved") and lease.get("web_slot") == slot:
            matching.append(lease)
    if not matching:
        return False
    if not (ready := browser_ready(directory / "ready.json")):
        return True
    try:
        with CDP(ready) as cdp:
            targets = cdp.targets()
            return any(lease["instance"] == ready["cdp_path"] and lease["target"] in targets
                       for lease in matching)
    except (OSError, RuntimeError, WebSocketException):
        return True  # Keep the slot fenced until Chrome can confirm the target is gone.


def reap():
    try:
        with locked("tabs.lock", blocking=False):
            if (ready := browser_ready()) and next(LEASES.glob("*.json"), None):
                with CDP(ready) as cdp:
                    records(cdp)
    except (OSError, RuntimeError, WebSocketException):
        pass  # A later sweep can retry a busy lock or failed CDP call.


def allocate(pid, *, front=False, ai_studio=False):
    with locked("tabs.lock"):
        if not (ready := browser_ready()):
            command = "crew browser --instance gemini" if INSTANCE else "crew browser"
            if LOGIN.exists():
                raise RuntimeError(f"owner sign-in mode is active. Run {command} login --done when sign-in is complete")
            raise RuntimeError(f"local CDP browser is unavailable. Run {command} up --cdp")
        with CDP(ready) as cdp:
            live = records(cdp)
            if ai_studio and sum(lease.get("ai_studio", False) for lease in live) >= MAX_STUDIO_TABS:
                raise RuntimeError("all three local AI Studio tabs are in use")
            if len(live) >= MAX_TABS:
                raise RuntimeError("all eight crew browser tabs are in use")
            if (start := process_start(pid)) is None:
                raise RuntimeError("browser session has already ended")
            token = uuid.uuid4().hex
            path = LEASES / (token + ".json")
            url = "about:blank#crew-" + token
            lease = {"pid": pid, "start": start, "instance": ready["cdp_path"], "url": url,
                     "ai_studio": ai_studio}
            atomic_write(path, json.dumps(lease))
            lease["target"] = cdp.call("Target.createTarget", url=url, background=ai_studio or not front)["targetId"]
            atomic_write(path, json.dumps(lease))
            return {"endpoint": cdp.endpoint, "token": token, "url": url}


def lease_path(token):
    if not re.fullmatch(r"[a-f0-9]{32}", token):
        raise RuntimeError("invalid crew browser tab token")
    return LEASES / (token + ".json")


def preserve(token, web_slot=None):
    path = lease_path(token)
    with locked("tabs.lock"):
        lease = json.loads(path.read_text())
        if not lease.get("target"):
            raise RuntimeError("cannot preserve an unallocated tab")
        lease["preserved"] = True
        if web_slot is not None:
            lease["web_slot"] = web_slot
        write_artifact(path, json.dumps(lease).encode(), durable=True)


def release(token):
    path = lease_path(token)
    with locked("tabs.lock"):
        if path.exists() and (ready := browser_ready()):
            with CDP(ready) as cdp:
                close_record(cdp, path, json.loads(path.read_text()), cdp.targets())


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="action", required=True)
    new = commands.add_parser("allocate")
    new.add_argument("pid", type=int)
    new.add_argument("--front", action="store_true")
    new.add_argument("--ai-studio", action="store_true")
    keep = commands.add_parser("preserve")
    keep.add_argument("token")
    keep.add_argument("--web-slot", type=int, choices=range(2))
    commands.add_parser("release").add_argument("token")
    arguments = parser.parse_args()
    try:
        if arguments.action == "allocate":
            print(json.dumps(allocate(arguments.pid, front=arguments.front, ai_studio=arguments.ai_studio)))
        elif arguments.action == "preserve":
            preserve(arguments.token, arguments.web_slot)
        else:
            release(arguments.token)
    except (OSError, RuntimeError, ValueError, WebSocketException) as error:
        print(f"crew browser tab: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
