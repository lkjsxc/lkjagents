"""Read local fuel evidence for automatic seat failover; never refresh a provider."""
from contextlib import closing
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
import json
import math
import os
from pathlib import Path
import sqlite3

from crew_claude_usage import MAX_SAMPLE_AGE

CEILING_ENV = "CREW_SEAT_FAILOVER_CEILING_PCT"
MONITORED = ("claude", "claude-api")


def ceiling_percent():
    try:
        value = Decimal(os.environ.get(CEILING_ENV, "90"))
        if value.is_finite() and 0 <= value <= 100:
            return value
    except InvalidOperation:
        pass
    # A typo must not silently disable the ceiling.
    return Decimal(90)


def number(value):
    try:
        return type(value) in (int, float) and math.isfinite(value) and value >= 0
    except OverflowError:
        return False


def fresh(observed, now):
    return number(observed) and 0 <= now - observed < MAX_SAMPLE_AGE


def model_tier(model):
    """Relative model classes, not dollar prices across independent providers."""
    parts = model.name.split("-")
    if "sonnet" in parts or "sol" in parts:
        return 0
    if any(part in parts for part in ("neon", "opus", "astra")):
        return 1
    if "mythos" in parts:
        return 2
    # Unknown models cannot claim to be cheaper than a known primary.
    return 3


