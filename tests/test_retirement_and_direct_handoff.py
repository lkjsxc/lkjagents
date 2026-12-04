"""Exercise P2 through the Rust CLI with a disposable Store and independent SQLite reads."""

import hashlib
import json
from pathlib import Path
import sqlite3
from tempfile import TemporaryDirectory
import time
import unittest
from datetime import datetime, timezone

from tests.m3.support import Resident, cli


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def row(identity, status, **fields):
    return json.dumps({
        "id": identity, "owner": "lead", "status": status, "project": "fixture",
        "title": identity, "source_refs": ["fixture://generated"], **fields,
    })


class RetirementAndDirectHandoff(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.core = self.enterContext(Resident(self.root / "state"))
        self.manifest = self.root / "manifest.json"

    def seed(self, task):
        self.core.sql("INSERT INTO tasks(row) VALUES(?)", (task,), write=True)
        return task

    def prepare(self, tasks):
        payload = {"reason": "retired_proof_gate", "tasks": [
            {"id": json.loads(task)["id"], "expected_row_sha256": digest(task),
             "superseded_by": "fixture://retired-gate-receipt"}
            for task in reversed(tasks)
        ]}
        self.manifest.write_text(json.dumps(payload))
        return ("ledger", "triage", "--manifest", self.manifest)

    def apply(self, args, plan, **kwargs):
        return self.core.run(*args, "--apply", "--expect-sha256", plan["plan_sha256"], **kwargs)

    def cut(self):
        return dict(self.core.sql("SELECT id,row FROM tasks"))

    def test_archive_preserves_exact_active_rows_fences_and_foreign_keys(self):
        retired = [self.seed(row(f"task:retired-{n}", "blocked")) for n in range(128)]
        active = [self.seed(row(f"task:project-{n}", "active")) for n in range(16)]
        fenced = [self.seed(row(f"task:fenced-{n}", "blocked")) for n in range(8)]
        for task in fenced:
            identity = json.loads(task)["id"]
            self.core.sql("INSERT INTO attempts(id,task_id,state,owner) VALUES(?,?,'uncertain','lead')",
                          (identity, identity), write=True)
        self.core.sql("INSERT INTO attempts(id,task_id,state,owner) VALUES('prior','task:retired-0','consumed','lead')",
                      write=True)
        args = self.prepare(retired)
        before = self.cut()
        plan = self.core.run(*args)
        self.assertEqual(plan, self.core.run(*args))
        self.assertFalse((self.core.state / "backups").exists())
        self.assertEqual(self.cut(), before)
        receipt = self.apply(args, plan)
        self.assertEqual(receipt["outcome"], "archived")
        self.assertEqual(receipt["count"], len(retired))
        after = self.cut()
        for task in active + fenced:
            self.assertEqual(after[json.loads(task)["id"]], task)
        self.assertEqual(set(after), set(before))
        for task in retired:
            identity = json.loads(task)["id"]
            archived = json.loads(after[identity])
            self.assertEqual(archived.pop("status"), "done")
            evidence = archived.pop("archive")
            self.assertEqual(evidence["resolution"], "cancelled")
            self.assertEqual(evidence["previous_status"], "blocked")
            self.assertEqual(evidence["batch_id"], receipt["batch_id"])
            self.assertEqual({**archived, "status": "blocked"}, json.loads(task))
        originals = dict(self.core.sql("SELECT task_id,original_row FROM archived_tasks"))
        self.assertEqual(originals, {json.loads(task)["id"]: task for task in retired})
        self.assertEqual(self.core.sql("PRAGMA foreign_key_check"), [])
        self.assertEqual(self.core.sql("SELECT count(*) FROM attempts WHERE state='uncertain'"), [(len(fenced),)])
        self.assertEqual(self.core.sql("SELECT task_id FROM attempts WHERE id='prior'"), [("task:retired-0",)])
        self.assertEqual(len(self.core.run("ledger", "archived")["tasks"]), len(retired))
        self.assertEqual({task["id"] for task in self.core.run("board")["tasks"]}, {
            json.loads(task)["id"] for task in active + fenced
        })
        self.assertEqual({task["id"] for task in self.core.run("board", "--all")["tasks"]}, set(before))
        backup = Path(receipt["backup"])
        with sqlite3.connect(backup.as_uri() + "?mode=ro", uri=True) as saved:
            self.assertEqual(saved.execute("PRAGMA integrity_check").fetchone(), ("ok",))
            self.assertEqual(dict(saved.execute("SELECT id,row FROM tasks")), before)
            self.assertEqual(saved.execute("SELECT count(*) FROM archive_batches").fetchone(), (0,))
        self.assertEqual(self.apply(args, plan), receipt)
        with self.core.stopped():
            self.assertEqual(cli(self.core.state, *args, "--apply", "--expect-sha256", plan["plan_sha256"]), receipt)
        self.assertEqual(self.cut(), after)
        self.assertEqual(list(backup.parent.glob("*.db")), [backup])

    def test_archive_holds_whole_batch_and_rolls_back_failed_write(self):
        first = self.seed(row("task:first", "blocked"))
        second = self.seed(row("task:second", "blocked"))
        active = self.seed(row("task:active", "active"))
        fenced = self.seed(row("task:fenced", "blocked"))
        self.core.sql("INSERT INTO attempts(id,task_id,state,owner) VALUES('fence','task:fenced','accepted','lead')",
                      write=True)
        dependent = self.seed(row("task:dependent", "ready", depends_on=["task:first"]))
        before = self.cut()
        for protected in (active, fenced, first):
            args = self.prepare([second, protected])
            hold = self.core.run(*args, ok=False)
            self.assertEqual(hold.returncode, 2)
            plan = json.loads(hold.stdout)
            self.assertEqual([t["hold"] for t in plan["tasks"] if t["hold"]], ["task_protected"])
            self.assertEqual(self.apply(args, plan, ok=False).returncode, 2)
            self.assertEqual(self.cut(), before)

        self.core.sql("DELETE FROM tasks WHERE id=?", (json.loads(dependent)["id"],), write=True)
        args = self.prepare([first, second])
        plan = self.core.run(*args)
        self.core.sql("UPDATE tasks SET row=json_set(row,'$.title','changed') WHERE id='task:second'", write=True)
        changed = self.cut()
        self.assertEqual(self.apply(args, plan, ok=False).returncode, 2)
        self.assertEqual(self.cut(), changed)
        self.core.sql("UPDATE tasks SET row=? WHERE id='task:second'", (second,), write=True)
        before = self.cut()
        self.core.sql("""CREATE TRIGGER fail_archive BEFORE INSERT ON archived_tasks
                         WHEN NEW.task_id='task:second' BEGIN SELECT RAISE(ABORT,'fixture'); END""", write=True)
        self.assertEqual(self.apply(args, plan, ok=False).returncode, 2)
        self.assertEqual(self.cut(), before)
        self.assertEqual(self.core.sql("SELECT * FROM archive_batches"), [])
        self.assertEqual(self.core.sql("SELECT * FROM archived_tasks"), [])
        self.core.sql("DROP TRIGGER fail_archive", write=True)
        self.assertEqual(self.apply(args, plan)["count"], 2)

    def test_successor_handoff_commits_once_and_never_nudges_lead(self):
        self.core.sql("INSERT INTO principals VALUES('builder','helper','running'),"
                      "('chatgpt:reviewer','stream','working'),('other','helper','running')", write=True)
        self.seed(row("task:build", "active", execution_owner="builder"))
        self.seed(row("task:review", "blocked", owner="chatgpt:reviewer",
                      depends_on=["task:build", "task:prerequisite"], next_action="Review the synthetic revision."))
        self.seed(row("task:prerequisite", "blocked"))
        args = ("handoff", "chatgpt:reviewer", "--task", "task:build", "--next-task", "task:review")
        call = lambda *extra, sender="builder", ok=True: cli(
            self.core.state, *args, *extra, env={"CREW_NAME": sender}, ok=ok
        )
        commit = "a" * 40
        self.assertEqual(call("--commit", commit, "--id", "wrong-sender", sender="other", ok=False).returncode, 2)
        self.assertEqual(call("--commit", commit, "--id", "prerequisite", ok=False).returncode, 2)
        self.assertEqual(self.core.sql("SELECT status FROM tasks WHERE id='task:build'"), [("active",)])
        self.core.sql("UPDATE tasks SET row=json_set(row,'$.status','done') WHERE id='task:prerequisite'", write=True)
        self.core.sql("INSERT INTO attempts(id,task_id,state,owner) VALUES('build-attempt','task:build','uncertain','lead')",
                      write=True)
        self.assertEqual(call("--commit", commit, "--id", "unresolved", ok=False).returncode, 2)
        self.core.sql("UPDATE attempts SET state='consumed' WHERE id='build-attempt'", write=True)
        receipt = call("--commit", commit, "--id", "handoff")
        self.assertEqual(receipt["outcome"], "handoff")
        self.assertEqual(call("--commit", commit, "--id", "handoff"), receipt)
        self.assertEqual(call("--commit", "b" * 40, "--id", "handoff", ok=False).returncode, 2)
        self.assertEqual(self.core.sql("SELECT id,status FROM tasks WHERE id IN ('task:build','task:review') ORDER BY id"),
                         [("task:build", "done"), ("task:review", "active")])
        self.assertEqual(self.core.sql("SELECT recipient,task_id FROM mail"), [("chatgpt:reviewer", "task:review")])
        self.assertEqual(self.core.sql("SELECT count(*) FROM wakes WHERE recipient='lead'"), [(0,)])
        mail = cli(self.core.state, "inbox", "chatgpt:reviewer", json_output=False)
        self.assertIn(commit, mail)
        self.assertIn("Review the synthetic revision.", mail)
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='direct_handoff'"), [(1,)])

    def test_fuel_counts_only_recorded_effects_and_measures_usage_coverage(self):
        at_ms = int(time.time() * 1000) - 1000
        at = datetime.fromtimestamp(at_ms / 1000, timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
        def event(kind, body):
            self.core.sql("INSERT INTO events(at,kind,metadata) VALUES(?,?,?)",
                          (at, kind, json.dumps(body)), write=True)
        def meter(identity, provider, recipient, cause, observed, turn, evidence, offset=0):
            self.core.sql("""INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,session_id,turn_id,usage)
                           VALUES(?,?,?,?,?,?,'session',?,?)""",
                          (identity, at_ms + offset, recipient, provider, cause, observed, turn,
                           None if evidence is None else json.dumps(evidence)), write=True)
        meter("lead1", "agy", "lead", "wake", 1, "first",
              {"event": "result", "result": {"status": "SUCCESS", "usage": {"input_tokens": 100, "output_tokens": 20}}})
        meter("lead2", "agy", "lead", "bootstrap", 1, "second",
              {"event": "step_update", "step_update": {"usage": {"input_tokens": 200000}}})
        meter("lead3", "agy", "lead", "wake", 0, None, None)
        meter("worker1", "claude", "helper", "work", 1, "one",
              {"type": "result", "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 3}})
        for number, total in enumerate((100, 150, 150)):
            meter(f"codex-{number}", "codex", "helper", "work", 1, f"codex-{min(number, 1)}",
                  {"type": "event_msg", "payload": {"type": "token_count",
                   "info": {"total_token_usage": {"total_tokens": total}}}}, number)
        event("browser_turn", {"session_id": "browser", "turn_id": "first"})
        event("browser_busy", {"id": "one"})
        event("browser_busy", {"id": "one"})
        event("direct_handoff", {"id": "one"})
        for commit, verified in (("c" * 40, True), ("c" * 40, True), ("d" * 40, False)):
            event("integration_accepted", {"project": "fixture", "branch": "main", "commit": commit, "verified": verified})
        self.core.sql("INSERT INTO native_lifecycle(spawn_request,generation,started_at_ms,state) VALUES('s','g1',?,'online')",
                      (at_ms - 1,), write=True)
        event("spawn_not_started", {"request_id": "s"})
        report = self.core.run("fuel", "--since", "24h", "--json")
        for key, value in {"lead_wakes": 2, "lead_turns": 2, "lead_tokens": 120,
                           "crew_tokens": 187, "usage_coverage": .5, "direct_handoffs": 1,
                           "shipped_commits": 1, "browser_busy": 1, "startup_false_wakes": 1}.items():
            self.assertEqual(report[key], value, key)
        self.assertEqual(report["usage"], {"lead_unknown": 1, "crew_unknown": 3, "crew_measured": 3, "crew_turns": 6})
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail"), [(0,)])
        self.assertEqual(self.core.sql("SELECT count(*) FROM wakes"), [(0,)])
