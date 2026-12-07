"""Exercise the holder executables and native bridge with owned provider fixtures."""
from contextlib import closing, nullcontext
from datetime import datetime, timedelta
import hashlib
import json
import os
from pathlib import Path
import runpy
import select
import signal
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading
import time
import unittest
from unittest.mock import patch, Mock

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "bin"
sys.path.insert(0, str(BIN))
import crew_seat
from crew_seat import Cooldowns, Model, ProviderFailure, failure_signal, model_chain, quota_delay
from tests.m3.support import BINARY, Resident, cli

LEAD_PRIMARY = "agy:gemini-pro-orchestrator-neon"
AGY_OPUS = "agy:claude-opus-5-5-high"
CLAUDE_OPUS = "claude:claude-opus-5-5"
CLAUDE_SONNET = "claude:claude-sonnet-5-5"
AGY_SONNET = "agy:claude-sonnet-5-5-high"
WAKE = "[crew] mail waiting: run crew inbox"
QUOTA = "Individual quota reached. Resets in 2s."
OAUTH_EXPIRED = "Failed to authenticate. API Error: 401 OAuth session expired."

FAKE_PROVIDER = r'''
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

backend = Path(sys.argv[0]).name
if "--version" in sys.argv:
    print("2.1.330 (owned fixture)")
    sys.exit(0)
state = Path(os.environ["CREW_STATE"])
name = os.environ["CREW_NAME"]
notes = Path(os.environ["CREW_NOTES_PATH"])
marker = Path(os.environ["CREW_HANDOFF_MARKER"])
model = sys.argv[sys.argv.index("--model") + 1]
key = f"{backend}:{model}"
native = "--session-id" in sys.argv
resume_flag = "--conversation" if backend == "agy" else "--resume"
resume = sys.argv[sys.argv.index(resume_flag) + 1] if resume_flag in sys.argv else None
if backend == "codex" and "resume" in sys.argv:
    resume = sys.argv[sys.argv.index("resume") + 1]
identity = sys.argv[sys.argv.index("--session-id") + 1] if native else resume or f"{backend}-{os.getpid()}"
script = json.loads((state / "provider-plan.json").read_text())
trace = state / "provider.ndjson"

def emit(value):
    print(json.dumps(value), flush=True)

def turn(prompt, input_uuid=None):
    if "REFRESH:" in prompt:
        phase = "refresh"
    elif prompt.startswith("[crew] mail waiting:"):
        phase = "wake"
    elif prompt.startswith("BOOTSTRAP"):
        phase = "bootstrap"
    elif prompt.startswith(("Continue your assignment", "Continue the unfinished")):
        phase = "continue"
    else:
        phase = "worker"
    history = [json.loads(line) for line in trace.read_text().splitlines()] if trace.exists() else []
    count = sum((row["name"], row["model"], row["phase"]) == (name, key, phase) for row in history)
    actions = script.get(f"{name}/{key}/{phase}", [])
    action = actions[count] if count < len(actions) else {}
    if count >= len(actions) and actions and actions[-1].get("repeat"):
        action = actions[-1]
    effort = next((a.split("=", 1)[1] for a in sys.argv if a.startswith("model_reasoning_effort=")), None)
    row = dict(name=name, model=key, phase=phase, prompt=prompt, resume=resume, identity=identity, effort=effort,
               notes=str(notes), marker=str(marker))
    with trace.open("a") as out:
        out.write(json.dumps(row) + "\n")
    if backend == "claude" and input_uuid and "--replay-user-messages" in sys.argv:
        emit({"type": "user", "uuid": input_uuid, "session_id": identity, "isReplay": True,
              "parent_tool_use_id": None, "message": {"role": "user", "content": prompt}})
    error = action.get("error") or action.get("quota")
    if action.get("hang"):
        time.sleep(60)
    if action.get("exit_without_result"):
        sys.exit(1)
    if command := action.get("crew_command"):
        subprocess.check_output([os.environ["CREW_SEAT_CREW_BIN"], *command])
    if (phase == "refresh" and not error) or action.get("marker"):
        notes.write_text("Current state: fixture only. Next step: continue.\n")
    if action.get("marker"):
        marker.touch()
    if phase == "refresh" and (binary := action.get("send_during_refresh")):
        for mail_id in ("new-work-a", "new-work-b"):
            subprocess.check_output([binary, "send", name, "--from", "fixture", "--id", mail_id, mail_id])
    if action.get("stderr"):
        print(error, file=sys.stderr, flush=True)
        if action.get("no_result"):
            return
        error = "request failed"
    if phase == "wake" and not error and not native and not action.get("leave_unread"):
        time.sleep(action.get("read_delay", 0))
        if binary := action.get("inbox_binary"):
            mail = subprocess.check_output([binary, "inbox", name], text=True)
            (state / "fixture-inbox.txt").write_text(mail)
        else:
            with sqlite3.connect(state / "crew.db", timeout=5) as db:
                db.execute("UPDATE mail SET read_at='fixture' WHERE id=(SELECT id FROM mail "
                           "WHERE recipient=? AND delivery='admitted' AND read_at IS NULL ORDER BY rowid LIMIT 1)", (name,))
    usage = action.get("tokens", 0)
    if backend == "agy":
        for step in action.get("tool_steps", []):
            emit({"event": "step_update", "conversation_id": identity, "step_update": step})
        emit({"event": "step_update", "conversation_id": identity,
              "step_update": {"step_type": "agent_response", "text_delta": "fixture",
                              "usage": {"input_tokens": usage, "cache_read_tokens": 0,
                                        "context_window": action.get("window")}}})
        emit({"event": "result", "result": {"conversation_id": identity, "error": error,
                                           "usage": {"output_tokens": action.get("reply_tokens")},
                                           "status": "ERROR" if error else "SUCCESS"}})
    elif backend == "claude":
        assistant = {"type": "assistant", "session_id": identity, "message": {"content": [],
                     "usage": {"input_tokens": usage, "cache_read_input_tokens": 0}}}
        if action.get("exit_before_result"):
            emit({**assistant, "error": error})
            sys.exit(1)
        emit(assistant)
        emit({"type": "result", "session_id": identity, "subtype": "error_during_execution" if error else "success",
              "is_error": bool(error), "errors": [error] if error else [], "result": "fixture"})
        if action.get("queued_result"):
            emit({"type": "user", "uuid": input_uuid, "session_id": identity, "isReplay": True,
                  "parent_tool_use_id": None, "message": {"role": "user", "content": "prior input"}})
            emit({"type": "result", "session_id": identity, "subtype": "success",
                  "is_error": False, "result": "unsolicited background turn"})
    else:
        emit({"type": "thread.started", "thread_id": identity})
        if error:
            emit({"type": "turn.failed", "error": {"message": error}})
        else:
            emit({"type": "turn.completed", "usage": {"input_tokens": usage}})

if backend == "codex":
    turn(sys.stdin.read())
else:
    for line in sys.stdin:
        message = json.loads(line)
        if message.get("type") == "control_request":
            emit({"type": "system", "subtype": "init", "session_id": identity, "model": model,
                  "permissionMode": "bypassPermissions", "cwd": os.getcwd()})
        else:
            turn(message["message"]["content"], message.get("uuid"))
'''

FAKE_CREW = r'''
import json
import os
from pathlib import Path
import sys

with (Path(os.environ["CREW_STATE"]) / "notices.ndjson").open("a") as out:
    out.write(json.dumps({"from": os.environ["CREW_NAME"], "argv": sys.argv[1:]}) + "\n")
'''


