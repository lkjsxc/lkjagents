"""Read Claude Code's subscription usage without sending a model prompt."""

from datetime import datetime, timedelta
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError


MYTHOS_MODEL = "claude-mythos-5-2"
OPUS_MODEL = "claude-opus-5-5"
FABLE_LEAD = 3
BUCKETS = {
    "Current session": "session",
    "Current week (all models)": "weekly",
    "Current week (Fable)": "fable",
    "Current week (Opus)": "opus",
    "Current week (Mythos)": "mythos",
}
PERIOD_SECONDS = {key: (5 * 3600 if key == "session" else 7 * 86400) for key in BUCKETS.values()}
MAX_SAMPLE_AGE = 75 * 60
USAGE = re.compile(r"(?<![\d.])(\d{1,3})% used\s*$")
RESET = re.compile(r"Resets (?:(\w{3}) (\d{1,2}), )?(\d{1,2})(?::(\d{2}))?(am|pm) \(([\w/+.-]+)\)")
MONTHS = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec".split()
# Claude Code 2.1.332 can insert the CVP program between model and plan.
# Accept only the witnessed program and a recognized subscription on one line.
SUBSCRIPTION = re.compile(
    r"\bMythos 5\.2[ \t]*·[ \t]*(?:CVP: Defense Access[ \t]*·[ \t]*)?"
    r"Claude (?:Pro|Max|Ultra|Team|Enterprise)\b"
)
TRUST_QUESTION = "Is this a project you created or one you trust?"
TRUST_DEFAULT = re.compile(r"^[ \t]*❯ +No, exit[ \t]*$", re.M)
TRUST_SELECTED = re.compile(r"^[ \t]*❯ +Yes, I trust this folder[ \t]*$", re.M)
HOST_AUTH_REFUSAL = re.compile(
    r"^[ \t]*(?:[❯>✻⎿│⚠][ \t]*)*API Error:[ \t]*(?:401\b|403\b[^\n]*"
    r"OAuth (?:access )?token has been revoked)", re.M | re.I)
USAGE_ERROR = "Couldn't load usage data"
USAGE_AUTH_ERROR = re.compile(
    r'"type"\s*:\s*"authentication_error"|'
    r'"message"\s*:\s*"OAuth (?:access )?token has been revoked\b', re.I)


def credential_identity():
    """Identify the current regular login file without opening it."""
    from crew_claude_login import file_identity, login_path

    try:
        info = login_path().lstat()
    except OSError:
        return None
    if stat.S_ISREG(info.st_mode):
        return file_identity(info)


def reset_at(line, observed_at, period):
    match = RESET.fullmatch(line)
    if not match:
        return None
    month, day, hour, minute, meridiem, tz = match.groups()
    try:
        current = datetime.fromtimestamp(observed_at, ZoneInfo(tz))
        hour = int(hour)
        if hour not in range(1, 13):
            return None
        reset = current.replace(hour=hour % 12 + 12 * (meridiem == "pm"),
                                minute=int(minute or 0), second=0, microsecond=0)
        if month:
            reset = reset.replace(month=MONTHS.index(month) + 1, day=int(day))
            if reset < current and current.month == 12 and reset.month == 1:
                reset = reset.replace(year=reset.year + 1)
        elif reset < current and current - reset > timedelta(minutes=1):
            reset += timedelta(days=1)
        remaining = reset.timestamp() - observed_at
        return int(reset.timestamp()) if 0 < remaining <= period + 60 else None
    except (ValueError, ZoneInfoNotFoundError):
        return None


def parse_screen(screen, observed_at):
    """Parse rendered rows by bucket label. An absent row has unknown usage."""
    if ("Refreshing usage" in screen or "Usage credits" not in screen
            or "Showing last-known usage" in screen or "couldn't refresh" in screen.lower()
            or re.search(r"(?:failed|unable|could not) to (?:refresh|load|fetch) usage", screen, re.I)):
        return None
    lines = [line.strip() for line in screen.splitlines() if line.strip()]
    buckets = {}
    for index, line in enumerate(lines):
        bucket = BUCKETS.get(line)
        if bucket is None:
            continue
        if bucket in buckets or index + 2 >= len(lines):
            return None
        usage = USAGE.search(lines[index + 1])
        period = PERIOD_SECONDS[bucket]
        reset = reset_at(lines[index + 2], observed_at, period)
        if not usage or int(usage[1]) > 100 or reset is None:
            return None
        buckets[bucket] = {"used": int(usage[1]), "resets_at": reset, "period_seconds": period}
    if not {"session", "weekly"} <= buckets.keys():
        return None
    return {"source": "Claude Code /usage", "observed_at": int(observed_at), "buckets": buckets}


