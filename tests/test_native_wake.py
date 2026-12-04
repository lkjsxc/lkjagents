"""Native wake fences survive a lost reply and an interrupted first write."""
import importlib.util
import hashlib
import io
import json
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
    def test_auth_expiry_requires_the_pinned_diagnostic(self):
        message = ("Your access token could not be refreshed because your refresh token was already used. "
                   "Please log out and sign in again.")
        self.assertTrue(native.codex_auth_expired({"message": message}))
        self.assertTrue(native.codex_auth_expired({"message": message, "codexErrorInfo": "unauthorized"}, turn=True))
        self.assertFalse(native.codex_auth_expired({"message": "HTTP 401 Unauthorized"}))
        self.assertFalse(native.codex_auth_expired({"message": message, "codexErrorInfo": "other"}, turn=True))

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
import sys
import time

if sys.argv[1:] == ["--version"]:
    print("2.1.330 synthetic Claude")
    raise SystemExit

def argument(name):
    return sys.argv[sys.argv.index(name) + 1]

native = argument("--session-id")
control = Path(os.environ["SYNTHETIC_CONTROL"])
store = Path(os.environ["CREW_STATE"]) / "crew.db"
print(json.dumps(dict(type="system", subtype="init", model=argument("--model"),
                      permissionMode="bypassPermissions", cwd=os.getcwd(), session_id=native)), flush=True)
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

    def holder(self, name, *, uncertain=None):
        home = self.root / name
        home.mkdir(mode=0o700)
        for path in (record := home / "records", control := home / "control"):
            path.mkdir(mode=0o700)
        identity = f"native-{name}"
        if uncertain:
            (control / "wakes.json").write_text(json.dumps({f"wake:{uncertain}": {
                "native_id": identity, "text_sha256": hashlib.sha256(native.WAKE.encode()).hexdigest(),
                "stage": "dispatched", "prompt_uuid": "uncertain-input",
            }}))
        def digest(path):
            return hashlib.sha256(path.read_bytes()).hexdigest()

        config = dict(provider="claude", model="claude-mythos-5-2", mode="bypassPermissions", generation="g1",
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
        template = home / "spec.json"
        template.write_text(json.dumps(spec))
        log = self.enterContext((home / "holder.log").open("w+"))
        process = subprocess.Popen([BINARY, "session", "--spec", template], stdout=log, stderr=log, start_new_session=True)

        def cleanup():
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                process.wait(timeout=8)
        self.addCleanup(cleanup)
        return SimpleNamespace(spec=record / "launch-spec.json", control=control, identity=identity,
                               endpoint=spec["endpoint"], process=process, record=record)

    def start(self, *holders):
        automation = dict(enabled=True, workspace_open=True, adapter_root=str(self.usage.root),
                          storage_pool=str(self.root))
        core = self.enterContext(Resident(self.state, adapter_root=self.usage.root, automation=automation,
                                          sessions=[holder.spec for holder in holders]))
        core.wait(lambda: len(core.sql("SELECT native_id FROM sessions")) == len(holders))
        return core

    def send(self, core, holder, mid):
        recipient = holder.identity.removeprefix("native-")
        self.assertEqual(core.run("send", recipient, "Synthetic mail", "--from", "lead", "--id", mid)["outcome"], "admitted")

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
            job = self.root / "job"
            job.mkdir()
            (job / "exit.json").write_text(json.dumps(dict(result="success", exit_code=0)))
            core.seed_meta("detached-job:parent:example", dict(
                id="owned-detached-job", owner="parent", name="example", unit="owned-example.service",
                worktree=str(self.root), log_path=str(job / "output.log"), argv=["/usr/bin/true"], phase="running",
                stop_requested=False, admitted_at=datetime.now(timezone.utc).isoformat(), boot=None))
        second = self.delivered(core, parent, "job:owned-detached-job")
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
