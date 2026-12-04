"""Run a repository's existing gate and write one machine-readable receipt."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from typing import NamedTuple


class Gate(NamedTuple):
    scope: str
    marker: str
    commands: list[tuple[str, ...]]
    defaults: dict[str, str] | None = None


GATES = {"lkjagents": Gate("Rust workspace tests", "Cargo.toml", [("cargo", "test", "--locked", "--workspace")])}


def checkout_identity(cwd):
    sha = subprocess.check_output(["git", "rev-parse", "--verify", "HEAD"], cwd=cwd, text=True).strip()
    dirty = subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=normal"], cwd=cwd, text=True)
    return {"head": sha, "dirty": bool(dirty)}


def verify(argv, workspace, state):
    parser = argparse.ArgumentParser(prog="crew verify", description=__doc__, allow_abbrev=False)
    parser.add_argument("repo", choices=sorted(GATES))
    parser.add_argument("--cwd", type=Path, help="select an existing worktree for this repository")
    parser.add_argument("--plan", action="store_true", help="print the selected gate without running it")
    args = parser.parse_args(argv)
    gate = GATES[args.repo]
    cwd = (args.cwd or workspace / args.repo).resolve()
    marker = cwd / gate.marker
    if not marker.is_file():
        parser.error(f"missing gate path: {marker}")
    scripts = {command[2] for command in gate.commands if command[:2] == ("pnpm", "run")}
    if scripts:
        try:
            configured = json.loads(marker.read_text()).get("scripts", {})
        except (OSError, ValueError, AttributeError):
            parser.error(f"could not read gate scripts: {marker}")
        if not isinstance(configured, dict):
            parser.error(f"could not read gate scripts: {marker}")
        missing = sorted(scripts.difference(configured))
        if missing:
            parser.error(f"missing pnpm scripts in {marker}: {', '.join(missing)}")
    defaults = gate.defaults or {}
    env = {**defaults, **os.environ}
    plan = {"repo": args.repo, "cwd": str(cwd), "scope": gate.scope,
            "commands": gate.commands, "gate_env": {key: env[key] for key in defaults}}
    if args.plan:
        print(json.dumps(plan, ensure_ascii=False))
        return 0

    try:
        lease_fd = int(env.pop("CREW_VERIFY_HOST_LEASE_FD"))
        dev, ino = map(int, env.pop("CREW_VERIFY_HOST_LEASE_ID").split(":"))
        metadata = os.fstat(lease_fd)
        if (metadata.st_dev, metadata.st_ino) != (dev, ino):
            raise ValueError("wrong host lease inode")
        if lease_fd < 3 or not any(
            fields[2:5] in (["FLOCK", "ADVISORY", "READ"], ["FLOCK", "ADVISORY", "WRITE"])
            for fields in (line.split() for line in Path(f"/proc/self/fdinfo/{lease_fd}").read_text().splitlines())
            if fields and fields[0] == "lock:"
        ):
            raise ValueError("not a held flock")
        os.set_inheritable(lease_fd, False)
    except (KeyError, ValueError, OSError):
        parser.exit(2, "crew verify: missing inherited host lease\n")

    try:
        before = checkout_identity(cwd)
    except (OSError, subprocess.CalledProcessError):
        parser.exit(2, "crew verify: could not identify the checkout\n")
    base = state / "verify" / args.repo
    base.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="gate-", dir=base))
    results = []
    started = datetime.now(timezone.utc).isoformat()
    exit_code = 0
    log_path = directory / "gate.log"
    with log_path.open("xb") as log:
        for command in gate.commands:
            log.write(("\n$ " + json.dumps(command) + "\n").encode())
            log.flush()
            begin = time.monotonic()
            try:
                result = subprocess.run(command, cwd=cwd, env=env, stdout=log,
                                        stderr=subprocess.STDOUT, pass_fds=(lease_fd,))
                exit_code = result.returncode if result.returncode >= 0 else 128 - result.returncode
            except OSError as exc:
                log.write((str(exc) + "\n").encode())
                exit_code = 127
            except KeyboardInterrupt:
                exit_code = 130
            results.append({"argv": command, "exit": exit_code, "seconds": round(time.monotonic() - begin, 3)})
            if exit_code:
                break
    try:
        after = checkout_identity(cwd)
    except (OSError, subprocess.CalledProcessError):
        after = None
    if not exit_code and (after is None or before["head"] != after["head"]):
        exit_code = 2
    receipt = {**plan, "before": before, "after": after, "started": started,
               "completed": datetime.now(timezone.utc).isoformat(), "steps": results,
               "exit": exit_code, "log": str(log_path)}
    path = directory / "result.json"
    with path.open("x") as file:
        json.dump(receipt, file, indent=2, ensure_ascii=False)
        file.write("\n")
    print(json.dumps({"repo": args.repo, "scope": gate.scope, "exit": exit_code, "receipt": str(path)}))
    return exit_code
