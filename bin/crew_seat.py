"""Shared model selection, provider transport, and context handoff for crew seats."""
import contextlib
from dataclasses import dataclass, field
import fcntl
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import shlex
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid

# Claude invokes the key helper below with -I and an isolated import path.
if __name__ != "__main__":
    import crew_lead
    from crew_fuel import Fuel, model_tier


DEFAULT_STATE = Path.home() / ".local/state/crew"
LOCAL_BIN = Path.home() / ".local/bin"
WORKSPACE = Path(os.environ.get("CREW_WORKSPACE", Path.home() / "workspace"))
CLAUDE_BACKENDS = {"claude", "claude-api"}
CLAUDE_API_KEY = Path.home() / ".local/state/crew/secrets/anthropic-api.key"
CLAUDE_RUNTIME = Path.home() / ".local/lib/crew/claude-runtime/2.1.330"
CLAUDE_API_ENV = {"DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_AUTOUPDATER": "1"}


def read_claude_api_key(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(fd, "rb") as source:
            metadata = os.fstat(source.fileno())
            if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid()
                    or stat.S_IMODE(metadata.st_mode) != 0o600):
                raise ValueError
            key = source.read(4097).strip().decode("ascii")
            if len(key) > 4096 or not re.fullmatch(r"[!-~]+", key):
                raise ValueError
    except (OSError, ValueError):
        raise OSError("Claude API key unavailable") from None
    return key


def claude_api_environment():
    return {**CLAUDE_API_ENV, "ANTHROPIC_API_KEY": read_claude_api_key(CLAUDE_API_KEY),
            "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB": "1"}


def claude_api_cwd(state_dir, workspace):
    cwd = state_dir.resolve() / "cwd"
    # The pinned scrub sandbox creates mount points in the CLI's original cwd.
    if any(cwd.is_relative_to(path.resolve()) for path in (WORKSPACE, Path(workspace))):
        raise OSError("Claude API cwd must be outside the workspace")
    cwd.mkdir(mode=0o700, exist_ok=True)
    metadata = cwd.lstat()
    if (not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.getuid()
            or stat.S_IMODE(metadata.st_mode) != 0o700):
        raise OSError("Claude API cwd must be an owned private directory")
    return cwd


# USD per million uncached input, output, and cache-read tokens.
# https://platform.claude.com/docs/en/about-claude/pricing
CLAUDE_API_PRICES = {
    "claude-sonnet-5-5": (2, 10, .10),
    "claude-opus-5-5": (4, 20, .20),
    "claude-mythos-5-2": (8, 40, .20),
}
CLAUDE_API_TOOLS = ("Agent", "Bash", "Edit", "Glob", "Grep", "Read", "Skill", "Write",
                    "WebFetch", "WebSearch", "mcp__crew_fixture__inbox")


def claude_api_usage(event, model):
    usage = event.get("usage")
    if not isinstance(usage, dict):
        return None
    fields = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
    counts = {key: usage[key] for key in fields if type(usage.get(key)) is int and 0 <= usage[key] < 2**53}
    value = {"type": "result", "usage": counts}
    rates = CLAUDE_API_PRICES.get(model)
    # The CLI's total_cost_usd spans the whole conversation, including resumed turns.
    if rates and all(key in counts for key in fields[:2]):
        input_price, output_price, cache_price = rates
        cache = usage.get("cache_creation")
        writes = counts.get("cache_creation_input_tokens", 0)
        hour = cache.get("ephemeral_1h_input_tokens", 0) if isinstance(cache, dict) else 0
        hour = hour if type(hour) is int and 0 <= hour <= writes else 0
        cost = (counts["input_tokens"] * input_price + counts["output_tokens"] * output_price
                + counts.get("cache_read_input_tokens", 0) * cache_price
                + ((writes - hour) * 1.25 + hour * 2) * input_price)
        value["estimated_cost_usd"] = cost / 1_000_000
    return value

CHAINS = {
    "lead": ("agy:gemini-pro-orchestrator-neon", "agy:claude-opus-5-5-high",
             "claude:claude-opus-5-5", "agy:claude-sonnet-5-5-high", "claude:claude-sonnet-5-5"),
    "concierge": ("claude:claude-sonnet-5-5", "claude:claude-opus-5-5",
                  "agy:claude-sonnet-5-5-high", "agy:claude-opus-5-5-high", "agy:gemini-4-neon-high"),
    "worker:claude": ("claude:claude-opus-5-5", "agy:claude-opus-5-5-high",
                      "claude:claude-sonnet-5-5", "agy:claude-sonnet-5-5-high"),
    "worker:codex": ("codex:gpt-6.2-sol", "codex:gpt-6.2-astra",
                     "agy:claude-opus-5-5-high", "claude:claude-opus-5-5"),
}
for role in ("ui", "ux", "japanese-owner"):
    CHAINS["worker:" + role] = CHAINS["worker:claude"]

# Active mail can start a turn. Inbox also shows passive mail after active mail.
ELIGIBLE_MAIL = """FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
 WHERE m.recipient=? AND m.delivery='admitted' AND m.read_at IS NULL
 AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
 AND (m.task_id IS NULL OR t.mail_eligible)"""
UNREAD = ("SELECT m.id " + ELIGIBLE_MAIL +
          " ORDER BY COALESCE(json_extract(m.row,'$.admitted_at'),json_extract(m.row,'$.ts')),m.id LIMIT 1")
STILL_UNREAD = "SELECT 1 " + ELIGIBLE_MAIL + " AND m.id=?"
HANDOFF_UNREAD = """SELECT m.id FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
 WHERE m.recipient=? AND m.delivery IN ('admitted','passive') AND m.read_at IS NULL
 AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
 AND (m.task_id IS NULL OR t.mail_eligible)
 ORDER BY m.delivery,m.rowid"""
HANDOFF_MAIL_HEADING = "\n\n## Unread inbox mail at handoff\n\n"
WAKE = {
    "lead": ("[crew] mail waiting: run `crew inbox lead` without a pipe. Run it again only if "
             "the footer reports more unread mail. Then act and end the turn."),
    "concierge": ("[crew] mail waiting: run `crew inbox concierge` (again until it prints nothing). "
                  "Talk with the owner asynchronously, like a messenger: write in Japanese to their Concierge "
                  "timeline with `crew reply TEXT` (`crew reply -` reads stdin) whenever you have something to say, "
                  "as many or as few messages as fit; a message answers no particular Post. Then act and end the turn."),
}
QUOTA = re.compile(
    r"\b(?:429|(?:insufficient[ _-]+)?quota|rate[ _-]*limit\w*|"
    r"(?:(?:usage|session|weekly|daily|request|token|capacity)[ _-]+)?"
    r"(?:limit[ _-]+(?:reached|exceeded)|(?:reached|hit|exceeded)(?:[ _-]+(?:your|the|usage|rate|session|weekly|daily|token))*[ _-]+limit)|"
    r"(?:usage|session|weekly|daily|request|token)[ _-]*limit(?:[ _-]*(?:reached|exceeded))?|"
    r"limit[ _-]+(?:of[ _-]+)?(?:usage|requests)|"
    r"resource[ _-]*exhausted|too[ _-]+many[ _-]+requests|overload\w*|capacity)\b", re.I)
AUTH = re.compile(
    r"\b(?:failed to authenticate|oauth[ _-]+session[ _-]+expired|authentication[ _-]+(?:error|failed)|"
    r"apiKeyHelper script is failing|login[ _-]+required|not logged in|please (?:log|sign) in|"
    r"unauthenticated|authorization[ _-]+(?:error|failed)|permission_denied|403[ _:-]+forbidden|"
    r"(?:invalid|revoked)[ _-]+(?:oauth[ _-]+|bearer[ _-]+)?token|"
    r"(?:oauth|access|refresh)[ _-]+token[ _-]+(?:has[ _-]+been[ _-]+|is[ _-]+)?(?:revoked|invalid|expired)|"
    r"invalid[ _-]+api[ _-]+key|401[ _:-]+unauthori[sz]ed|"
    r"(?:http(?:/\d(?:\.\d)?)?(?:\s+(?:error|status))?|api error|status(?:[ _-]*code)?\"?)"
    r"\s*[:=]?\s*\"?(?:401|403))\b", re.I)
BILLING = re.compile(
    r"\b(?:billing[ _-]+(?:error|issue|problem|unavailable)|payment required|"
    r"credit balance is too low|(?:insufficient|exhausted|out of) (?:api )?credits?|"
    r"(?:spend|spending) limit (?:reached|exceeded)|"
    r"(?:http(?:/\d(?:\.\d)?)?(?:\s+(?:error|status))?|api error|status(?:[ _-]*code)?\"?)"
    r"\s*[:=]?\s*\"?402)\b", re.I)
RESET = re.compile(
    r"\bresets?\s+in\s+(?=\d)(?:(\d{1,9})\s*h\s*)?(?:(\d{1,9})\s*m\s*)?(?:(\d{1,9})\s*s)?",
    re.I)


def environment_int(name, default):
    return int(os.environ.get(name, default))


