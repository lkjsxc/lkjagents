"""Read-only provider counters and native quota/context observations."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
sys.path.insert(0,str(Path(__file__).resolve().parent))
import crew_callbacks
LIMIT_RE = re.compile(r"You've hit your ([\w.\- ]+?) limit · resets ([^.()]+?)(?: \(([\w./+-]+)\))?(?:\.|$)")
MONTHS = {m: i + 1 for i,m in enumerate("Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec".split())}

def parse_reset(text, timezone="UTC"):
    """Convert the reset time in its reported timezone to epoch seconds."""
    m = re.search(r"(?:(\w{3}) (\d{1,2}), )?(\d{1,2})(?::(\d{2}))?\s*(am|pm)", text or "")
    if not m:
        return None
    from datetime import datetime, timedelta
    from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

    try:
        current = datetime.now(ZoneInfo(timezone))
    except ZoneInfoNotFoundError:
        return None
    hour = int(m.group(3)) % 12 + (12 if m.group(5) == "pm" else 0)
    minute = int(m.group(4) or 0)
    reset = current.replace(hour=hour, minute=minute, second=0, microsecond=0)
    if m.group(1) in MONTHS:
        mon, day = MONTHS[m.group(1)], int(m.group(2))
        reset = reset.replace(month=mon, day=day)
        if reset < current - timedelta(days=1):
            reset = reset.replace(year=reset.year + 1)
    elif reset < current - timedelta(minutes=1):
        reset += timedelta(days=1)
    return reset.timestamp()

def last_limit(rows):
    """The limit message if it is the newest assistant message of the transcript."""
    for r in reversed(rows):
        if r.get("type") != "assistant":
            continue
        if not r.get("isApiErrorMessage"):
            return None
        for c in (r.get("message") or {}).get("content") or []:
            m = LIMIT_RE.search(c.get("text", "") if isinstance(c, dict) else "")
            if m:
                return {"kind": m.group(1).strip(), "resets": m.group(2).strip(),
                        "timezone": m.group(3) or "UTC", "uuid": r.get("uuid")}
        return None
    return None

def counts(state):
    from browser_requests import request_counts, chatgpt_prompt_counts
    from gemini_session import request_counts as gemini_counts
    day=datetime.now(timezone.utc).date().isoformat()
    log=Path(os.environ.get("CREW_CHATGPT_SUBMITTED",str(Path(os.environ.get("CREW_STATE", Path.home() / ".local/state/crew")) / "submitted.jsonl")))
    return {"day":day,"chatgpt":chatgpt_prompt_counts(log,day),
            "gemini":gemini_counts(state/"gemini",day),
            "mistral":request_counts(state/"mistral",day,("web","vibe"))}


def tail(path, limit=400_000):
    with path.open("rb") as source:
        source.seek(max(0,path.stat().st_size-limit))
        lines=source.read().decode("utf-8","replace").splitlines()
    result=[]
    for line in lines:
        try:
            value=json.loads(line)
            if isinstance(value,dict):result.append(value)
        except ValueError:pass
    return result


def native_observations(runtimes):
    limits=[]; pace=None; context=None; latest=0
    for runtime in runtimes:
        root=Path(runtime["record_root"])
        files=sorted(root.rglob("*.jsonl"),key=lambda p:p.stat().st_mtime,reverse=True)[:4]
        for path in files:
            rows=tail(path)
            sid=runtime["native_id"]
            if runtime["provider"]=="claude":
                rows=[r for r in rows if r.get("sessionId")==sid and r.get("isSidechain") is not True]
                limit=last_limit(rows)
                if limit:
                    kind=limit["kind"].lower()
                    if kind not in ("5-hour","weekly","session","opus","fable","mythos"):
                        if kind.startswith("mythos"):kind="mythos"
                        elif kind.startswith("fable"):kind="fable"
                        elif kind.startswith("opus"):kind="opus"
                        else:continue
                    limits.append({"kind":kind,"until":parse_reset(limit["resets"],limit["timezone"]) or time.time()+5*3600,
                        "resets":limit["resets"],"by":runtime["recipient"],"native_id":sid,"identity":limit["uuid"]})
                break
            if runtime["provider"]!="codex":continue
            # A Codex rollout begins with its native parent identity.
            with path.open(encoding="utf-8") as source:
                try:first=json.loads(source.readline())
                except ValueError:continue
            if first.get("type")!="session_meta" or first.get("payload",{}).get("id")!=sid:continue
            for row in reversed(rows):
                payload=row.get("payload") or {}
                if pace is None or path.stat().st_mtime>latest:
                    primary=(payload.get("rate_limits") or {}).get("primary")
                    if isinstance(primary,dict):
                        try:
                            used=float(primary["used_percent"]);window=float(primary["window_minutes"])*60
                            reset=float(primary["resets_at"]);elapsed=min(max(0.0,1-(reset-time.time())/window),1.0)
                            pace={"used":used,"pace":round(100*elapsed,1),"ahead":round(used-100*elapsed,1),"resets_at":reset}
                            latest=path.stat().st_mtime
                        except (ValueError,KeyError,TypeError,ZeroDivisionError):pass
                usage=(payload.get("info") or {}).get("last_token_usage")
                if context is None and runtime["recipient"]=="lead" and isinstance(usage,dict):
                    context={"native_id":sid,"input_tokens":usage.get("input_tokens"),"record_mtime":path.stat().st_mtime}
    return {"pace":pace,"lead_context":context,"limits":limits}


def main():
    state=Path(os.environ["CREW_STATE"])
    if sys.argv[1:]==["counts"]:
        print(json.dumps(counts(state)));return
    observed=native_observations(crew_callbacks.call("runtimes"))
    observed["counts"]=counts(state)
    crew_callbacks.call("maintenance-observe",observed)


if __name__=="__main__":main()