class SeatFixture(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.state = self.root / "state"
        self.state.mkdir()
        workspace = self.root / "workspace"
        workspace.mkdir()
        self.env = {"HOME": str(self.root), "CREW_WORKSPACE": str(workspace),
                    "CREW_STATE": str(self.state), "CREW_LEAD_POLL_SEC": ".05",
                    "CREW_CONCIERGE_POLL_SEC": ".05", "CREW_SEAT_MIN_COOLDOWN_SEC": "1",
                    "CREW_SEAT_TURN_TIMEOUT_SEC": "5", "PATH": "/usr/local/bin:/usr/bin:/bin"}
        for binary in ("agy", "claude", "codex", "crew"):
            path = self.root / binary
            path.write_text(f"#!{sys.executable}\n" + (FAKE_CREW if binary == "crew" else FAKE_PROVIDER))
            path.chmod(0o700)
            self.env[f"CREW_SEAT_{binary.upper()}_BIN"] = str(path)
        self.env["CREW_LEAD_AGY_BIN"] = str(self.root / "agy")
        with self.db() as db:
            db.executescript("""
                CREATE TABLE mail(id TEXT PRIMARY KEY, recipient TEXT, delivery TEXT, read_at TEXT, task_id TEXT, row TEXT);
                CREATE TABLE tasks(id TEXT PRIMARY KEY, status TEXT, row TEXT);
                CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
                CREATE TABLE events(seq INTEGER PRIMARY KEY, kind TEXT, metadata TEXT);
                CREATE TABLE streams(name TEXT PRIMARY KEY,row TEXT);
                CREATE TABLE timers(task_id TEXT PRIMARY KEY,row TEXT,enabled INTEGER);
                CREATE VIEW task_policy AS SELECT id, row, json_extract(row,'$.owner') AS owner,
                    status, 0 AS historical, json_type(row,'$.archive') IS NOT NULL AS archived,
                    status NOT IN ('paused','blocked')
                    AND json_type(row,'$.archive') IS NULL AND json_type(row,'$.fence') IS NULL AS mail_eligible
                    FROM tasks;
                CREATE TABLE fuel_invocations(id TEXT PRIMARY KEY,at_ms INTEGER,recipient TEXT,
                    provider TEXT,cause TEXT,observed INTEGER DEFAULT 0,session_id TEXT,turn_id TEXT,usage TEXT);
            """)
        for role, home in (("lead", "lead-agy"), ("concierge", "concierge-claude")):
            path = self.state / home
            path.mkdir()
            (path / "bootstrap.md").write_text(f"BOOTSTRAP {role}")
        self.plan()
        # Existing lifecycle controls explicitly have fuel for subscription fallback.
        (self.state / "limits.json").write_text(json.dumps({
            "observed_at": time.time(), "buckets": {"weekly": {"used": 80}},
            "claude_api": {"estimated_spend_usd": 80, "reference_credit_usd": 100}}))

    def db(self):
        return closing(sqlite3.connect(self.state / "crew.db", timeout=5, isolation_level=None))

    def plan(self, *rules):
        (self.state / "provider-plan.json").write_text(json.dumps(dict(rules)))

    def policy(self, name, mode, model=None, chain=None, effort=None):
        with self.db() as db:
            row = db.execute("SELECT value FROM meta WHERE key=?", ("model-policy:" + name,)).fetchone()
            revision = json.loads(row[0])["revision"] + 1 if row else 1
            value = {"name": name, "mode": mode, "model": model, "chain": chain, "effort": effort,
                     "revision": revision}
            db.execute("INSERT OR REPLACE INTO meta VALUES (?,?)", ("model-policy:" + name, json.dumps(value)))

    def seat_state(self, home):
        path = self.state / home / "model-state.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def seed(self, recipient, count=1):
        with self.db() as db:
            start = db.execute("SELECT count(*) FROM mail WHERE recipient=?", (recipient,)).fetchone()[0]
            db.executemany("INSERT INTO mail (id,recipient,delivery) VALUES (?,?,'admitted')",
                           [(f"{recipient}-{index}", recipient) for index in range(start, start + count)])

    def read_count(self, recipient):
        with self.db() as db:
            return db.execute("SELECT count(*) FROM mail WHERE recipient=? AND read_at IS NOT NULL",
                              (recipient,)).fetchone()[0]

    def start(self, program, *args, env=None, pipe=False):
        process = subprocess.Popen([sys.executable, str(BIN / program), *map(str, args)],
                                   cwd=self.root, env={**self.env, **(env or {})}, text=True,
                                   stdin=subprocess.PIPE if pipe else subprocess.DEVNULL,
                                   stdout=subprocess.PIPE if pipe else subprocess.DEVNULL)
        self.addCleanup(self.stop, process)
        return process

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        for pipe in (process.stdin, process.stdout):
            if pipe:
                pipe.close()

    def wait(self, predicate, seconds=7):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            result = predicate()
            if result:
                return result
            time.sleep(.015)
        self.fail("Timed out. Provider stages: " + str([(r["name"], r["model"], r["phase"]) for r in self.trace()]))

    @staticmethod
    def rows(path):
        if not path.exists():
            return []
        raw = path.read_text()
        return [json.loads(line) for line in raw.split("\n")[:-1]]

    def trace(self, name=None):
        return [row for row in self.rows(self.state / "provider.ndjson") if name is None or row["name"] == name]

    def notices(self, sender):
        return [row["argv"] for row in self.rows(self.state / "notices.ndjson") if row["from"] == sender]

    def real_store(self):
        (self.state / "crew.db").unlink()
        core = self.enterContext(Resident(self.state))
        core.seed_meta("lead-external", True)
        return core

    def fuel_core(self, weekly, *, extra=(), missing=False, age=0):
        core = self.real_store()
        (self.state / "limits.json").unlink()
        primary = "agy:gemini-4-neon-high"
        chain = [CLAUDE_OPUS, "claude-api:claude-opus-5-5", *extra]
        core.run("model", "lead", primary, "--chain", ",".join(chain))
        if not missing:
            core.seed_meta("snapshot:claude-usage.json", {
                "observed_at": time.time() - age, "buckets": {"weekly": {"used": weekly}}})
        core.sql("INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,usage) "
                 "VALUES('fixture-api',?,'lead','claude-api','wake',1,?)",
                 (time.time_ns() // 1_000_000, json.dumps({"estimated_cost_usd": 97.06})), write=True)
        until = Cooldowns(self.state).record(primary, 300)
        core.run("send", "lead", "--from", "fixture", "Fuel acceptance work")
        return core, primary, until

    def fuel_evidence(self, name, core, **values):
        result = {"case": name, "state_is_disposable": True,
                  "models": core.run("status")["models"],
                  "provider_models": [row["model"] for row in self.trace("lead")],
                  "mail_read": self.read_count("lead"), **values}
        if destination := os.environ.get("CREW_FAILOVER_EVIDENCE_DIR"):
            path = Path(destination)
            path.mkdir(parents=True, exist_ok=True)
            (path / (name + ".json")).write_text(json.dumps(result, indent=2) + "\n")
        return result["models"]["lead"]

    def test_fuel_96_waits_and_real_status_names_both_budget_skips(self):
        core, primary, until = self.fuel_core(96)
        self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("waiting"))
        status = self.fuel_evidence("weekly-96-wait", core, weekly=96, api_spend=97.06)
        self.assertIsNone(status["running"])
        self.assertFalse(status["failover"])
        self.assertEqual(status["waiting_until"], until)
        self.assertIn("waiting on primary cooldown", status["failover_reason"])
        self.assertIn("weekly usage 96% > 90%", status["failover_reason"])
        self.assertIn("monthly API spend 97.06% > 90%", status["failover_reason"])
        self.assertEqual(self.trace(), [])
        self.assertEqual(self.read_count("lead"), 0)
        self.assertEqual(core.run("limits")["claude_api"]["estimated_spend_usd"], 97.06)

    def test_fuel_80_selects_real_fallback_and_consumes_work(self):
        core, _, _ = self.fuel_core(80)
        self.start("lead-holder")
        self.wait(lambda: self.read_count("lead") == 1)
        status = self.fuel_evidence("weekly-80-fallback", core, weekly=80, api_spend=97.06)
        self.assertEqual(status["running"], CLAUDE_OPUS)
        self.assertTrue(status["failover"])
        self.assertIn("primary agy:gemini-4-neon-high cooldown", status["failover_reason"])
        self.assertIn("monthly API spend 97.06% > 90%", status["failover_reason"])
        self.assertEqual([row["model"] for row in self.trace()], [CLAUDE_OPUS, CLAUDE_OPUS])

    def test_fuel_96_uses_eligible_independent_cheaper_provider(self):
        core, _, _ = self.fuel_core(96, extra=(AGY_SONNET,))
        self.start("lead-holder")
        self.wait(lambda: self.read_count("lead") == 1)
        status = self.fuel_evidence("weekly-96-cheaper", core, weekly=96, api_spend=97.06)
        self.assertEqual(status["running"], AGY_SONNET)
        self.assertTrue(status["failover"])
        self.assertIn("weekly usage 96% > 90%", status["failover_reason"])
        self.assertEqual([row["model"] for row in self.trace()], [AGY_SONNET, AGY_SONNET])

    def test_fuel_missing_and_stale_wait_then_refresh_admits(self):
        core, primary, until = self.fuel_core(None, missing=True)
        self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("waiting"))
        status = self.fuel_evidence("missing-usage-wait", core)
        self.assertIn("missing usage", status["failover_reason"])
        core.seed_meta("snapshot:claude-usage.json", {
            "observed_at": time.time() - 4500, "buckets": {"weekly": {"used": 80}}})
        self.wait(lambda: "stale" in self.seat_state("lead-agy").get("failover_reason", ""))
        status = self.fuel_evidence("stale-usage-wait", core)
        self.assertIn("stale", status["failover_reason"])
        self.assertEqual(status["waiting_until"], until)
        self.assertEqual(self.trace(), [])
        self.wait(lambda: len(self.notices("lead")) == 1)
        core.seed_meta("snapshot:claude-usage.json", {
            "observed_at": time.time(), "buckets": {"weekly": {"used": 80}}})
        self.wait(lambda: self.read_count("lead") == 1)
        self.assertEqual(self.seat_state("lead-agy")["active"], CLAUDE_OPUS)

    def test_fuel_rechecks_active_fallback_and_restart_without_spending_on_handoff(self):
        core, _, _ = self.fuel_core(80)
        process = self.start("lead-holder")
        self.wait(lambda: self.read_count("lead") == 1)
        core.seed_meta("snapshot:claude-usage.json", {
            "observed_at": time.time(), "buckets": {"weekly": {"used": 96}}})
        self.wait(lambda: self.seat_state("lead-agy").get("waiting"))
        self.assertEqual([row["phase"] for row in self.trace()], ["bootstrap", "wake"])
        self.stop(process)
        saved = self.seat_state("lead-agy")
        saved.update(active=CLAUDE_OPUS, waiting=None)
        (self.state / "lead-agy/model-state.json").write_text(json.dumps(saved))
        self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("waiting"))
        self.assertEqual([row["phase"] for row in self.trace()], ["bootstrap", "wake"])
        self.fuel_evidence("rechecked-fallback-wait", core)

    def test_once_skips_over_ceiling_without_changing_holder_state(self):
        primary = "agy:gemini-4-neon-high"
        self.policy("lead", "prefer", primary, chain=[CLAUDE_OPUS, AGY_SONNET])
        (self.state / "limits.json").write_text(json.dumps({
            "observed_at": time.time(), "buckets": {"weekly": {"used": 96}}}))
        self.plan((f"lead/{primary}/worker", [{"quota": QUOTA}]))
        subprocess.run([str(BIN / "lead-holder"), "--once", "fixture question"],
                       env=self.env, capture_output=True, text=True, timeout=5, check=True)
        self.assertEqual([row["model"] for row in self.trace()], [primary, AGY_SONNET])
        self.assertFalse((self.state / "lead-agy/model-state.json").exists())

    def test_native_recommendation_uses_fuel_gate_without_switching_generation(self):
        sol = "codex:gpt-6.2-sol"
        self.policy("native-fuel", "prefer", sol, chain=[CLAUDE_OPUS, AGY_SONNET])
        (self.state / "limits.json").write_text(json.dumps({
            "observed_at": time.time(), "buckets": {"weekly": {"used": 96}}}))
        control = self.root / "native" / "control"
        control.mkdir(parents=True)
        with patch.dict(os.environ, {**self.env, "CREW_NAME": "native-fuel"}):
            seat = crew_seat.NativeSeat(control, "codex", "gpt-6.2-sol")
            seat.diagnostic = ProviderFailure(False, 60)
            events = []
            seat.finish("native-fixture", "turn-fixture", "failed",
                        lambda kind, **fields: events.append({"kind": kind, **fields}))
        self.assertEqual(str(seat.model), sol)
        self.assertEqual(events[0]["recommended"], AGY_SONNET)
        self.assertIn("weekly usage 96% > 90%", events[0]["failover_reason"])

    def test_native_default_chain_cannot_exempt_a_different_subscription_model(self):
        (self.state / "limits.json").write_text(json.dumps({
            "observed_at": time.time(), "buckets": {"weekly": {"used": 96}}}))
        control = self.root / "native-sonnet" / "control"
        control.mkdir(parents=True)
        with patch.dict(os.environ, {**self.env, "CREW_NAME": "native-sonnet"}):
            seat = crew_seat.NativeSeat(control, "claude", "claude-sonnet-5-5")
            seat.diagnostic = ProviderFailure(False, 60)
            events = []
            seat.finish("native-fixture", "turn-fixture", "failed",
                        lambda kind, **fields: events.append({"kind": kind, **fields}))
        self.assertEqual(str(seat.model), CLAUDE_SONNET)
        self.assertEqual(events[0]["recommended"], AGY_SONNET)
        self.assertIn("weekly usage 96% > 90%", events[0]["failover_reason"])

    def test_claude_wake_waits_for_its_own_result_before_counting_unread(self):
        core = self.real_store()
        self.policy("lead", "pin", CLAUDE_OPUS)
        self.plan((f"lead/{CLAUDE_OPUS}/bootstrap", [{"queued_result": True}]),
                  (f"lead/{CLAUDE_OPUS}/wake", [{"read_delay": .4, "inbox_binary": str(BINARY)}]))
        self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("turn") == 1)
        core.run("send", "lead", "--from", "fixture", "--id", "delayed-read", "fixture work")
        self.wait(lambda: self.read_count("lead") == 1)
        path = self.state / "lead-agy" / "context-turns.ndjson"
        wake = self.wait(lambda: next((r for r in self.rows(path) if r["phase"] == "wake"), None))
        read_at, = core.sql("SELECT read_at FROM mail WHERE recipient='lead' AND read_at IS NOT NULL")[0]
        self.assertEqual(wake["status"], "success")
        self.assertGreaterEqual(wake["at_ms"], int(datetime.fromisoformat(read_at.replace("Z", "+00:00")).timestamp() * 1000))

    def test_stuck_mail_warns_only_on_growth_and_progress_restores_poll(self):
        self.seed("lead")
        # The two non-addressable categories must not keep a recovered holder busy.
        with self.db() as db:
            db.execute("INSERT INTO mail(id,recipient,delivery) VALUES('fenced','lead','admitted')")
            db.execute("INSERT INTO meta VALUES('mail-output:fenced','{}')")
            db.execute("INSERT INTO mail(id,recipient,delivery) VALUES('fyi','lead','passive')")
        with patch.dict(os.environ, self.env):
            seat = crew_seat.SeatRunner("lead", cwd=self.root)
        seat.current = seat.primary
        clock = 10_000.0
        waits = []
        notices = []
        turns = []
        def wake(*args):
            turns.append(seat.unread()[0])
            if len(turns) >= 5:
                with self.db() as db:
                    db.execute("UPDATE mail SET read_at='fixture' WHERE id=?", (turns[-1],))
                    if len(turns) == 5:
                        db.execute("INSERT INTO mail(id,recipient,delivery) VALUES('new','lead','admitted')")
            return "success", {}
        class Finished(Exception):
            pass
        def sleep(wait):
            nonlocal clock
            waits.append(wait)
            # Force enough time to pass for repeats; a held count alone never warns.
            clock += 3601
            if len(waits) == 7:
                raise Finished
        with patch.multiple(seat, owner=Mock(side_effect=nullcontext), ready=Mock(return_value=0),
                            held=Mock(return_value=False), open_agent=Mock(return_value=Mock(identity="fixture")),
                            turn=Mock(side_effect=wake), finish_turn=Mock(return_value="success"),
                            quiet_lead_rotation=Mock(return_value=False),
                            tell=Mock(side_effect=lambda text: notices.append(text))), \
                patch.object(crew_seat.time, "time", side_effect=lambda: clock), \
                patch.object(crew_seat.time, "sleep", side_effect=sleep):
            with self.assertRaises(Finished):
                seat.holder()
        self.assertEqual(turns, ["lead-0"] * 5 + ["new"])
        self.assertEqual(len(notices), 2)
        self.assertIn("3 turns that left the same mail unread", notices[0])
        self.assertIn("4 turns that left the same mail unread", notices[1])
        self.assertEqual(waits, [seat.poll * (1 + 8 * n) for n in (1, 2, 3, 4, 0, 0, 0)])
        self.assertEqual(seat.stuck, 0)

    def test_stuck_checks_original_eligible_id_not_new_inbox_head(self):
        with self.db() as db:
            db.execute("INSERT INTO mail(id,recipient,delivery,row) VALUES('original','lead','admitted',?)",
                       (json.dumps({"admitted_at": "2026-01-02"}),))
        with patch.dict(os.environ, self.env):
            seat = crew_seat.SeatRunner("lead", cwd=self.root)
        self.assertEqual(seat.unread(), ("original",))
        with self.db() as db:
            db.execute("INSERT INTO mail(id,recipient,delivery,row) VALUES('earlier','lead','admitted',?)",
                       (json.dumps({"admitted_at": "2026-01-01"}),))
        self.assertEqual(seat.unread(), ("earlier",))
        seat.record_wake("original")
        self.assertEqual(seat.stuck, 1)
        with patch.object(seat, "tell") as tell, patch.object(crew_seat.time, "time", return_value=10000):
            seat.record_wake("original")
            seat.record_wake("original")
            seat.warn_stuck()
            tell.assert_called_once()
        with patch.object(seat, "tell") as tell, patch.object(crew_seat.time, "time", return_value=15000):
            seat.warn_stuck()
            tell.assert_not_called()
        # Losing eligibility to a fence is not evidence of successful output,
        # but it must no longer be treated as a replayable stuck row.
        with self.db() as db:
            db.execute("INSERT INTO meta VALUES('mail-output:original','{}')")
        seat.record_wake("original")
        self.assertEqual(seat.stuck, 0)

    def test_lead_cascades_from_bootstrap_and_wake_across_backends(self):
        self.plan((f"lead/{LEAD_PRIMARY}/bootstrap", [{"quota": QUOTA}]),
                  (f"lead/{AGY_OPUS}/wake", [{"quota": QUOTA}]))
        self.seed("lead")
        self.start("lead-holder")
        self.wait(lambda: self.read_count("lead") == 1)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("lead")],
                         [(LEAD_PRIMARY, "bootstrap"), (AGY_OPUS, "bootstrap"), (AGY_OPUS, "wake"),
                          (CLAUDE_OPUS, "bootstrap"), (CLAUDE_OPUS, "wake")])
        home = self.state / "lead-agy"
        self.assertFalse((home / "conversation").exists())
        self.assertTrue((home / "session").exists())
        model_state = json.loads((home / "model-state.json").read_text())
        self.assertEqual(model_state["active"], CLAUDE_OPUS)
        self.assertEqual(model_state["last_quota"]["model"], AGY_OPUS)
        self.assertEqual([n[:2] for n in self.notices("lead")], [["send", "concierge"]] * 2)
        self.assertIn("wake quota limit", (home / "holder.log").read_text())
        self.assertIn("bootstrap quota limit", (home / "transcript.log").read_text())
        observed = [("agy", "bootstrap"), ("agy", "bootstrap"), ("agy", "wake"),
                    ("claude", "bootstrap"), ("claude", "wake")]
        def measured():
            with self.db() as db:
                return db.execute("SELECT provider,cause FROM fuel_invocations WHERE observed=1 ORDER BY rowid").fetchall()
        self.wait(lambda: len(measured()) == len(observed))
        self.assertEqual(measured(), observed)

    def test_concierge_prefers_equal_tier_after_a_model_is_cooled_by_lead(self):
        self.plan((f"lead/{CLAUDE_SONNET}/bootstrap", [{"quota": "usage limit reached. Resets in 30s."}]))
        self.policy("lead", "prefer", CLAUDE_SONNET, chain=[LEAD_PRIMARY])
        self.start("lead-holder")
        ledger = Cooldowns(self.state)
        self.wait(lambda: ledger.snapshot().get(CLAUDE_SONNET))
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1)
        self.assertEqual([r["model"] for r in self.trace("concierge")], [AGY_SONNET, AGY_SONNET])
        self.assertEqual(len(self.notices("concierge")), 1)

    def test_concierge_refreshes_fallback_and_returns_to_primary(self):
        self.plan((f"concierge/{CLAUDE_SONNET}/wake", [{"quota": QUOTA, "stderr": True}]))
        Cooldowns(self.state).record(CLAUDE_OPUS, 30)
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: len([r for r in self.trace("concierge") if r["phase"] == "bootstrap"]) == 3)
        self.assertEqual(self.read_count("concierge"), 1)
        rows = self.trace("concierge")
        self.assertEqual([(r["model"], r["phase"]) for r in rows],
                         [(CLAUDE_SONNET, "bootstrap"), (CLAUDE_SONNET, "wake"),
                          (AGY_SONNET, "bootstrap"), (AGY_SONNET, "wake"), (AGY_SONNET, "refresh"),
                          (CLAUDE_SONNET, "bootstrap")])
        self.assertIn("concierge-notes.md", rows[-2]["prompt"])
        self.assertIn("read the current handoff notes", rows[-1]["prompt"])
        self.assertIsNone(rows[-1]["resume"])
        self.assertTrue((self.state / "concierge-notes.md").is_file())
        self.assertEqual(len(self.notices("concierge")), 2)
        self.assertIn("returned to primary", self.notices("concierge")[-1][-1])

    def launch_detached(self, name, requested_model, *, parent=None, env=None, check=True):
        brief = self.root / "brief.md"
        brief.write_text("Run the fixture task.")
        args = [str(BIN / "agy-worker"), name, requested_model, str(self.root), str(brief)]
        if parent is not None:
            args.extend(["--parent", parent])
        launch = subprocess.run(args, env={**self.env, **(env or {})},
                                capture_output=True, text=True, timeout=15, check=check)
        if not check:
            return launch
        worker = json.loads(launch.stdout)
        home = Path(worker["dir"])
        try:
            pidfd = os.pidfd_open(worker["runner_pid"])
        except ProcessLookupError:
            pidfd = None
        if pidfd is not None:
            self.addCleanup(os.close, pidfd)
            self.addCleanup(self.stop_detached, pidfd)
        return home, pidfd

    def detached(self, name, requested_model, *, parent=None, env=None):
        home, pidfd = self.launch_detached(name, requested_model, parent=parent, env=env)
        status = home / "status.json"

        def done():
            value = json.loads(status.read_text()) if status.exists() else {}
            return value if value.get("state") in {"failed", "done"} else None

        final = self.wait(done)
        # The worker may still write its final notice after publishing status.
        if pidfd is not None:
            self.assertTrue(select.select([pidfd], [], [], 5)[0], "detached worker did not exit")
        return home, final

    @staticmethod
    def stop_detached(pidfd):
        if select.select([pidfd], [], [], 0)[0]:
            return
        for sig in (signal.SIGTERM, signal.SIGKILL):
            try:
                signal.pidfd_send_signal(pidfd, sig)
            except ProcessLookupError:
                return
            if select.select([pidfd], [], [], 5)[0]:
                return
        raise RuntimeError("could not stop detached fixture worker")

    def test_detached_startup_ack_uses_same_pinned_policy_as_constructor(self):
        self.policy("pinned", "pin", CLAUDE_OPUS)
        home, final = self.detached("pinned", "agy:claude-fable-5")
        self.assertEqual(final["state"], "done")
        self.assertEqual(final["backend"], "claude")
        self.assertIn("initialized_at", final)
        self.assertEqual([r["model"] for r in self.trace("pinned")], [CLAUDE_OPUS])
        sample = json.loads((home / "holder-observation.json").read_text())
        self.assertEqual(sample["pid"], final["pid"])
        self.assertEqual(sample["process_start_ticks"], final["process_start_ticks"])
        self.assertEqual(sample["boot_id"], final["boot_id"])

    def test_detached_terminal_notices_go_only_to_the_parent(self):
        core = self.real_store()
        cli(self.state, "spawn", "manager", "--parent", "lead", "--cwd", self.root,
            "--task", "Run the fixture task.", env={"CREW_NAME": "lead"})
        for name, caller, override, parent, state in (
            ("seat-done", "manager", None, "manager", "done"),
            ("seat-failed", "manager", None, "manager", "failed"),
            ("lead-done", "lead", None, "lead", "done"),
            ("lead-failed", "lead", None, "lead", "failed"),
            ("override", "lead", "manager", "manager", "done"),
            ("no-caller", None, None, "lead", "done"),
        ):
            with self.subTest(name=name):
                self.policy(name, "pin", AGY_OPUS)
                if state == "failed":
                    self.plan((f"{name}/{AGY_OPUS}/worker", [{"error": "404 model not found"}]))
                env = {"CREW_SEAT_CREW_BIN": str(BINARY)}
                if caller is not None:
                    env["CREW_NAME"] = caller
                home, final = self.detached(name, AGY_OPUS, parent=override, env=env)
                self.assertEqual(final["state"], state)
                self.assertEqual(core.sql(
                    "SELECT recipient, delivery, json_extract(row,'$.text') FROM mail "
                    "WHERE id LIKE 'seat-notice-%' AND json_extract(row,'$.from')=?", (name,)),
                    [(parent, "admitted", f"[{name}] Worker {state} ({final['result_status']}). "
                      f"See {home}/transcript.log.")])

    def test_detached_success_skips_fallback_notice_after_reporting_to_its_parent(self):
        core = self.real_store()
        env = {"CREW_NAME": "manager", "CREW_SEAT_CREW_BIN": str(BINARY)}
        for name, command, expected in (
            ("reported", ["done", "Fixture finished."], [("manager", 0)]),
            ("reported-elsewhere", ["send", "lead", "Fixture update."], [("lead", 0), ("manager", 1)]),
        ):
            with self.subTest(name=name):
                self.policy(name, "pin", AGY_OPUS)
                self.plan((f"{name}/{AGY_OPUS}/worker", [{"crew_command": command}]))
                _, final = self.detached(name, AGY_OPUS, env=env)
                self.assertEqual(final["state"], "done")
                self.assertEqual(core.sql(
                    "SELECT recipient, id LIKE 'seat-notice-%' FROM mail "
                    "WHERE json_extract(row,'$.from')=? ORDER BY rowid", (name,)), expected)

    def test_detached_initialization_failure_is_retained_and_name_not_reused(self):
        launch = self.launch_detached("bad-init", AGY_OPUS, env={"CREW_WORKER_POLL_SEC": "invalid"}, check=False)
        self.assertNotEqual(launch.returncode, 0)
        home = self.state / "agy-workers" / "bad-init"
        path = home / "status.json"
        status = json.loads(path.read_text())
        self.assertEqual((status["state"], status["result_status"]), ("failed", "INITIALIZATION_FAILED"))
        self.assertIn("invalid", status["error"])
        self.assertNotIn("initialized_at", status)
        before = path.read_bytes()
        again = self.launch_detached("bad-init", AGY_OPUS, check=False)
        self.assertNotEqual(again.returncode, 0)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.trace("bad-init"), [])

    def test_missing_ack_preserves_uncertain_start_without_relaunch(self):
        launcher = runpy.run_path(str(BIN / "agy-worker"))
        home = self.root / "unacknowledged"
        home.mkdir()
        status = {"state": "starting", "pid": 42}
        crew_seat.write_json(home / "status.json", status)
        process = Mock(pid=42)
        process.poll.return_value = None
        self.assertFalse(launcher["await_startup"](process, home, timeout=0))
        self.assertEqual(json.loads((home / "status.json").read_text()), status)
        self.assertEqual(json.loads((home / "startup-wait.json").read_text())["state"], "unacknowledged")
        process.terminate.assert_not_called()
        process.kill.assert_not_called()

    def test_policy_unreadable_is_not_absent_or_auto(self):
        self.assertEqual(crew_seat.read_policy(self.state, "absent"), {})
        self.policy("pinned", "pin", CLAUDE_OPUS)
        with patch.dict(os.environ, self.env):
            seat = crew_seat.SeatRunner("worker:claude", name="pinned", cwd=self.root)
        with patch.object(crew_seat, "read_policy", side_effect=crew_seat.PolicyReadError("storage unavailable")):
            self.assertFalse(seat.apply_policy())
            self.assertEqual(seat.mode, "pin")
            self.assertEqual(str(seat.primary), CLAUDE_OPUS)
            self.assertEqual(seat.policy_error, "storage unavailable")
        self.assertTrue(seat.apply_policy())
        self.assertIsNone(seat.policy_error)
        with self.db() as db:
            db.execute("DROP TABLE meta")
        with self.assertRaisesRegex(crew_seat.PolicyReadError, "storage unavailable"):
            crew_seat.read_policy(self.state, "absent")
        launch = self.launch_detached("unreadable", AGY_OPUS, check=False)
        self.assertNotEqual(launch.returncode, 0)
        status = json.loads((self.state / "agy-workers/unreadable/status.json").read_text())
        self.assertEqual(status["result_status"], "INITIALIZATION_FAILED")
        self.assertIn("storage unavailable", status["error"])
        self.assertEqual(self.trace("unreadable"), [])

    def test_worker_heartbeat_wait_and_signal_receipts(self):
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGKILL):
            with self.subTest(sig=sig):
                name = f"waiting-{sig.name}"
                self.policy(name, "pin", AGY_OPUS)
                Cooldowns(self.state).record(AGY_OPUS, 120)
                home, pidfd = self.launch_detached(name, AGY_OPUS)
                self.assertIsNotNone(pidfd)
                evidence = home / "holder-observation.json"
                def waiting():
                    sample = json.loads(evidence.read_text())
                    return sample if sample["state"] == "waiting" else None
                first = self.wait(waiting)
                self.assertGreater(first["process_start_ticks"], 0)
                self.assertTrue(first["boot_id"])
                if sig == signal.SIGTERM:
                    later = self.wait(lambda: (sample if (sample := waiting()) and
                                              sample["heartbeat"] > first["heartbeat"] else None), seconds=5)
                    self.assertEqual(later["started"], first["started"])
                    self.assertEqual(later["since"], first["since"])
                signal.pidfd_send_signal(pidfd, sig)
                self.assertTrue(select.select([pidfd], [], [], 5)[0])
                status = json.loads((home / "status.json").read_text())
                self.assertEqual(status["pid"], first["pid"])
                self.assertIn("initialized_at", status)
                if sig == signal.SIGKILL:
                    self.assertEqual(status["state"], "running")
                    self.assertNotIn("finished_at", status)
                    self.assertEqual(json.loads(evidence.read_text())["state"], "waiting")
                else:
                    self.assertEqual((status["state"], status["result_status"], status["signal"]),
                                     ("stopped", sig.name, sig))
                    final = json.loads(evidence.read_text())
                    self.assertEqual(final["state"], "stopped")
                    self.assertEqual(final["started"], first["started"])
                self.assertEqual(self.trace(name), [])

    def test_holder_start_is_immutable_across_state_changes_and_rotation(self):
        with patch.dict(os.environ, self.env):
            seat = crew_seat.SeatRunner("lead", cwd=self.root)
        with seat.owner():
            path = seat.home / "holder-observation.json"
            first = json.loads(path.read_text())
            for state in ("dispatch", "running", "idle", "waiting"):
                seat.observe_holder(state)
                sample = json.loads(path.read_text())
                self.assertEqual(sample["state"], state)
                self.assertEqual(sample["started"], first["started"])
                self.assertGreaterEqual(sample["since"], first["since"])
            seat.rotate("fixture rotation")
            self.assertEqual(json.loads(path.read_text())["started"], first["started"])

    def test_timeout_and_no_result_are_distinct_terminal_receipts(self):
        for name, action, status in (("timeout", {"hang": True}, "PROVIDER_TIMEOUT"),
                                     ("eof", {"exit_without_result": True}, "NO_RESULT")):
            with self.subTest(name=name):
                self.policy(name, "pin", AGY_OPUS)
                self.plan((f"{name}/{AGY_OPUS}/worker", [action]))
                with patch.dict(self.env, {"CREW_SEAT_TURN_TIMEOUT_SEC": "1"}):
                    _, final = self.detached(name, AGY_OPUS)
                self.assertEqual((final["state"], final["result_status"]), ("failed", status))

    def test_failed_rotation_notes_are_not_handoff_evidence(self):
        with patch.dict(os.environ, self.env):
            seat = crew_seat.SeatRunner("lead", cwd=self.root)
        agent = Mock(identity="fixture", context_seen=True, window=100, context=100)
        seat.agent = agent
        def failed(*_):
            seat.marker.touch()
            return "failed", {}
        with patch.multiple(seat, open_agent=Mock(return_value=agent), persist=Mock(),
                            rotate=Mock(), turn=Mock(side_effect=failed)):
            self.assertFalse(seat.quiet_lead_rotation())
            self.assertIsNone(seat.rotation_session)
            self.assertFalse(seat.marker.exists())
            seat.rotate.assert_not_called()
            seat.turn.side_effect = None
            seat.turn.return_value = ("success", {})
            self.assertTrue(seat.quiet_lead_rotation())
            self.assertEqual(seat.rotation_session, agent.identity)
            seat.rotate.assert_not_called()
            self.assertTrue(seat.quiet_lead_rotation())
            seat.rotate.assert_called_once()

    def test_detached_worker_fails_over_from_agy_to_claude(self):
        self.plan((f"detached/{AGY_OPUS}/worker", [{"quota": QUOTA}]))
        home, final = self.detached("detached", AGY_OPUS.split(":")[1])
        self.assertEqual((final["state"], final["backend"], final["model"]), ("done", "claude", "claude-opus-5-5"))
        self.assertEqual([r["model"] for r in self.trace("detached")], [AGY_OPUS, CLAUDE_OPUS])
        self.assertTrue(all(row["notes"] == str(home / "handoff-notes.md") for row in self.trace("detached")))
        self.assertEqual(self.notices("detached")[-1][-1],
                         f"[detached] Worker done (success). See {home}/transcript.log.")

    def test_codex_worker_falls_forward_and_rotates_from_notes(self):
        sol, astra = "codex:gpt-6.2-sol", "codex:gpt-6.2-astra"
        self.plan((f"technical/{sol}/worker", [{"quota": "usageLimitExceeded"}]),
                  (f"technical/{astra}/continue", [{"marker": True}]))
        parent_notes = self.state / "lead-notes.md"
        parent_notes.write_text("parent notes")
        self.env["CREW_NOTES_PATH"] = str(parent_notes)
        home, final = self.detached("technical", sol)
        rows = self.trace("technical")
        self.assertEqual([(row["model"], row["phase"]) for row in rows],
                         [(sol, "worker"), (astra, "continue"), (astra, "continue")])
        self.assertNotEqual(rows[1]["identity"], rows[2]["identity"])
        self.assertIn("read the current handoff notes", rows[2]["prompt"])
        self.assertEqual(parent_notes.read_text(), "parent notes")
        self.assertFalse((home / "handoff-ready").exists())
        self.assertEqual(final["state"], "done")

    def test_once_uses_a_throwaway_conversation(self):
        home = self.state / "concierge-claude"
        (home / "session").write_text("existing-concierge")
        process = subprocess.run([str(BIN / "concierge-holder"), "--once", "fixture question"],
                                 env=self.env, capture_output=True, text=True, timeout=5, check=True)
        self.assertEqual(json.loads(process.stdout)["subtype"], "success")
        self.assertIsNone(self.trace("concierge")[0]["resume"])
        self.assertEqual((home / "session").read_text(), "existing-concierge")
        self.assertFalse((home / "model-state.json").exists())

    def test_default_context_is_informational_without_fixed_cutoff(self):
        self.plan((f"lead/{LEAD_PRIMARY}/wake", [{"tokens": 250000}, {"tokens": 260000, "marker": True}]))
        self.seed("lead", 2)
        self.start("lead-holder")
        self.wait(lambda: len([r for r in self.trace("lead") if r["phase"] == "bootstrap"]) == 2)
        rows = self.trace("lead")
        self.assertEqual([r["phase"] for r in rows], ["bootstrap", "wake", "wake", "bootstrap"])
        self.assertIn(f"[seat: {LEAD_PRIMARY} | context ~250k/512k (48%) | turn 3]", rows[2]["prompt"])
        self.assertNotIn("$CREW_HANDOFF_MARKER", rows[2]["prompt"])
        log = (self.state / "lead-agy" / "holder.log").read_text()
        self.assertEqual(log.count("self-initiated handoff refresh"), 1)
        self.assertEqual(log.count("conversation refreshed"), 0)

    def test_passive_mail_is_coalesced_into_one_real_wake(self):
        core = self.real_store()
        self.plan((f"lead/{LEAD_PRIMARY}/wake", [{"inbox_binary": str(BINARY), "repeat": True}]))
        holder = self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("turn") == 1)
        for i in range(10):
            core.run("send", "lead", "--kind", "fyi", "--from", f"worker-{i % 3}",
                     "--id", f"fyi-{i}", f"progress-{i}\nDetailed body.")
        sent = core.run("send", "lead", "--kind", "fyi", "--from", "worker-0",
                        "--id", "fyi-9", "progress-9\nDetailed body.")
        self.assertEqual(sent["outcome"], "noop")
        conflict = core.run("send", "lead", "--kind", "question", "--from", "worker-0",
                            "--id", "fyi-9", "progress-9\nDetailed body.", ok=False)
        self.assertNotEqual(conflict.returncode, 0)
        meta = core.run("meta", "--from", "observer", "fixture observation")
        self.assertEqual(core.sql("SELECT delivery,read_at FROM mail WHERE id=?", (meta["mail_id"],)),
                         [("passive", None)])
        time.sleep(.25)
        self.assertEqual([r["phase"] for r in self.trace("lead")], ["bootstrap"])
        self.assertEqual(core.sql("SELECT count(*) FROM mail WHERE delivery='passive' AND read_at IS NULL"), [(11,)])
        done = core.run("done", "--from", "fixture", "--id", "done-one", "finished work")
        self.wait(lambda: self.seat_state("lead-agy").get("turn") == 2)
        time.sleep(.25)
        trace = self.trace("lead")
        self.assertEqual([row["phase"] for row in trace], ["bootstrap", "wake"])
        self.assertEqual(trace[1]["prompt"].splitlines()[0], crew_seat.WAKE["lead"])
        self.assertNotIn("progress-", trace[1]["prompt"])
        self.assertNotIn("fixture observation", trace[1]["prompt"])
        inbox = (self.state / "fixture-inbox.txt").read_text()
        self.assertIn("DONE: finished work", inbox)
        self.assertIn("[META] fixture observation", inbox)
        for i in range(10):
            self.assertEqual(inbox.count(f"progress-{i}\nDetailed body."), 1)
        self.assertEqual(core.sql("SELECT count(*) FROM mail WHERE delivery='passive' AND read_at IS NULL"), [(0,)])
        self.assertEqual(core.sql("SELECT json_extract(row,'$.kind'), read_at IS NOT NULL FROM mail WHERE id=?",
                                  (done["mail_id"],)), [("done", 1)])

        self.stop(holder)
        self.start("lead-holder")
        core.run("send", "lead", "--from", "fixture", "default question")
        self.wait(lambda: len(self.trace("lead")) == 3)
        self.assertTrue(self.trace("lead")[2]["prompt"].startswith(crew_seat.WAKE["lead"]))

    def test_worker_spawns_children_and_receives_done_without_waking_lead(self):
        core = self.real_store()
        holder = self.start("lead-holder")
        self.wait(lambda: self.seat_state("lead-agy").get("turn") == 1)

        def spawn(parent, child):
            result = cli(self.state, "spawn", child, "--parent", parent, "--cwd", self.root,
                         "--task", "Run true", env={"CREW_NAME": parent})
            self.assertEqual(result["outcome"], "spawn_admitted")

        spawn("lead", "manager")
        spawn("manager", "worker")
        spawn("worker", "leaf")
        for command in ("status", "board"):
            self.assertEqual(core.run(command)["parent_chains"]["leaf"], ["lead", "manager", "worker"])

        for kind in ("fyi", "meta"):
            core.run("send", "worker", "--id", kind, "--kind", kind, "--from", "manager", "Passive")
        done = cli(self.state, "done", "Ran true", env={"CREW_NAME": "worker"})
        self.assertEqual(done["parent"], "manager")
        self.assertEqual(core.sql("SELECT recipient,delivery,read_at FROM mail WHERE id=?", (done["mail_id"],)),
                         [("manager", "admitted", None)])
        self.assertEqual(core.sql("SELECT recipient,delivery,read_at FROM mail WHERE id IN ('fyi','meta')"),
                         [("worker", "passive", None)] * 2)
        self.assertEqual(core.mail("lead"), [])
        self.assertEqual([row["phase"] for row in self.trace("lead")], ["bootstrap"])

        self.assertEqual(core.run("close", "manager")["outcome"], "closed")
        board = core.run("board", "--all")
        self.assertEqual([board["agents"][name]["status"] for name in ("manager", "worker", "leaf")],
                         ["closed"] * 3)
        self.assertEqual(board["parent_chains"], {})
        self.stop(holder)

    def test_quiet_rotation_uses_model_window_and_seeds_fresh_conversation(self):
        core = self.real_store()
        core.seed_meta("snapshot:agents.json", {"fixture-worker": {"status": "running"}})
        core.seed_streams({"fixture-queue": {"state": "working"}})
        core.seed_meta("lead-external", True)
        core.run("queue", "fixture-queue", "add", "fixture queued work", json_output=False)
        core.run("at", "1h", "lead", "--from", "fixture", "fixture future timer")
        core.run("send", "lead", "--kind", "fyi", "--from", "alumnus", "archived progress")
        self.assertIn("archived progress", core.run("inbox", "lead", json_output=False))
        core.run("send", "lead", "--kind", "fyi", "--from", "fixture-worker", "fixture progress")
        steps = [
            {"step_index": 1, "state": "ACTIVE", "step_type": "tool",
             "tool_info": {"name": "terminal", "parameters": {"command": "crew inbox lead"}}},
            {"step_index": 1, "state": "DONE", "step_type": "tool",
             "tool_info": {"output": "fixture mail bytes"}},
            {"step_index": 2, "state": "DONE", "step_type": "tool",
             "tool_info": {"output": [{"type": "text", "text": "tool bytes"},
                                      {"type": "image", "token_count": 64}]}},
        ]
        self.plan((f"lead/{LEAD_PRIMARY}/wake", [
            {"tokens": 60000, "window": 200000, "tool_steps": steps, "reply_tokens": 17},
            {"tokens": 65000, "window": 200000},
        ]), (f"lead/{LEAD_PRIMARY}/refresh", [{"marker": True, "send_during_refresh": str(BINARY)}]))
        core.run("send", "lead", "first action")
        core.run("send", "lead", "second action")
        self.start("lead-holder")
        self.wait(lambda: len([r for r in self.trace("lead") if r["phase"] == "bootstrap"]) == 2)
        rows = self.trace("lead")
        self.assertEqual([r["phase"] for r in rows],
                         ["bootstrap", "wake", "wake", "refresh", "wake", "wake", "bootstrap"])
        self.assertIn("ROTATE SOON", rows[3]["prompt"])
        self.assertEqual(rows[3]["identity"], rows[0]["identity"])
        self.assertEqual([row["identity"] for row in rows[4:6]], [rows[0]["identity"]] * 2)
        self.assertNotEqual(rows[6]["identity"], rows[0]["identity"])
        self.assertIsNone(rows[6]["resume"])
        for marker in ("Current state: fixture only.", "fixture-worker | running",
                       "fixture-worker: fixture progress", "fixture-queue | ready | 1",
                       "Timers | recipient | due (UTC)", " | lead | "):
            self.assertIn(marker, rows[6]["prompt"])
        self.assertNotIn("archived progress", rows[6]["prompt"])
        self.assertNotIn("Before acting, read the current handoff notes", rows[6]["prompt"])
        self.assertEqual(self.read_count("lead"), 5)
        self.assertEqual(core.sql("SELECT count(*) FROM mail WHERE delivery='passive'"), [(2,)])
        self.assertIn("archived progress", core.run("inbox", "lead", "--all", json_output=False))
        observation = self.rows(self.state / "lead-agy/context-turns.ndjson")[1]
        self.assertEqual((observation["input_context_delta"], observation["provider_output_tokens"]), (60000, 17))
        self.assertEqual(observation["surfaced_utf8_bytes"]["mail"], len("fixture mail bytes"))
        self.assertEqual(observation["estimated_tokens"]["tool_output"], 3)
        self.assertEqual(observation["estimated_tokens"]["images"], 64)
        self.assertEqual(observation["estimated_tokens"]["replies"], 2)
        self.assertNotIn("fixture mail bytes", json.dumps(observation))

    def test_self_timer_echoes_need_an_explicit_wake(self):
        core = self.real_store()
        hidden = core.run("meta", "--from", "lead", "local observation")
        self.assertIsNone(hidden["mail_id"])
        self.assertIn("local observation", (self.state / "meta.md").read_text())
        quiet = core.run("every", "quiet-fixture", "1m", "lead", "--from", "lead", "quiet timer")
        loud = core.run("at", "1m", "lead", "--from", "lead", "--notify-lead", "loud timer")
        due = core.due([quiet["id"], loud["id"]], seconds_ago=190)
        matched = core.wait(lambda: core.sql("""
            SELECT o.timer_id,m.delivery FROM timer_occurrences o JOIN mail m ON m.id=o.mail_id
            ORDER BY o.timer_id
        """) if core.sql("SELECT count(*) FROM timer_occurrences") == [(2,)] else None)
        self.assertEqual(dict(matched), {quiet["id"]: "suppressed", loud["id"]: "admitted"})
        enabled, next_due = core.sql("SELECT enabled,json_extract(row,'$.due_at') FROM timers WHERE task_id=?",
                                     (quiet["id"],))[0]
        self.assertEqual(enabled, 1)
        original = datetime.fromisoformat(due)
        original = original.replace(microsecond=original.microsecond // 1000 * 1000)
        self.assertEqual(datetime.fromisoformat(next_due),
                         original + timedelta(minutes=4))

    def test_all_cooled_waits_and_hold_leaves_mail_unread(self):
        self.policy("lead", "auto", chain=[LEAD_PRIMARY, AGY_OPUS])
        ledger = Cooldowns(self.state)
        expires = ledger.record(LEAD_PRIMARY, 1)
        ledger.record(AGY_OPUS, 30)
        self.seed("lead")
        with self.db() as db:
            db.execute("INSERT INTO meta VALUES ('hold','1')")
        self.start("lead-holder")
        state_file = self.state / "lead-agy" / "model-state.json"
        self.wait(lambda: state_file.exists() and json.loads(state_file.read_text()).get("waiting"))
        self.assertEqual(self.trace(), [])
        time.sleep(max(0, expires - time.time()) + .1)
        self.assertEqual(self.trace(), [])
        self.assertEqual(self.read_count("lead"), 0)
        with self.db() as db:
            db.execute("DELETE FROM meta WHERE key='hold'")
        self.wait(lambda: self.read_count("lead") == 1)
        self.assertEqual([r["model"] for r in self.trace("lead")], [LEAD_PRIMARY, LEAD_PRIMARY])
        self.assertEqual(sum("waiting on primary cooldown" in argv[-1] for argv in self.notices("lead")), 1)

    def native_claude(self, parent="lead"):
        native_id = "00000000-0000-4000-8000-000000000001"
        home = self.root / "native"
        record = home / "claude-home" / "projects"
        record.mkdir(parents=True)
        control = home / "control"
        brief = self.root / "original.md"
        (home / "launch.json").write_text(json.dumps({"brief": str(brief)}))
        digest = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
        config = {"provider": "claude", "model": CLAUDE_OPUS.split(":")[1], "mode": "bypassPermissions",
                  "generation": "fixture", "native_id": native_id, "cwd": str(self.root),
                  "record_root": str(record), "control_dir": str(control), "runtime": str(self.root / "claude"),
                  "runtime_sha256": digest(self.root / "claude"), "included": False, "instructions": "Fixture",
                  "output_sha256": digest(BIN / "crew_output.py")}
        process = self.start("crew_native.py", env={"CREW_NAME": "native-worker", "CREW_PARENT": parent,
                             "CREW_NATIVE_CONFIG": json.dumps(config)}, pipe=True)
        def response():
            ready, _, _ = select.select([process.stdout], [], [], 5)
            self.assertTrue(ready, "Native bridge did not reply")
            return json.loads(process.stdout.readline())

        hello = response()
        self.assertEqual(hello["native_id"], native_id)
        self.assertEqual(hello["model"], config["model"])

        def rpc(op, **fields):
            process.stdin.write(json.dumps({"request_id": op, "body": {"op": op, **fields}}) + "\n")
            process.stdin.flush()
            return response()["body"]

        return home, control, brief, native_id, rpc

    def test_native_quota_resumes_in_place_without_a_second_notice_then_can_handoff(self):
        from crew_native import WAKE as PINNED_WAKE
        self.plan((f"native-worker/{CLAUDE_OPUS}/wake", [{"quota": "429 resource_exhausted. Resets in 30s.",
                                                        "tokens": 135000},
                                                       {"tokens": 136000},
                                                       {"marker": True, "tokens": 137000}]))
        home, control, brief, native_id, rpc = self.native_claude(parent="fixture-manager")
        first = rpc("wake", wake_id="wake:original", text=PINNED_WAKE)
        self.assertEqual(first["outcome"], "effect_recorded")
        self.assertEqual(first["seat"]["notes_path"], str(home / "handoff-notes.md"))
        self.assertEqual(first["seat"]["handoff_marker"], str(home / "handoff-ready"))
        events = control / "seat-events.jsonl"
        self.wait(lambda: len(self.rows(events)) == 1)
        event = self.rows(events)[0]
        self.assertEqual(event["kind"], "quota_limit")
        self.assertEqual(event["context_tokens"], 135000)
        self.assertEqual(event["recommended"], AGY_OPUS)
        ledger = Cooldowns(self.state)
        self.assertGreater(ledger.snapshot()[CLAUDE_OPUS], time.time() + 25)
        self.assertTrue(rpc("wake", wake_id="wake:original", text=PINNED_WAKE)["replay"])
        blocked = rpc("wake", wake_id="wake:new", text=PINNED_WAKE)
        self.assertEqual((blocked["outcome"], blocked["reason"], blocked["input_reason"]),
                         ("refused", "native_busy", "native_quota_cooldown"))
        self.assertEqual(blocked["cooldown_until"], event["cooldown_until"])
        self.assertNotIn("wake:new", json.loads((control / "wakes.json").read_text()))
        self.assertEqual(len(self.trace("native-worker")), 1)
        self.assertEqual(self.trace("native-worker")[0]["prompt"], WAKE)
        self.assertEqual(rpc("events", after=0)["events"], [])
        self.wait(lambda: len(self.notices("native-worker")) == 1)
        self.assertIn(str(brief), self.notices("native-worker")[0][-1])
        self.assertIn(AGY_OPUS, self.notices("native-worker")[0][-1])
        # Expiry admits the pending wake in place, without a handoff or a
        # second notice. An ordinary healthy turn must not park the worker.
        instance = rpc("health")["runtime_instance"]
        ledger.path.write_text("{}")
        second = rpc("wake", wake_id="wake:new", text=PINNED_WAKE)
        self.assertEqual(second["outcome"], "effect_recorded")
        self.assertEqual(second["seat"]["context_tokens"], 135000)
        self.assertIn("handoff_hint", second["seat"])
        self.wait(lambda: rpc("health")["busy"] is False)
        self.assertEqual(rpc("health")["runtime_instance"], instance)
        self.assertEqual(self.rows(events), [event])
        self.assertEqual(len(self.notices("native-worker")), 1)
        self.assertTrue(rpc("wake", wake_id="wake:new", text=PINNED_WAKE)["replay"])
        # A later explicit marker is a distinct intentional handoff.
        third = rpc("wake", wake_id="wake:handoff", text=PINNED_WAKE)
        self.assertEqual(third["outcome"], "effect_recorded")
        self.wait(lambda: len(self.rows(events)) == 2)
        self.assertEqual(self.rows(events)[1]["kind"], "seat_handoff")
        self.assertEqual(self.rows(events)[1]["native_id"], native_id)
        self.wait(lambda: len(self.notices("native-worker")) == 2)
        self.assertEqual([argv[:2] for argv in self.notices("native-worker")],
                         [["send", "fixture-manager"]] * 2)
        self.assertEqual([row["model"] for row in self.trace("native-worker")], [CLAUDE_OPUS] * 3)
        self.assertFalse((home / "handoff-ready").exists())
        self.assertEqual(ledger.snapshot(), {})

    def test_native_handoff_without_cooldown_or_fallback_reports_park(self):
        control = self.state / "native-handoff" / "control"
        control.mkdir(parents=True)
        with patch.dict(os.environ, {"CREW_STATE": str(self.state), "CREW_NAME": "native-worker"}):
            seat = crew_seat.NativeSeat(control, "codex", "gpt-6.2-sol")
        seat.chain = (seat.model,)
        seat.notes.write_text("Fixture notes\n")
        seat.marker.touch()
        events = []
        seat.finish("native-fixture", "turn-fixture", "completed", lambda kind, **fields: events.append((kind, fields)))
        self.assertEqual(events[0][0], "seat_handoff")
        self.assertIsNone(events[0][1]["recommended"])
        self.assertEqual(seat.cooldowns.snapshot(), {})
        notice = seat.notices.get_nowait()["text"]
        self.assertIn("actionable mail is waiting", notice)
        self.assertNotIn("cooldown", notice)

    def test_native_auth_failure_fences_a_new_wake_without_provider_input(self):
        from crew_native import WAKE as PINNED_WAKE
        self.plan((f"native-worker/{CLAUDE_OPUS}/wake", [
            {"error": "Failed to authenticate: OAuth token revoked. Please log in again."},
        ]))
        _, control, _, native_id, rpc = self.native_claude()
        self.assertEqual(rpc("wake", wake_id="wake:original", text=PINNED_WAKE)["outcome"],
                         "effect_recorded")
        self.wait(lambda: self.rows(control / "seat-events.jsonl"))
        state = json.loads((control / "auth-state.json").read_text())
        self.assertEqual((state["native_id"], state["reason"], state["state"]),
                         (native_id, "oauth_token_revoked", "failed"))
        self.assertTrue(rpc("wake", wake_id="wake:original", text=PINNED_WAKE)["replay"])
        for _ in range(2):
            refused = rpc("wake", wake_id="wake:new", text=PINNED_WAKE)
            self.assertEqual(refused["input_reason"], "native_auth_failed")
        self.assertEqual(len(self.trace("native-worker")), 1)
        self.assertNotIn("wake:new", json.loads((control / "wakes.json").read_text()))
        self.assertEqual(self.notices("native-worker"), [])

    def test_native_auth_refusal_before_eof_stays_worker_local(self):
        from crew_native import WAKE as PINNED_WAKE
        self.plan((f"native-worker/{CLAUDE_OPUS}/wake", [
            {"error": "API Error: 401 OAuth token has been revoked", "exit_before_result": True},
        ]))
        _, control, _, native_id, rpc = self.native_claude()
        wake = rpc("wake", wake_id="wake:original", text=PINNED_WAKE)
        self.assertEqual(wake["outcome"], "effect_recorded")
        events = self.wait(lambda: self.rows(control / "seat-events.jsonl"))
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["native_id"], native_id)
        self.assertEqual(events[0]["kind"], "claude_auth_local")
        self.assertFalse(Cooldowns(self.state).path.exists())
        self.assertTrue(rpc("wake", wake_id="wake:original", text=PINNED_WAKE)["replay"])

    def test_policy_switch_hands_off_across_providers_at_the_next_turn(self):
        self.seed("lead")
        self.start("lead-holder")
        self.wait(lambda: self.read_count("lead") == 1)
        self.policy("lead", "prefer", CLAUDE_OPUS)
        self.seed("lead")
        self.wait(lambda: self.read_count("lead") == 2)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("lead")],
                         [(LEAD_PRIMARY, "bootstrap"), (LEAD_PRIMARY, "wake"), (LEAD_PRIMARY, "refresh"),
                          (CLAUDE_OPUS, "bootstrap"), (CLAUDE_OPUS, "wake")])
        self.assertIn("Current state: fixture only. Next step: continue.", self.trace("lead")[3]["prompt"])
        saved = self.seat_state("lead-agy")
        self.assertEqual((saved["active"], saved["primary"], saved["mode"], saved["policy_revision"]),
                         (CLAUDE_OPUS, CLAUDE_OPUS, "prefer", 1))
        self.assertIsNone(saved["effort"])
        self.assertIn("(prefer policy)", self.notices("lead")[-1][-1])
        # Returning to auto moves back to the default primary the same way.
        self.policy("lead", "auto")
        self.seed("lead")
        self.wait(lambda: self.read_count("lead") == 3)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("lead")][5:],
                         [(CLAUDE_OPUS, "refresh"), (LEAD_PRIMARY, "bootstrap"), (LEAD_PRIMARY, "wake")])
        self.assertEqual(self.seat_state("lead-agy")["mode"], "auto")

    def test_same_provider_switch_keeps_the_conversation(self):
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1)
        first = self.trace("concierge")[-1]["identity"]
        self.policy("concierge", "pin", CLAUDE_OPUS)
        self.seed("concierge")
        self.wait(lambda: self.read_count("concierge") == 2)
        rows = self.trace("concierge")
        self.assertEqual([(r["model"], r["phase"]) for r in rows],
                         [(CLAUDE_SONNET, "bootstrap"), (CLAUDE_SONNET, "wake"), (CLAUDE_OPUS, "wake")])
        self.assertEqual(rows[-1]["resume"], first)
        self.assertIn("same conversation", self.notices("concierge")[-1][-1])

    def test_concierge_switches_to_codex_sol_with_handoff(self):
        sol = "codex:gpt-6.2-sol"
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1)
        self.policy("concierge", "prefer", sol, chain=[CLAUDE_SONNET])
        self.seed("concierge")
        self.wait(lambda: self.read_count("concierge") == 2)
        rows = self.trace("concierge")
        self.assertEqual([(row["model"], row["phase"]) for row in rows],
                         [(CLAUDE_SONNET, "bootstrap"), (CLAUDE_SONNET, "wake"), (CLAUDE_SONNET, "refresh"),
                          (sol, "bootstrap"), (sol, "wake")])
        self.assertIn("read the current handoff notes", rows[3]["prompt"])
        self.assertEqual(self.seat_state("concierge-claude")["active"], sol)

    def test_concierge_switches_after_oauth_expired_policy_handoff(self):
        self.plan((f"concierge/{CLAUDE_SONNET}/refresh", [
            {"error": OAUTH_EXPIRED, "stderr": True, "no_result": True, "repeat": True},
        ]))
        notes = self.state / "concierge-notes.md"
        notes.write_text("Existing fixture notes.\n")
        self.seed("concierge")
        self.start("concierge-holder", env={"CREW_SEAT_TURN_TIMEOUT_SEC": "30",
                                            "CREW_SEAT_AUTH_COOLDOWN_SEC": "120"})
        self.wait(lambda: self.read_count("concierge") == 1)
        now = time.time()
        self.policy("concierge", "prefer", AGY_SONNET, chain=[CLAUDE_OPUS, AGY_OPUS])
        self.seed("concierge")
        self.wait(lambda: self.read_count("concierge") == 2, seconds=3)
        rows = self.trace("concierge")
        self.assertEqual([(r["model"], r["phase"]) for r in rows],
                         [(CLAUDE_SONNET, "bootstrap"), (CLAUDE_SONNET, "wake"), (CLAUDE_SONNET, "refresh"),
                          (AGY_SONNET, "bootstrap"), (AGY_SONNET, "wake")])
        self.assertEqual(self.seat_state("concierge-claude")["active"], AGY_SONNET)
        self.assertIn("read the current handoff notes", rows[3]["prompt"])
        self.assertEqual(notes.read_text(), "Existing fixture notes.\n")
        log = (self.state / "concierge-claude" / "holder.log").read_text()
        self.assertIn("model switch handoff authentication failure", log)
        self.assertEqual(log.count(f"Proceeding to {AGY_SONNET} with existing notes."), 1)
        self.assertGreaterEqual(Cooldowns(self.state).snapshot()[CLAUDE_SONNET], now + 120)

    def test_concierge_switches_after_one_failed_policy_handoff(self):
        self.plan((f"concierge/{CLAUDE_SONNET}/refresh", [{"error": "request failed", "repeat": True}]))
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1)
        self.policy("concierge", "pin", AGY_SONNET)
        self.seed("concierge")
        self.wait(lambda: self.read_count("concierge") == 2, seconds=3)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("concierge")][2:],
                         [(CLAUDE_SONNET, "refresh"), (AGY_SONNET, "bootstrap"), (AGY_SONNET, "wake")])
        self.assertEqual(Cooldowns(self.state).snapshot(), {})
        log = (self.state / "concierge-claude" / "holder.log").read_text()
        self.assertEqual(log.count(f"Proceeding to {AGY_SONNET} with existing notes."), 1)

    def test_quota_refusal_does_not_hold_the_notes_turn_open(self):
        self.plan((f"concierge/{CLAUDE_SONNET}/refresh", [{"quota": QUOTA, "stderr": True, "no_result": True}]))
        self.seed("concierge")
        self.start("concierge-holder", env={"CREW_SEAT_TURN_TIMEOUT_SEC": "30"})
        self.wait(lambda: self.read_count("concierge") == 1)
        self.policy("concierge", "pin", AGY_SONNET)
        self.seed("concierge")
        self.wait(lambda: self.read_count("concierge") == 2, seconds=3)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("concierge")][2:],
                         [(CLAUDE_SONNET, "refresh"), (AGY_SONNET, "bootstrap"), (AGY_SONNET, "wake")])
        self.assertEqual(set(Cooldowns(self.state).snapshot()), {CLAUDE_SONNET})

    def test_auth_cooldown_keeps_seats_and_workers_off_shared_login(self):
        self.plan((f"concierge/{CLAUDE_SONNET}/wake", [{"error": {"type": "invalid_api_key"}, "repeat": True}]),
                  (f"detached/{AGY_OPUS}/worker", [{"quota": QUOTA}]))
        self.seed("concierge")
        started = time.time()
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1, seconds=3)
        self.assertEqual([(r["model"], r["phase"]) for r in self.trace("concierge")],
                         [(CLAUDE_SONNET, "bootstrap"), (CLAUDE_SONNET, "wake"),
                          (AGY_SONNET, "bootstrap"), (AGY_SONNET, "wake")])
        until = Cooldowns(self.state).snapshot()[CLAUDE_SONNET]
        self.assertGreaterEqual(until, started + 1800)
        self.assertLessEqual(until, time.time() + 1800)
        _, final = self.detached("detached", AGY_OPUS.split(":")[1])
        self.assertEqual(final["state"], "done")
        self.assertEqual([r["model"] for r in self.trace("detached")], [AGY_OPUS, AGY_SONNET])

    def test_pin_waits_out_its_cooldown_instead_of_failing_over(self):
        self.policy("concierge", "pin", CLAUDE_OPUS)
        Cooldowns(self.state).record(CLAUDE_OPUS, 2)
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.seat_state("concierge-claude").get("waiting"))
        self.assertEqual(self.trace(), [])
        self.wait(lambda: self.read_count("concierge") == 1)
        self.assertEqual({r["model"] for r in self.trace("concierge")}, {CLAUDE_OPUS})

    def test_refused_policy_is_reported_and_leaves_the_chain(self):
        self.policy("concierge", "pin", "codex:gpt-6.2-astra")
        self.seed("concierge")
        self.start("concierge-holder")
        self.wait(lambda: self.read_count("concierge") == 1)
        saved = self.seat_state("concierge-claude")
        self.assertEqual(saved["active"], CLAUDE_SONNET)
        self.assertIn("outside the floor", saved["policy_error"])
        self.assertEqual(saved["policy_revision"], 1)

    def test_codex_effort_reaches_only_codex(self):
        sol = "codex:gpt-6.2-sol"
        self.policy("effortful", "pin", sol, effort="xhigh")
        home, final = self.detached("effortful", sol)
        self.assertEqual(final["state"], "done")
        self.assertEqual([r["effort"] for r in self.trace("effortful")], ["xhigh"])
        self.assertEqual(json.loads((home / "model-state.json").read_text())["effort"], "xhigh")


