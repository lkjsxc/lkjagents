#!/usr/bin/env python3
"""Qualify a booked host timing command from an independent Linux /proc observer.

Only a reviewed workload comm pattern and visible PID namespace are covered.
An invalid or unknown verdict is not a usable timing sample.
"""
import argparse
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time


MAX_GAP_NS = 250_000_000
PF_EXITING = 0x4
TAIL_CHUNK = 8192


def inode(metadata):
    return metadata.st_dev, metadata.st_ino


def identity(process):
    fields = (process / "stat").read_text().rsplit(")", 1)[1].split()
    # exit_files() can precede the transition to Z; PF_EXITING also covers
    # that interval, when a dying process no longer has its lease descriptor.
    exiting = fields[0] in ("Z", "X") or bool(int(fields[6]) & PF_EXITING)
    return (int(process.name), int(fields[19])), exiting


def lease_mode(process, expected):
    """Do not mistake an ordinary open on the inode for flock ownership."""
    modes = set()
    for fd in (process / "fd").iterdir():
        try:
            if inode(fd.stat()) != expected:
                continue
            info = (process / "fdinfo" / fd.name).read_text()
            if inode(fd.stat()) != expected:
                continue
        except FileNotFoundError:
            continue
        for line in info.splitlines():
            fields = line.split()
            if fields[:1] == ["lock:"] and fields[2:4] == ["FLOCK", "ADVISORY"]:
                modes.add({"READ": "shared", "WRITE": "exclusive"}[fields[4]])
    if len(modes) > 1:
        raise RuntimeError("inconsistent flock modes")
    return next(iter(modes), None)


def sample(lock, expected, pattern, excluded):
    at = time.monotonic_ns()
    members, errors = [], []
    try:
        if inode(lock.stat()) != expected:
            errors.append("lock identity changed")
        for process in Path("/proc").iterdir():
            if not process.name.isdecimal():
                continue
            try:
                comm = (process / "comm").read_text().rstrip("\n")
                if not pattern.fullmatch(comm):
                    continue
                before, exiting = identity(process)
                if exiting or before in excluded:
                    continue
                mode = lease_mode(process, expected)
                after, exiting = identity(process)
                if after == before and not exiting:
                    members.append({"comm": comm, "identity": before, "mode": mode})
            except (FileNotFoundError, ProcessLookupError):
                continue
            except (OSError, ValueError, IndexError, KeyError, RuntimeError) as exc:
                errors.append(f"pid {process.name}: {type(exc).__name__}")
        if inode(lock.stat()) != expected:
            errors.append("lock identity changed")
    except OSError as exc:
        errors.append(type(exc).__name__)
    return {"at_ns": at, "end_ns": time.monotonic_ns(), "members": members, "errors": errors}


def observe(lock, expected, pattern, log_path, stop, driver):
    own, _ = identity(Path(f"/proc/{os.getpid()}"))
    excluded = {own, driver}
    pattern = re.compile(pattern)
    with log_path.open("x", buffering=1) as log:
        while True:
            log.write(json.dumps(sample(lock, expected, pattern, excluded)) + "\n")
            if stop.exists():
                return
            try:
                current, exiting = identity(Path(f"/proc/{driver[0]}"))
                if current != driver or exiting:
                    return
            except (FileNotFoundError, ProcessLookupError):
                return
            time.sleep(0.01)


def read_samples(path):
    if not path.is_file():
        return []
    return [json.loads(line) for line in path.read_text().splitlines(keepends=True) if line.endswith("\n")]


