#!/usr/bin/env python3
"""Execute one Core-authorized maintenance job; no orchestration file writers."""
from datetime import datetime, timezone
import fcntl
import hashlib
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys

sys.path.insert(0,str(Path(__file__).resolve().parent))
import crew_callbacks


def main():
    signal.signal(signal.SIGCHLD,signal.SIG_DFL)
    os.umask(0o077)
    kind,identity=sys.argv[1:]
    state=Path(os.environ["CREW_STATE"])
    locks=state/"maintenance"
    locks.mkdir(parents=True,exist_ok=True,mode=0o700)
    with (locks/(hashlib.sha256(kind.encode()).hexdigest()+".lock")).open("a") as lock:
        try:fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:return
        result=crew_callbacks.call("maintenance-authorize",{"id":identity})
        if result.get("permit") is not True:return
        instant=datetime.fromtimestamp(result["instant_ms"]/1000,timezone.utc)
        if kind=="observe":
            import crew_observe
            crew_observe.main()
        elif kind=="packs":
            from crew_pack import refresh_nightly
            refresh_nightly(state,instant=instant)
        elif kind=="browser":
            from browser_runtime import keep_all
            keep_all()
        elif kind=="daily":
            raise RuntimeError("no daily project workflow is configured")
        elif kind=="claude-usage":
            from crew_claude_usage import capture_failure, capture_local
            try: sample=capture_local(record_host_auth=True)
            except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                # A pane may contain account information. Log the capture stage only.
                print(f"Claude usage refresh failed ({capture_failure(error)})", file=sys.stderr)
                crew_callbacks.call("claude-usage",{"job_id":identity,"error":"refresh_failed"})
            else:
                crew_callbacks.call("claude-usage",{"job_id":identity,"sample":sample})
        elif kind=="claude-login":
            from crew_claude_login import LoginUnavailable, renew_host
            try:
                renew_host(state, os.environ["CREW_CLAUDE_USAGE_RUNTIME"])
            except (LoginUnavailable, OSError, subprocess.SubprocessError):
                raise SystemExit("Claude host login renewal unconfirmed") from None
        elif kind=="edge":
            raise RuntimeError("remote browser maintenance is not configured")
        elif kind.startswith("watch:"):
            namespace=runpy.run_path(str(Path(__file__).with_name("crew-adapters")))["main"].__globals__
            namespace["watch_streams"]([kind.removeprefix("watch:")])
        else:raise RuntimeError("unknown maintenance job")


if __name__=="__main__":main()
