"""Real automation/worker mail dispatch with an isolated synthetic browser seam."""
import fcntl
import hashlib
import json
from pathlib import Path
import tempfile
import time
import unittest

from tests.m3.support import ROOT, Resident


URL = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"

# Run the real maintenance authorization, lock, adapter loader, and worker. Only
# browser I/O is replaced. Other maintenance kinds exit before touching a provider.
MAINTENANCE = r'''
import contextlib
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import runpy
import sys

if not sys.argv[1].startswith("watch:"):
    raise SystemExit(0)
source = Path(__SOURCE__)
state = Path(os.environ["CREW_STATE"])
loader = runpy.run_path
maintenance = loader(str(source / "bin/crew_maintenance.py"))

def stamp():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")

def records(name):
    path = state / name
    if not path.exists():
        return []
    with path.open() as log:
        fcntl.flock(log, fcntl.LOCK_SH)
        return [json.loads(line) for line in log]

def record(name, value):
    with (state / name).open("a") as log:
        fcntl.flock(log, fcntl.LOCK_EX)
        log.write(json.dumps(value) + "\n")
        log.flush()

def load_adapter(path):
    assert Path(path).name == "crew-adapters", path
    loaded = loader(str(source / "bin/crew-adapters"))
    namespace = loaded["main"].__globals__

    @contextlib.contextmanager
    def route(browser, *, writer=False, **_):
        yield {"fixture_writer": writer}

    def browser(args, timeout=400, *, browser, env=None):
        command = args[0]
        assert browser == "local-extension", browser
        get = lambda flag: args[args.index(flag) + 1]
        url = get("--url")
        control = json.loads((state / "browser-control.json").read_text())
        assert url == control["url"], url
        effects = records("browser-effects.jsonl")
        user = effects[-1]["user_message_id"] if effects else "fixture-initial-user"
        if command == "status":
            complete = control["complete"]
            record("browser-checks.jsonl", {"complete": complete, "user_message_id": user})
            return {"ok": True, "url": url, "state": "stopped" if complete else "working",
                    "turn_state": "complete" if complete else "in_progress", "stop_button": not complete,
                    "changing": False, "notices": [], "recovering": False, "checked": stamp(),
                    "user_message_id": user}
        assert command == "reply", "Unexpected browser effect: " + command
        assert env and env["fixture_writer"] is True
        assert control["complete"], "Attempted reply while fixture turn was running"
        effect = {"url": url, "message": get("--message"), "action_id": get("--launch"),
                  "prompt_sha256": get("--prompt-sha256"), "label": get("--label"),
                  "mode": get("--mode"), "user_message_id": "fixture-user-" + str(len(effects) + 1)}
        record("browser-effects.jsonl", effect)
        return {"ok": True, "sent": True, "url": url, "user_message_id": effect["user_message_id"],
                "prompt_sha256": effect["prompt_sha256"], "activity": "working", "observed_at": stamp()}

    original = namespace["watch_streams"]
    def watched(names):
        record("watch-runs.jsonl", {"phase": "authorized", "names": names})
        try:
            return original(names)
        finally:
            record("watch-runs.jsonl", {"phase": "finished", "names": names})

    namespace["watch_streams"] = watched
    namespace["chatgpt_route"] = route
    namespace["chatgpt_run"] = browser
    return loaded

runpy.run_path = load_adapter
maintenance["main"]()
'''


def records(path):
    if not path.exists():
        return []
    with path.open() as log:
        fcntl.flock(log, fcntl.LOCK_SH)
        return [json.loads(line) for line in log]


