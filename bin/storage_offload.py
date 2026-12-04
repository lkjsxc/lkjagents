#!/usr/bin/env python3
"""Copy one prepared cold archive to rclone crypt and record a verified readback."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import time


STATE = Path.home() / ".local/state/crew"
CONFIG = STATE / "secrets/storage-rclone.conf"
RCLONE = Path.home() / ".local/bin/rclone"


def rclone(*args):
    result = subprocess.run([RCLONE, "--config", CONFIG, "--contimeout", "15s",
                             "--timeout", "2m", *args], capture_output=True)
    if result.returncode:
        raise RuntimeError(f"rclone {args[0]} failed ({result.returncode})")
    return result.stdout


def fingerprint(path):
    info = path.stat()
    return info.st_ino, info.st_dev, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def require_private(path, directory=False):
    info = path.lstat()
    matches = stat.S_ISDIR if directory else stat.S_ISREG
    if not matches(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError(f"Owner-only {'directory' if directory else 'file'} required: {path}")


def quota(additional):
    usage = json.loads(rclone("about", "crewdrive:", "--json"))
    total, used, free = (usage.get(field) for field in ("total", "used", "free"))
    if any(type(value) is not int or value < 0 for value in (total, used, free)) or not total:
        raise ValueError("Drive quota did not report finite total, used and free bytes")
    # Reserve for the crypt header/block tags and filesystem/API overhead.
    budget = additional + additional // 100 + 1024 * 1024 if additional else 0
    if free < budget or 5 * (max(used, total - free) + budget) > 4 * total:
        raise ValueError("Copy would exceed the 80% Drive quota ceiling")
    return {"quota_total_bytes": total, "quota_used_bytes": used, "quota_free_bytes": free}


def offload(path, description):
    path = path.absolute()
    require_private(CONFIG.parent, directory=True)
    require_private(CONFIG)
    require_private(path)
    source = fingerprint(path)
    with path.open("rb") as file:
        sha256 = hashlib.file_digest(file, "sha256").hexdigest()
    if fingerprint(path) != source:
        raise ValueError("Archive changed while hashing")
    # Generated paths are content-addressed and remain unique across reruns.
    namespace = f"archives/{sha256}"
    plain_remote = f"crewcrypt:{namespace}/{path.name}"
    before = quota(source[2])
    rclone("copyto", "--immutable", "--no-traverse", path, plain_remote)
    matches = rclone("check", "--download", "--one-way", "--include", "/" + path.name,
                     "--match", "-", path.parent, f"crewcrypt:{namespace}").splitlines()
    if matches != [os.fsencode(path.name)]:
        raise ValueError("Download comparison did not match the exact archive")
    if fingerprint(path) != source:
        raise ValueError("Archive changed during transfer")
    # Check the raw Drive names and crypt listing independently. Never log the raw name.
    raw_files = rclone("lsf", "crewdrive:crew-cold-storage", "--recursive", "--files-only").splitlines()
    if not raw_files or any(os.fsencode(path.name) in item for item in raw_files):
        raise ValueError("Drive filename encryption check failed")
    listed = rclone("lsf", f"crewcrypt:{namespace}", "--files-only").splitlines()
    if listed != [os.fsencode(path.name)]:
        raise ValueError("Crypt readback did not identify the exact archive")
    after = quota(0)
    receipt = {"archive": path.name, "contents": description, "crypt_path": plain_remote,
               "sha256": sha256, "bytes": source[2], "verified_at": int(time.time()),
               "method": "rclone check --download through crypt",
               "quota_before": before, "quota_after": after}
    manifest_path = STATE / "storage-offload-manifest.jsonl"
    if manifest_path.exists():
        require_private(manifest_path)
        for line in manifest_path.read_text().splitlines():
            previous = json.loads(line)
            if previous["crypt_path"] == plain_remote:
                print(json.dumps(receipt, sort_keys=True))
                return
    with manifest_path.open("a") as manifest:
        manifest.write(json.dumps(receipt, sort_keys=True) + "\n")
        manifest.flush()
        os.fsync(manifest.fileno())
    print(json.dumps(receipt, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--contents", required=True)
    args = parser.parse_args()
    if not args.archive.name or any(char not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_"
                                    for char in args.archive.name):
        parser.error("Use a simple archive filename")
    os.umask(0o077)
    try:
        lock = os.open(STATE / "locks/storage-offload.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        with os.fdopen(lock):
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            offload(args.archive, args.contents)
    except (OSError, ValueError, RuntimeError) as exc:
        parser.exit(1, str(exc) + "\n")


if __name__ == "__main__":
    main()