def usage_auth_refused(screen):
    if HOST_AUTH_REFUSAL.search(screen):
        return True
    # Claude 2.1.330 can render the provider's error envelope on a fresh
    # failure. A retained usage view can report only a generic failure.
    _, header, response = screen.partition(USAGE_ERROR)
    return bool(header and USAGE_AUTH_ERROR.search(" ".join(response.split())[:240]))


class CaptureUnavailable(RuntimeError):
    """A capture stage failed without exposing terminal output."""


class CaptureAuthRefused(CaptureUnavailable):
    """The fresh host CLI reported an explicit authentication refusal."""


def capture(cwd, runtime=None):
    """Use an isolated tmux server so the owner and worker panes are untouched."""
    claude = runtime if runtime is not None else shutil.which("claude")
    if not claude or not os.access(claude, os.X_OK):
        raise CaptureUnavailable("executable unavailable")
    excluded = {"TMUX", "TMUX_PANE", "CLAUDECODE", "CREW_NAME", "CREW_PARENT", "CLAUDE_CONFIG_DIR"}
    env = {key: value for key, value in os.environ.items()
           if key not in excluded and not key.startswith(("ANTHROPIC_", "CLAUDE_CODE_USE_",
                                                           "CLAUDE_CODE_OAUTH_", "CLAUDE_CODE_CUSTOM_OAUTH_"))}
    env["LC_ALL"] = "C.UTF-8"
    with TemporaryDirectory(prefix="crew-claude-") as directory:
        command = ["tmux", "-S", str(Path(directory) / "tmux"), "-f", "/dev/null"]

        def run(*args, check=True):
            return subprocess.run([*command, *args], capture_output=True, text=True,
                                  env=env, timeout=5, check=check).stdout

        def wait_for(read, seconds, failure, *, usage=False):
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                screen = run("capture-pane", "-p")
                if usage and usage_auth_refused(screen):
                    raise CaptureAuthRefused("/usage authentication refused")
                if result := read(screen):
                    return result
                time.sleep(0.25)
            raise CaptureUnavailable(failure)

        seen_trust = moved_trust_selection = confirmed_trust = False

        def subscription_ready(screen):
            nonlocal seen_trust, moved_trust_selection, confirmed_trust
            if TRUST_QUESTION in screen:
                # The pinned runtime can draw its first frame before it accepts keys.
                if not seen_trust:
                    seen_trust = True
                    return False
                if not confirmed_trust and TRUST_SELECTED.search(screen):
                    # This directory is owned by the probe and contains no project files.
                    check_workspace(cwd)
                    run("send-keys", "Enter")
                    confirmed_trust = True
                elif not moved_trust_selection and TRUST_DEFAULT.search(screen):
                    run("send-keys", "Down")
                    moved_trust_selection = True
                return False
            if "Choose the text style" in screen or "Select login method" in screen:
                raise CaptureUnavailable("account setup required")
            return SUBSCRIPTION.search(screen)

        try:
            run("new-session", "-d", "-x", "120", "-y", "52", "-c", str(cwd),
                claude, "--model", MYTHOS_MODEL, "--setting-sources", "", "--strict-mcp-config",
                "--mcp-config", '{"mcpServers":{}}', "--tools", "")
            wait_for(subscription_ready, 8, "subscription prompt unavailable")
            run("send-keys", "-l", "/usage")
            run("send-keys", "Enter")
            return wait_for(lambda screen: parse_screen(screen, time.time()), 12,
                            "/usage output unavailable or incomplete", usage=True)
        finally:
            run("kill-server", check=False)


def describe(sample, now):
    observed = sample.get("observed_at")
    age = now - observed if isinstance(observed, (int, float)) else None
    local = lambda stamp: datetime.fromtimestamp(stamp).astimezone().strftime("%m-%d %H:%M %Z")
    if age is None:
        return ["CLAUDE usage unavailable (crew limits --refresh)"]
    rows = [f"CLAUDE {sample['source']} at {local(observed)}" +
            (" (stale)" if not 0 <= age < MAX_SAMPLE_AGE else "")]
    for bucket in BUCKETS.values():
        row = sample["buckets"].get(bucket)
        if row is None:
            rows.append(f"  {bucket}: not reported")
            continue
        left = row["resets_at"] - now
        if left <= 0:
            rows.append(f"  {bucket}: expired at {local(row['resets_at'])}")
            continue
        pace = 100 * max(0, 1 - left / row["period_seconds"])
        rows.append(f"  {bucket}: {row['used']}% used, even pace {pace:.0f}%, resets {local(row['resets_at'])}")
    return rows


