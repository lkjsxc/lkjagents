"""Real Rust CLI/Core and browser flocks with a counted disposable transport."""
from contextlib import contextmanager
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest

from tests.m3.support import BINARY, ROOT, Resident


URL = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
NEXT = URL[:-1] + "2"
THIRD = URL[:-1] + "3"
FOURTH = URL[:-1] + "4"
FIFTH = URL[:-1] + "5"
SIXTH = URL[:-1] + "6"
SEVENTH = URL[:-1] + "7"

HOLD_LOCK = """
import fcntl, sys
with open(sys.argv[1], "a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    print("locked", flush=True)
    sys.stdin.read()
"""

TRANSPORT = """
from datetime import datetime, timezone
import json, os, sqlite3, sys
from pathlib import Path

operation = sys.argv[3]
scenario = os.environ.get("CREW_FIXTURE_BROWSER", "")
witness = Path(os.environ["CREW_FIXTURE_WITNESS"])
if operation == "submit" and scenario != "refuse":
    # Independently read the committed grant before counting the external effect.
    state = Path(os.environ["CREW_STATE"])
    with sqlite3.connect(f"file:{state}/crew.db?mode=ro", uri=True) as db:
        label = sys.argv[sys.argv.index("--label") + 1]
        rows = db.execute(
            '''
            SELECT key, json_extract(value,'$.name') FROM meta
            WHERE (key GLOB 'stream-launch:*' OR key GLOB 'stream-continuation:*')
            AND json_extract(value,'$.stage')='attempted'
            ''',
        ).fetchall()
    grant, = [key for key, name in rows if label in (name, name + "-c1")]
    with witness.open("a") as file:
        print(json.dumps({"operation": operation, "grant": grant}), file=file)
    if scenario == "lost-ack":
        sys.exit(1)
    response = {"ok": True, "url": os.environ["CREW_FIXTURE_NEXT"]}
    if os.environ.get("CREW_FIXTURE_LIVE_SUBMIT") == "1":
        response.update(activity="working", observed_at=datetime.now(timezone.utc).isoformat())
elif operation == "submit":
    response = {"ok": False, "sent": False, "why": "owned positive pre-send guard"}
else:
    url = sys.argv[sys.argv.index("--url") + 1]
    with witness.open("a") as file:
        print(json.dumps({"operation": operation, "url": url}), file=file)
    working = scenario == "working"
    response = {"ok": True, "state": "working" if working else "stopped", "url": url,
                "turn_state": "in_progress" if working else "complete", "stop_button": working,
                "checked": datetime.now(timezone.utc).isoformat()}
print(json.dumps(response))
"""


