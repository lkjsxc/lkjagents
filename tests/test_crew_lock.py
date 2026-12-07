"""Exercise shared crew locks and raw flock on the same disposable inode."""

from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import select
import signal
import subprocess
from tempfile import TemporaryDirectory
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CREW_TEST_BINARY", ROOT / "target/debug/crew")).resolve()
HOLD = ["sh", "-c", "echo ready; read release"]


class CrewLock(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.locks = self.home / ".local/state/crew/locks"
        self.lock = self.locks / "quiet.lock"
        self.records = self.locks / "quiet.lock.records"
        self.env = {
            "HOME": temp.name,
            "CREW_STATE": str(self.home / "decoy"),
            "PATH": os.defpath,
        }

    @contextmanager
    def start(self, command, seat):
        with subprocess.Popen(
            command,
            cwd=self.home,
            env=dict(self.env, CREW_NAME=seat),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as child:
            try:
                yield child
            finally:
                # Closing stdin releases the fixture shell even if its wrapper died.
                child.stdin.close()
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=5)

    def crew(self, *args, prefix=()):
        return subprocess.run(
            [*prefix, BINARY, "lock", *args],
            cwd=self.home,
            env=self.env,
            text=True,
            capture_output=True,
            timeout=10,
        )

    def status(self, predicate=lambda _: True):
        deadline = time.monotonic() + 5
        while True:
            result = self.crew("status", "quiet", "--json")
            self.assertEqual(result.returncode, 0, result.stderr)
            state = json.loads(result.stdout)
            if predicate(state):
                return state
            if time.monotonic() >= deadline:
                self.fail(f"lock status did not reach expected state: {state}")
            time.sleep(0.025)

    def ready(self, child):
        self.assertTrue(select.select([child.stdout], [], [], 5)[0], "holder never started")
        self.assertEqual(child.stdout.readline(), "ready\n")

    def release(self, child):
        child.stdin.write("release\n")
        child.stdin.flush()
        self.assertEqual(child.wait(timeout=5), 0, child.stderr.read())

    def queue(self, stack, seat, pids, *args, command=HOLD):
        child = stack.enter_context(self.start([BINARY, "lock", "quiet", *args, "--", *command], seat))
        pids.append(child.pid)
        state = self.status(lambda state: len(state["waiters"]) == len(pids))
        self.assertEqual([row["pid"] for row in state["waiters"]], pids)
        return child

    def stop(self, child):
        child.send_signal(signal.SIGSTOP)
        _, status = os.waitpid(child.pid, os.WUNTRACED)
        self.assertTrue(os.WIFSTOPPED(status))

    def test_only_queue_head_can_acquire(self):
        with ExitStack() as stack:
            holder = stack.enter_context(self.start([BINARY, "lock", "quiet", "--", *HOLD], "holder"))
            self.ready(holder)
            pids = []
            first = self.queue(stack, "first", pids)
            second = self.queue(stack, "second", pids)
            self.stop(first)
            self.release(holder)
            third = self.queue(stack, "third", pids)
            # Delay only the oldest waiter while the flock is free. Both a
            # queued follower and a fresh arrival must wait for it.
            self.assertFalse(select.select([second.stdout, third.stdout], [], [], 0.25)[0])
            self.assertIsNone(self.status()["holder"])
            immediate = self.crew("quiet", "--wait", "0", "--", "true")
            self.assertEqual(immediate.returncode, 0, immediate.stderr)
            self.assertEqual([row["pid"] for row in self.status()["waiters"]], pids)
            first.send_signal(signal.SIGCONT)
            for child in (first, second, third):
                self.ready(child)
                self.assertEqual(self.status()["holder"]["pid"], child.pid)
                self.release(child)
        self.assertFalse(list(self.records.iterdir()))

    def test_priority_acquires_next_and_preserves_ordinary_fifo(self):
        with ExitStack() as stack:
            holder = stack.enter_context(self.start([BINARY, "lock", "quiet", "--", *HOLD], "holder"))
            self.ready(holder)
            pids = []
            ordinary = [self.queue(stack, seat, pids) for seat in ("first", "second", "third")]
            priority = stack.enter_context(self.start(
                [BINARY, "lock", "quiet", "--priority", "--", *HOLD], "publication",
            ))
            state = self.status(lambda state: len(state["waiters"]) == 4)
            self.assertEqual(state["holder"]["pid"], holder.pid)
            self.assertEqual(
                [(waiter["pid"], waiter["priority"]) for waiter in state["waiters"]],
                [(priority.pid, True), *((pid, False) for pid in pids)],
            )
            human = self.crew("status", "quiet")
            self.assertEqual(human.returncode, 0, human.stderr)
            self.assertIn('waiter [priority] "publication"', human.stdout)
            self.assertIn('waiter [ordinary] "first"', human.stdout)
            pending = [priority, *ordinary]
            self.assertFalse(select.select([child.stdout for child in pending], [], [], 0.2)[0])
            self.release(holder)
            for child in pending:
                self.ready(child)
                self.assertEqual(self.status()["holder"]["pid"], child.pid)
                self.release(child)
        self.assertFalse(list(self.records.iterdir()))

    def test_scoped_priority_inherited_by_named_lock_and_dead_priority_is_pruned(self):
        with ExitStack() as stack:
            holder = stack.enter_context(self.start([BINARY, "lock", "quiet", "--", *HOLD], "holder"))
            self.ready(holder)
            ordinary = self.queue(stack, "ordinary", [])
            env = ["env", "CREW_LOCK_PRIORITY=quiet"]
            other = stack.enter_context(self.start([*env, BINARY, "lock", "other", "--", *HOLD], "other"))
            self.ready(other)
            other_status = self.crew("status", "other", "--json")
            self.assertEqual(other_status.returncode, 0, other_status.stderr)
            self.assertFalse(json.loads(other_status.stdout)["holder"]["priority"])
            first = stack.enter_context(self.start([*env, BINARY, "lock", "quiet", "--", *HOLD], "scoped"))
            self.status(lambda state: len(state["waiters"]) == 2)
            second = stack.enter_context(self.start([BINARY, "lock", "quiet", "--priority", "--", *HOLD], "next"))
            state = self.status(lambda state: len(state["waiters"]) == 3)
            self.assertEqual(
                [(row["pid"], row["priority"]) for row in state["waiters"]],
                [(first.pid, True), (second.pid, True), (ordinary.pid, False)],
            )
            first.kill()
            self.assertEqual(first.wait(timeout=5), -signal.SIGKILL)
            self.release(holder)
            self.ready(second)
            self.release(second)
            self.ready(ordinary)
            self.release(ordinary)
            self.release(other)
        self.assertFalse(list(self.records.iterdir()))

    def test_dead_queue_head_is_skipped_without_status_pruning(self):
        with ExitStack() as stack:
            holder = stack.enter_context(self.start([BINARY, "lock", "quiet", "--", *HOLD], "holder"))
            self.ready(holder)
            pids = []
            first = self.queue(stack, "first", pids)
            next_waiter = self.queue(stack, "next", pids)
            first.kill()
            self.assertEqual(first.wait(timeout=5), -signal.SIGKILL)
            self.release(holder)
            self.ready(next_waiter)
            self.assertEqual(len(list(self.records.iterdir())), 1)
            self.release(next_waiter)

    def test_timeout_and_nested_try_release_queue_positions(self):
        with ExitStack() as stack:
            outer = stack.enter_context(self.start([BINARY, "lock", "quiet", "--", *HOLD], "outer"))
            inner = stack.enter_context(self.start([BINARY, "lock", "inner", "--", *HOLD], "inner"))
            self.ready(outer)
            self.ready(inner)
            pids = []
            timeout = self.queue(stack, "timeout", pids, "--wait", "2", command=["false"])
            nested = self.queue(stack, "nested", pids, command=[BINARY, "lock", "--wait", "0", "inner",
                                                              "--", "touch", "unexpected"])
            next_waiter = self.queue(stack, "next", pids)
            self.assertEqual(timeout.wait(timeout=5), 1)
            self.assertIn("timed out waiting for lock", timeout.stderr.read())
            self.assertEqual([row["pid"] for row in self.status()["waiters"]], pids[1:])
            self.release(outer)
            self.assertEqual(nested.wait(timeout=5), 1)
            self.assertIn('inner: holder "inner"', nested.stderr.read())
            self.assertFalse((self.home / "unexpected").exists())
            state = self.crew("status", "inner", "--json")
            self.assertEqual(state.returncode, 0, state.stderr)
            self.assertFalse(json.loads(state.stdout)["waiters"])
            self.ready(next_waiter)
            self.assertEqual(self.status()["holder"]["pid"], next_waiter.pid)
            self.release(next_waiter)
            self.release(inner)
        self.assertFalse(list(self.records.iterdir()))

    def test_holder_waiter_order_and_cleanup(self):
        with self.start([BINARY, "lock", "quiet", "--", *HOLD], "holder-seat") as holder:
            self.ready(holder)
            inode = self.lock.stat().st_ino
            raw = subprocess.run(
                ["flock", "-n", self.lock, "true"], env=self.env, timeout=5, check=False,
            )
            self.assertEqual(raw.returncode, 1)
            with self.start(
                [BINARY, "lock", "quiet", "--wait", "15", "--", "sh", "-c", "exit 42"], "first-seat",
            ) as first:
                self.status(lambda state: len(state["waiters"]) == 1)
                with self.start(
                    [BINARY, "lock", "quiet", "--", "touch", "unexpected"], "second-seat",
                ) as second:
                    state = self.status(lambda state: len(state["waiters"]) == 2)
                    observed = state["holder"]
                    self.assertEqual(observed["kind"], "crew")
                    self.assertEqual(observed["seat"], "holder-seat")
                    self.assertEqual(observed["pid"], holder.pid)
                    self.assertEqual(observed["cwd"], str(self.home))
                    self.assertEqual(observed["command"], HOLD)
                    self.assertTrue(observed["started_at"].endswith("Z"))
                    self.assertGreaterEqual(observed["elapsed_seconds"], 0)
                    self.assertEqual(
                        [(row["seat"], row["pid"]) for row in state["waiters"]],
                        [("first-seat", first.pid), ("second-seat", second.pid)],
                    )
                    all_status = self.crew("status", "--json")
                    self.assertEqual(all_status.returncode, 0, all_status.stderr)
                    self.assertEqual([row["name"] for row in json.loads(all_status.stdout)], ["quiet"])
                    second.kill()
                    second.wait(timeout=5)
                    state = self.status()
                    self.assertEqual([row["pid"] for row in state["waiters"]], [first.pid])
                    self.assertEqual(len(list(self.records.iterdir())), 2)
                refused = self.crew("quiet", "--wait", "1", "--", "touch", "unexpected")
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertEqual(refused.stderr.count("holder-seat"), 1, refused.stderr)
                self.assertGreaterEqual(self.status()["holder"]["elapsed_seconds"], 1)
                self.release(holder)
                self.assertEqual(first.wait(timeout=5), 42)
                stderr = first.stderr.read()
                self.assertEqual(stderr.count("holder-seat"), 1, stderr)
            self.assertFalse((self.home / "unexpected").exists())
            self.assertFalse((self.home / "decoy").exists())
            self.assertIsNone(self.status()["holder"])
            self.assertFalse(list(self.records.iterdir()))
            self.assertEqual(self.lock.stat().st_ino, inode)

    def test_nested_bash_holder_is_visible_across_pid_namespaces(self):
        prefix = ["unshare", "-Urpf", "--mount-proc"]
        available = subprocess.run([*prefix, "true"], env=self.env, capture_output=True, timeout=5)
        if available.returncode:
            self.skipTest("A disposable user and PID namespace is unavailable")

        script = self.home / "nested.bash"
        script.write_text('"$@"\n')
        outer = ["bash", str(script), BINARY, "lock", "--wait", "0", "browser", "--", *HOLD]
        with self.start([BINARY, "lock", "--wait", "45", "quiet", "--", *outer], "nested-seat") as holder:
            self.ready(holder)
            for name in ("quiet", "browser"):
                record, = self.locks.joinpath(f"{name}.lock.records").glob("*.json")
                original = record.read_bytes()
                result = self.crew("status", name, "--json", prefix=prefix)
                self.assertEqual(result.returncode, 0, result.stderr)
                # A namespace-local boot ID is not grounds for removing a
                # record whose exact OFD ownership witness is still live.
                self.assertEqual(record.read_bytes(), original)
                observed = json.loads(result.stdout)["holder"]
                self.assertEqual(observed["kind"], "crew")
                self.assertEqual(observed["seat"], "nested-seat")
                if name == "quiet":
                    self.assertEqual(observed["pid"], holder.pid)
                    self.assertEqual(observed["command"], list(map(str, outer)))
            refused = self.crew("quiet", "--wait", "0", "--", "touch", "unexpected", prefix=prefix)
            self.assertEqual(refused.returncode, 1, refused.stderr)
            self.assertIn("nested-seat", refused.stderr)
            self.assertFalse((self.home / "unexpected").exists())
            self.assertEqual(self.status()["holder"]["seat"], "nested-seat")
            self.release(holder)
        self.assertIsNone(self.status()["holder"])

    def test_raw_holder_and_immediate_timeout(self):
        self.locks.mkdir(parents=True)
        with self.start(["flock", self.lock, *HOLD], "raw-seat") as raw:
            self.ready(raw)
            state = self.status()
            self.assertEqual(state["holder"], {"kind": "unknown", "pid": raw.pid})
            human = self.crew("status", "quiet")
            self.assertEqual(human.returncode, 0, human.stderr)
            self.assertIn(f"unknown holder, pid {raw.pid}", human.stdout)
            refused = self.crew("quiet", "--wait", "0", "--", "touch", "unexpected")
            self.assertEqual(refused.returncode, 1, refused.stderr)
            self.assertEqual(refused.stderr.count(f"unknown holder, pid {raw.pid}"), 1)
            self.assertFalse((self.home / "unexpected").exists())
            self.assertFalse(self.status()["waiters"])
            self.release(raw)

    def test_raw_descriptor_holder_after_flock_exits(self):
        self.locks.mkdir(parents=True)
        self.lock.touch()
        # An older process with the same inode open and an actual flock on a
        # different inode must not be reported as the raw holder.
        with self.start(
            ["sh", "-c", 'exec 8<"$1"; exec 9>"$2"; flock -n 9 && echo ready && read release',
             "sh", self.lock, self.home / "other.lock"],
            "unrelated-descriptor",
        ) as decoy:
            self.ready(decoy)
            self.assertIsNone(self.status()["holder"])
            with self.start(
                ["sh", "-c", 'exec 9>"$1"; flock -n 9 && echo ready && read release', "sh", self.lock],
                "raw-descriptor",
            ) as shell:
                self.ready(shell)
                self.assertEqual(self.status()["holder"], {"kind": "unknown", "pid": shell.pid})
                self.release(shell)
            self.assertIsNone(self.status()["holder"])
            self.release(decoy)

    def test_killed_supervisor_releases_lock_and_prunes_its_record(self):
        with self.start([BINARY, "lock", "quiet", "--", *HOLD], "killed-seat") as holder:
            self.ready(holder)
            holder.kill()
            holder.wait(timeout=5)
            record, = self.records.glob("*.json")
            stale = record.read_bytes()
            self.assertIsNone(self.status()["holder"])
            self.assertFalse(record.exists())
            acquired = self.crew("quiet", "--wait", "0", "--", "true")
            self.assertEqual(acquired.returncode, 0, acquired.stderr)
            holder.stdin.close()
            self.assertFalse(list(self.records.iterdir()))
            with self.start(["flock", self.lock, *HOLD], "next-raw") as raw:
                self.ready(raw)
                record.write_bytes(stale)
                self.assertEqual(self.status()["holder"], {"kind": "unknown", "pid": raw.pid})
                self.assertFalse(record.exists())
                self.release(raw)


if __name__ == "__main__":
    unittest.main()