class SeatPolicy(unittest.TestCase):
    def test_isolated_api_helper_reaches_the_key_status(self):
        with TemporaryDirectory() as directory:
            result = subprocess.run(
                [sys.executable, "-I", str(BIN / "crew_seat.py"), "claude-api-key",
                 str(Path(directory) / "absent")],
                text=True, capture_output=True, timeout=5,
            )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.strip(), "Claude API key unavailable")
        self.assertEqual(result.stdout, "")

    def test_quota_signals_and_reset_bounds(self):
        cases = {"Individual quota reached. Resets in 4h56m19s.": 17779, "HTTP 429": 3600,
                 "rate_limit_exceeded": 3600, "RESOURCE_EXHAUSTED": 3600,
                 "Overloaded; Resets in 100h.": 86400, "capacity exhausted": 3600,
                 "usage limit reached; Resets in 2s.": 60, "ordinary error": None}
        with patch.dict(os.environ, CREW_SEAT_MIN_COOLDOWN_SEC="60", CREW_SEAT_DEFAULT_COOLDOWN_SEC="3600"):
            for diagnostic, expected in cases.items():
                with self.subTest(diagnostic=diagnostic):
                    self.assertEqual(quota_delay(diagnostic), expected)
            self.assertIsNone(failure_signal("claude", {"type": "assistant", "message": {"content": "quota reached"}}))
            self.assertEqual(failure_signal("claude", {"type": "rate_limit_event", "rate_limit_info": {
                "status": "rejected", "resetsAt": time.time() + 2}}), ProviderFailure(False, 60))
            self.assertIsNone(failure_signal("claude", {"type": "rate_limit_event", "rate_limit_info": {
                "status": "allowed_warning"}}))

    def test_authentication_diagnostics_require_the_error_lane(self):
        with patch.dict(os.environ, CREW_SEAT_AUTH_COOLDOWN_SEC="77"):
            for diagnostic in ("Failed to authenticate", "OAuth session expired", "authentication_error",
                               "invalid_api_key", "HTTP 401", "HTTP/2 401 Unauthorized", "API Error: 401",
                               {"status_code": 401}):
                with self.subTest(diagnostic=diagnostic):
                    error = {"type": "turn.failed", "error": diagnostic}
                    self.assertEqual(failure_signal("codex", error), ProviderFailure(True, 77))
        self.assertIsNone(failure_signal("codex", {"type": "turn.failed", "error": "Processed 401 files"}))
        self.assertIsNone(failure_signal("claude", {"type": "assistant", "message": {"content": OAUTH_EXPIRED}}))
        self.assertIsNone(failure_signal("claude", {"type": "result", "subtype": "success", "result": OAUTH_EXPIRED}))

    def test_chain_floor_is_enforced_for_overrides(self):
        with patch.dict(os.environ, clear=True):
            self.assertEqual([str(model) for model in model_chain("lead")],
                             [LEAD_PRIMARY, AGY_OPUS, CLAUDE_OPUS, AGY_SONNET, CLAUDE_SONNET])
            self.assertEqual(list(map(str, model_chain("worker:codex")))[:2],
                             ["codex:gpt-6.2-sol", "codex:gpt-6.2-astra"])
            for value in ("codex:gpt-6.1-sol", "codex:gpt-6.2-luna", "claude:claude-fable-5",
                          "claude:claude-haiku", "agy:deepseek", "agy:pi"):
                with self.subTest(value=value):
                    with self.assertRaises(ValueError):
                        model_chain("worker:codex", policy={"mode": "pin", "model": value})
                    with self.assertRaises(ValueError):
                        model_chain("worker:codex", policy={"mode": "auto", "chain": [value]})
            for role in ("concierge", "worker:claude", "worker:ui", "worker:ux", "worker:japanese-owner"):
                with self.subTest(role=role):
                    with self.assertRaises(ValueError):
                        Model.parse("codex:gpt-6.2-astra", role)
            self.assertEqual(list(map(str, model_chain("lead", policy={"mode": "auto", "chain": [AGY_OPUS, CLAUDE_OPUS]}))),
                             [AGY_OPUS, CLAUDE_OPUS])
            self.assertEqual(list(map(str, model_chain("lead", policy={"mode": "pin", "model": CLAUDE_OPUS}))),
                             [CLAUDE_OPUS])
            self.assertEqual(list(map(str, model_chain("lead", policy={"mode": "prefer", "model": CLAUDE_OPUS})))[:3],
                             [CLAUDE_OPUS, LEAD_PRIMARY, AGY_OPUS])
            # Environment variables no longer select models.
            with patch.dict(os.environ, CREW_LEAD_FAILOVER_CHAIN=CLAUDE_OPUS, CREW_LEAD_MODEL="x"):
                self.assertEqual(str(model_chain("lead")[0]), LEAD_PRIMARY)

    def test_api_billing_cools_only_the_api_route_and_uses_private_file(self):
        api = Model.parse("claude-api:claude-sonnet-5-5", "lead")
        opus = Model.parse("claude-api:claude-opus-5-5", "concierge")
        with self.assertRaises(ValueError):
            Model.parse("claude-api:claude-haiku-5", "lead")
        for diagnostic in ("API Error: 402", "billing_error", "Your credit balance is too low"):
            event = {"type": "result", "is_error": True, "result": diagnostic}
            failure = failure_signal(api.backend, event)
            self.assertEqual((failure.label, failure.account_wide), ("billing refusal", True))
            self.assertIsNone(failure_signal("claude", event))
            self.assertIsNone(failure_signal(api.backend, {**event, "is_error": False, "subtype": "success"}))
        with TemporaryDirectory() as directory:
            state = Path(directory)
            ledger = Cooldowns(state)
            until = ledger.record(api, 30, authentication=failure.account_wide)
            self.assertEqual(ledger.until(ledger.snapshot(), opus), until)
            self.assertEqual(ledger.until(ledger.snapshot(), CLAUDE_OPUS), 0)
            key = state / "key"
            key.write_text("fixture-key\n")
            key.chmod(0o600)
            with patch.object(crew_seat, "CLAUDE_API_KEY", key):
                self.assertEqual(crew_seat.claude_api_environment()["ANTHROPIC_API_KEY"], "fixture-key")
                key.chmod(0o644)
                with self.assertRaisesRegex(OSError, "Claude API key unavailable"):
                    crew_seat.claude_api_environment()

    def test_concurrent_ledger_writers_preserve_distinct_models_and_later_reset(self):
        state = Path(self.enterContext(TemporaryDirectory()))
        barrier = threading.Barrier(3)
        results = []

        def record(model, seconds):
            barrier.wait()
            results.append(Cooldowns(state).record(model, seconds))

        threads = [threading.Thread(target=record, args=pair) for pair in
                   [(AGY_OPUS, 90), (AGY_OPUS, 3), (CLAUDE_OPUS, 60)]]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=4)
        self.assertEqual(len(results), 3)
        snapshot = Cooldowns(state).snapshot()
        self.assertEqual(set(snapshot), {AGY_OPUS, CLAUDE_OPUS})
        self.assertEqual(snapshot[AGY_OPUS], max(results))


if __name__ == "__main__":
    unittest.main()
