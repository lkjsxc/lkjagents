#!/usr/bin/env python3
"""Prepare an existing context pack and project guide for native Rust spawn."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "bin"))
import crew_pack


def prepare(request):
    cwd = Path(request["cwd"])
    state = Path(request["state"])
    project = request.get("project")
    guides = {p.stem: p for p in (ROOT / "charters/projects").glob("*.md")
              if re.fullmatch(r"[a-z][a-z0-9_-]{0,31}", p.stem)}
    if project is not None and project not in guides:
        raise ValueError("unknown project guide")
    result = {"pack": None, "guide": None}
    scoped = crew_pack.session_checkout(cwd)
    if scoped and (project is None or scoped[0] == project):
        profile, checkout = scoped
        try:
            pack, *_ = crew_pack.build(profile, state, checkout)
            result["pack"] = str(pack)
        except (OSError, ValueError) as exc:
            print(f"crew: {profile} context pack unavailable for {checkout}: {exc}", file=sys.stderr)
    if project is None:
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        try:
            origin = subprocess.check_output(
                ["git", "-C", str(cwd), "config", "--local", "--get", "remote.origin.url"],
                env=env, stderr=subprocess.DEVNULL, timeout=2, text=True,
            ).strip()
            project = re.split(r"[/:]", origin.rstrip("/"))[-1].removesuffix(".git")
        except (OSError, UnicodeError, subprocess.SubprocessError):
            project = None
    if project in guides:
        result["guide"] = str(guides[project])
    return result


if __name__ == "__main__":
    print(json.dumps(prepare(json.loads(sys.argv[1]))))