def pace(sample, now):
    """Choose from current provider buckets, with session availability as a cap."""
    observed = sample.get("observed_at", 0)
    if not 0 <= now - observed < MAX_SAMPLE_AGE:
        return None
    rows = sample.get("buckets", {})
    required = ("session", "weekly", "fable")
    if any(bucket not in rows or rows[bucket]["resets_at"] <= now for bucket in required):
        return None
    weekly, fable = (rows[key]["used"] for key in ("weekly", "fable"))
    first = min((rows["fable"], rows["weekly"]), key=lambda row: row["resets_at"])
    target = 100 * max(0, 1 - (first["resets_at"] - now) / first["period_seconds"])
    model = MYTHOS_MODEL if fable < 100 and fable < weekly + FABLE_LEAD else OPUS_MODEL
    if weekly >= 100 or rows["session"]["used"] >= 100:
        model = None
    elif rows.get("opus", {}).get("resets_at", 0) > now and rows["opus"]["used"] >= 100 and model == OPUS_MODEL:
        model = None
    elif rows.get("mythos", {}).get("resets_at", 0) > now and rows["mythos"]["used"] >= 100 and model == MYTHOS_MODEL:
        model = None
    weekly_at_fable_end = weekly + (100 - fable) / 2
    if model is None:
        intensity = "hold Claude; route work to ChatGPT and Neon"
    elif weekly_at_fable_end >= 100 or weekly > target + FABLE_LEAD:
        intensity = "reduce Claude starts; prioritize work that needs the selected model"
    elif weekly < target and (fable < target or model == OPUS_MODEL):
        intensity = "raise valuable work on the selected model as capacity permits"
    else:
        intensity = "maintain current pace"
    return {"fable": fable, "weekly": weekly, "target": target, "model": model, "intensity": intensity,
            "weekly_at_fable_end": weekly_at_fable_end}


def pace_line(decision):
    return (f"fable {decision['fable']}% / weekly {decision['weekly']}% / target {decision['target']:.0f}%")


def check_workspace(cwd):
    info = cwd.lstat()
    if (not stat.S_ISDIR(info.st_mode) or cwd.resolve() != cwd or info.st_uid != os.geteuid()
            or info.st_mode & 0o077 or any(cwd.iterdir())):
        raise CaptureUnavailable("usage workspace must be an empty private directory")
    if any((parent / ".git").exists() for parent in cwd.parents):
        raise CaptureUnavailable("usage workspace must be outside a Git checkout")


def capture_local(*, record_host_auth=False):
    """Retry in a fresh terminal using the same dedicated empty workspace."""
    state = Path(os.environ.get("CREW_STATE", Path.home() / ".local/state/crew"))
    cwd = state.resolve() / "maintenance" / "claude-usage-workspace"
    cwd.mkdir(mode=0o700, parents=True, exist_ok=True)
    check_workspace(cwd)
    runtime = os.environ.get("CREW_CLAUDE_USAGE_RUNTIME")
    identity = credential_identity() if record_host_auth else None
    try:
        return capture(cwd, runtime)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"Claude usage capture attempt 1 failed ({capture_failure(error)}); retrying",
              file=sys.stderr)
    try:
        return capture(cwd, runtime)
    except CaptureAuthRefused:
        if identity and identity == credential_identity():
            # Scope the cooldown to the login which the host actually tried.
            from crew_seat import Cooldowns
            Cooldowns(state).record_claude_auth(identity)
        raise


def capture_failure(error):
    return str(error) if isinstance(error, CaptureUnavailable) else type(error).__name__


if __name__=="__main__":
    import json,signal
    signal.signal(signal.SIGCHLD,signal.SIG_DFL)
    if sys.argv[1:]:raise SystemExit("usage: crew_claude_usage.py")
    try:print(json.dumps(capture_local()))
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"Claude Code usage refresh failed ({capture_failure(error)})", file=sys.stderr)
        raise SystemExit(75)