def quota_delay(diagnostic, reset_at=None):
    """Classify a provider diagnostic. Callers must select the error lane first."""
    if not diagnostic or not QUOTA.search(diagnostic):
        return None
    minimum = min(86400, max(0, environment_int("CREW_SEAT_MIN_COOLDOWN_SEC", 60)))
    delay = environment_int("CREW_SEAT_DEFAULT_COOLDOWN_SEC", 3600)
    match = RESET.search(diagnostic)
    if match and any(match.groups()):
        delay = sum(int(part or 0) * unit for part, unit in zip(match.groups(), (3600, 60, 1)))
    elif isinstance(reset_at, (int, float)):
        delay = reset_at - time.time()
    return min(86400, max(minimum, delay))


@dataclass(frozen=True, order=True)
class ProviderFailure:
    # Authentication takes precedence when different pipes report different failures.
    authentication: bool
    delay: int | float
    billing: bool = False
    auth_reason: str | None = field(default=None, compare=False)

    @property
    def label(self):
        if self.authentication:
            return "authentication failure"
        return "billing refusal" if self.billing else "quota limit"

    @property
    def account_wide(self):
        return self.authentication or self.billing


def provider_failure(diagnostic, reset_at=None, *, backend=None):
    if backend == "claude-api" and "bubblewrap is required" in diagnostic:
        # Keep the existing runtime cooldown without claiming a provider login failure.
        return ProviderFailure(True, max(1, environment_int("CREW_SEAT_AUTH_COOLDOWN_SEC", 1800)))
    if AUTH.search(diagnostic):
        # Only bounded reason codes cross into Core; provider error text may
        # contain account details and must stay in the private transcript.
        reason = "provider_authentication_failed"
        if re.search(r"\brevoked\b", diagnostic, re.I):
            reason = "oauth_token_revoked"
        elif re.search(r"\bexpired\b", diagnostic, re.I):
            reason = "oauth_token_expired"
        elif re.search(r"login[ _-]+required|not logged in|please (?:log|sign) in", diagnostic, re.I):
            reason = "login_required"
        elif re.search(r"\b403\b|forbidden|authorization|permission_denied", diagnostic, re.I):
            reason = "provider_authorization_failed"
        return ProviderFailure(True, max(1, environment_int("CREW_SEAT_AUTH_COOLDOWN_SEC", 1800)),
                               auth_reason=reason)
    if backend == "claude-api" and BILLING.search(diagnostic):
        return ProviderFailure(False, max(1, environment_int("CREW_SEAT_AUTH_COOLDOWN_SEC", 1800)), billing=True)
    delay = quota_delay(diagnostic, reset_at)
    return ProviderFailure(False, delay) if delay is not None else None


@dataclass(frozen=True)
class Model:
    backend: str
    name: str

    def __str__(self):
        return f"{self.backend}:{self.name}"

    @classmethod
    def parse(cls, value, role):
        backend, _, name = value.strip().lower().partition(":")
        gpt = "gpt" in name or backend == "codex"
        codex = re.fullmatch(r"gpt-(\d+)\.(\d+)-(sol|astra)", name)
        role_allows_gpt = (role in {"lead", "worker:codex"}
                           or (role, backend, name) == ("concierge", "codex", "gpt-6.2-sol"))
        if (backend not in {"agy", "claude", "claude-api", "codex"}
                or len(name) > 128 or not re.fullmatch(r"[a-z0-9][a-z0-9.-]*", name)
                or re.search(r"fable|haiku|deep-?seek|(?:^|[.-])pi(?:[.-]|$)", name)
                or gpt and (not role_allows_gpt or not codex
                            or (int(codex[1]), int(codex[2])) < (6, 2))
                or backend in CLAUDE_BACKENDS and not name.startswith("claude-")
                or backend == "agy" and not (gpt or name.startswith(("claude-", "gemini-")))):
            raise ValueError(f"model outside the floor for {role} ({value})")
        return cls(backend, name)


EFFORTS = ("low", "medium", "high", "xhigh")
MODES = ("auto", "prefer", "pin")


class PolicyReadError(RuntimeError):
    """A missing/unreadable store or malformed row is not an absent policy."""


def read_policy(state, name):
    """Read Core's policy; only a successful lookup with no row means auto."""
    try:
        with contextlib.closing(sqlite3.connect(Path(state).resolve().joinpath("crew.db").as_uri() + "?mode=ro",
                                                uri=True, timeout=5)) as connection:
            row = connection.execute("SELECT value FROM meta WHERE key=?", ("model-policy:" + name,)).fetchone()
    except sqlite3.Error as error:
        raise PolicyReadError("model policy storage unavailable") from error
    try:
        value = json.loads(row[0]) if row else {}
    except (TypeError, ValueError) as error:
        raise PolicyReadError("model policy row malformed") from error
    if not isinstance(value, dict):
        raise PolicyReadError("model policy row must be an object")
    return value


def model_chain(role, primary=None, policy=None):
    """The ordered models a seat may run. Core's policy row is the only override."""
    policy = policy or {}
    mode = policy.get("mode", "auto")
    if mode not in MODES:
        raise ValueError(f"unknown policy mode {mode!r}")
    if mode == "pin":
        values = (policy["model"],)
    else:
        values = tuple(policy.get("chain") or CHAINS[role])
        if primary:
            values = (primary, *values)
        if mode == "prefer":
            values = (policy["model"], *values)
    return tuple(dict.fromkeys(Model.parse(value, role) for value in values))


def validated_policy(role, primary, policy):
    chain = model_chain(role, primary, policy)
    effort = policy.get("effort")
    if effort is not None and (effort not in EFFORTS or chain[0].backend != "codex"):
        raise ValueError(f"effort {effort!r} does not apply to {chain[0]}")
    return chain