class BrowserDispatchContention(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="browser-dispatch-contention-")))
        adapter = root / "adapter"
        shutil.copytree(ROOT / "bin", adapter / "bin", ignore=shutil.ignore_patterns("__pycache__"))
        (adapter / "browser").mkdir()
        (adapter / "browser/chatgpt.py").write_text(TRANSPORT)
        with (adapter / "bin/browser_runtime.py").open("a") as runtime:
            runtime.write("""
EXTENSION_LOCK_SECONDS = float(os.environ.get("CREW_FIXTURE_LOCK_SECONDS", "5"))
enabled_channel = lambda: "chrome-beta"
plain_browser_record = lambda: {"channel": "chrome-beta"}
check_desktop_idle = lambda *args, **kwargs: "a" * 32
""")
        with (adapter / "bin/crew_callbacks.py").open("a") as callbacks:
            callbacks.write("""
fixture_call = call
def call(operation, payload=None):
    fault = os.environ.get("CREW_FIXTURE_CALLBACK")
    if fault == "miss-grant" and operation == "stream-dispatch":
        raise RuntimeError("fixture request was never delivered")
    result = fixture_call(operation, payload)
    if (fault, operation) in (("lose-begin", "stream-begin"), ("lose-grant", "stream-dispatch")):
        raise RuntimeError("fixture acknowledgement lost")
    return result
""")
        self.browser = root / "browser"
        self.browser.mkdir(mode=0o700)
        (self.browser / "extension-token").touch()
        launcher = self.enterContext(socket.socket(socket.AF_UNIX))
        launcher.bind(str(self.browser / "extension-launch.sock"))
        self.witness = root / "external.jsonl"
        self.prompt = root / "fixture.md"
        self.prompt.write_text("Disposable test prompt.\n")
        self.core = self.enterContext(Resident(root / "state", adapter_root=adapter, environment={
            "CREW_BROWSER_DIR": str(self.browser),
            "CREW_FIXTURE_WITNESS": str(self.witness),
            "CREW_FIXTURE_NEXT": NEXT,
        }))
        self.adapter = adapter / "bin/crew-adapters"

    def process(self, *args, **fault):
        process = subprocess.Popen([str(BINARY), *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   env={**os.environ, **self.core.env, **fault}, text=True)
        self.addCleanup(self.reap, process)
        return process

    @staticmethod
    def reap(process):
        if process.poll() is None:
            process.kill()
        process.communicate(timeout=10)

    def submit(self, name="fixture", *, mode="project", **fault):
        return self.process("chatgpt", "submit", name, "--prompt", str(self.prompt),
                            "--browser", "local-extension", "--parent", "lead", "--mode", mode, **fault)

    @contextmanager
    def hold_lock(self, name="lifecycle.lock"):
        with subprocess.Popen([sys.executable, "-c", HOLD_LOCK, str(self.browser / name)],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as holder:
            self.assertEqual(holder.stdout.readline(), "locked\n")
            try:
                yield
            finally:
                holder.stdin.close()
                self.assertEqual(holder.wait(timeout=5), 0)

    def writer_waiting(self):
        with (self.browser / "submit.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
        return False

    def effects(self, operation):
        if not self.witness.exists():
            return []
        return [row for row in map(json.loads, self.witness.read_text().splitlines())
                if row["operation"] == operation]

    def finish(self, process, code):
        stdout, stderr = process.communicate(timeout=15)
        self.assertEqual(process.returncode, code, (stdout, stderr))
        return stdout, stderr

    def watch(self, *names, **fault):
        result = subprocess.run([sys.executable, "-I", str(self.adapter), "_watch-stream", *names],
                                capture_output=True, env={**os.environ, **self.core.env, **fault},
                                text=True, timeout=12)
        self.assertEqual((result.returncode, result.stderr), (0, ""))

    def assert_no_dispatch(self):
        self.assertEqual(self.effects("submit"), [])
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='stream_dispatch'"), [(0,)])

    def test_short_contention_waits_and_dispatches_once(self):
        watcher = {"state": "working", "url": URL, "browser": "local-extension", "last_check": "working"}
        self.core.seed_streams({"watcher": watcher})
        with self.hold_lock():
            process = self.submit()
            self.core.wait(self.writer_waiting)
            self.watch()
            self.assertEqual(self.effects("status"), [])
            self.assertEqual(self.core.streams(), {"watcher": watcher})
            self.assertEqual(self.core.sql("SELECT count(*) FROM commands WHERE json_extract(body,'$.op')='stream_begin'"),
                             [(0,)])
        stdout, _ = self.finish(process, 0)
        self.assertEqual(json.loads(stdout)["url"], NEXT)
        grant, = self.effects("submit")
        self.assertEqual(self.core.meta(grant["grant"])["stage"], "confirmed")

    def test_lock_deadline_leaves_no_reservation_or_seat(self):
        with self.hold_lock():
            stdout, _ = self.finish(self.submit(CREW_FIXTURE_LOCK_SECONDS="0.2"), 75)
            self.assertIs(json.loads(stdout)["sent"], False)
        self.assert_no_dispatch()
        self.assertEqual(self.core.streams(), {})
        self.assertEqual(self.core.sql("SELECT name FROM principals WHERE kind='stream'"), [])
        self.assertEqual(self.core.sql("SELECT key FROM meta WHERE key GLOB 'stream-launch:*'"), [])

    def test_lost_post_dispatch_ack_stays_fenced_across_retry(self):
        self.finish(self.submit(CREW_FIXTURE_BROWSER="lost-ack"), 2)
        grant, = self.effects("submit")
        self.assertEqual(self.core.meta(grant["grant"])["stage"], "uncertain")
        self.assertEqual(self.core.streams()["fixture"]["state"], "unconfirmed")
        with self.core.stopped():
            pass
        self.finish(self.submit(), 2)
        self.assertEqual(self.effects("submit"), [grant])

    def test_pre_grant_failures_cancel_but_lost_grant_keeps_the_fence(self):
        for fault in ("lose-begin", "miss-grant"):
            with self.subTest(fault=fault):
                self.finish(self.submit(CREW_FIXTURE_CALLBACK=fault), 1)
                self.assertEqual(self.core.streams(), {})
        self.assertEqual(self.core.sql(
            "SELECT json_extract(value,'$.stage') FROM meta WHERE key GLOB 'stream-launch:*' ORDER BY key"),
            [("refused",), ("refused",)])
        self.assert_no_dispatch()
        self.finish(self.submit(CREW_FIXTURE_CALLBACK="lose-grant"), 2)
        self.assertEqual(self.core.streams()["fixture"]["state"], "unconfirmed")
        self.finish(self.submit(), 2)
        self.assertEqual(self.effects("submit"), [])

    def test_positive_pre_send_refusal_releases_an_untracked_name(self):
        self.finish(self.submit(CREW_FIXTURE_BROWSER="refuse"), 1)
        self.assertEqual(self.core.streams(), {})
        self.finish(self.submit(), 0)
        self.assertEqual(len(self.effects("submit")), 1)

    def test_watcher_continuation_sends_only_after_the_committed_grant(self):
        self.core.seed_streams({"fixture": {
            "state": "stopped", "url": URL, "browser": "local-extension", "prompt": str(self.prompt),
        }})
        self.watch()
        self.assertEqual(len(self.effects("status")), 1)
        self.assert_no_dispatch()
        self.watch()
        self.assertEqual(len(self.effects("status")), 2)
        grant, = self.effects("submit")
        self.assertTrue(grant["grant"].startswith("stream-continuation:"))
        self.assertEqual(self.core.meta(grant["grant"])["stage"], "confirmed")
        self.assertEqual(self.core.streams()["fixture"]["url"], NEXT)

    def test_watcher_observes_held_rows_without_automatic_actions(self):
        # A held conversation can still occupy a provider seat. A complete
        # stopped observation must clear its liveness without continuing it.
        now = int(time.time() * 1000)
        held = {"state": "stopped", "hold": True, "url": URL, "last_check": "working",
                "prompt": str(self.prompt), "mode": "project",
                "liveness": {"url": URL, "at_ms": now, "until_ms": now + 60_000}}
        unheld = {"state": "working", "url": NEXT, "last_check": "working"}
        self.core.seed_streams({"held": held, "unheld": unheld})
        before = time.monotonic()
        with self.hold_lock():
            self.watch()
        with self.hold_lock("submit.lock"):
            self.watch()
        self.assertLess(time.monotonic() - before, 4)
        self.assertEqual(self.effects("status"), [])
        self.assertEqual(self.core.streams(), {"held": held, "unheld": unheld})
        self.watch()
        self.assertCountEqual([effect["url"] for effect in self.effects("status")], [URL, NEXT])
        rows = self.core.streams()
        self.assertIs(rows["held"]["hold"], True)
        self.assertEqual(rows["held"]["state"], "stopped")
        self.assertEqual(rows["held"]["last_check"], "stopped")
        self.assertIsNone(rows["held"]["liveness"]["until_ms"])
        self.assertEqual(rows["unheld"]["state"], "stopped")
        self.assertEqual(self.effects("stop"), [])
        self.assert_no_dispatch()
        self.assertEqual(self.core.sql("SELECT key FROM meta WHERE key GLOB 'stream-continuation:*'"), [])

    def track(self, name, url, mode):
        self.finish(self.process("chatgpt", "track", name, "--url", url, "--mode", mode), 0)

    def assert_capacity_refused(self, name, mode, limit, blockers):
        stdout, _ = self.finish(self.submit(name, mode=mode), 1)
        refused = json.loads(stdout)
        caption = "xhigh" if mode == "xhigh" else "pro"
        self.assertIn(f"ChatGPT {caption} capacity is {limit}", refused["why"])
        self.assertIs(refused["sent"], False)
        self.assertEqual({b["name"] for b in refused["blockers"]}, set(blockers))
        self.assertTrue(all(b["reason"] == "verified_live" for b in refused["blockers"]))
        self.assertNotIn(name, self.core.streams())

    def test_pro_and_xhigh_caps_are_independent_of_tracking(self):
        # Each verified provider conversation has a distinct identity within
        # its mode. Tracking a name is registration, not a seat reservation.
        self.core.seed_streams({
            "held-pro": {"state": "working", "hold": True, "url": URL, "mode": "project",
                         "tracking_id": "held-project-lifetime"},
            "legacy-pro": {"state": "working", "url": NEXT,
                           "started": datetime.now(timezone.utc).isoformat()},
            "finished": {"state": "done", "url": NEXT, "mode": "xhigh"},
        })
        self.watch("held-pro", "legacy-pro", CREW_FIXTURE_BROWSER="working")
        self.assert_capacity_refused("third-pro", "project", 2, {"held-pro", "legacy-pro"})
        self.track("unverified-pro", THIRD, "project")
        self.assertNotIn("liveness", self.core.streams()["unverified-pro"])
        self.assert_no_dispatch()

        self.track("research-one", FOURTH, "xhigh")
        self.watch("research-one", CREW_FIXTURE_BROWSER="working")
        self.finish(self.submit("research-two", mode="xhigh", CREW_FIXTURE_NEXT=FIFTH,
                                CREW_FIXTURE_LIVE_SUBMIT="1"), 0)
        self.track("research-three", SIXTH, "xhigh")
        self.watch("research-three", CREW_FIXTURE_BROWSER="working")
        self.assert_capacity_refused("fourth-xhigh", "xhigh", 3,
                                     {"research-one", "research-two", "research-three"})
        self.track("unverified-xhigh", THIRD, "xhigh")
        self.assertNotIn("liveness", self.core.streams()["unverified-xhigh"])
        self.assertEqual(len(self.effects("submit")), 1)
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='stream_dispatch'"), [(1,)])

        self.core.run("done", "--from", "chatgpt:held-pro", "--conversation",
                      "held-project-lifetime", "disposable completion")
        self.finish(self.submit("third-pro", CREW_FIXTURE_NEXT=SEVENTH,
                                CREW_FIXTURE_LIVE_SUBMIT="1"), 0)
        self.assert_capacity_refused("still-full-xhigh", "xhigh", 3,
                                     {"research-one", "research-two", "research-three"})

    def test_concurrent_tracking_is_free_but_dispatch_cannot_claim_same_slot(self):
        self.core.seed_streams({"first": {"state": "working", "url": URL, "hold": True}})
        self.watch("first", CREW_FIXTURE_BROWSER="working")
        candidates = [self.process("chatgpt", "track", name, "--url", url, "--mode", "project")
                      for name, url in (("second", NEXT), ("third", THIRD))]
        for candidate in candidates:
            self.finish(candidate, 0)
        rows = self.core.streams()
        self.assertEqual(set(rows), {"first", "second", "third"})
        self.assertTrue(all("liveness" not in rows[name] for name in ("second", "third")))

        candidates = [self.submit(name, CREW_FIXTURE_NEXT=url, CREW_FIXTURE_LIVE_SUBMIT="1")
                      for name, url in (("launch-two", FOURTH), ("launch-three", FIFTH))]
        outputs = [candidate.communicate(timeout=15) for candidate in candidates]
        self.assertEqual(sorted(candidate.returncode for candidate in candidates), [0, 1], outputs)
        winner = "launch-two" if candidates[0].returncode == 0 else "launch-three"
        loser = 1 if candidates[0].returncode == 0 else 0
        refusal = json.loads(outputs[loser][0])
        self.assertIs(refusal["sent"], False)
        self.assertEqual({b["name"] for b in refusal["blockers"]}, {"first", winner})
        self.assertEqual(len(self.effects("submit")), 1)
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='stream_dispatch'"), [(1,)])


if __name__ == "__main__":
    unittest.main()
