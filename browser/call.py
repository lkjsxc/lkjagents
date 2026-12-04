#!/usr/bin/env python3
"""Run one or more browser MCP tools in a single owned tab."""
import argparse
import json
from pathlib import Path
import queue
import subprocess
import sys
import threading

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
from browser_transport import BROWSERS, REMOTE_CLEANUP_TIMEOUT, select

parser = argparse.ArgumentParser(description=__doc__, epilog='Use list for the tool names.')
parser.add_argument("--browser", choices=BROWSERS)
parser.add_argument("--wait", type=int, default=90, metavar="SECONDS")
parser.add_argument("--front", action="store_true")
parser.add_argument("--visual", action="store_true", help="load images, media and fonts")
parser.add_argument("tools", nargs="+", metavar="TOOL_OR_JSON")
options = parser.parse_args()
calls = []
items = iter(options.tools)
try:
    for tool in items:
        calls.append((tool, {} if tool == "list" else json.loads(next(items))))
except (StopIteration, ValueError):
    parser.error("each tool except list requires a JSON argument")
if any(not isinstance(params, dict) for _, params in calls):
    parser.error("tool arguments must be JSON objects")
wait = options.wait
try:
    visual = options.visual or any(tool == "browser_take_screenshot" for tool, _ in calls)
    browser = select(options.browser)
    # Use the same installed entry point and browser directory as the MCP config.
    argv = ["crew", "browser", "mcp", "--browser", browser]
    if options.front:
        argv.append("--front")
    if visual:
        argv.append("--visual")
    p = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True)
except (OSError, ValueError) as exc:
    parser.error(str(exc))
q = queue.Queue()
def read_replies():
    for line in p.stdout:
        q.put(line)
    q.put(None)

threading.Thread(target=read_replies, daemon=True).start()
err = []
threading.Thread(target=lambda: [err.append(l) for l in p.stderr], daemon=True).start()
n = 0
def rpc(method, params=None, notify=False, timeout=60):
    global n
    m = {"jsonrpc": "2.0", "method": method}
    if params is not None: m["params"] = params
    if not notify:
        n += 1; m["id"] = n
    try:
        p.stdin.write(json.dumps(m) + "\n")
        p.stdin.flush()
    except OSError:
        return {"error": {"message": "browser broker closed: " + "".join(err)[-600:]}}
    if notify: return None
    while True:
        try: line = q.get(timeout=timeout)
        except queue.Empty:
            return {"error": {"message": "timeout after %ss; stderr: %s" % (timeout, "".join(err)[-600:])}}
        if line is None:
            return {"error": {"message": "browser broker closed: " + "".join(err)[-600:]}}
        try: r = json.loads(line)
        except ValueError: continue
        if r.get("id") == n: return r
rc = 0
owned_session = False
try:
    r = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "example-project", "version": "1"}})
    if "error" in r: print("initialize failed:", r["error"]["message"]); sys.exit(2)
    rpc("notifications/initialized", notify=True)
    for tool, a in calls:
        if tool == "list":
            r = rpc("tools/list")
            if "error" in r:
                print("tools/list failed:", r["error"]["message"], file=sys.stderr)
                rc = 1
                break
            print(" ".join(t["name"] for t in r["result"]["tools"]))
            continue
        if tool.startswith("browser_") and tool != "browser_close":
            owned_session = True
        name = "browser_run_code_unsafe" if tool == "browser_run_code" else tool
        r = rpc("tools/call", {"name": name, "arguments": a}, timeout=wait)
        if "error" in r: print("ERROR", tool, r["error"]["message"]); rc = 1; break
        res = r["result"]
        if tool == "browser_close" and not res.get("isError"):
            owned_session = False
        if res.get("isError"): rc = 1
        print("## %s%s" % (tool, " (error)" if res.get("isError") else ""))
        for c in res.get("content", []):
            if c.get("type") == "text":
                print(c["text"])
        if res.get("isError"):
            break
finally:
    if owned_session and p.poll() is None:
        try:
            close = rpc("tools/call", {"name": "browser_close", "arguments": {}}, timeout=25)
            if "error" in close or close.get("result", {}).get("isError"):
                print("Browser cleanup was not confirmed", file=sys.stderr)
                rc = 1
        except (OSError, ValueError):
            print("Browser cleanup was not confirmed", file=sys.stderr)
            rc = 1
    try: p.stdin.close()
    except Exception: pass
    try: p.wait(timeout=REMOTE_CLEANUP_TIMEOUT if browser == "remote" else 12)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
sys.exit(rc)
