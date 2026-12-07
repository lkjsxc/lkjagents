"""Wait uses a read-only connection and the exact submitted job lifetime."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest

from tests.m3.support import BINARY


FIRST_ID = "a" * 64
SECOND_ID = "b" * 64


class JobWait(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.db = self.enterContext(closing(sqlite3.connect(self.root / "crew.db")))
        self.db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        self.job = dict(owner="worker", name="build", worktree=str(self.root), argv=["true"],
                        phase="running", stop_requested=False,
                        admitted_at="2026-12-04T00:00:00Z", timeout_seconds=60)
        self.assign_id(FIRST_ID)
        self.log.write_bytes(b"prefix" + b"x" * 4092 + b"tail")
        self.save()
        self.env = {**os.environ, "CREW_STATE": str(self.root), "CREW_NAME": "worker"}

    def assign_id(self, job_id):
        self.log = self.root / "jobs" / job_id / "output.log"
        self.log.parent.mkdir(parents=True)
        self.job.update(id=job_id, unit=f"crew-job-{job_id}.service", log_path=str(self.log))

    def save(self):
        self.db.execute("INSERT OR REPLACE INTO meta VALUES('detached-job:worker:build',?)",
                        (json.dumps(self.job),))
        self.db.commit()

    def run_wait(self, *argv):
        result = subprocess.run([str(BINARY), "job", "wait", "build", *argv],
                                capture_output=True, env=self.env, timeout=5)
        return result.returncode, json.loads(result.stdout)

    def test_wait_settles_and_returns_only_requested_tail(self):
        with subprocess.Popen([str(BINARY), "job", "wait", "build", "--from", "worker", "--id", FIRST_ID,
                               "--tail"], env=self.env, stdout=subprocess.PIPE) as wait:
            # First prove that an active job leaves the process blocked.
            with self.assertRaises(subprocess.TimeoutExpired):
                wait.communicate(timeout=.15)
            self.job.update(phase="exited", finished_at="2026-12-04T00:01:00Z",
                            exit=dict(result="timeout", cause="killed", status="TERM", exit_code=143))
            self.save()
            stdout, _ = wait.communicate(timeout=4)
        result = json.loads(stdout)
        self.assertEqual((result["id"], result["wait_outcome"], result["exit_code"]), (FIRST_ID, "settled", 143))
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["log_tail"], "x" * 4092 + "tail")
        self.assertNotIn("log_tail", self.run_wait("--timeout", "0")[1])

    def test_deadline_and_name_reuse(self):
        code, result = self.run_wait("--id", FIRST_ID, "--timeout", "0")
        self.assertEqual((code, result["phase"], result["wait_outcome"]), (0, "running", "deadline"))
        self.assertFalse(result["timed_out"])
        self.assign_id(SECOND_ID)
        self.job.update(phase="canceled", finished_at="2026-12-04T00:00:02Z")
        self.save()
        self.assertEqual(self.run_wait("--id", FIRST_ID), (2, dict(outcome="refused", reason="job_replaced", id=FIRST_ID)))
        self.log.symlink_to(self.root / "crew.db")
        code, result = self.run_wait("--id", SECOND_ID, "--tail")
        self.assertEqual((code, result["phase"], result["wait_outcome"]), (0, "canceled", "settled"))
        self.assertEqual(result["log_tail_error"], "job_log_unavailable")
        self.assertNotIn("log_tail", result)
