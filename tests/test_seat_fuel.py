"""Automatic fuel admission and ordering using synthetic, local-only evidence."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import sqlite3
import sys
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
from crew_fuel import CEILING_ENV, MAX_SAMPLE_AGE, Fuel, ceiling_percent
from crew_seat import Model, model_chain, select_models

PRIMARY = "agy:gemini-4-neon-high"
CLAUDE = "claude:claude-opus-5-5"
API = "claude-api:claude-opus-5-5"
CHEAPER = "agy:claude-sonnet-5-5-high"


class FuelSelection(unittest.TestCase):
    def setUp(self):
        self.state = Path(self.enterContext(TemporaryDirectory()))
        self.now = time.time()
        self.enterContext(patch.dict(os.environ, {CEILING_ENV: "90"}))

    def snapshot(self, *, weekly=80, spend=80, name="limits.json", **fields):
        value = {"observed_at": self.now, "buckets": {"weekly": {"used": weekly}},
                 "claude_api": {"estimated_spend_usd": spend, "reference_credit_usd": 100}, **fields}
        (self.state / name).write_text(json.dumps(value))
        return value

    def choose(self, *fallbacks, primary=PRIMARY, cooldowns=None, now=None):
        chain = model_chain("lead", policy={
            "mode": "prefer", "model": primary, "chain": list(fallbacks or (CLAUDE, API))})
        return select_models(chain, cooldowns if cooldowns is not None else {primary: self.now + 600},
                             self.state, now=self.now if now is None else now)

    @staticmethod
    def selected(choice):
        return str(choice.eligible[0]) if choice.eligible else None

    def store(self, weekly=80, costs=()):
        db = sqlite3.connect(self.state / "crew.db")
        self.addCleanup(db.close)
        db.executescript("""CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE fuel_invocations(provider TEXT,observed INTEGER,at_ms INTEGER,usage TEXT);""")
        db.execute("INSERT INTO meta VALUES('snapshot:claude-usage.json',?)",
                   (json.dumps({"observed_at": self.now, "buckets": {"weekly": {"used": weekly}}}),))
        db.executemany("INSERT INTO fuel_invocations VALUES(?,?,?,?)", costs)
        db.commit()
        return db

    def test_over_ceiling_waits_on_primary_not_zero_cooldown(self):
        self.snapshot(weekly=96, spend=97.06)
        choice = self.choose()
        self.assertEqual(choice.eligible, ())
        self.assertEqual(choice.waiting_until, self.now + 600)
        self.assertIn("waiting on primary cooldown", choice.reason)
        self.assertIn("weekly usage 96% > 90%", choice.reason)
        self.assertIn("monthly API spend 97.06% > 90%", choice.reason)

    def test_boundary_and_configured_ceiling(self):
        for ceiling, used, allowed in (("90", 90, True), ("90", 90.0001, False),
                                       ("95", 94, True), ("75", 80, False), ("0", 0, True)):
            with self.subTest(ceiling=ceiling, used=used), patch.dict(os.environ, {CEILING_ENV: ceiling}):
                self.snapshot(weekly=used, spend=used)
                self.assertEqual(bool(self.choose().eligible), allowed)
        for value in ("", "nan", "Infinity", "-1", "101", "bad"):
            with self.subTest(value=value), patch.dict(os.environ, {CEILING_ENV: value}):
                self.assertEqual(ceiling_percent(), 90)

    def test_api_ratio_uses_credit_and_exact_decimal_boundary(self):
        for spend, credit, allowed in ((2.7, 3, True), (2.7001, 3, False), (48, 50, False)):
            with self.subTest(spend=spend):
                self.snapshot(weekly=96, claude_api={
                    "estimated_spend_usd": spend, "reference_credit_usd": credit})
                self.assertEqual(self.selected(self.choose()), API if allowed else None)

    def test_missing_telemetry_skips_only_monitored_fallbacks(self):
        choice = self.choose(CLAUDE, API, CHEAPER)
        self.assertEqual(self.selected(choice), CHEAPER)
        self.assertIn("missing usage", choice.reason)
        self.assertEqual(self.choose(CLAUDE, API).eligible, ())

    def test_eligible_subscription_and_api_have_positive_controls(self):
        self.snapshot()
        self.assertEqual(self.selected(self.choose()), CLAUDE)
        self.snapshot(weekly=96, spend=80)
        self.assertEqual(self.selected(self.choose()), API)

    def test_cheaper_or_equal_precedes_more_expensive_without_reordering_ties(self):
        self.snapshot()
        self.assertEqual(self.selected(self.choose(CLAUDE, CHEAPER, primary="agy:claude-sonnet-5-5")), CHEAPER)
        self.assertEqual(self.selected(self.choose("claude:claude-mythos-5-2", CLAUDE, CHEAPER)), CLAUDE)
        # Preference permits a higher tier when no equal/cheaper candidate qualifies.
        self.assertEqual(self.selected(self.choose(CLAUDE, primary="agy:claude-sonnet-5-5")), CLAUDE)

    def test_cooldown_and_subscription_scope_are_independent(self):
        self.snapshot(weekly=96, spend=97.06)
        choice = self.choose(CLAUDE, CHEAPER, "codex:gpt-6.2-sol",
                             cooldowns={PRIMARY: self.now + 600, "agy": self.now + 600})
        self.assertEqual(self.selected(choice), "codex:gpt-6.2-sol")
        self.assertIn(f"{CHEAPER}: cooldown", choice.reason)
        self.assertEqual(self.selected(self.choose(CLAUDE, CHEAPER)), CHEAPER)

    def test_primary_and_pin_are_not_automatic_fuel_admission(self):
        self.snapshot(weekly=96, spend=97.06)
        self.assertEqual(self.selected(self.choose(PRIMARY, primary=CLAUDE, cooldowns={})), CLAUDE)
        pinned = model_chain("lead", policy={"mode": "pin", "model": API})
        self.assertEqual(self.selected(select_models(pinned, {}, self.state, now=self.now)), API)
        waiting = select_models(pinned, {API: self.now + 600}, self.state, now=self.now)
        self.assertEqual(waiting.eligible, ())
        self.assertEqual(waiting.waiting_until, self.now + 600)

    def test_stale_future_invalid_and_expired_samples_fail_closed(self):
        cases = [
            {"observed_at": self.now - MAX_SAMPLE_AGE},
            {"observed_at": self.now + .01},
            {"observed_at": None},
            {"observed_at": 10 ** 400},
            {"buckets": {"weekly": {"used": -1}}},
            {"buckets": {"weekly": {"used": 101}}},
            {"buckets": {"weekly": {"used": True}}},
            {"buckets": {"weekly": {"used": "80"}}},
            {"buckets": {"weekly": {"used": float("nan")}}},
            {"buckets": {"weekly": {"used": float("inf")}}},
            {"buckets": {"weekly": {"used": 10 ** 400}}},
            {"buckets": {"weekly": {"used": 80, "status": "stale"}}},
            {"buckets": {"weekly": {"used": 80, "status": "expired"}}},
            {"buckets": {"weekly": {"used": 80, "resets_at": self.now}}},
            {"buckets": []},
        ]
        for fields in cases:
            with self.subTest(fields=fields):
                self.snapshot(**fields)
                self.assertEqual(self.choose(CLAUDE).eligible, ())
                self.assertIn("fuel cannot be verified", self.choose(CLAUDE).reason)

    def test_api_invalid_credit_month_coverage_and_timestamp_fail_closed(self):
        month = datetime.fromtimestamp(self.now, timezone.utc).strftime("%Y-%m")
        for fields in ({"reference_credit_usd": 0}, {"reference_credit_usd": -1},
                       {"reference_credit_usd": None}, {"estimated_spend_usd": "80"},
                       {"month_utc": "2000-01"}, {"observed_at": self.now - MAX_SAMPLE_AGE},
                       {"measured_turns": 1, "observed_turns": 2},
                       {"estimated_spend_usd": 10 ** 400}, {"reference_credit_usd": 10 ** 400},
                       {"observed_at": 10 ** 400}):
            with self.subTest(fields=fields):
                self.snapshot(claude_api={"estimated_spend_usd": 80, "reference_credit_usd": 100,
                                         "month_utc": month, **fields})
                self.assertEqual(self.choose(API).eligible, ())

    def test_wrapped_usage_raw_pace_and_file_mtime_contract(self):
        value = self.snapshot()
        value["usage"] = {"observed_at": self.now, "buckets": value.pop("buckets")}
        (self.state / "limits.json").write_text(json.dumps(value))
        self.assertEqual(self.selected(self.choose(CLAUDE)), CLAUDE)
        (self.state / "limits.json").unlink()
        self.snapshot(name="pace.json", weekly=96)
        self.assertEqual(self.choose(CLAUDE).eligible, ())
        (self.state / "pace.json").unlink()
        path = self.state / "claude-usage.json"
        path.write_text(json.dumps({"buckets": {"weekly": {"used": 80}}}))
        os.utime(path, (self.now, self.now))
        self.assertEqual(self.selected(self.choose(CLAUDE)), CLAUDE)
        os.utime(path, (self.now - MAX_SAMPLE_AGE, self.now - MAX_SAMPLE_AGE))
        self.assertEqual(self.choose(CLAUDE).eligible, ())

    def test_invalid_or_oversized_files_do_not_crash_or_admit(self):
        for content in ("{", "null", "[]", " " * (64 * 1024 + 1)):
            with self.subTest(content=content[:20]):
                (self.state / "limits.json").write_text(content)
                self.assertEqual(self.choose().eligible, ())

    def test_store_reads_current_month_and_conservative_export_maximum(self):
        now_ms = int(self.now * 1000)
        start = datetime.fromtimestamp(self.now, timezone.utc).replace(
            day=1, hour=0, minute=0, second=0, microsecond=0)
        self.store(weekly=96, costs=[
            ("claude-api", 1, now_ms, '{"estimated_cost_usd":97.06}'),
            ("claude-api", 1, int(start.timestamp() * 1000) - 1, '{"estimated_cost_usd":1000}'),
            ("claude", 1, now_ms, '{"estimated_cost_usd":1000}'),
            ("claude-api", 0, now_ms, '{"estimated_cost_usd":1000}')])
        self.assertEqual(self.choose().eligible, ())
        self.assertIn("97.06%", self.choose().reason)
        self.snapshot(weekly=80, spend=80)
        self.assertEqual(self.choose().eligible, (), "a lower export cannot erase current Store usage")

    def test_relative_state_path_reads_store(self):
        self.store(weekly=96)
        model = Model.parse(CLAUDE, "lead")
        fuel = Fuel(os.path.relpath(self.state), self.now)
        self.assertIn("weekly usage 96% > 90%", fuel.refusal(model))

    def test_null_store_values_do_not_crash_or_certify_subscription(self):
        db = self.store()
        db.execute("UPDATE meta SET value=NULL WHERE key='snapshot:claude-usage.json'")
        db.execute("INSERT INTO meta VALUES('snapshot:claude-limits.json',NULL)")
        db.commit()
        self.assertIn("invalid usage", self.choose(CLAUDE).reason)
        self.assertEqual(self.choose(CLAUDE).eligible, ())
        self.assertEqual(self.selected(self.choose(API)), API)

    def test_weekly_reset_null_is_not_equivalent_to_omission(self):
        for reset, allowed, reason in (({}, True, None),
                                       ({"resets_at": None}, False, "invalid weekly reset"),
                                       ({"resets_at": self.now}, False, "expired weekly usage"),
                                       ({"resets_at": self.now + 600}, True, None)):
            with self.subTest(reset=reset):
                self.snapshot(buckets={"weekly": {"used": 0, **reset}})
                choice = self.choose(CLAUDE)
                self.assertEqual(bool(choice.eligible), allowed)
                if reason:
                    self.assertIn(reason, choice.reason)

    def test_fresh_export_can_block_empty_store_api_estimate(self):
        self.store()
        self.snapshot(spend=97.06)
        self.assertEqual(self.choose(API).eligible, ())
        self.snapshot(spend=97.06, observed_at=self.now - MAX_SAMPLE_AGE)
        self.assertEqual(self.selected(self.choose(API)), API, "current Store estimate survives stale exports")

    def test_incomplete_store_cost_is_not_assumed_zero(self):
        self.store(costs=[("claude-api", 1, int(self.now * 1000), "{}")])
        self.assertEqual(self.choose(API).eligible, ())
        self.assertIn("incomplete API usage", self.choose(API).reason)

    def test_partial_store_over_ceiling_is_not_erased_by_lower_complete_export(self):
        self.store(costs=[
            ("claude-api", 1, int(self.now * 1000), '{"estimated_cost_usd":97.06}'),
            ("claude-api", 1, int(self.now * 1000), "{}")])
        self.snapshot(spend=80)
        self.assertEqual(self.choose(API).eligible, ())
        self.assertIn("97.06% > 90%", self.choose(API).reason)

    def test_incomplete_store_below_ceiling_cannot_be_certified_by_an_export(self):
        self.store(costs=[("claude-api", 1, int(self.now * 1000), "{}")])
        self.snapshot(spend=80)
        self.assertEqual(self.choose(API).eligible, ())
        self.assertIn("incomplete API usage", self.choose(API).reason)

    def test_noncurrent_display_export_is_not_refreshed_by_its_file_timestamp(self):
        path = self.state / "limits.json"
        path.write_text(json.dumps({"buckets": {"weekly": {
            "used": 80, "resets_at": self.now + 1000, "status": "stale"}}}))
        os.utime(path, (self.now, self.now))
        self.assertEqual(self.choose(CLAUDE).eligible, ())

    def test_provider_bucket_cooldown_still_blocks_with_low_weekly_usage(self):
        db = self.store()
        db.execute("INSERT INTO meta VALUES('snapshot:claude-limits.json',?)",
                   (json.dumps({"session": {"until": self.now + 600}}),))
        db.commit()
        self.assertEqual(self.choose(CLAUDE).eligible, ())
        self.assertIn("provider session cooldown", self.choose(CLAUDE).reason)
        self.assertEqual(self.selected(self.choose(CLAUDE, CHEAPER)), CHEAPER)

    def test_no_fable_even_when_telemetry_is_below_ceiling(self):
        self.snapshot(weekly=0, spend=0)
        for model in ("claude:claude-fable-5", "agy:claude-fable-5-high", "claude-api:claude-fable-5"):
            with self.subTest(model=model), self.assertRaises(ValueError):
                Model.parse(model, "lead")


if __name__ == "__main__":
    unittest.main()
