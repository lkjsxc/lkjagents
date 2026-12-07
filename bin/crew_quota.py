#!/usr/bin/env python3
"""Read local quota evidence and optionally save a private static view."""
import argparse
from datetime import datetime, timedelta, timezone
from html import escape
import json
import os
from pathlib import Path
import re
import stat

from browser_requests import chatgpt_prompt_counts, request_counts
from crew_private import DEFAULT_STATE, artifact_dir, write_artifact


UTC = timezone.utc
JST = timezone(timedelta(hours=9), "JST")
ROOT = Path(__file__).resolve().parents[1]
CODEX_LOGS = 24
CODEX_TAIL = 1024 * 1024
CODEX_SOURCE = f"Codex token_count events (last 1 MiB of {CODEX_LOGS} most recently written rollouts)"
CLAUDE_SOURCE = "Claude limits observed by Rust Core"
CHATGPT_SOURCE = "Crew ChatGPT ledger · prompts/submitted.jsonl"
EVENT_TYPE = re.compile(rb'"type"\s*:\s*"event_msg"')
TOKEN_TYPE = re.compile(rb'"type"\s*:\s*"token_count"')
CLAUDE_RESET = re.compile(r"(?:(\w{3}) (\d{1,2}), )?(1[0-2]|0?[1-9])(?::([0-5]\d))?\s*(am|pm)", re.I)
MONTHS = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec".split()
LABEL = re.compile(r"[a-z0-9][a-z0-9 ._-]{0,39}", re.I | re.ASCII)


def timestamp(value):
    if not isinstance(value, str):
        return None
    try:
        time = datetime.fromisoformat(value)
        return time.astimezone(UTC) if time.tzinfo else None
    except (ValueError, OverflowError):
        return None


def epoch(value):
    if type(value) in (int, float) and value > 0:
        try:
            return datetime.fromtimestamp(value, UTC)
        except (ValueError, OverflowError, OSError):
            pass
    return None


def iso(time):
    return time.isoformat(timespec="seconds").replace("+00:00", "Z") if time else None


def row(label, source, usage, observed, now, *, reset=None, reset_status="reported", stale_hours=24, metrics=None):
    age = (now - observed).total_seconds() if observed else None
    if age is None:
        freshness = "unknown"
    elif age < 0:
        freshness = "clock skew"
    else:
        freshness = "stale" if age >= stale_hours * 3600 or (reset and reset <= now) else "recent"
    return dict(label=label, source=source, usage=usage, metrics=metrics,
                observed_utc=iso(observed), freshness=freshness, stale_after_hours=stale_hours,
                reset_utc=iso(reset), reset_status=reset_status if reset else "unknown")


