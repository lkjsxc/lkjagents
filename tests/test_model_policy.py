"""`crew model` through the real Rust CLI and Core with disposable state."""
import json
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
import time

from tests.m3.support import Resident


class ModelPolicy(unittest.TestCase):
    def setUp(self):
        self.area = Path(self.enterContext(TemporaryDirectory()))
        self.core = self.enterContext(Resident(self.area / "state"))

    def model(self, *args, ok=True):
        return self.core.run("model", *args, ok=ok)

    def refused(self, *args):
        result = self.model(*args, ok=False)
        self.assertEqual(result.returncode, 2, result.stdout)
        text = result.stderr or result.stdout
        return json.loads(text.strip().splitlines()[-1])["reason"]

    def test_set_show_and_clear_a_seat_policy(self):
        first = self.model("lead", "claude:claude-opus-5-5", "--reason", "owner asked")
        self.assertEqual((first["outcome"], first["applies"]), ("model_policy", "next_turn"))
        self.assertEqual(first["policy"]["mode"], "prefer")
        self.assertEqual(first["policy"]["revision"], 1)
        pinned = self.model("lead", "codex:gpt-6.2-sol", "--pin", "--effort", "xhigh")
        self.assertEqual((pinned["policy"]["mode"], pinned["policy"]["effort"], pinned["policy"]["revision"]),
                         ("pin", "xhigh", 2))
        # A seat reports what it applied; the view joins both and shows the pending switch.
        home = self.core.state / "lead-agy"
        home.mkdir()
        (home / "model-state.json").write_text(json.dumps(
            {"active": "agy:claude-opus-5-5-high", "primary": "agy:gemini-pro-orchestrator-neon",
             "mode": "auto", "policy_revision": 1, "effort": "high"}))
        view = self.model("lead", "--json")
        live = view["lead"]["live"]
        self.assertEqual((live["backend"], live["model"], live["failover"], live["switch_pending"]),
                         ("agy", "claude-opus-5-5-high", True, True))
        self.assertIsNone(live["effort"])
        text = self.core.run("model", json_output=False)
        self.assertRegex(text, r"lead +agy:claude-opus-5-5-high +policy pin codex:gpt-6\.2-sol +"
                               r"\(failover from agy:gemini-pro-orchestrator-neon; switch pending at next turn\)")
        status = self.core.run("status")["models"]["lead"]
        self.assertEqual((status["running"], status["mode"], status["failover"]),
                         ("agy:claude-opus-5-5-high", "pin", True))
        board = self.core.run("board")
        self.assertEqual(board["models"]["lead"]["policy"]["revision"], 2)
        cleared = self.model("lead", "--auto")
        self.assertEqual((cleared["policy"]["mode"], cleared["policy"]["model"], cleared["policy"]["revision"]),
                         ("auto", None, 3))
        events = [json.loads(row[0]) for row in self.core.sql(
            "SELECT metadata FROM events WHERE kind='model_policy' ORDER BY seq")]
        self.assertEqual([event["revision"] for event in events], [1, 2, 3])

    def test_floor_effort_and_role_refusals(self):
        self.assertEqual(self.refused("lead", "claude:claude-fable-5"), "model_floor")
        self.assertEqual(self.refused("concierge", "codex:gpt-6.2-astra"), "model_floor")
        self.assertEqual(self.refused("lead", "claude:claude-opus-5-5", "--effort", "high"),
                         "effort_not_applicable")
        conflict = self.model("lead", "agy:gemini-4-neon-high", "--pin", "--chain", "claude:claude-opus-5-5", ok=False)
        self.assertIn("cannot be used with", conflict.stderr)
        self.assertEqual(self.core.sql("SELECT count(*) FROM meta WHERE key GLOB 'model-policy:*'")[0][0], 0)

    def test_concierge_can_prefer_codex_sol(self):
        result = self.model("concierge", "codex:gpt-6.2-sol", "--chain", "claude:claude-sonnet-5-5")
        policy = result["policy"]
        self.assertEqual(result["applies"], "next_turn")
        self.assertEqual((policy["mode"], policy["model"], policy["chain"]),
                         ("prefer", "codex:gpt-6.2-sol", ["claude:claude-sonnet-5-5"]))

    def test_api_route_admission_and_monthly_spend_are_independent_of_subscription(self):
        with self.core.stopped():
            self.core.seed_meta("snapshot:capacity.json", {
                "paused": True, "paused_reason": "Claude weekly limit", "paused_until": time.time() + 900})
            self.core.seed_meta("snapshot:claude-limits.json", {"weekly": {"until": time.time() + 900}})
        self.assertEqual(self.refused("lead", "claude-api:claude-haiku-5"), "model_floor")
        policy = self.model("api-worker", "claude-api:claude-sonnet-5-5")
        result = self.core.run("spawn", "api-worker", "--kind", "claude", "--cwd", self.area,
                               "--parent", "lead", "--task", "API route fixture")
        self.assertEqual(result["outcome"], "spawn_admitted")
        live = self.model("api-worker", "--json")["api-worker"]["live"]
        self.assertEqual((live["backend"], live["model"], live["applied_revision"], live["switch_pending"]),
                         ("claude-api", "claude-sonnet-5-5", policy["policy"]["revision"], False))
        self.assertIsNone(self.core.meta("snapshot:claude-usage.json"))

        now = datetime.now(timezone.utc)
        month_start = now.replace(day=1, hour=0, minute=0, second=0, microsecond=0)
        current, previous = int(now.timestamp() * 1000), int(month_start.timestamp() * 1000) - 1
        with self.core.stopped():
            for identity, when, provider, usage in [
                ("api", current, "claude-api", {"estimated_cost_usd": 1.125}),
                ("api-missing", current, "claude-api", {}),
                ("subscription", current, "claude", {"estimated_cost_usd": 2.0}),
                ("last-month", previous, "claude-api", {"estimated_cost_usd": 3.0}),
            ]:
                self.core.sql(
                    "INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,usage) "
                    "VALUES(?,?, 'lead',?, 'wake',1,?)", (identity, when, provider, json.dumps(usage)), write=True)
        view = self.core.run("limits")["claude_api"]
        self.assertEqual(view, {"month_utc": now.strftime("%Y-%m"), "estimated_spend_usd": 1.125,
                                "reference_credit_usd": 100, "measured_turns": 1, "observed_turns": 2})

    def test_native_worker_takes_its_policy_at_the_next_generation(self):
        with self.core.stopped():
            self.core.seed_meta("snapshot:agents.json", {"w1": {
                "kind": "codex", "model": "gpt-6.2-sol", "effort": "high", "status": "running",
                "spawn_request": "command:old", "parent": "lead"}})
        self.assertEqual(self.refused("w1", "codex:gpt-6.3-sol"), "model_native_unsupported")
        result = self.model("w1", "codex:gpt-6.2-astra", "--pin", "--effort", "xhigh")
        self.assertEqual(result["applies"], "next_generation")
        live = self.model("w1", "--json")["w1"]["live"]
        self.assertEqual((live["model"], live["effort"], live["switch_pending"]), ("gpt-6.2-sol", "high", True))
        self.core.run("close", "w1")
        spawned = self.core.run("spawn", "w1", "--kind", "codex", "--model", "gpt-6.2-sol", "--effort", "high",
                                "--cwd", self.area, "--parent", "lead", "--task", "Owned policy fixture")
        self.assertEqual(spawned["outcome"], "spawn_admitted", spawned)
        row = self.core.meta("snapshot:agents.json")["w1"]
        self.assertEqual((row["model"], row["effort"], row["policy_revision"]), ("gpt-6.2-astra", "xhigh", 1))
        self.assertFalse(self.model("w1", "--json")["w1"]["live"]["switch_pending"])
        # A pin refuses a spawn of a different provider instead of silently ignoring the owner's choice.
        self.model("w2", "claude:claude-opus-5-5", "--pin")
        refused = self.core.run("spawn", "w2", "--kind", "codex", "--model", "gpt-6.2-sol", "--cwd", self.area,
                                "--parent", "lead", "--task", "Owned policy fixture", ok=False)
        self.assertIn("model_policy_kind", refused.stderr + refused.stdout)


if __name__ == "__main__":
    unittest.main()