def last_sample(path):
    """Read only the last complete JSONL record (ignore an in-flight append).

    Search backwards for two newline boundaries. Work is independent of the
    historical log length; only the last record and any incomplete tail matter.
    """
    try:
        with path.open("rb") as log:
            pos = log.seek(0, os.SEEK_END)
            end = None
            start = 0
            while pos:
                length = min(pos, TAIL_CHUNK)
                pos -= length
                log.seek(pos)
                chunk = log.read(length)
                if end is None:
                    boundary = chunk.rfind(b"\n")
                    if boundary < 0:
                        continue
                    end = pos + boundary
                    chunk = chunk[:boundary]
                boundary = chunk.rfind(b"\n")
                if boundary >= 0:
                    start = pos + boundary + 1
                    break
            if end is None:
                return None
            log.seek(start)
            return json.loads(log.read(end - start))
    except FileNotFoundError:
        return None


def classify(samples, begin, end, cleanup_seen):
    """Require observation before admission and after independent lease return."""
    if begin is None or end is None or begin >= end:
        return "unknown"
    before = [s for s in samples if s["end_ns"] <= begin]
    after = [s for s in samples if s["at_ns"] >= end]
    window = [s for s in samples if s["at_ns"] <= end and s["end_ns"] >= begin]
    # Conservatively cover the two enclosing samples as well: a raw job that
    # disappears just before launch or survives just after return is not a
    # qualified quiet window. A new job in this bracket may cost a sample,
    # but must not turn an unobserved overlap into a clean result.
    bracket = [*before[-1:], *window, *after[:1]]
    if any(m["mode"] != "exclusive" for s in bracket for m in s["members"]):
        return "invalid_overlap"
    if not cleanup_seen or not before or not after or not window:
        return "unknown"
    if (any(s["errors"] or s["end_ns"] - s["at_ns"] > MAX_GAP_NS for s in bracket)
            or any(b["at_ns"] - a["at_ns"] > MAX_GAP_NS for a, b in zip(bracket, bracket[1:]))
            or not any(m["mode"] == "exclusive" for s in window for m in s["members"])):
        return "unknown"
    return "clean"