def codex_windows(sessions):
    logs = []
    for path in sessions.glob("*/*/*/rollout-*.jsonl"):
        try:
            info = path.lstat()
            if stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                logs.append((info.st_mtime_ns, path))
        except OSError:
            continue

    latest, windows = None, None
    for _, path in sorted(logs, reverse=True)[:CODEX_LOGS]:
        try:
            with open(path, "rb", opener=lambda p, f: os.open(p, f | os.O_NOFOLLOW | os.O_NONBLOCK)) as log:
                info = os.fstat(log.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                    continue
                if info.st_size > CODEX_TAIL:
                    log.seek(info.st_size - CODEX_TAIL)
                for line in log.read(CODEX_TAIL).splitlines():
                    if b'"rate_limits"' not in line or not EVENT_TYPE.search(line) or not TOKEN_TYPE.search(line):
                        continue
                    try:
                        event = json.loads(line)
                    except (ValueError, RecursionError):
                        continue
                    payload = event.get("payload") if isinstance(event, dict) else None
                    if (not isinstance(payload, dict) or event.get("type") != "event_msg"
                            or payload.get("type") != "token_count"):
                        continue
                    limits = payload.get("rate_limits")
                    at = timestamp(event.get("timestamp"))
                    if at is None or (latest and at <= latest) or not isinstance(limits, dict):
                        continue
                    if limits.get("limit_id") not in (None, "codex"):
                        continue
                    candidates = {key: limits[key] for key in ("primary", "secondary")
                                  if isinstance(limits.get(key), dict)}
                    if candidates:
                        latest, windows = at, candidates
        except OSError:
            continue
    return latest, windows or {}


def codex_rows(sessions, now):
    at, windows = codex_windows(sessions)
    if not windows:
        return [row("Codex", CODEX_SOURCE, "Usage unknown", None, now, stale_hours=2)]
    rows = []
    for key, window in windows.items():
        minutes = window.get("window_minutes")
        if type(minutes) is not int or minutes <= 0:
            minutes = None
        name = key
        if minutes:
            for unit, size in (("d", 1440), ("h", 60), ("m", 1)):
                if minutes % size == 0:
                    name = f"{minutes // size}{unit}"
                    break
        percent = window.get("used_percent")
        if type(percent) not in (float, int) or not 0 <= percent <= 100:
            percent = None
        usage = f"{percent:g}% used" if percent is not None else "Usage unknown"
        reset = epoch(window.get("resets_at"))
        metrics = dict(window=key, window_minutes=minutes, used_percent=percent)
        rows.append(row(f"Codex · {name}", CODEX_SOURCE, usage, at, now,
                        reset=reset, stale_hours=2, metrics=metrics))
    return rows


def claude_reset(value):
    raw = value.get("resets")
    reset = epoch(value.get("until"))
    match = CLAUDE_RESET.fullmatch(raw.strip()) if isinstance(raw, str) else None
    if not match or reset is None:
        return None
    month, day, hour, minute, half = match.groups()
    if month and (MONTHS[reset.month - 1].lower(), reset.day) != (month.lower(), int(day)):
        return None
    clock = (int(hour) % 12 + 12 * (half.lower() == "pm"), int(minute or 0))
    # The watcher substitutes now + five hours when the provider text cannot be parsed.
    return reset if (reset.hour, reset.minute) == clock and not (reset.second or reset.microsecond) else None


def claude_rows(state, now):
    from crew_callbacks import invoke
    try:
        limits = invoke("limits","--json",environment={"CREW_STATE":str(state.absolute())})["limits"]
    except (OSError, RuntimeError, ValueError):
        limits = {}
    rows = []
    for key, value in sorted(limits.items()) if isinstance(limits, dict) else ():
        if not LABEL.fullmatch(key) or not isinstance(value, dict):
            continue
        at = timestamp(value.get("seen"))
        reset = claude_reset(value)
        usage = "Limit observed"
        if reset and reset <= now:
            usage = "Watcher's reset time passed"
        rows.append(row(f"Claude · {key}", CLAUDE_SOURCE, usage, at, now,
                        reset=reset, reset_status="watcher-parsed"))
    return rows or [row("Claude", CLAUDE_SOURCE, "Usage unknown", None, now)]


def ledger_rows(state, chatgpt_log, day, now):
    observed = {}
    counts = {}
    try:
        if chatgpt_log.is_file():
            counts = chatgpt_prompt_counts(chatgpt_log, day, observed=observed)
    except (OSError, ValueError):
        pass
    rows = []
    for key, title in (("Pro", "ChatGPT Pro"), ("xhigh", "ChatGPT 極高")):
        usage, metrics = "Ledger unavailable", None
        if key in counts:
            sent, unconfirmed = counts[key]
            metrics = dict(sent=sent, unconfirmed=unconfirmed)
            usage = f"{sent} sent · {unconfirmed} unconfirmed"
        rows.append(row(title, CHATGPT_SOURCE, usage, timestamp(observed.get(key)), now, metrics=metrics))
    for ledger, apps in (("gemini", {"studio": "AI Studio", "web": "Gemini Web Chat"}),
                         ("gemini/task", {"task": "Gemini Web Task"}),
                         ("mistral", {"web": "Mistral Le Chat", "vibe": "Mistral Vibe CLI"})):
        observed, counts = {}, {}
        folder = state / ledger
        try:
            if (folder / "attempts").is_dir():
                counts = request_counts(folder, day, apps, observed=observed)
        except (OSError, ValueError, KeyError, TypeError):
            observed = {}
        for app, title in apps.items():
            metrics = counts.get(app)
            usage = ("{attempts} attempts · {dispatch_unconfirmed} unconfirmed · "
                     "{provider_refused} provider refusals · {provider_error} other provider errors · "
                     "{refused} refused before dispatch").format(**metrics) if metrics is not None else "Ledger unavailable"
            source = f"Crew dispatch ledger · {ledger}/attempts"
            rows.append(row(title, source, usage, timestamp(observed.get(app)), now, metrics=metrics))
    return rows


def snapshot(state, sessions, chatgpt_log, now):
    now = now.astimezone(UTC)
    day = now.date().isoformat()
    return dict(schema=1, captured_utc=iso(now), ledger_day_utc=day,
                entries=[*codex_rows(sessions, now), *claude_rows(state, now),
                         *ledger_rows(state, chatgpt_log, day, now)])


def clocks(value):
    time = timestamp(value)
    if time is None:
        return "Unknown"
    return f"{time:%Y-%m-%d %H:%M:%S} UTC / {time.astimezone(JST):%Y-%m-%d %H:%M:%S} JST"


def details(entry):
    when = f"{clocks(entry['observed_utc'])} · {entry['freshness']}"
    labels = {"reported": "Reported", "watcher-parsed": "Parsed by watcher"}
    reset = f"{labels[entry['reset_status']]} · {clocks(entry['reset_utc'])}" if entry["reset_utc"] else "Unknown"
    return (("Usage", entry["usage"]), ("Observed", when), ("Provider reset", reset), ("Source", entry["source"]))


def header(data):
    day = timestamp(data["ledger_day_utc"] + "T00:00:00Z")
    return (f"Captured {clocks(data['captured_utc'])}.",
            f"Crew counters for {day:%Y-%m-%d} UTC ({day.astimezone(JST):%m-%d %H:%M} to "
            f"{(day + timedelta(days=1)).astimezone(JST):%m-%d %H:%M} JST). "
            "Crew counts measure recorded activity. Provider allowance and reset times may be unknown.",
            "Freshness is evaluated at capture. Codex expires after 2 hours, other records after 24 hours, "
            "and snapshots with a passed provider reset are stale.")


def render_text(data):
    blocks = ["Crew quota", *header(data)]
    for entry in data["entries"]:
        blocks.append("\n".join([entry["label"], *(f"  {label}  {value}" for label, value in details(entry))]))
    return "\n\n".join(blocks) + "\n"


def render_html(data):
    notes = "".join(f"<p>{escape(line)}</p>" for line in header(data))
    cards = []
    for entry in data["entries"]:
        items = "".join(f"<dt>{escape(label)}</dt><dd>{escape(value)}</dd>" for label, value in details(entry))
        cards.append(f"<article><h2>{escape(entry['label'])}</h2><dl>{items}</dl></article>")
    return """<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<title>Crew quota</title><style>
:root{color-scheme:light dark;font:100%/1.5 system-ui,sans-serif}
body{box-sizing:border-box;max-width:64rem;margin:auto;padding:1rem}
main{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,24rem),1fr));gap:.75rem}
article{min-width:0;border:1px solid GrayText;border-radius:.5rem;padding:.75rem 1rem;overflow-wrap:anywhere}
h1,h2{margin:0}h2{font-size:1.125rem}dl{margin:.5rem 0 0}dt{font-weight:600}dd{margin:0 0 .5rem;font-variant-numeric:tabular-nums}
</style></head><body><h1>Crew quota</h1>""" + notes + "<main>" + "".join(cards) + "</main></body></html>\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", type=Path, default=Path(os.environ.get("CREW_STATE", DEFAULT_STATE)))
    parser.add_argument("--codex-sessions", type=Path, default=Path.home() / ".codex/sessions")
    parser.add_argument("--chatgpt-log", type=Path, default=ROOT.parent / "prompts/submitted.jsonl")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--json", action="store_true", help="print machine-readable evidence")
    output.add_argument("--save", action="store_true", help="save owner-only HTML and JSON under the state directory")
    args = parser.parse_args()
    data = snapshot(args.state, args.codex_sessions, args.chatgpt_log, datetime.now(UTC))
    if args.save:
        try:
            directory = artifact_dir(args.state, "quota")
            write_artifact(directory / "snapshot.json", (json.dumps(data, ensure_ascii=False, indent=2) + "\n").encode())
            write_artifact(directory / "index.html", render_html(data).encode())
        except (OSError, ValueError) as exc:
            parser.exit(1, f"{exc}\n")
        print(directory / "index.html")
    elif args.json:
        print(json.dumps(data, ensure_ascii=False, indent=2))
    else:
        print(render_text(data), end="")


if __name__ == "__main__":
    main()
