"""Synthetic usage capture seam shared by Core and actual-native P34 cases."""
import json
from pathlib import Path
import shutil
from tests.m3.support import ROOT

CAPTURE = r'''
import json
import os
from pathlib import Path
import signal
import sys
import time

ROOT = Path(__file__).resolve().parents[1]

def capture_failure(error):
    return type(error).__name__

def capture_local(*, record_host_auth=False):
    config = json.loads((ROOT / "usage-control.json").read_text())
    now = time.time()
    with (ROOT / "usage-captures.jsonl").open("a") as out:
        out.write(json.dumps({"at": now, "case": config.get("case"), "pid": os.getpid()}) + "\n")
    if config.get("fail"):
        raise RuntimeError("owned usage failure")
    sample = {"source": "Claude Code /usage", "observed_at": now + config.get("offset", 0),
              "buckets": {}}
    for name, used, left, period in (
        ("session", config.get("session", 10), 3600, 18000),
        ("weekly", config.get("weekly", 20), 453600, 604800),
        ("fable", config.get("fable", 22), 151200, 604800),
    ):
        if name not in config.get("omit", []):
            sample["buckets"][name] = {"used": used, "resets_at": now + left, "period_seconds": period}
    for name in ("opus", "mythos"):
        if name in config:
            sample["buckets"][name] = {"used": config[name], "resets_at": now + 1000,
                                       "period_seconds": 604800}
    return sample

if __name__ == "__main__":
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    try:
        print(json.dumps(capture_local()))
    except RuntimeError:
        raise SystemExit(75)
'''


class UsageFixture:
    def __init__(self, root):
        self.root = Path(root)
        bin_dir = self.root / "bin"
        bin_dir.mkdir(parents=True, mode=0o700)
        (bin_dir / "crew_claude_usage.py").write_text(CAPTURE)
        shutil.copyfile(ROOT / "bin/crew_callbacks.py", bin_dir / "crew_callbacks.py")
        maintenance = (ROOT / "bin/crew_maintenance.py").read_text()
        anchor = "    kind,identity=sys.argv[1:]"
        assert maintenance.count(anchor) == 1
        # Keep the actual authorization, capture, callback and lock path. Every
        # unrelated external maintenance adapter is excluded from this fixture.
        maintenance = maintenance.replace(anchor, anchor + '\n    if kind!="claude-usage":return')
        (bin_dir / "crew_maintenance.py").write_text(maintenance)
        (bin_dir / "crew_observe.py").write_text("import json\nprint(json.dumps({}))\n")
        (bin_dir / "crew_launch.py").write_text(
            'import json\nfrom pathlib import Path\n'
            'root=Path(__file__).resolve().parents[1]\n'
            'with (root/"prepare.jsonl").open("a") as out:out.write("{}\\n")\n'
            'print(json.dumps({"pack":None,"guide":None}))\n')
        self.set()

    def set(self, **fields):
        path = self.root / "usage-control.json"
        temporary = self.root / "usage-control.new"
        temporary.write_text(json.dumps(fields))
        temporary.replace(path)

    def captures(self):
        path = self.root / "usage-captures.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def preparations(self):
        path = self.root / "prepare.jsonl"
        return len(path.read_text().splitlines()) if path.exists() else 0