def exclusive_return(lock, expected):
    """Probe the original inode with a new open description, never an inherited FD."""
    fd = os.open(lock, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        if inode(os.fstat(fd)) != expected or inode(lock.stat()) != expected:
            raise RuntimeError("lock identity changed")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        return inode(lock.stat()) == expected
    finally:
        os.close(fd)


def qualify(crew, slot, pattern, out, command):
    re.compile(pattern)
    if not command:
        raise ValueError("timing command required")
    if slot.startswith("-"):
        raise ValueError("slot ID must not start with '-'")
    status = json.loads(subprocess.check_output([crew, "storage", "lease", "status"], timeout=10))
    booking = status["booking"]
    if not booking or booking["id"] != slot or booking["started"]:
        raise ValueError("no matching unstarted booking")
    lock = Path(status["host_lock"])
    expected = status["device"], status["inode"]
    driver, _ = identity(Path(f"/proc/{os.getpid()}"))
    if lease_mode(Path(f"/proc/{os.getpid()}"), expected) is not None:
        raise ValueError("observer must run outside the admitted process tree")
    cutoff = datetime.fromisoformat(booking["cleanup_by"])
    deadline = time.monotonic() + (cutoff - datetime.now(timezone.utc)).total_seconds()
    log, stop = out / "observation.jsonl", out / "observer.stop"
    observer = subprocess.Popen([sys.executable, __file__, "_watch", str(lock),
                                 str(expected[0]), str(expected[1]), pattern, str(log), str(stop),
                                 str(driver[0]), str(driver[1])])
    begin = end = None
    child = None
    reason = None
    try:
        ready_by = min(deadline, time.monotonic() + 5)
        while last_sample(log) is None:
            if observer.poll() is not None or time.monotonic() >= ready_by:
                raise RuntimeError("observer did not establish a start bracket")
            time.sleep(0.01)
        with (out / "timing.log").open("xb") as output:
            begin = time.monotonic_ns()
            child = subprocess.Popen([crew, "storage", "lease", "timing", slot, *command],
                                     stdout=output, stderr=subprocess.STDOUT)
            failure_checked = False
            while time.monotonic() < deadline and datetime.now(timezone.utc) < cutoff:
                if observer.poll() is not None:
                    raise RuntimeError("observer exited before lease return")
                if child.poll() is not None:
                    if child.returncode != 0 and not failure_checked:
                        failure_checked = True
                        current = json.loads(subprocess.check_output(
                            [crew, "storage", "lease", "status"], timeout=10))
                        active = current["booking"]
                        if not active or active["id"] != slot or not active["started"]:
                            reason = f"timing refused before admission (exit {child.returncode})"
                            break
                        # An admitted failed command may have detached children
                        # still holding exclusive. Observe their full cleanup.
                    if exclusive_return(lock, expected):
                        end = time.monotonic_ns()
                        if time.monotonic() >= deadline or datetime.now(timezone.utc) >= cutoff:
                            reason = "cleanup deadline exceeded during lease return"
                        break
                time.sleep(0.01)
        if end is None:
            if reason is None:
                reason = "cleanup deadline exceeded or no independent lease return"
        else:
            # Keep the observer alive through a complete post-return sample.
            bracket_by = time.monotonic() + 2
            while True:
                latest = last_sample(log)
                if latest is not None and latest["at_ns"] >= end:
                    break
                if observer.poll() is not None or time.monotonic() >= bracket_by:
                    raise RuntimeError("observer did not establish an end bracket")
                time.sleep(0.01)
            # Revalidate the same booking; a cancel/rebook with a reused ID
            # cannot silently substitute another cutoff or schedule receipt.
            final = json.loads(subprocess.check_output([crew, "storage", "lease", "status"], timeout=10))
            if final["booking"] != {**booking, "started": True} or (final["device"], final["inode"]) != expected:
                reason = "booking or lock identity changed during qualification"
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        reason = str(exc)
    finally:
        stop.touch()
        try:
            observer.wait(timeout=5)
        except subprocess.TimeoutExpired:
            observer.kill()
            observer.wait()
        exit_code = child.poll() if child is not None else None
        verdict = classify(read_samples(log), begin, end, end is not None)
        if verdict == "clean" and (reason is not None or observer.returncode != 0 or exit_code != 0):
            verdict = "unknown"
        result = {"slot": slot, "verdict": verdict, "reason": reason, "exit_code": exit_code,
                  "begin_ns": begin, "end_ns": end, "host_lock": str(lock), "identity": expected,
                  "match_comm": pattern, "cleanup_by": cutoff.isoformat(), "observer_exit": observer.returncode}
        (out / "verdict.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result), flush=True)
    return {"clean": 0, "invalid_overlap": 1, "unknown": 2}[verdict]


def main():
    os.umask(0o077)
    if len(sys.argv) > 1 and sys.argv[1] == "_watch":
        lock, dev, ino, pattern, log, stop, pid, ticks = sys.argv[2:]
        observe(Path(lock), (int(dev), int(ino)), pattern, Path(log), Path(stop), (int(pid), int(ticks)))
        return 0
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--crew", required=True, type=Path)
    parser.add_argument("--slot", required=True)
    parser.add_argument("--match-comm", required=True, help="reviewed full-match regex of competing and timing process names")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    created = False
    try:
        args.out.mkdir(mode=0o700)
        created = True
        return qualify(args.crew.resolve(), args.slot, args.match_comm, args.out, command)
    except (OSError, RuntimeError, ValueError, TypeError, KeyError, IndexError,
            re.error, subprocess.SubprocessError) as exc:
        # Unknown is distinct from observed overlap. Do not overwrite an
        # existing evidence directory when its creation failed.
        result = {"slot": args.slot, "verdict": "unknown", "reason": str(exc),
                  "exit_code": None, "begin_ns": None, "end_ns": None,
                  "match_comm": args.match_comm}
        if created:
            try:
                (args.out / "verdict.json").write_text(json.dumps(result, indent=2) + "\n")
            except OSError as error:
                print(f"cannot write verdict: {error}", file=sys.stderr)
        print(json.dumps(result), flush=True)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