class Fuel:
    """Use the most conservative fresh evidence, including Core's live Store.

    JSON exports are optional. A missing or stale export does not invalidate a
    current Store observation. If no usable evidence exists, the monitored
    provider is unavailable for automatic fallback, never assumed empty.
    """
    def __init__(self, state, now):
        self.now = now
        self.ceiling = ceiling_percent()
        self.samples = {backend: [] for backend in MONITORED}
        self.limits = {}
        state = Path(state).resolve()
        self.read_store(state)
        for name in ("limits.json", "pace.json", "claude-usage.json"):
            path = state / name
            try:
                with path.open("rb") as source:
                    observed = os.fstat(source.fileno()).st_mtime
                    raw = source.read(64 * 1024 + 1)
                value = json.loads(raw) if len(raw) <= 64 * 1024 else None
                if not isinstance(value, dict):
                    raise ValueError
            except FileNotFoundError:
                continue
            except (OSError, ValueError, UnicodeError):
                for backend in MONITORED:
                    self.samples[backend].append((None, "invalid usage", name))
                continue
            self.read_snapshot(value, observed, name)

    def read_store(self, state):
        try:
            with closing(sqlite3.connect((state / "crew.db").as_uri() + "?mode=ro",
                                         uri=True, timeout=.25)) as connection:
                connection.execute("BEGIN")
                try:
                    row = connection.execute(
                        "SELECT value FROM meta WHERE key='snapshot:claude-usage.json'").fetchone()
                    if row:
                        value = json.loads(row[0])
                        if not isinstance(value, dict):
                            raise ValueError
                        self.read_snapshot(value, None, "crew.db")
                except (sqlite3.Error, ValueError, TypeError):
                    self.samples["claude"].append((None, "invalid usage", "crew.db"))
                try:
                    row = connection.execute(
                        "SELECT value FROM meta WHERE key='snapshot:claude-limits.json'").fetchone()
                    if row:
                        self.read_limits(json.loads(row[0]), "crew.db")
                except (sqlite3.Error, ValueError, TypeError):
                    pass
                try:
                    now = datetime.fromtimestamp(self.now, timezone.utc)
                    start = now.replace(day=1, hour=0, minute=0, second=0, microsecond=0)
                    # Same UTC month and observed-invocation basis as crew limits.
                    cost, measured, turns = connection.execute("""
                        SELECT coalesce(sum(cost),0.0), count(cost), count(*) FROM (
                          SELECT CASE WHEN json_valid(usage) THEN
                            CASE WHEN json_type(usage,'$.estimated_cost_usd') IN ('integer','real')
                              AND json_extract(usage,'$.estimated_cost_usd') >= 0
                            THEN json_extract(usage,'$.estimated_cost_usd') END END AS cost
                          FROM fuel_invocations WHERE provider='claude-api' AND observed=1
                            AND at_ms BETWEEN ? AND ?)
                        """, (int(start.timestamp() * 1000), int(self.now * 1000))).fetchone()
                    self.read_snapshot({"claude_api": {
                        "estimated_spend_usd": cost, "reference_credit_usd": 100,
                        "month_utc": now.strftime("%Y-%m"),
                        "measured_turns": measured, "observed_turns": turns}},
                        self.now, "crew.db")
                except sqlite3.Error:
                    self.samples["claude-api"].append((None, "unavailable usage", "crew.db"))
        except sqlite3.Error:
            pass

    def read_limits(self, limits, source):
        if not isinstance(limits, dict):
            return
        for bucket in ("session", "5-hour", "weekly", "opus", "mythos", "fable"):
            row = limits.get(bucket)
            until = row.get("until") if isinstance(row, dict) else None
            if number(until) and until > self.now:
                self.limits[bucket] = (until, source)

    def read_snapshot(self, value, observed, source):
        self.read_limits(value.get("limits", value), source)
        usage = value.get("usage")
        if not isinstance(usage, dict):
            usage = value
        if isinstance(usage, dict) and "buckets" in usage:
            buckets = usage.get("buckets")
            weekly = buckets.get("weekly") if isinstance(buckets, dict) else None
            used = weekly.get("used") if isinstance(weekly, dict) else None
            stamp = usage.get("observed_at", value.get("observed_at", observed))
            issue = None
            if not fresh(stamp, self.now):
                issue = "stale or missing usage timestamp"
            elif not number(used) or used > 100:
                issue = "invalid weekly usage"
            elif weekly.get("status", "current") != "current":
                issue = "non-current weekly usage"
            elif "resets_at" in weekly:
                # Summary exports may omit reset metadata; an explicit null
                # or malformed reset does not certify an active window.
                reset = weekly["resets_at"]
                if not number(reset):
                    issue = "invalid weekly reset"
                elif reset <= self.now:
                    issue = "expired weekly usage"
            self.samples["claude"].append(
                (None if issue else Decimal(str(used)), issue, source))
        api = value.get("claude_api")
        if isinstance(api, dict):
            spend, credit = api.get("estimated_spend_usd"), api.get("reference_credit_usd")
            stamp = api.get("observed_at", value.get("observed_at", observed))
            month = datetime.fromtimestamp(self.now, timezone.utc).strftime("%Y-%m")
            issue = None
            if not fresh(stamp, self.now) or api.get("month_utc", month) != month:
                issue = "stale or missing API usage timestamp"
            elif not number(spend) or not number(credit) or credit == 0:
                issue = "invalid API spend or credit"
            percent = None if issue else Decimal(str(spend)) * 100 / Decimal(str(credit))
            if issue is None and ("measured_turns" in api or "observed_turns" in api):
                measured, turns = api.get("measured_turns"), api.get("observed_turns")
                if (type(measured) is not int or type(turns) is not int
                        or not 0 <= measured == turns):
                    issue = "incomplete API usage"
            # An incomplete estimate is still a lower bound: 97 known dollars
            # cannot become unknown/zero and be overridden by an older $80 export.
            self.samples["claude-api"].append((percent, issue, source))

    def refusal(self, model):
        if model.backend not in MONITORED:
            return None
        if model.backend == "claude":
            buckets = ["session", "5-hour", "weekly"]
            if "opus" in model.name:
                buckets.append("opus")
            elif "mythos" in model.name:
                buckets += ["mythos", "fable"]
            for bucket in buckets:
                if bucket in self.limits:
                    until, source = self.limits[bucket]
                    return f"provider {bucket} cooldown until {until:.3f} ({source})"
        samples = self.samples[model.backend]
        known = [(percent, source) for percent, issue, source in samples if percent is not None]
        if known:
            percent, source = max(known, key=lambda item: item[0])
            if percent > self.ceiling:
                bucket = "weekly usage" if model.backend == "claude" else "monthly API spend"
                return f"{bucket} {float(percent):g}% > {float(self.ceiling):g}% ceiling ({source})"
        incomplete = next((row for row in samples if row[1] == "incomplete API usage"), None)
        if incomplete:
            return f"incomplete API usage ({incomplete[2]}); fuel cannot be verified"
        if any(percent is not None and issue is None for percent, issue, source in samples):
            return None
        issue, source = (samples[-1][1], samples[-1][2]) if samples else ("missing usage", "local state")
        return f"{issue} ({source}); fuel cannot be verified"