def atomic_text(path, content):
    fd, tmp = tempfile.mkstemp(prefix=path.name + ".", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as out:
            out.write(content)
            out.flush()
            os.fsync(out.fileno())
        os.replace(tmp, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        Path(tmp).unlink(missing_ok=True)


def write_json(path, value):
    atomic_text(path, json.dumps(value, ensure_ascii=False, indent=2) + "\n")


def read_json(path):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return {}


class Cooldowns:
    def __init__(self, state, *, claude_identity=None):
        self.path = state / "failover-cooldowns.json"
        self.claude_identity = claude_identity

    def snapshot(self):
        values = read_json(self.path)
        if any(key.startswith("claude-auth/") for key in values):
            from crew_claude_usage import credential_identity
            if identity := self.claude_identity or credential_identity():
                until = values.get(self.claude_auth_key(identity), 0)
                if until:
                    values["claude"] = max(until, values.get("claude", 0))
        return values

    @staticmethod
    def claude_auth_key(identity):
        return "claude-auth/" + "/".join(map(str, identity))

    def record_claude_auth(self, identity):
        return self.record(self.claude_auth_key(identity),
                           max(1, environment_int("CREW_SEAT_AUTH_COOLDOWN_SEC", 1800)))

    @staticmethod
    def until(values, model):
        key = str(model)
        return max(values.get(key, 0), values.get(key.partition(":")[0], 0))

    def record(self, model, delay, *, authentication=False):
        return self.record_until(model, time.time() + delay, authentication=authentication)

    def record_until(self, model, until, *, authentication=False):
        self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with open(self.path.with_suffix(".lock"), "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            now = time.time()
            values = {key: until for key, until in read_json(self.path).items() if until > now}
            key = str(model)
            if authentication and until > now:
                # Models on the same backend share the provider login.
                backend = key.partition(":")[0]
                values[backend] = max(until, values.get(backend, 0))
            until = max(until, self.until(values, model))
            if until > now:
                values[key] = until
            write_json(self.path, values)
            return until


@dataclass(frozen=True)
class Selection:
    eligible: tuple
    waiting_until: float | None
    reason: str | None
    fuel_blocked: tuple


def select_models(chain, cooldowns, state, *, now=None, exclude=()):
    """One automatic failover rule for holders, one-shots and native advice."""
    now = time.time() if now is None else now
    primary = chain[0]
    fuel = Fuel(state, now)
    eligible, skipped, fuel_blocked = [], [], []
    for model in chain:
        if model in exclude:
            continue
        until = Cooldowns.until(cooldowns, model)
        if until > now:
            if model != primary:
                skipped.append(f"{model}: cooldown until {until:.3f}")
            continue
        # Primary/pin is the operator's choice, not automatic fuel admission.
        refusal = fuel.refusal(model) if model != primary else None
        if refusal:
            fuel_blocked.append(model)
            skipped.append(f"{model}: {refusal}")
        else:
            eligible.append(model)
    # Stable within each group: explicit chain order still resolves ties.
    eligible.sort(key=lambda model: (model != primary, model_tier(model) > model_tier(primary)))
    until = Cooldowns.until(cooldowns, primary)
    reason = None
    if until > now:
        action = "failover" if eligible else "waiting on primary cooldown"
        reason = f"{action}: primary {primary} cooldown until {until:.3f}"
        if eligible:
            reason += "; prefer equal-or-cheaper tier, then chain order"
        if skipped:
            reason += "; skipped " + "; skipped ".join(skipped)
        reason = reason[:4096]
    return Selection(tuple(eligible), until if not eligible and until > now else None, reason,
                     tuple(fuel_blocked))


def context_tokens(backend, event, seen=False):
    """Read the last main-context input size, counting cache input once."""
    if backend in CLAUDE_BACKENDS:
        if event.get("type") == "assistant" and not event.get("parent_tool_use_id"):
            usage = (event.get("message") or {}).get("usage") or {}
        elif event.get("type") == "result" and not seen:
            usage = event.get("usage") or {}
        else:
            return None
        fields = ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
    elif backend == "agy":
        usage = (event.get("step_update") or {}).get("usage") or {}
        fields = ("input_tokens", "cache_read_tokens")
    else:
        if event.get("method") == "thread/tokenUsage/updated":
            usage = ((event.get("params") or {}).get("tokenUsage") or {}).get("last") or {}
            fields = ("inputTokens",)
        elif event.get("type") == "turn.completed":
            usage = event.get("usage") or {}
            fields = ("input_tokens",)
        else:
            return None
    counts = [usage.get(field) for field in fields]
    if any(isinstance(count, int) and count >= 0 for count in counts):
        return sum(count for count in counts if isinstance(count, int) and count >= 0)
    return None


def failure_text(value):
    return value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)


def failure_signal(backend, event):
    """Read provider error fields without classifying ordinary model text as a refusal."""
    kind = event.get("event" if backend == "agy" else "type")
    reset_at = None
    if backend == "agy" and kind == "result":
        result = event.get("result") or {}
        if result.get("status") == "SUCCESS":
            return None
        error = result.get("error") or result.get("status")
    elif backend in CLAUDE_BACKENDS and kind == "rate_limit_event":
        info = event.get("rate_limit_info") or {}
        if info.get("status") != "rejected":
            return None
        error, reset_at = "rate limit rejected", info.get("resetsAt", info.get("resets_at"))
    elif (backend in CLAUDE_BACKENDS and kind == "result"
          and (event.get("is_error") or event.get("subtype") != "success")):
        error = [event.get(key) for key in ("error", "errors", "result", "subtype")]
    elif (backend in CLAUDE_BACKENDS and kind == "assistant"
          and (event.get("error") or event.get("isApiErrorMessage") is True)
          and not event.get("parent_tool_use_id")):
        error = [event.get("error"), (event.get("message") or {}).get("content")]
    elif kind in {"error", "turn.failed"}:
        error = event.get("error") or event.get("message")
    else:
        return None
    if backend == "codex" and isinstance(error, dict) and error.get("codexErrorInfo") == "unauthorized":
        return provider_failure(failure_text(error) + " authentication_failed", reset_at, backend=backend)
    return provider_failure(failure_text(error), reset_at, backend=backend)


def output_line(path, text):
    with path.open("a") as out:
        out.write(text)


def notify(environment, recipient, text, mail_id=None):
    argv = [environment.get("CREW_SEAT_CREW_BIN") or environment.get("CREW_EXECUTABLE")
            or str(LOCAL_BIN / "crew"), "send", recipient]
    if mail_id:
        argv += ["--id", mail_id]
    try:
        return subprocess.run([*argv, text], env=environment, capture_output=True, timeout=5).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


class Backend:
    def __init__(self, seat, model, resume=None):
        self.seat, self.model, self.identity = seat, model, resume
        self.context = 0
        self.window = crew_lead.model_window(model)
        self.context_seen = False
        self.turns = 0
        self.process = None
        self.events = queue.Queue()
        self.readers = []
        self.diagnostic = None

    def log(self, text):
        self.seat.log(text)

    def launch(self, argv, *, extra=None, cwd=None):
        environment = {**self.seat.environment, **(extra or {})}
        self.process = subprocess.Popen(
            argv, cwd=self.seat.cwd if cwd is None else cwd, env=environment, text=True, errors="replace", bufsize=1,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        for lane in ("stdout", "stderr"):
            reader = threading.Thread(target=self.read, args=(lane, getattr(self.process, lane)), daemon=True)
            self.readers.append(reader)
            reader.start()
        self.log(f"{self.model.backend} started pid={self.process.pid} model={self.model.name} resume={self.identity}")

    def read(self, lane, source):
        try:
            with source:
                for line in source:
                    if lane == "stderr":
                        failure = provider_failure(line, backend=self.model.backend)
                        if self.model.backend != "claude-api":
                            output_line(self.seat.home / f"{self.model.backend}.stderr", line)
                        if failure is not None:
                            self.events.put(("diagnostic", failure))
                        continue
                    try:
                        event = json.loads(line)
                    except ValueError:
                        if self.model.backend != "claude-api":
                            output_line(self.seat.home / "stream.ndjson", line)
                        failure = provider_failure(line, backend=self.model.backend)
                        if failure is not None:
                            self.events.put(("diagnostic", failure))
                        continue
                    if isinstance(event, dict):
                        if self.model.backend != "claude-api" or failure_signal("claude-api", event) is None:
                            output_line(self.seat.home / "stream.ndjson", line)
                        self.events.put(("event", event))
        finally:
            self.events.put(("closed", lane))

    def stop(self):
        process = self.process
        if process is None:
            return
        with contextlib.suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        if any(reader.is_alive() for reader in self.readers) or process.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
        with contextlib.suppress(OSError):
            process.stdin.close()
        for reader in self.readers:
            reader.join(timeout=2)
        self.process = None
        self.readers.clear()
        self.events = queue.Queue()

    def accepts_event(self, event):
        return True

    def turn(self, prompt, phase=None, observation=None):
        if self.process is not None and self.process.poll() is not None:
            self.stop()
        self.turns += 1
        self.diagnostic = None
        output_line(self.seat.home / "transcript.log",
                    f"\n=== {time.strftime('%Y-%m-%d %H:%M:%S')} > {prompt[:300]}\n")
        meter = None
        observed = False
        try:
            self.begin(prompt)
            if phase is not None and (self.seat.account or self.model.backend == "claude-api"):
                meter = self.seat.meter_input(self.model.backend, phase)
        except OSError as error:
            self.log(f"{self.model} input failed ({error})")
        deadline = time.monotonic() + self.seat.timeout
        closed = set()
        failed = None
        usage_seen = False
        while self.process is not None and len(closed) < 2:
            try:
                lane, value = self.events.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                if failed is None and self.diagnostic is None:
                    self.log(f"{self.model} turn timed out")
                break
            if lane == "event" and not self.accepts_event(value):
                if time.monotonic() >= deadline:
                    break
                continue
            failure = None
            if lane == "diagnostic":
                failure = value
            elif lane == "event":
                failure = failure_signal(self.model.backend, value)
            if failure is not None:
                self.diagnostic = max(self.diagnostic or failure, failure)
                if failure.account_wide or phase in ("model switch handoff", "primary handoff"):
                    # A refusal can leave the streaming process open without a result.
                    deadline = min(deadline, time.monotonic() + .1)
            if lane == "closed":
                closed.add(value)
            elif lane == "event":
                kind = value.get("type")
                step = value.get("step_update") or {}
                confirmed = (
                    self.model.backend == "agy" and value.get("event") == "step_update"
                    and (step.get("step_type") == "agent_response" or
                         step.get("step_type") == "tool" and step.get("state") == "ACTIVE")
                    or self.model.backend == "codex" and kind in ("turn.started", "item.started", "item.completed")
                    or self.model.backend in CLAUDE_BACKENDS and self.input_acknowledged
                )
                if confirmed:
                    observe_holder = getattr(self.seat, "observe_holder", None)
                    if observe_holder is not None:
                        observe_holder("running", confirm=True)
                usage = context_tokens(self.model.backend, value, usage_seen)
                if usage is not None:
                    self.context = usage
                    self.context_seen = True
                    usage_seen = True
                if observation is not None:
                    observation.context_seen = usage_seen
                    try:
                        window = crew_lead.window_observation(self.model, value)
                        if window:
                            self.window = window
                        observation.observe(value)
                    except (AttributeError, TypeError, ValueError):
                        observation.unparsed_events += 1
                result = self.consume(value)
                if meter and (result is not None or not observed):
                    observed = self.seat.meter_readback(
                        meter, self.model, self.identity, value, result, observed
                    )
                if result is not None:
                    if self.ok(result):
                        self.diagnostic = None
                        return result
                    if self.diagnostic is not None and self.diagnostic.account_wide:
                        return result
                    # A failed result and its stderr diagnostic can arrive on different pipes.
                    failed = result
                    deadline = min(deadline, time.monotonic() + .1)
            if time.monotonic() >= deadline:
                break
        if (failed is None and self.diagnostic is None and len(closed) < 2
                and self.process is not None and time.monotonic() >= deadline):
            # Local deadline evidence, not a provider terminal receipt.
            return {"status": "PROVIDER_TIMEOUT", "error": f"turn exceeded {self.seat.timeout}s"}
        return failed

    def send(self, value):
        self.process.stdin.write(json.dumps(value, ensure_ascii=False) + "\n")
        self.process.stdin.flush()

    def transcript(self, text):
        output_line(self.seat.home / "transcript.log", text)

    def tool(self, name, parameters):
        self.transcript(f"\n$ {name} {json.dumps(parameters, ensure_ascii=False)[:600]}\n")

    def terminal(self, status, error):
        self.transcript(f"\n--- {time.strftime('%H:%M:%S')} turn end: {status} {error} context~{self.context}\n")


class AgyBackend(Backend):
    session_file = "conversation"

    def begin(self, prompt):
        if self.process is None:
            argv = [self.seat.binary("agy"), "--input-format", "stream-json", "--output-format", "stream-json",
                    "--model", self.model.name, "--dangerously-skip-permissions"]
            if self.identity:
                argv += ["--conversation", self.identity]
            self.launch([*argv, "--print="])
        self.send({"event": "user", "message": {"content": prompt}})

    def consume(self, event):
        kind = event.get("event")
        self.identity = event.get("conversation_id") or self.identity
        step = event.get("step_update") or {}
        if kind == "step_update" and step.get("step_type") == "agent_response":
            self.transcript(step.get("text_delta") or "")
        elif kind == "step_update" and step.get("step_type") == "tool" and step.get("state") == "ACTIVE":
            info = step.get("tool_info") or {}
            self.tool(info.get("name"), info.get("parameters"))
        elif kind == "result":
            result = event.get("result") or {}
            self.identity = result.get("conversation_id") or self.identity
            self.terminal(result.get("status"), result.get("error") or "")
            return result

    @staticmethod
    def ok(result):
        return bool(result) and result.get("status") == "SUCCESS"

    @staticmethod
    def missing(result):
        return bool(result) and "not found" in str(result.get("error", "")).lower()


class ClaudeBackend(Backend):
    session_file = "session"

    def begin(self, prompt):
        self.input_uuid = str(uuid.uuid4())
        self.input_acknowledged = False
        self.input_session = self.identity
        self.fresh_process = self.process is None
        if self.process is None:
            api = self.model.backend == "claude-api"
            argv = [self.seat.binary(self.model.backend), "-p", "--input-format", "stream-json", "--output-format",
                    "stream-json", "--verbose", "--replay-user-messages", "--model", self.model.name]
            if self.identity:
                argv += ["--resume", self.identity]
            extra, cwd = None, None
            if api:
                cwd = claude_api_cwd(self.seat.home, self.seat.cwd)
                argv += ["--setting-sources", "", "--permission-mode", "default",
                         "--add-dir", str(self.seat.cwd), "--allowedTools", *CLAUDE_API_TOOLS]
                if self.seat.role in ("lead", "concierge"):
                    # Claude's built-in environment scrub forces bubblewrap in 2.1.330.
                    # Give the key to Claude through its helper pipe so host commands keep their access.
                    helper = shlex.join([sys.executable, "-I", str(Path(__file__).resolve()),
                                         "claude-api-key", str(CLAUDE_API_KEY)])
                    argv += ["--settings", json.dumps({"apiKeyHelper": helper, "sandbox": {"enabled": False}})]
                    extra = CLAUDE_API_ENV
                else:
                    try:
                        extra = claude_api_environment()
                    except OSError:
                        self.diagnostic = provider_failure("invalid api key", backend=self.model.backend)
                        return
            else:
                argv.append("--dangerously-skip-permissions")
            self.launch(argv, extra=extra, cwd=cwd)
        self.send({"type": "user", "uuid": self.input_uuid,
                   "message": {"role": "user", "content": prompt}})

    def accepts_event(self, event):
        kind = event.get("type")
        session = event.get("session_id")
        if kind == "user" and event.get("isReplay") is True and event.get("uuid") == self.input_uuid:
            if (not event.get("parent_tool_use_id") and session
                    and (self.input_session is None or session == self.input_session)):
                self.input_session = session
                self.input_acknowledged = True
                observe_holder = getattr(self.seat, "observe_holder", None)
                if observe_holder is not None:
                    observe_holder("running", confirm=True)
            return False
        if kind == "result":
            if event.get("parent_tool_use_id") or (self.input_session and session != self.input_session):
                return False
            if not self.input_acknowledged:
                # A newly launched process can refuse startup/resume before it
                # reads stdin. It cannot prove successful completion that way.
                if self.fresh_process and not self.ok(event):
                    return True
                self.log("ignored Claude result before current input acknowledgement")
                return False
        if not self.input_acknowledged:
            if self.input_session and session and session != self.input_session:
                return False
            # Account-wide startup diagnostics still govern admission.
            failure = failure_signal(self.model.backend, event)
            return failure is not None and (self.fresh_process or failure.account_wide)
        return True

    def consume(self, event):
        kind = event.get("type")
        self.identity = event.get("session_id") or self.identity
        if kind == "assistant" and not event.get("error") and not event.get("parent_tool_use_id"):
            for block in (event.get("message") or {}).get("content") or []:
                if block.get("type") == "text":
                    self.transcript(block.get("text", "") + "\n")
                elif block.get("type") == "tool_use":
                    self.tool(block.get("name"), block.get("input"))
        elif kind == "result":
            self.terminal(event.get("subtype"), "error" if event.get("is_error") else "")
            return event

    @staticmethod
    def ok(result):
        return bool(result) and result.get("subtype") == "success" and not result.get("is_error")

    @staticmethod
    def missing(result):
        return bool(result) and "no conversation found" in failure_text(result).lower()


class CodexBackend(Backend):
    session_file = "codex-thread"

    def begin(self, prompt):
        self.stop()
        argv = [self.seat.binary("codex"), "--dangerously-bypass-approvals-and-sandbox", "exec"]
        argv += ["--json", "--skip-git-repo-check", "--model", self.model.name]
        if self.seat.effort:
            argv += ["-c", f"model_reasoning_effort={self.seat.effort}"]
        if self.identity:
            argv += ["resume", self.identity]
        self.launch([*argv, "-"])
        self.process.stdin.write(prompt)
        self.process.stdin.close()

    def consume(self, event):
        kind = event.get("type")
        if kind == "thread.started":
            self.identity = event.get("thread_id") or self.identity
        elif kind == "item.completed":
            item = event.get("item") or {}
            if item.get("type") == "agent_message":
                self.transcript(item.get("text", "") + "\n")
            elif item.get("type") == "command_execution":
                self.tool("command", item.get("command"))
        elif kind in {"turn.completed", "turn.failed"}:
            self.terminal(kind, event.get("error") or "")
            return event

    @staticmethod
    def ok(result):
        return bool(result) and result.get("type") == "turn.completed"

    @staticmethod
    def missing(result):
        return bool(result) and "thread not found" in failure_text(result).lower()


BACKENDS = {"agy": AgyBackend, "claude": ClaudeBackend, "claude-api": ClaudeBackend, "codex": CodexBackend}


def telemetry(model, context, maximum, turn):
    if maximum and maximum > 0:
        return f"[seat: {model} | context ~{context // 1000}k/{maximum // 1000}k ({context * 100 // maximum}%) | turn {turn}]"
    return f"[seat: {model} | context ~{context // 1000}k | turn {turn}]"


def handoff_nudge(notes, marker):
    return (f"At a good handoff point, write current state and the next step (at most 80 lines) to {notes} "
            f"(`$CREW_NOTES_PATH`), then touch {marker} (`$CREW_HANDOFF_MARKER`).")


class NativeSeat:
    """Observe a pinned native model without changing its provider or receipt identity."""
    def __init__(self, control, backend, model, *, claude_identity=None):
        root = control.parent
        self.model = Model(backend, model)
        self.notes, self.marker = root / "handoff-notes.md", root / "handoff-ready"
        self.paths = {"CREW_NOTES_PATH": str(self.notes), "CREW_HANDOFF_MARKER": str(self.marker)}
        self.context, self.turn, self.diagnostic = 0, 0, None
        self.usage_seen = False
        self.environment = {key: os.environ[key] for key in
                            ("CREW_STATE", "CREW_NAME", "CREW_EXECUTABLE", "CREW_SEAT_CREW_BIN", "PATH", "HOME")
                            if key in os.environ}
        self.name = self.environment.get("CREW_NAME")
        self.parent = os.environ.get("CREW_PARENT", "lead")
        self.role = self.name if self.name in {"lead", "concierge"} else "worker:" + ("claude" if backend in CLAUDE_BACKENDS else backend)
        self.requested = None
        self.state = self.environment.get("CREW_STATE")
        self.chain = model_chain(self.role)
        self.read_policy()
        self.brief = os.environ.get("CREW_BRIEF_PATH") or read_json(root / "launch.json").get("brief")
        state = self.environment.get("CREW_STATE")
        self.cooldowns = Cooldowns(Path(state), claude_identity=claude_identity) if state else None
        self.soft = max(0, environment_int("CREW_WORKER_SOFT_REFRESH_TOKENS", 0))
        self.maximum = max(0, environment_int("CREW_WORKER_CONTEXT_MAX_TOKENS", 0))
        self.notices = queue.Queue()
        self.stop = threading.Event()
        self.sent_path = control / "handoff-notices.json"
        self.last_marker = None
        self.handoff_ready = False

    def read_policy(self):
        """A native unit cannot change its own model; a different policy model waits for the next generation."""
        if not (self.state and self.name):
            return
        try:
            policy = read_policy(self.state, self.name)
        except PolicyReadError:
            return  # Preserve the last known advice; this is not a policy removal.
        try:
            self.chain = validated_policy(self.role, None, policy)
        except (KeyError, TypeError, ValueError):
            self.chain, self.requested = model_chain(self.role), None
            return
        wanted = self.chain[0] if policy.get("mode") in {"prefer", "pin"} else None
        self.requested = wanted if wanted != self.model else None

    def metadata(self):
        result = {"context_tokens": self.context, "notes_path": str(self.notes), "handoff_marker": str(self.marker),
                  "telemetry": telemetry(self.model, self.context, self.maximum, self.turn)}
        if self.soft <= 0 or self.context >= self.soft:
            result["handoff_hint"] = handoff_nudge(self.notes, self.marker)
        if self.requested:
            result["model_switch"] = (f"Core policy moves you to {self.requested} at your next generation. "
                                      "Finish the current step, then " + handoff_nudge(self.notes, self.marker))
        return result

    def until(self):
        return self.cooldowns.until(self.cooldowns.snapshot(), self.model) if self.cooldowns else 0

    @property
    def delay(self):
        return self.diagnostic.delay if self.diagnostic is not None else None

    def begin(self):
        self.turn += 1
        self.usage_seen = False
        self.read_policy()
        return self.metadata()

    def observe(self, value):
        usage = context_tokens(self.model.backend, value, self.usage_seen)
        if usage is not None:
            self.context = usage
            self.usage_seen = True
        failure = failure_signal(self.model.backend, value)
        if failure is not None:
            self.diagnostic = max(self.diagnostic or failure, failure)

    def marker_stamp(self):
        try:
            stat = self.marker.stat()
            return f"{stat.st_dev}:{stat.st_ino}:{stat.st_mtime_ns}"
        except FileNotFoundError:
            return None

    def record_unread_mail(self):
        db = (Path(self.state) / "crew.db").as_uri() + "?mode=ro"
        with contextlib.closing(sqlite3.connect(db, uri=True, timeout=.25)) as connection:
            ids = [mid for mid, in connection.execute(HANDOFF_UNREAD, (self.name,))]
        notes = self.notes.read_text() if self.notes.exists() else ""
        previous, marker, contents = notes.rpartition(HANDOFF_MAIL_HEADING)
        if marker and contents.startswith("    [") and len(contents.splitlines()) == 1:
            notes = previous
        atomic_text(self.notes, notes.rstrip("\n") + HANDOFF_MAIL_HEADING + "    " + json.dumps(ids) + "\n")

    def finish(self, native, boundary, status, emit):
        failure, self.diagnostic = self.diagnostic, None
        unavailable = failure is not None and status != "completed"
        if unavailable and failure.authentication and failure.auth_reason:
            # Core owns the one waking notice for native auth failures. Keep
            # the existing cooldown policy, but not the separate quota notice.
            if self.model.backend == "claude":
                # Only the host usage probe can establish an account-wide refusal.
                emit("claude_auth_local", reason="native_claude_auth_local", boundary=boundary)
            elif self.cooldowns:
                self.cooldowns.record(self.model, failure.delay, authentication=True)
            return failure
        marker = self.marker_stamp()
        if marker == self.last_marker:
            marker = None
        if not unavailable and not (status == "completed" and marker):
            return
        kind = "quota_limit" if unavailable else "seat_handoff"
        values = {}
        worker_handoff = kind == "seat_handoff" and self.name not in (None, "lead", "concierge")
        if worker_handoff and self.state:
            try:
                self.record_unread_mail()
            except (OSError, sqlite3.Error, ValueError):
                values["notes_status"] = "unread_mail_snapshot_unavailable"
        if unavailable and self.cooldowns:
            values["cooldown_until"] = self.cooldowns.record(
                self.model, failure.delay, authentication=failure.account_wide)
        cooldowns = self.cooldowns.snapshot() if self.cooldowns else {}
        # The native generation's actual model is its primary. A default chain
        # can start at a different model (e.g. Opus for a Sonnet generation).
        chain = (self.model, *(model for model in self.chain if model != self.model))
        selection = select_models(chain, cooldowns, Path(self.state or self.notes.parent),
                                  exclude=(self.model,))
        fallback = (str(self.requested) if self.requested and not unavailable else
                    str(selection.eligible[0]) if selection.eligible else None)
        values["failover_reason"] = selection.reason
        if self.cooldowns and self.name not in (None, "lead", "concierge") and (unavailable or self.notes.is_file()):
            mail_id = "seat-handoff-" + hashlib.sha256(f"{native}/{boundary}/{kind}".encode()).hexdigest()
            detail = failure.label.capitalize() if unavailable else "Handoff ready"
            lines = [f"[{self.name}] {detail} on {self.model}."]
            if fallback:
                lines.append(f"Recommended next model {fallback}.")
            if unavailable:
                if not fallback and values.get("cooldown_until", 0) > time.time():
                    lines.append("The current model is on cooldown.")
                if self.model.backend == "claude":
                    lines.append("This generation can resume in place when its cooldown expires; no close is required.")
                else:
                    lines.append(f"To reuse this name, wait for `crew close {self.name}` to succeed before spawning.")
            else:
                lines.append("Core can continue this assignment in a fresh generation when actionable mail is waiting.")
            lines.append(f"Original brief {self.brief or 'unavailable'}. Handoff notes {self.notes}.")
            text = "\n".join(lines)
            values["notice"] = {"id": mail_id, "text": text}
        emit(kind, reason="native_" + kind, boundary=boundary, backend=self.model.backend, model=self.model.name,
             recommended=fallback, marker_stamp=marker, **self.metadata(), **values)
        if worker_handoff:
            self.handoff_ready = True
        if marker and self.marker_stamp() == marker:
            self.last_marker = marker
            self.marker.unlink(missing_ok=True)
        if "notice" in values:
            self.notices.put(values["notice"])

    def deliver(self, history, native):
        for event in history:
            if event.get("native_id") == native and event.get("marker_stamp"):
                self.last_marker = event["marker_stamp"]
                if event.get("kind") == "seat_handoff" and self.name not in (None, "lead", "concierge"):
                    self.handoff_ready = True
        if not self.cooldowns or not self.name or self.name in {"lead", "concierge"}:
            return
        for event in history:
            if event.get("native_id") == native and event.get("notice"):
                self.notices.put(event["notice"])
        threading.Thread(target=self.send_notices, daemon=True).start()

    def send_notices(self):
        sent = read_json(self.sent_path)
        while not self.stop.is_set():
            try:
                mail = self.notices.get(timeout=1)
            except queue.Empty:
                continue
            if mail["id"] in sent:
                continue
            if notify(self.environment, self.parent, mail["text"], mail["id"]):
                sent[mail["id"]] = True
                write_json(self.sent_path, sent)
            elif not self.stop.wait(10):
                self.notices.put(mail)


def holder_process_identity():
    # Linux /proc stat field 22 is the process start tick, independent of PID reuse.
    # The comm field may contain spaces or parentheses.
    try:
        ticks = int(Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[19])
        boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    except (OSError, ValueError, IndexError):
        ticks, boot = None, None
    return {"pid": os.getpid(), "process_start_ticks": ticks, "boot_id": boot}


class HolderObservation:
    """Best-effort, private read-side evidence; never controls delivery or routing."""
    def __init__(self, home, interval, *, started=None):
        self.path = home / "holder-observation.json"
        self.interval = max(1.0, min(15.0, interval))
        self.lock = threading.Lock()
        self.done = threading.Event()
        self.started = time.time() if started is None else started
        self.identity = holder_process_identity()
        self.state, self.since = "idle", time.time()
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.publish()
        self.thread.start()

    def publish(self):
        try:
            write_json(self.path, {"version": 1, "state": self.state, "since": self.since,
                                   "started": self.started, **self.identity,
                                   "heartbeat": time.time(), "interval_seconds": self.interval})
        except OSError:
            pass  # Telemetry failure cannot abort an input or mail transition.

    def loop(self):
        while not self.done.wait(self.interval):
            with self.lock:
                self.publish()

    def set(self, state, *, confirm=False):
        with self.lock:
            if confirm and self.state != "dispatch":
                return
            if self.state != state:
                self.state, self.since = state, time.time()
                self.publish()

    def close(self):
        self.done.set()
        self.thread.join()
        self.set("stopped")


class SeatRunner:
    def __init__(self, role, *, name=None, cwd=WORKSPACE, home=None, primary=None, account=False, parent=None):
        self.role = role
        self.account = account
        self.meter_failed = False
        self.name = name or role
        self.state = Path(os.environ.get("CREW_STATE", DEFAULT_STATE)).resolve()
        self.worker = role.startswith("worker:")
        prefix = "CREW_" + ("WORKER" if self.worker else role.upper())
        self.spawn_primary = primary
        self.started = time.time()
        self.chain, self.primary = (), None
        self.mode, self.effort, self.revision, self.policy_error = "auto", None, None, None
        self.policy_read_failed = False
        default_home = {"lead": "lead-agy", "concierge": "concierge-claude"}.get(role)
        self.home = Path(home or os.environ.get(prefix + "_HOME", self.state / (default_home or self.name))).resolve()
        self.home.mkdir(mode=0o700, parents=True, exist_ok=True)
        notes = self.home / "handoff-notes.md" if self.worker else self.state / f"{role}-notes.md"
        self.notes = Path(os.environ.get(prefix + "_NOTES_PATH", notes)).resolve()
        self.owner_direction = self.state / crew_lead.OWNER_DIRECTION_FILE
        self.marker = self.home / "handoff-ready"
        self.cwd = cwd
        self.poll = max(.01, float(os.environ.get(prefix + "_POLL_SEC", {"lead": 15, "concierge": 2}.get(role, 2))))
        self.timeout = environment_int("CREW_SEAT_TURN_TIMEOUT_SEC", {"lead": 2700, "concierge": 1800}.get(role, 3600))
        self.soft = 0 if role == "lead" else max(0, environment_int(prefix + "_SOFT_REFRESH_TOKENS", 0))
        self.hard = 0 if role == "lead" else max(0, environment_int(prefix + "_REFRESH_TOKENS", 0))
        self.maximum = max(0, environment_int(prefix + "_CONTEXT_MAX_TOKENS", self.hard))
        if parent is None:
            parent = "concierge" if role == "lead" else "lead"
        self.environment = {
            "HOME": "/home/agent", "USER": "agent", "LOGNAME": "agent", "LANG": "C.UTF-8", "TERM": "xterm-256color",
            "PATH": "/home/agent/.local/bin:/home/agent/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
            "CREW_NAME": self.name, "CREW_PARENT": parent,
            "CREW_STATE": str(self.state), "CREW_NOTES_PATH": str(self.notes), "CREW_HANDOFF_MARKER": str(self.marker),
        }
        if role == "concierge":
            self.environment["CREW_CONCIERGE_HOLDER"] = "1"
        for key in ("CREW_SEAT_CREW_BIN", "CREW_EXECUTABLE"):
            if key in os.environ:
                self.environment[key] = os.environ[key]
        self.cooldowns = Cooldowns(self.state)
        self.model_state = self.home / "model-state.json"
        self.saved = read_json(self.model_state)
        # The older rotation_session field meant merely "offered", not success.
        self.rotation_session = self.saved.get("rotation_notes_session")
        self.last_quota = self.saved.get("last_quota")
        self.pending_quota = self.saved.get("pending_quota")
        self.failover_reason = self.saved.get("failover_reason")
        self.apply_policy(announce=False, initial=True)
        self.current = next((model for model in self.chain if str(model) == self.saved.get("active")), None)
        self.waiting = self.saved.get("waiting", False)
        self.outbox = self.saved.get("outbox", [])
        self.retry_notice = 0
        self.agent = None
        self.holder_observation = None
        self.last_turn_result = None
        self.failures = self.stuck = 0
        self.alerted = 0
        self.stuck_mail = None
        self.warned = (0, 0)

    def binary(self, backend):
        if backend == "claude-api":
            return os.environ.get("CREW_SEAT_CLAUDE_BIN", str(CLAUDE_RUNTIME))
        lead_agy = os.environ.get("CREW_LEAD_AGY_BIN") if self.role == "lead" and backend == "agy" else None
        return lead_agy or os.environ.get(f"CREW_SEAT_{backend.upper()}_BIN", str(LOCAL_BIN / backend))

    def log(self, text):
        line = time.strftime("%Y-%m-%dT%H:%M:%S%z ") + text + "\n"
        output_line(self.home / "holder.log", line)

    def handoff_log(self, text):
        self.log(text)
        output_line(self.home / "transcript.log", "\n[seat] " + text + "\n")

    def tell(self, text):
        if not self.send_notice(text, "seat-notice-" + uuid.uuid4().hex):
            self.log("crew notification failed")

    def send_notice(self, text, identity):
        return notify(self.environment, self.environment["CREW_PARENT"], f"[{self.name}] {text}", identity)

    def flush_notices(self):
        if not self.outbox or time.monotonic() < self.retry_notice:
            return
        note = self.outbox[0]
        if self.send_notice(note["text"], note["id"]):
            self.outbox.pop(0)
            self.persist()
        else:
            self.retry_notice = time.monotonic() + 10
            self.log("crew notification failed")

    @contextlib.contextmanager
    def owner(self):
        with (self.home / "holder.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.holder_observation = HolderObservation(self.home, self.poll, started=self.started)
            try:
                if self.pending_quota:
                    self.settle_cooldown()
                yield
            finally:
                if self.holder_observation is not None:
                    self.holder_observation.close()
                    self.holder_observation = None
                self.stop()

    def observe_holder(self, state, *, confirm=False):
        if self.holder_observation is not None:
            self.holder_observation.set(state, confirm=confirm)

    def store(self, sql, *params):
        with contextlib.closing(sqlite3.connect(self.state.joinpath("crew.db").as_uri() + "?mode=ro",
                                                uri=True, timeout=5)) as connection:
            return connection.execute(sql, params).fetchone()

    def meter_write(self, sql, params):
        # Telemetry is isolated from mail, wakes and receipt state. A storage
        # failure must never replay provider input.
        try:
            with contextlib.closing(sqlite3.connect(self.state.joinpath("crew.db").as_uri() + "?mode=rw",
                                                    uri=True, timeout=.25)) as connection, connection:
                connection.execute("BEGIN IMMEDIATE")
                active = connection.execute(
                    "SELECT 1 FROM meta WHERE key='writer-fence' AND json_extract(value,'$.active')=1"
                ).fetchone()
                if active:
                    return False
                connection.execute(sql, params)
            self.meter_failed = False
            return True
        except sqlite3.Error:
            if not self.meter_failed:
                self.log("fuel observation could not be persisted")
            self.meter_failed = True
            return False

    def meter_input(self, backend, phase):
        identity = uuid.uuid4().hex
        if self.meter_write(
            "INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause) VALUES(?,?,?,?,?)",
            (identity, time.time_ns() // 1_000_000, self.name, backend, phase),
        ):
            return identity
        return None

    def meter_readback(self, identity, model, session, event, result, observed):
        backend = model.backend
        # Retain only structured usage fields, never a prompt or response.
        event_type = event.get("type")
        if backend == "agy":
            if result is None and (event.get("step_update") or {}).get("step_type") != "agent_response":
                return False
            turn = (result or {}).get("turn_id")
            fields = ("input_tokens", "output_tokens", "cache_read_tokens")
        elif backend in CLAUDE_BACKENDS:
            if result is None and (event_type != "assistant" or event.get("parent_tool_use_id")):
                return False
            turn = event.get("uuid") if result is not None else None
            fields = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
        else:
            if result is None and event_type != "turn.started":
                return False
            turn = event.get("turn_id")
            fields = ("input_tokens", "output_tokens")
        count = (result or {}).get("usage")
        evidence = None
        if result is not None and not observed and not BACKENDS[backend].ok(result) and not count:
            return False
        if isinstance(count, dict):
            usage = {key: count[key] for key in fields if type(count.get(key)) is int and count[key] >= 0}
            if backend == "agy":
                evidence = {"event": "result", "result": {"status": result.get("status"), "usage": usage}}
            elif backend == "claude-api":
                evidence = claude_api_usage(result, model.name)
            else:
                evidence = {"type": event_type, "usage": usage}
        return self.meter_write(
            "UPDATE fuel_invocations SET observed=1, session_id=?, turn_id=?, usage=? WHERE id=?",
            (session if isinstance(session, str) else None,
             turn if isinstance(session, str) and isinstance(turn, str) else None,
             json.dumps(evidence) if evidence is not None else None, identity),
        )

    def unread(self):
        try:
            return self.store(UNREAD, self.name)
        except sqlite3.Error:
            return None

    def reset_stuck(self):
        self.stuck = 0
        self.stuck_mail = None
        self.warned = (self.warned[0], 0)

    def still_unread(self, mail_id):
        try:
            return self.store(STILL_UNREAD, self.name, mail_id) is not None
        except sqlite3.Error:
            # Missing evidence is not proof that the row stayed eligible.
            return False

    def record_wake(self, mail_id):
        if not self.still_unread(mail_id):
            self.reset_stuck()
        else:
            if self.stuck_mail != mail_id:
                self.reset_stuck()
                self.stuck_mail = mail_id
            self.stuck += 1

    def warn_stuck(self):
        failures, stuck = self.warned
        # Reset the episode's high-water marks after progress. A persistent
        # count must not generate an hourly warning while the holder is idle.
        self.warned = (min(failures, self.failures), min(stuck, self.stuck))
        if ((self.failures >= 3 and self.failures > self.warned[0])
                or (self.stuck >= 3 and self.stuck > self.warned[1])) and time.time() - self.alerted > 3600:
            self.alerted = time.time()
            self.warned = (self.failures, self.stuck)
            self.tell(f"{self.current} has {self.failures} failed turns and {self.stuck} turns that left "
                      f"the same mail unread. See {self.home}/holder.log and transcript.log.")

    def held(self):
        try:
            return bool(self.store("SELECT 1 FROM meta WHERE key='hold' AND value='1'"))
        except sqlite3.Error:
            return True

    def persist(self, reset_context=False):
        if self.agent:
            context, turn = self.agent.context, self.agent.turns
            window = self.agent.window
            context_seen = self.agent.context_seen
        elif not reset_context:
            context, turn = self.saved.get("context_tokens", 0), self.saved.get("turn", 0)
            window = self.saved.get("context_window", 0)
            context_seen = self.saved.get("context_seen", False)
        else:
            context, turn = 0, 0
            window, context_seen = 0, False
        codex = self.current is not None and self.current.backend == "codex"
        self.saved = {"active": str(self.current) if self.current else None, "primary": str(self.primary),
                      "mode": self.mode, "policy_revision": self.revision, "policy_error": self.policy_error,
                      "effort": self.effort if codex else None,
                      "waiting": self.waiting, "failover_reason": self.failover_reason,
                      "last_quota": self.last_quota, "outbox": self.outbox,
                      "pending_quota": self.pending_quota,
                      "context_tokens": context, "turn": turn}
        if self.role == "lead":
            self.saved.update(rotation_notes_session=self.rotation_session,
                              context_window=window, context_seen=context_seen)
        write_json(self.model_state, self.saved)

    def stop(self):
        if self.agent:
            self.agent.stop()
            self.agent = None

    def clear_session(self):
        self.stop()
        self.rotation_session = None
        for backend in BACKENDS.values():
            (self.home / backend.session_file).unlink(missing_ok=True)

    def rotate(self, reason):
        self.clear_session()
        self.persist(reset_context=True)
        self.marker.unlink(missing_ok=True)
        self.handoff_log(reason)

    def select(self, available, earliest, reason=None):
        previous = self.current
        was_waiting = self.waiting
        reason_changed = self.failover_reason != reason
        self.failover_reason = reason
        if previous == available and bool(was_waiting) == bool(earliest):
            if reason_changed or was_waiting and was_waiting != earliest:
                self.waiting = earliest
                self.persist()
            return
        legacy = not self.saved and not self.worker and available == self.primary and str(available) == CHAINS[self.role][0]
        kept = self.keeps_conversation(previous, available)
        if kept:
            self.stop()
            self.saved["context_window"] = 0
        elif not legacy:
            self.clear_session()
        self.current, self.waiting = available, earliest
        self.failures = 0
        self.reset_stuck()
        self.warned = (0, 0)
        origin = previous or self.primary
        if available is None:
            detail = reason or f"Waiting on primary cooldown until {earliest:.3f}."
        elif origin != available or was_waiting:
            action = "returned to primary" if available == self.primary else "switched"
            how = "same conversation" if kept else f"Notes {self.notes}"
            detail = f"{action} {origin} → {available} ({self.mode} policy). {how}."
        else:
            self.persist(reset_context=not legacy)
            return
        self.outbox.append({"text": detail, "id": "seat-notice-" + uuid.uuid4().hex})
        self.persist(reset_context=not kept)
        if previous:
            self.marker.unlink(missing_ok=True)
        self.handoff_log(detail)
        self.flush_notices()

    def apply_policy(self, announce=True, *, initial=False):
        """Adopt a new Core policy revision. Runs only between turns."""
        try:
            policy = read_policy(self.state, self.name)
        except PolicyReadError as error:
            if initial:
                raise
            # A failed read must not reset a previously applied pin to auto.
            if not self.policy_read_failed or self.policy_error != str(error):
                self.policy_read_failed, self.policy_error = True, str(error)
                self.log(self.policy_error)
                if announce:
                    self.persist()
            return False
        revision = policy.get("revision", 0) if isinstance(policy.get("revision", 0), int) else 0
        if revision == self.revision and not self.policy_read_failed and not initial:
            return False
        self.policy_read_failed = False
        self.revision = revision
        try:
            chain = validated_policy(self.role, self.spawn_primary, policy)
        except (KeyError, TypeError, ValueError) as error:
            if initial:
                if self.worker:
                    raise
                # Long-lived lead/concierge preserve the existing invalid-policy
                # refusal behavior; a new detached worker has no prior authority.
                self.chain = model_chain(self.role, self.spawn_primary)
                self.primary = self.chain[0]
            self.policy_error = str(error)[:200]
            self.log(f"model policy revision {revision} refused ({self.policy_error})")
            if announce:
                self.persist()
            return False
        self.chain, self.primary, self.policy_error = chain, chain[0], None
        self.mode, self.effort = policy.get("mode", "auto"), policy.get("effort")
        self.log(f"model policy revision {revision}: {self.mode} {' > '.join(map(str, chain))}")
        if announce:
            self.persist()
        return True

    def keeps_conversation(self, previous, model):
        # Claude Code and Codex resume a saved conversation under a different model.
        return (previous is not None and model is not None
                and (previous.backend == model.backend == "codex"
                     or previous.backend in CLAUDE_BACKENDS and model.backend in CLAUDE_BACKENDS))

    def ready(self, allow_return=True):
        self.flush_notices()
        changed = self.apply_policy()
        handoff = None
        while True:
            now = time.time()
            cooldowns = self.cooldowns.snapshot()
            selection = select_models(self.chain, cooldowns, self.state, now=now)
            available = selection.eligible
            if not available:
                self.observe_holder("waiting")
                self.select(None, selection.waiting_until, selection.reason)
                delay = selection.waiting_until - time.time()
                return max(.01, min(delay, self.poll, 10 if self.outbox else self.poll))
            self.observe_holder("idle")
            target = available[0]
            returning = self.current in available and self.current != target and target == self.primary
            if self.current in available and not (returning and (changed or allow_return)):
                reason = selection.reason
                if returning:
                    reason = f"primary {self.primary} available; return pending at next turn"
                self.select(self.current, None, reason)
                return 0
            if (handoff is None and self.current is not None
                    and Cooldowns.until(cooldowns, self.current) <= now
                    and self.current not in selection.fuel_blocked
                    and not self.keeps_conversation(self.current, target)):
                if not allow_return:
                    return self.poll
                phase = "primary handoff" if returning and not changed else "model switch handoff"
                handoff = (phase, self.policy_handoff(phase))
                # The handoff or another seat may have cooled the proposed target.
                continue
            if handoff is not None and not handoff[1]:
                self.handoff_log(f"{handoff[0]} on {self.current} did not finish. "
                                 f"Proceeding to {target} with existing notes.")
            self.select(target, None, selection.reason)
            return 0

    def open_agent(self):
        if self.agent is None:
            backend = BACKENDS[self.current.backend]
            saved = self.home / backend.session_file
            identity = saved.read_text().strip() if saved.exists() else None
            self.agent = backend(self, self.current, identity)
            if identity:
                self.agent.context = self.saved.get("context_tokens", 0)
                self.agent.turns = self.saved.get("turn", 0)
                self.agent.window = self.saved.get("context_window", 0) or self.agent.window
                self.agent.context_seen = self.saved.get("context_seen", self.agent.context > 0)
        return self.agent

    def prompt(self, text):
        agent = self.agent
        window = agent.window if self.role == "lead" else self.maximum
        line = telemetry(self.current, agent.context, window, agent.turns + 1)
        if self.soft > 0 and agent.context >= self.soft:
            line += "\n" + handoff_nudge(self.notes, self.marker)
        return text + "\n\n" + line

    def fresh(self, text):
        parts = [text]
        if self.role in ("lead", "concierge") and self.owner_direction.is_file():
            read_error = False
            try:
                owner_block = crew_lead.format_owner_direction(self.owner_direction)
            except OSError:
                self.log("owner direction could not be read")
                owner_block = None
                read_error = True
            if owner_block is not None and owner_block not in text:
                parts.append(owner_block)
            if owner_block is not None or read_error:
                parts.append(
                    f"Before acting, read and prioritize the canonical standing owner direction at "
                    f"{self.owner_direction} first; it overrides any conflicting or stale line in "
                    f"{self.notes} or other handoff notes."
                )
        if self.notes.is_file():
            parts.append(f"Before acting, read the current handoff notes at {self.notes}.")
        return "\n\n".join(parts)

    def refresh(self):
        if self.role in ("lead", "concierge"):
            return (f"[crew] REFRESH: keep active state and the next step in {self.notes} (at most 80 lines), "
                    f"and keep standing owner decisions in {self.owner_direction} (replacing affected entries "
                    "rather than leaving competing lines). Then end the turn so the next session can continue.")
        return (f"[crew] REFRESH: update {self.notes} with current state and the next step (at most 80 lines). "
                "Then end the turn so the next session can continue.")

    def settle_cooldown(self):
        claim = self.pending_quota
        authentication = claim.get("authentication", False)
        billing = claim.get("billing", False)
        until = self.cooldowns.record_until(claim["model"], claim["until"], authentication=authentication or billing)
        self.clear_session()
        if not authentication:
            self.last_quota = {"model": claim["model"], "until": until}
        self.pending_quota = None
        self.persist(reset_context=True)
        reason = ProviderFailure(authentication, 0, billing).label
        self.handoff_log(f"{claim['phase']} {reason} on {claim['model']} until {int(until)}")

    def turn(self, text, phase):
        agent = self.open_agent()
        prompt = self.prompt(text)
        observation = None
        if self.role == "lead":
            previous = agent.context if agent.context_seen else None
            observation = crew_lead.TurnUsage(self.current, phase, prompt, previous, agent.turns + 1)
        result = None
        self.observe_holder("dispatch")
        try:
            result = agent.turn(prompt, phase, observation)
            self.last_turn_result = result
        finally:
            self.observe_holder("idle")
            if observation is not None:
                status = "success" if agent.ok(result) else "incomplete"
                data = observation.record(agent.identity, agent.context, agent.window, status)
                try:
                    output_line(self.home / "context-turns.ndjson", json.dumps(data) + "\n")
                except OSError:
                    self.log("lead turn observation could not be persisted")
        failure = agent.diagnostic
        if failure is not None:
            self.pending_quota = {"model": str(self.current), "until": time.time() + failure.delay,
                                  "phase": phase, "authentication": failure.authentication, "billing": failure.billing}
            self.persist()
            self.settle_cooldown()
            return "unavailable", result
        if agent.ok(result):
            if agent.identity:
                atomic_text(self.home / agent.session_file, agent.identity + "\n")
            self.persist()
            self.failures = 0
            self.warned = (0, self.warned[1])
            return "success", result
        self.failures += 1
        detail = (result or {}).get("subtype") if self.current.backend == "claude-api" else failure_text(result)
        self.log(f"{phase} failed on {self.current} ({str(detail)[:500]})")
        if agent.missing(result):
            self.clear_session()
            self.persist(reset_context=True)
        else:
            self.stop()
        return "failed", result

    def policy_handoff(self, phase):
        """Ask the outgoing conversation for notes before a model without shared history takes over."""
        if self.marker.exists() or not self.open_agent().identity:
            return True
        outcome, _ = self.turn(self.refresh(), phase)
        return outcome == "success"

    def finish_turn(self, hard=True):
        quiet_rotation_pending = self.rotation_session is not None and self.rotation_session == self.agent.identity
        if self.marker.exists() and not quiet_rotation_pending:
            self.rotate("self-initiated handoff refresh")
            return "rotated"
        if hard and self.hard > 0 and self.agent.context >= self.hard:
            outcome, _ = self.turn(self.refresh(), "hard handoff")
            if outcome == "success":
                self.rotate("conversation refreshed")
                return "rotated"
            return outcome
        return "success"

    def quiet_lead_rotation(self):
        agent = self.open_agent()
        if self.role != "lead" or not agent.identity:
            return False
        offered = self.rotation_session == agent.identity
        if not offered and (not agent.context_seen or not agent.window
                            or agent.context * crew_lead.ROTATE_WINDOW_DIVISOR < agent.window):
            return False
        try:
            if self.store(UNREAD, self.name) is not None:
                return False
        except sqlite3.Error:
            return False
        if not offered:
            identity = agent.identity
            had_marker = self.marker.exists()
            outcome, _ = self.turn("[crew] ROTATE SOON. " + self.refresh(), "rotation notes")
            if outcome != "success" or self.agent is None or self.agent.identity != identity:
                # A marker emitted during an incomplete notes turn is not proof.
                if not had_marker:
                    self.marker.unlink(missing_ok=True)
                return False
            self.rotation_session = identity
            self.persist()
            return True
        self.rotate("quiet lead conversation refresh")
        return True

    def holder(self):
        with self.owner():
            while True:
                held = self.held()
                wait = self.ready(allow_return=not held)
                if wait:
                    time.sleep(wait)
                    continue
                if held:
                    time.sleep(self.poll)
                    continue
                before = self.unread()
                if before is None or before[0] != self.stuck_mail:
                    self.reset_stuck()
                if self.open_agent().identity is None:
                    bootstrap = (self.home / "bootstrap.md").read_text()
                    if self.role == "lead":
                        try:
                            bootstrap = crew_lead.seed(
                                self.state / "crew.db", self.notes, bootstrap, self.owner_direction,
                                workspace=self.cwd,
                            )
                        except (OSError, sqlite3.Error):
                            self.log("lead conversation seed could not be read")
                            time.sleep(self.poll)
                            continue
                    else:
                        bootstrap = self.fresh(bootstrap)
                    result, _ = self.turn(bootstrap, "bootstrap")
                    if result == "success":
                        if self.agent.identity or self.marker.exists():
                            result = self.finish_turn(hard=False)
                        else:
                            self.failures += 1
                            self.log(f"bootstrap returned no session ID on {self.current}")
                            self.stop()
                    if result in ("unavailable", "rotated"):
                        continue
                elif before:
                    result, _ = self.turn(WAKE[self.role], "wake")
                    if result == "success":
                        result = self.finish_turn()
                        self.record_wake(before[0])
                    if result in ("unavailable", "rotated"):
                        continue
                elif self.role == "lead" and self.quiet_lead_rotation():
                    continue
                if self.stuck_mail and not self.still_unread(self.stuck_mail):
                    self.reset_stuck()
                self.warn_stuck()
                scale = 4 if self.role == "lead" else 10
                wait = min(600, self.poll * (1 + scale * self.failures + 2 * scale * self.stuck))
                primary = self.cooldowns.until(self.cooldowns.snapshot(), self.primary)
                if self.current != self.primary and primary > time.time():
                    wait = min(wait, max(.01, primary - time.time()))
                time.sleep(wait)

    def once(self, text):
        while True:
            cooldowns = self.cooldowns.snapshot()
            now = time.time()
            selection = select_models(self.chain, cooldowns, self.state, now=now)
            model = selection.eligible[0] if selection.eligible else None
            if model is None:
                time.sleep(max(.01, min(selection.waiting_until - now, self.poll)))
                continue
            agent = BACKENDS[model.backend](self, model)
            try:
                result = agent.turn(text)
            finally:
                agent.stop()
            failure = agent.diagnostic
            if failure is not None:
                until = self.cooldowns.record(model, failure.delay, authentication=failure.account_wide)
                self.handoff_log(f"one-shot {failure.label} on {model} until {int(until)}")
                continue
            if self.role == "concierge" and model.backend in CLAUDE_BACKENDS:
                result_text = json.dumps({key: result.get(key) for key in ("subtype", "is_error", "result")},
                                         ensure_ascii=False)[:500] if result else "None"
            else:
                result_text = json.dumps(result, ensure_ascii=False, indent=1)
            print(result_text)
            return 0 if agent.ok(result) else 1

    def worker_task(self, brief, *, initialized=None):
        prompt = brief.read_text()
        with self.owner():
            if initialized is not None:
                initialized()
            while True:
                wait = self.ready()
                if wait:
                    time.sleep(wait)
                    continue
                outcome, result = self.turn(self.fresh(prompt), "worker")
                if outcome == "success":
                    outcome = self.finish_turn()
                    if outcome not in ("success", "rotated"):
                        result = self.last_turn_result
                if outcome == "rotated":
                    prompt = (f"Continue your assignment from the handoff notes. "
                              f"The original brief is at {brief}.")
                elif outcome == "unavailable":
                    prompt = (f"Continue the unfinished parts of the assignment at {brief}. "
                              "Check current project state before repeating any external action.\n\n"
                              + brief.read_text())
                else:
                    return (outcome == "success", result)


class HolderStopped(SystemExit):
    def __init__(self, number):
        super().__init__(0)
        self.number = number


def install_signals():
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)

    def stopped(number, _frame):
        raise HolderStopped(number)

    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, stopped)


def holder_import_check(directory):
    """Read back actual holder imports without opening state or a provider."""
    names = ("crew_seat", "crew_lead", "crew_fuel", "crew_claude_usage")
    paths = {name: str(Path(sys.modules[name].__file__).resolve(strict=True)) for name in names}
    if any(Path(path) != directory / (name + ".py") for name, path in paths.items()):
        raise SystemExit("Crew holder imported modules outside its release")
    print(json.dumps(paths, sort_keys=True))
    return 0


def holder_main(role, *, account=False):
    install_signals()
    seat = SeatRunner(role, account=account)
    if sys.argv[1:2] == ["--once"]:
        return seat.once(" ".join(sys.argv[2:]))
    return seat.holder()


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] != "claude-api-key":
        raise SystemExit(2)
    try:
        print(read_claude_api_key(Path(sys.argv[2])))
    except OSError as error:
        raise SystemExit(str(error)) from None
