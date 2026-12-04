"""Select the crew browser transport."""
from contextlib import nullcontext
import os
from pathlib import Path

BROWSERS = ("local", "local-extension", "local-cdp", "remote")
CHATGPT_BROWSERS = ("local", "local-extension", "remote")
REMOTE_CLEANUP_TIMEOUT = 35
EDGE_OPENS_PAUSED = "Crew Edge opening paused. Use the local browser."


def select(browser=None):
    browser = browser or os.environ.get("CREW_BROWSER", "local")
    if browser not in BROWSERS:
        raise ValueError("browser must be local, local-extension, local-cdp or remote")
    return browser


def command(browser=None, *, front=False, visual=False, pool=None):
    browser = select(browser)
    if browser != "remote":
        argv = ["node", str(Path(__file__).with_name("browser_mcp.cjs"))]
        if browser != "local-cdp":
            argv.append("--extension")
            if pool is not None:
                argv.append(f"--pool={pool}")
        if visual:
            argv.append("--visual")
    else:
        host = os.environ.get("EDGE_HOST")
        if not host or host.startswith("-"):
            raise ValueError("set EDGE_HOST explicitly for the remote browser")
        state = Path(os.environ.get("CREW_STATE", Path.home() / ".local/state/crew"))
        if (state / "edge-opens-paused").exists():
            raise ValueError(EDGE_OPENS_PAUSED)
        argv = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host, "~/.local/bin/edge-mcp"]
    if front:
        argv.append("--front")
    if browser == "remote":
        argv.extend(("--snapshot-mode", "none", "--codegen", "none"))
    return argv


def remote_lock(browser, lock):
    return lock if browser == "remote" else nullcontext()