class StreamMailSchedulerTests(unittest.TestCase):
    def setUp(self):
        area = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="crew-mail-scheduler-"))).resolve()
        adapter = area / "adapter"
        (adapter / "bin").mkdir(parents=True)
        (adapter / "bin/crew_maintenance.py").write_text(
            MAINTENANCE.replace("__SOURCE__", repr(str(ROOT))))
        state = area / "state"
        state.mkdir()
        self.control_path = state / "browser-control.json"
        self.control(complete=True)
        options = {"enabled": True, "workspace_open": True, "adapter_root": str(adapter),
                   "storage_pool": str(area), "edge_tabs": False}
        self.core = self.enterContext(Resident(state, adapter_root=adapter, automation=options))
        # Admission remains live while the hold makes the two-mail batch
        # deterministic; production automation resumes when the hold is lifted.
        self.core.run("hold", "on")

    def control(self, *, complete):
        pending = self.control_path.with_suffix(".new")
        pending.write_text(json.dumps({"url": URL, "complete": complete}))
        pending.replace(self.control_path)

    def seed(self, *, state="done", mode="xhigh"):
        self.core.seed_streams({"fixture": {
            "state": state, "url": URL, "mode": mode, "browser": "local-extension",
            "prompt": "synthetic-prompt.md", "tracking_id": "fixture-tracking", "parent": "lead",
            "hold": mode == "xhigh", "started": "2026-11-29T01:00:00Z",
        }})

    def send(self, identity, text):
        result = self.core.run("send", "chatgpt:fixture", "--from", "lead", "--id", identity, "--", text)
        self.assertEqual(result["outcome"], "queued", result)

    def effects(self):
        return records(self.core.state / "browser-effects.jsonl")

    def runs(self):
        return records(self.core.state / "watch-runs.jsonl")

    def finished(self):
        return sum(row["phase"] == "finished" for row in self.runs())

    def restart_due_watch(self):
        with self.core.stopped():
            key = "maintenance-last:" + hashlib.sha256(b"watch:fixture").hexdigest()
            self.core.sql("DELETE FROM meta WHERE key=?", (key,), write=True)

    def assert_watch_waits(self, age_seconds):
        last = int(time.time() * 1000) - age_seconds * 1_000
        key = "maintenance-last:" + hashlib.sha256(b"watch:fixture").hexdigest()
        observe_key = "maintenance-last:" + hashlib.sha256(b"observe").hexdigest()
        with self.core.stopped():
            self.core.seed_meta(key, last)
            self.core.seed_meta("hold", 0)
            self.core.sql("DELETE FROM meta WHERE key=?", (observe_key,), write=True)
        self.core.wait(lambda: self.core.meta(observe_key) is not None)
        # The status reply follows the tick that scheduled observe and checked the watch.
        self.core.run("status")
        self.assertEqual(self.core.meta(key), last)

    def test_done_stream_is_scheduled_and_batches_two_mails_once_across_restart(self):
        self.seed()
        first = "Rebase the synthetic branch."
        second = "Rerun its focused gate."
        self.send("fixture-mail-one", first)
        self.send("fixture-mail-two", second)
        self.core.run("hold", "off")
        self.core.wait(lambda: self.finished() >= 1 and len(self.effects()) == 1, seconds=15)
        self.core.wait(lambda: self.core.sql(
            "SELECT count(*) FROM mail WHERE recipient='chatgpt:fixture' AND read_at IS NOT NULL") == [(2,)])
        effect, = self.effects()
        self.assertEqual(effect["url"], URL)
        self.assertEqual(effect["mode"], "xhigh")
        self.assertIn(first, effect["message"])
        self.assertIn(second, effect["message"])
        self.assertEqual(effect["prompt_sha256"], hashlib.sha256(effect["message"].encode()).hexdigest())
        self.assertEqual(self.core.streams()["fixture"]["mail_turns"], 1)
        self.assertEqual(self.core.meta("stream-continuation:" + effect["action_id"])["stage"], "confirmed")
        jobs = [json.loads(value) for value, in self.core.sql(
            "SELECT value FROM meta WHERE key LIKE 'maintenance-job:%' AND json_extract(value,'$.kind')='watch:fixture'")]
        self.assertTrue(any(job["stage"] == "dispatched" for job in jobs), jobs)
        before = self.finished()
        self.restart_due_watch()
        self.core.wait(lambda: self.finished() > before, seconds=15)
        self.assertEqual(self.effects(), [effect])
        self.assertFalse(self.core.callback("stream-mail-dispatch",
            {"name": "fixture", "action_id": effect["action_id"]})["permit"])
        self.assertEqual(self.core.streams()["fixture"]["mail_turns"], 1)
        # Closing and reusing a name leaves earlier mail as evidence. The old
        # lifetime's mail must not shorten the new stream's regular cadence.
        self.core.run("hold", "on")
        self.send("fixture-stale-mail", "Mail for the previous assignment.")
        self.core.run("close", "chatgpt:fixture")
        self.core.callback("stream-track", {"name": "fixture", "row": {
            "url": URL, "mode": "xhigh", "browser": "local-extension", "prompt": "synthetic-next.md",
        }})
        current = self.core.streams()["fixture"]
        self.assertFalse(self.core.callback("stream-mail-prepare", {
            "name": "fixture", "tracking_id": current["tracking_id"],
        })["handled"])
        self.assert_watch_waits(6 * 60)
        self.assertEqual(self.effects(), [effect])

    def test_scheduler_defers_mid_turn_mail_until_completion(self):
        self.seed(state="working", mode="project")
        self.control(complete=False)
        self.send("fixture-later-mail", "Perform the next synthetic task after this turn.")
        self.core.run("hold", "off")
        self.core.wait(lambda: self.finished() >= 1, seconds=15)
        checks = records(self.core.state / "browser-checks.jsonl")
        self.assertTrue(checks)
        self.assertTrue(all(row["complete"] is False for row in checks))
        self.assertEqual(self.effects(), [])
        self.assertEqual(self.core.sql(
            "SELECT count(*) FROM mail WHERE recipient='chatgpt:fixture' AND read_at IS NULL"), [(1,)])
        self.assert_watch_waits(2 * 60)
        self.assertEqual(records(self.core.state / "browser-checks.jsonl"), checks)
        before = self.finished()
        self.control(complete=True)
        self.restart_due_watch()
        self.core.wait(lambda: self.finished() > before and len(self.effects()) == 1, seconds=15)
        effect, = self.effects()
        self.assertEqual(effect["url"], URL)
        self.assertEqual(effect["mode"], "project")
        self.assertEqual(self.core.streams()["fixture"]["mail_turns"], 1)
        self.assertTrue(records(self.core.state / "browser-checks.jsonl")[-1]["complete"])


if __name__ == "__main__":
    unittest.main()
