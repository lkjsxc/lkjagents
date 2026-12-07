"""Real automation/worker mail dispatch with an isolated synthetic browser seam."""
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

from tests.m3.support import ROOT, Resident, cli


URL = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"

STOP_ADAPTER = """
from contextlib import contextmanager, redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import runpy
from types import SimpleNamespace

main = runpy.run_path(__ADAPTER__)["main"]
stop = runpy.run_path(main.__globals__["CHATGPT_PY"])["stop"]

@contextmanager
def route(browser, *, writer):
    assert (browser, writer) == ("local-extension", True)
    yield {"fixture_stop": True}

def browser(args, timeout, *, browser, env):
    assert browser == "local-extension" and env == {"fixture_stop": True}
    action, url_flag, url, label_flag, label, request_flag, request = args
    assert (action, url_flag, label_flag, label, request_flag) == (
        "stop", "--url", "--label", "fixture", "--close-request")
    assert request.startswith("command:")
    path = Path(os.environ["CREW_STATE"]) / "browser-control.json"
    def session(code, wait, route, *, mode):
        assert route == "local-extension" and mode == "xhigh" and url in code
        control = json.loads(path.read_text())
        assert url == control["url"]
        if control.get("stop_available", True):
            path.write_text(json.dumps({**control, "complete": True}))
            return {"ok": True, "stopped": True}, None
        return {"ok": False, "why": "Stop control unavailable"}, None

    stop.__globals__["session"] = session
    payload = StringIO()
    with redirect_stdout(payload):
        stop(SimpleNamespace(url=url, label=label, close_request=request, browser=browser))
    return json.loads(payload.getvalue())

main.__globals__.update(chatgpt_route=route, chatgpt_run=browser)
main()
"""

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
        source = Path(os.environ.get("CREW_TEST_CLOSE_ADAPTER", ROOT)).resolve()
        (adapter / "bin/crew_maintenance.py").write_text(
            MAINTENANCE.replace("__SOURCE__", repr(str(source))))
        stop_source = source / "bin/crew-adapters"
        (adapter / "bin/crew-adapters").write_text(STOP_ADAPTER.replace("__ADAPTER__", repr(str(stop_source))))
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

    def control(self, *, complete, **fields):
        pending = self.control_path.with_suffix(".new")
        pending.write_text(json.dumps({"url": URL, "complete": complete, **fields}))
        pending.replace(self.control_path)

    def seed(self, *, state="done", mode="xhigh", **fields):
        self.core.seed_streams({"fixture": {
            "state": state, "url": URL, "mode": mode, "browser": "local-extension",
            "prompt": "synthetic-prompt.md", "tracking_id": "fixture-tracking", "parent": "lead",
            "hold": mode == "xhigh", "started": "2026-11-29T01:00:00Z", **fields,
        }})

    def send(self, identity, text):
        result = self.core.run("send", "chatgpt:fixture", "--from", "lead", "--id", identity, "--", text)
        self.assertEqual(result["outcome"], "queued", result)

    def effects(self):
        return records(self.core.state / "browser-effects.jsonl")

    def test_close_working_stream_confirms_provider_stop_and_marks_late_mail(self):
        self.seed(state="working")
        self.control(complete=False)
        result = self.core.run("close", "chatgpt:fixture")
        self.assertEqual(result["outcome"], "closed")
        self.assertEqual(result["provider_stops"][0]["outcome"], "stopped")
        self.assertTrue(json.loads(self.control_path.read_text())["complete"])
        self.assertEqual(self.core.streams()["fixture"]["state"], "closed")

        done = self.core.run("done", "--from", "chatgpt:fixture", "--conversation",
                             "fixture-tracking", "Late final reply.")
        self.assertEqual(done["outcome"], "late_report")
        for _ in range(2):
            self.core.run("send", "lead", "--from", "chatgpt:fixture", "--conversation",
                          "fixture-tracking", "--id", "fixture-late", "--", "Late report.")
        self.assertEqual(self.core.sql(
            "SELECT delivery FROM mail WHERE recipient='lead' AND json_extract(row,'$.from')='chatgpt:fixture'"
            " ORDER BY rowid"), [("passive",), ("passive",)])
        done, message = [row for row in self.core.mail() if row["from"] == "chatgpt:fixture"]
        self.assertEqual(done["kind"], "done")
        self.assertTrue(all(row["late"] and row["text"].startswith("[LATE after stream close]")
                            for row in (done, message)))

    def test_reused_stream_keeps_old_connector_reports_passive(self):
        sender = "chatgpt:fixture"
        old = "fixture-original-conversation"
        self.seed(state="stopped", mail_lifetime=old, parent="old-parent")
        self.assertEqual(self.core.run("close", sender)["outcome"], "closed")
        url = "https://chatgpt.com/c/abcdef01-abcd-ef01-2345-6789abcdef01"
        tracked = self.core.callback("stream-track", {"name": "fixture", "row": {
            "url": url, "state": "working", "mode": "xhigh",
            "browser": "local-extension", "parent": "lead",
        }})
        current = tracked["conversation"]
        self.assertNotEqual(current, old)
        self.core.sql("INSERT INTO tasks(row) VALUES(?)",
                      (json.dumps({"id": "task:replacement", "owner": sender, "status": "active"}),),
                      write=True)
        self.core.run("queue", "fixture", "add", "Replacement ticket.", json_output=False)
        replacement = self.core.streams()["fixture"]
        previous = ("--from", sender, "--conversation", old)
        active = ("--from", sender, "--conversation", current)

        for _ in range(2):
            self.core.run("send", "lead", *previous, "--kind", "question", "--id", "old-question",
                          "Old conversation question.")
        conflict = self.core.run("send", "lead", *active, "--kind", "question", "--id", "old-question",
                                 "Old conversation question.", ok=False)
        self.assertNotEqual(conflict.returncode, 0, conflict)
        done = self.core.run("done", *previous, "--force", "Old conversation finished.")
        self.assertEqual((done["outcome"], done["parent"]), ("late_report", "old-parent"))
        proposal = self.core.run("meta", *previous, "Old conversation proposal.")
        self.assertEqual(proposal["outcome"], "late_report")
        unbound = self.core.run("done", "--from", sender, "Conversation unknown.")
        self.assertEqual(unbound["reason"], "stream_unbound")
        for action in (("next",), ("done", "1", "Old ticket report.")):
            refused = self.core.run("queue", "fixture", *previous, *action, ok=False)
            self.assertNotEqual(refused.returncode, 0, refused)
            self.assertIn("stream_replaced", refused.stdout + refused.stderr)
            unbound_queue = self.core.run("queue", "fixture", "--from", sender, *action, ok=False)
            self.assertIn("stream_unbound", unbound_queue.stdout + unbound_queue.stderr)
        observed = self.core.run("_callback", "stream-observe", input=json.dumps({
            "name": "fixture", "tracking_id": "fixture-tracking", "watch": True,
            "observation": {"ok": True, "state": "working", "url": url},
        }), ok=False)
        self.assertNotEqual(observed.returncode, 0, observed)
        self.assertIn("stream_binding", observed.stdout + observed.stderr)
        self.assertEqual(self.core.streams()["fixture"], replacement)
        self.assertEqual(self.core.sql("SELECT status FROM task_policy WHERE id='task:replacement'"), [("active",)])
        self.assertEqual(self.core.sql("SELECT status FROM task_policy WHERE id='queue:fixture:1'"), [("ready",)])
        self.assertEqual(self.core.sql(
            "SELECT kind FROM events WHERE kind IN ('done','meta') AND json_extract(metadata,'$.from')=?",
            (sender,)), [])
        reports = self.core.sql(
            "SELECT delivery,row FROM mail WHERE json_extract(row,'$.sender_conversation')=?", (old,))
        self.assertEqual(len(reports), 3)
        for delivery, payload in reports:
            report = json.loads(payload)
            self.assertEqual(delivery, "passive")
            self.assertTrue(report["late"])
            self.assertEqual(report["late_reason"], "stream_replaced")
            self.assertTrue(report["text"].startswith("[LATE after stream close]"))

        self.core.run("queue", "fixture", *active, "next", json_output=False)
        self.assertIn("beat", self.core.streams()["fixture"])
        self.assertEqual(self.core.run("done", *active, "Replacement finished.")["outcome"], "done")
        self.assertEqual(self.core.streams()["fixture"]["summary"], "Replacement finished.")
        self.assertEqual(self.core.sql("SELECT status FROM task_policy WHERE id='task:replacement'"), [("done",)])

    def test_pre_binding_prompt_reports_until_its_stream_is_replaced(self):
        sender = "chatgpt:fixture"
        caller = ("--from", sender)
        self.seed(state="stopped", legacy_report_tracking="fixture-tracking", parent="fixture-parent")
        self.core.sql("INSERT INTO tasks(row) VALUES(?)", (json.dumps({
            "id": "task:legacy", "owner": sender, "status": "active",
        }),), write=True)
        self.core.run("queue", "fixture", "add", "Legacy ticket.", json_output=False)
        self.assertIn("Legacy ticket.", self.core.run("queue", "fixture", *caller, "next", json_output=False))
        self.core.run("queue", "fixture", *caller, "done", "1", "Legacy ticket finished.", json_output=False)
        self.core.run("send", "fixture-parent", *caller, "--id", "legacy-report", "Legacy progress.")
        self.assertEqual(self.core.sql("SELECT delivery FROM mail WHERE id='legacy-report'"), [("admitted",)])
        self.assertEqual(self.core.run("meta", *caller, "Legacy proposal.")["outcome"], "meta_recorded")
        done = self.core.run("done", *caller, "Legacy work finished.")
        self.assertEqual((done["outcome"], done["parent"]), ("done", "fixture-parent"))
        self.assertEqual(self.core.streams()["fixture"]["state"], "done")
        self.assertEqual(self.core.sql("SELECT status FROM task_policy WHERE id='task:legacy'"), [("done",)])

        self.assertEqual(self.core.run("close", sender)["outcome"], "closed")
        closed = self.core.run("done", *caller, "Report after close.")
        self.assertEqual((closed["outcome"], closed["reason"]), ("late_report", "stream_closed"))
        tracked = self.core.callback("stream-track", {"name": "fixture", "row": {
            "url": "https://chatgpt.com/c/abcdef01-abcd-ef01-2345-6789abcdef01",
            "state": "working", "mode": "xhigh", "browser": "local-extension",
        }})
        self.assertNotEqual(tracked["conversation"], "fixture-tracking")
        replacement = self.core.streams()["fixture"]
        self.assertNotIn("legacy_report_tracking", replacement)
        late = self.core.run("done", *caller, "Late report after replacement.")
        self.assertEqual((late["outcome"], late["reason"]), ("late_report", "stream_unbound"))
        self.assertEqual(self.core.streams()["fixture"], replacement)

    def test_legacy_job_run_persists_the_submitting_conversation(self):
        owner = "chatgpt:fixture"
        self.seed(state="stopped", legacy_report_tracking="fixture-tracking")
        with self.core.stopped():
            config = json.loads(self.core.config.read_text())
            self.core.config.write_text(json.dumps({**config, "detached_jobs": True}))
            # Job preparation stops at this file before reaching the service manager.
            (self.core.state / "jobs").touch()
        job = self.core.run("job", "run", "legacy-job", "--from", owner, "--", "/usr/bin/true")
        self.assertEqual(job["conversation"], "fixture-tracking")
        stored = self.core.meta(f"detached-job:{owner}:legacy-job")
        self.assertEqual(stored["id"], job["id"])
        self.assertEqual(stored["conversation"], "fixture-tracking")

    def test_legacy_queue_next_requires_the_current_tracking_marker(self):
        caller = ("--from", "chatgpt:fixture")
        self.core.run("queue", "fixture", "add", "Legacy work.", json_output=False)

        def ticket():
            [(status, reservation)] = self.core.sql(
                "SELECT status,json_extract(row,'$.reservation')"
                " FROM task_policy WHERE id='queue:fixture:1'")
            return status, reservation

        def refused():
            before = self.core.streams()["fixture"]
            result = self.core.run("queue", "fixture", *caller, "next", ok=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("stream_unbound", result.stderr + result.stdout)
            self.assertEqual(self.core.streams()["fixture"], before)

        self.seed(state="stopped", legacy_report_tracking="earlier-tracking")
        refused()
        self.assertEqual(ticket(), ("ready", None))

        self.seed(state="stopped", legacy_report_tracking="fixture-tracking")
        self.assertIn("Legacy work.", self.core.run("queue", "fixture", *caller, "next", json_output=False))
        self.assertIn("beat", self.core.streams()["fixture"])
        reserved = ticket()
        self.assertEqual(reserved[0], "active")
        self.assertTrue(reserved[1])

        self.seed(state="stopped", tracking_id="replacement", mail_lifetime="new-conversation")
        refused()
        self.assertEqual(ticket(), reserved)

    def test_lead_can_finish_tracked_queue_tickets(self):
        self.seed(state="stopped", beat="2026-11-29T02:00:00Z")
        stream = self.core.streams()["fixture"]
        env = {**self.core.env, "CREW_NAME": "lead"}
        for ticket, caller in ((1, ()), (2, ("--from", "lead"))):
            with self.subTest(caller=caller):
                self.core.run("queue", "fixture", "add", "Synthetic work.", json_output=False)
                cli(self.core.state, "queue", "fixture", *caller, "done", ticket, "Lead completed.",
                    env=env, json_output=False)
                self.assertEqual(self.core.sql(
                    "SELECT status,json_extract(row,'$.summary') FROM tasks"
                    " WHERE json_extract(row,'$.id')=?", (f"queue:fixture:{ticket}",)),
                    [("done", "Lead completed.")])
        self.assertEqual(self.core.streams()["fixture"], stream)

    def test_codex_seat_can_reserve_tracked_queue_ticket(self):
        self.seed(state="stopped", beat="2026-11-29T02:00:00Z")
        stream = self.core.streams()["fixture"]
        env = {**self.core.env, "CREW_NAME": "codex-fixture"}
        self.core.run("queue", "fixture", "add", "Codex work.", json_output=False)
        result = cli(self.core.state, "queue", "fixture", "next", env=env, json_output=False)
        self.assertIn("Codex work.", result)
        [(status, reservation)] = self.core.sql(
            "SELECT status,json_extract(row,'$.reservation') FROM task_policy WHERE id='queue:fixture:1'")
        self.assertEqual(status, "active")
        self.assertTrue(reservation)
        self.assertEqual(self.core.streams()["fixture"], stream)

    def test_queue_without_stream_row_can_reserve_and_finish(self):
        self.core.run("queue", "queue-only", "add", "Work without a stream.", json_output=False)
        caller = ("--from", "chatgpt:queue-only")
        result = self.core.run("queue", "queue-only", *caller, "next", json_output=False)
        self.assertIn("Work without a stream.", result)
        self.core.run("queue", "queue-only", *caller, "done", "1", "Finished.", json_output=False)
        self.assertEqual(self.core.sql(
            "SELECT status FROM task_policy WHERE id='queue:queue-only:1'"), [("done",)])
        self.assertNotIn("queue-only", self.core.streams())

    def test_reused_stream_does_not_receive_old_detached_job_completion(self):
        owner = "chatgpt:fixture"
        self.seed(state="stopped", mail_lifetime="fixture-old-job-conversation")

        def running(name, conversation):
            identity = hashlib.sha256(name.encode()).hexdigest()
            path = self.core.state / "jobs" / identity / "output.log"
            path.parent.mkdir(parents=True)
            row = {"id": identity, "owner": owner, "name": name,
                   "unit": f"crew-job-{identity}.service", "argv": ["/usr/bin/true"],
                   "worktree": str(self.core.state), "log_path": str(path),
                   "phase": "running", "stop_requested": False,
                   "admitted_at": datetime.now(timezone.utc).isoformat()}
            if conversation is not None:
                row["conversation"] = conversation
            self.core.seed_meta(f"detached-job:{owner}:{name}", row)
            return row

        def service_exit(job):
            directory = Path(job["log_path"]).parent
            subprocess.run([os.environ["CREW_EXECUTABLE"], "job-exit", os.fsencode(directory).hex()],
                           env={**os.environ, "SERVICE_RESULT": "success", "EXIT_CODE": "exited",
                                "EXIT_STATUS": "0"}, check=True, capture_output=True, timeout=5)

        # Model services still running across the Core restart. The production
        # exit recorder provides their receipts only after the name is reused.
        old = running("old-job", "fixture-old-job-conversation")
        unbound = running("pre-cutover-job", None)
        self.assertEqual(self.core.run("close", owner)["outcome"], "closed")
        url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef02"
        tracked = self.core.callback("stream-track", {"name": "fixture", "row": {
            "url": url, "state": "working", "mode": "project", "browser": "local-extension",
        }})
        self.assertNotEqual(tracked["conversation"], old["conversation"])
        self.control(complete=True, url=url)
        with self.core.stopped():
            config = json.loads(self.core.config.read_text())
            self.core.config.write_text(json.dumps({**config, "detached_jobs": True}))
            service_exit(old)
            service_exit(unbound)

        def receipt(job):
            rows = self.core.sql("SELECT recipient,delivery,row FROM mail WHERE id=?", ("job:" + job["id"],))
            self.assertEqual(len(rows), 1)
            recipient, delivery, payload = rows[0]
            return recipient, delivery, json.loads(payload)

        for job, reason in ((old, "stream_replaced"), (unbound, "stream_unbound")):
            status = self.core.run("job", "wait", job["name"], "--from", owner, "--id", job["id"], "--timeout", "5")
            self.assertEqual((status["phase"], status["exit_code"]), ("exited", 0))
            recipient, delivery, mail = receipt(job)
            self.assertEqual((recipient, delivery), ("lead", "passive"))
            self.assertEqual(mail["late_reason"], reason)
            self.assertEqual(mail["job_owner"], owner)
            self.assertEqual(mail.get("recipient_conversation"), job.get("conversation"))
            self.assertNotIn("delivery_route", mail)
        self.assertEqual(self.core.mail(owner), [])
        self.assertEqual(self.core.sql("SELECT count(*) FROM wakes WHERE recipient IN (?, 'lead')", (owner,)), [(0,)])
        self.assertEqual(self.effects(), [])

        # A job bound to the replacement can still deliver via the real scheduler.
        with self.core.stopped():
            current = running("current-job", tracked["conversation"])
            service_exit(current)
        self.core.run("hold", "off")
        self.core.wait(lambda: self.finished() >= 1 and len(self.effects()) == 1, seconds=15)
        effect, = self.effects()
        self.assertEqual(effect["url"], url)
        self.assertIn("Detached job current-job finished (exit 0)", effect["message"])
        self.assertNotIn("old-job", effect["message"])
        self.assertNotIn("pre-cutover-job", effect["message"])
        recipient, delivery, mail = receipt(current)
        self.assertEqual((recipient, delivery, mail["stream_lifetime"], mail["recipient_conversation"]),
                         (owner, "admitted", tracked["conversation"], tracked["conversation"]))

    def test_close_reports_still_running_with_the_original_address(self):
        self.seed(state="working")
        self.control(complete=False, stop_available=False)
        result = self.core.run("close", "chatgpt:fixture", ok=False)
        self.assertEqual(result.returncode, 2)
        result = json.loads(result.stdout)
        self.assertEqual(result["outcome"], "still_running")
        self.assertEqual(result["url"], URL)
        self.assertEqual(result["provider_stops"][0]["why"], "Stop control unavailable")
        self.assertFalse(json.loads(self.control_path.read_text())["complete"])
        self.assertEqual(self.core.streams()["fixture"]["state"], "closed")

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

    def stopped_at_capacity(self, *, prior_mail):
        # The two incident rows differed in whether tracking_id had changed
        # after a prior mail turn. Neither should require a fresh lifetime.
        fields = {"mail_lifetime": "fixture-lifetime", "mail_turns": 3,
                  "mail_user_message_id": "fixture-initial-user"} if prior_mail else {}
        self.seed(state="stopped", research_watch={"url": URL, "completion": {"observed": True}},
                  **fields)
        # Real in-flight xhigh reservations hold all three slots without
        # making extra provider status calls in this fixture.
        stamp = datetime.now(timezone.utc).isoformat()
        for i in range(3):
            name = f"blocker-{i}"
            action = f"launch-{i}"
            row = {"state": "admitted", "mode": "xhigh", "launch_pending": action}
            self.core.sql("INSERT INTO streams(name,row) VALUES(?,?)", (name, json.dumps(row)), write=True)
            self.core.seed_meta("stream-launch:" + action,
                                {"id": action, "name": name, "stage": "attempted", "attempted_at": stamp})
        self.send("fixture-stopped-mail", "Resume the stopped turn in its own conversation.")
        mail, = self.core.mail("chatgpt:fixture")
        self.assertEqual(mail["stream_lifetime"], "fixture-lifetime" if prior_mail else "fixture-tracking")
        self.core.run("hold", "off")
        self.core.wait(lambda: self.finished() >= 1, seconds=15)
        ready = self.core.streams()["fixture"]["continuation_request"]
        self.assertEqual(ready["stage"], "ready")
        self.assertEqual(self.effects(), [])
        self.assertIsNone(self.core.meta("mail-output:fixture-stopped-mail"))
        self.assertEqual(self.core.sql("SELECT read_at FROM mail WHERE id='fixture-stopped-mail'"), [(None,)])
        # Release one synthetic slot and advance the fixture's scheduler to
        # its next due watch without waiting five real minutes.
        before = self.finished()
        with self.core.stopped():
            self.core.sql("UPDATE streams SET row=json_set(row,'$.state','closed') WHERE name='blocker-0'", write=True)
            key = "maintenance-last:" + hashlib.sha256(b"watch:fixture").hexdigest()
            self.core.sql("DELETE FROM meta WHERE key=?", (key,), write=True)
        self.core.wait(lambda: self.finished() > before and len(self.effects()) == 1, seconds=15)
        effect, = self.effects()
        self.assertEqual(effect["action_id"], ready["id"])
        self.assertEqual(effect["url"], URL)
        self.assertEqual(self.core.streams()["fixture"]["mail_turns"], 4 if prior_mail else 1)
        self.assertEqual(self.core.meta("mail-output:fixture-stopped-mail")["state"], "printed")
        self.assertEqual(self.core.meta("stream-continuation:" + effect["action_id"])["stage"], "confirmed")
        before = self.finished()
        self.restart_due_watch()
        self.core.wait(lambda: self.finished() > before, seconds=15)
        self.assertEqual(self.effects(), [effect])

    def test_stopped_stream_with_prior_mail_waits_for_capacity_and_sends_once(self):
        self.stopped_at_capacity(prior_mail=True)

    def test_stopped_stream_without_prior_mail_waits_for_capacity_and_sends_once(self):
        self.stopped_at_capacity(prior_mail=False)

    def test_done_legacy_job_mail_is_swept_without_a_provider_turn_even_after_restart(self):
        self.seed(mode="project")
        message = "Detached job fixture finished (exit 0). Log: /fixture/output.log"
        row = {"id": "job:fixture", "from": "core", "to": "chatgpt:fixture", "text": message,
               "kind": "done", "delivery_route": "chatgpt_prompt",
               "stream_lifetime": "fixture-tracking", "stream_url": URL}
        self.core.sql("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?, 'admitted')",
                      (row["id"], row["to"], json.dumps(row), hashlib.sha256(message.encode()).hexdigest()),
                      write=True)
        self.core.run("hold", "off")
        self.core.wait(lambda: self.finished() >= 1, seconds=15)
        self.assertEqual(self.effects(), [])
        self.assertEqual(records(self.core.state / "browser-checks.jsonl"), [])
        self.assertEqual(self.core.streams()["fixture"]["state"], "done")
        self.assertEqual(self.core.sql("SELECT json_extract(row,'$.delivery_route'),read_at FROM mail WHERE recipient='chatgpt:fixture'"), [("inbox", None)])
        self.assert_watch_waits(25 * 60)
        self.assertEqual(self.effects(), [])
        self.assertEqual(self.core.streams()["fixture"]["state"], "done")
        self.assertEqual(self.core.sql("SELECT count(*) FROM meta WHERE key GLOB 'stream-continuation:*'"), [(0,)])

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
