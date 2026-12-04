"""Independent observer classification and descriptor negative controls."""
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
import crew_host_lease_observer as observer
from crew_host_lease_observer import MAX_GAP_NS, classify, exclusive_return, inode, lease_mode


def sample(at, mode="empty", errors=()):
    return {"at_ns": at, "end_ns": at + 1, "errors": list(errors),
            "members": [] if mode == "empty" else [{"mode": mode}]}


class HostLeaseObserverTests(unittest.TestCase):
    def test_clean_requires_whole_bracket_and_independent_return(self):
        samples = [sample(0), sample(10, "exclusive"), sample(20, "exclusive"), sample(30)]
        self.assertEqual(classify(samples, 5, 25, True), "clean")
        self.assertEqual(classify(samples, 5, 25, False), "unknown")
        self.assertEqual(classify(samples[1:], 5, 25, True), "unknown")
        self.assertEqual(classify(samples[:-1], 5, 25, True), "unknown")
        self.assertEqual(classify([sample(0), sample(10, "exclusive", ["inaccessible"]), sample(30)], 5, 25, True), "unknown")
        self.assertEqual(classify([sample(0), sample(10, "exclusive"), sample(MAX_GAP_NS + 20)], 5, MAX_GAP_NS + 15, True), "unknown")

    def test_unleased_overlap_or_surviving_work_is_invalid(self):
        for mode in (None, "shared"):
            samples = [sample(0), sample(10, "exclusive"), sample(20, mode), sample(30)]
            self.assertEqual(classify(samples, 5, 25, True), "invalid_overlap")
            samples = [sample(0), sample(10, "exclusive"), sample(30, mode)]
            self.assertEqual(classify(samples, 5, 25, True), "invalid_overlap")

    def test_open_descriptor_is_not_ownership(self):
        with TemporaryDirectory() as directory:
            lock = Path(directory) / "host.lock"
            with lock.open("w+") as file:
                expected = inode(lock.stat())
                proc = Path(f"/proc/{os.getpid()}")
                self.assertIsNone(lease_mode(proc, expected))
                fcntl.flock(file, fcntl.LOCK_SH)
                self.assertEqual(lease_mode(proc, expected), "shared")
                self.assertFalse(exclusive_return(lock, expected))
                fcntl.flock(file, fcntl.LOCK_EX)
                self.assertEqual(lease_mode(proc, expected), "exclusive")
                self.assertFalse(exclusive_return(lock, expected))
            self.assertTrue(exclusive_return(lock, expected))


    def test_tail_bracket_ignores_history_and_partial_record(self):
        with TemporaryDirectory() as directory:
            log = Path(directory) / "observation.jsonl"
            self.assertIsNone(observer.last_sample(log))
            log.touch()
            self.assertIsNone(observer.last_sample(log))
            first = sample(10)
            second = {**sample(20), "padding": "x" * (observer.TAIL_CHUNK + 1)}
            log.write_text(json.dumps(first))
            self.assertIsNone(observer.last_sample(log))
            with log.open("a") as stream:
                stream.write("\n")
            self.assertEqual(observer.last_sample(log), first)
            # A long historical prefix must not be read or JSON-parsed by a
            # polling operation. The last record itself spans multiple chunks.
            log.write_bytes(b"not a JSON sample\n" * 100_000 +
                            json.dumps(second).encode() + b"\n")
            next_record = json.dumps(sample(30))
            with log.open("a") as stream:
                stream.write(next_record)
            with patch.object(observer.json, "loads", wraps=json.loads) as loads:
                self.assertEqual(observer.last_sample(log), second)
                self.assertLess(observer.last_sample(log)["at_ns"], 25)
                self.assertEqual(loads.call_count, 2)
            with log.open("a") as stream:
                stream.write("\n")
            self.assertGreaterEqual(observer.last_sample(log)["at_ns"], 25)
            # A large incomplete append must not hide the previous complete line.
            with log.open("a") as stream:
                stream.write("x" * (observer.TAIL_CHUNK * 2))
            self.assertEqual(observer.last_sample(log), sample(30))

    def test_exiting_process_identity(self):
        with TemporaryDirectory() as directory:
            proc = Path(directory) / "123"
            proc.mkdir()
            for state, flags, exiting in (("R", 0, False), ("S", 4, True),
                                          ("Z", 0, True), ("X", 0, True)):
                fields = [state] + ["0"] * 19
                fields[6], fields[19] = str(flags), "456"
                (proc / "stat").write_text("123 (comm with ) inside) " + " ".join(fields))
                self.assertEqual(observer.identity(proc), ((123, 456), exiting))

    def test_watcher_stops_for_exiting_driver(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            driver = (123, 456)
            with patch.object(observer, "identity", side_effect=[((1, 2), False), (driver, True)]), \
                    patch.object(observer, "sample", return_value=sample(10)):
                observer.observe(root / "lock", (1, 2), "fixture",
                                 root / "log", root / "stop", driver)
            self.assertEqual(observer.read_samples(root / "log"), [sample(10)])

    def test_setup_errors_are_unknown_and_do_not_overwrite_existing_evidence(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name, pattern, slot, command in (
                ("regex", "[", "fixture", ["/bin/true"]),
                ("dash", "fixture", "-slot", ["/bin/true"]),
                ("command", "fixture", "fixture", []),
                ("status", "fixture", "fixture", ["/bin/true"]),
            ):
                out = root / name
                argv = [sys.executable, observer.__file__, "--crew", str(root / "missing-crew"),
                        "--slot=" + slot, "--match-comm", pattern, "--out", str(out), "--", *command]
                result = subprocess.run(argv, capture_output=True, text=True, timeout=5)
                self.assertEqual(result.returncode, 2, result.stderr)
                verdict = json.loads((out / "verdict.json").read_text())
                self.assertEqual(verdict["verdict"], "unknown")
                self.assertTrue(verdict["reason"])
                self.assertIsNone(verdict["begin_ns"])
                # The second invocation must not overwrite the first evidence.
                original = (out / "verdict.json").read_bytes()
                repeat = subprocess.run(argv, capture_output=True, text=True, timeout=5)
                self.assertEqual(repeat.returncode, 2, repeat.stderr)
                self.assertEqual((out / "verdict.json").read_bytes(), original)
