"""P34 admission and board behavior through the real Rust CLI/Core."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import time
import unittest

from tests.m3.claude_fixture import UsageFixture
from tests.m3.support import Resident

MYTHOS = "claude-mythos-5-2"
OPUS = "claude-opus-5-5"


class ClaudeAdmission(unittest.TestCase):
    def setUp(self):
        self.area = Path(self.enterContext(TemporaryDirectory()))
        self.usage = UsageFixture(self.area / "adapters")
        self.core = self.enterContext(Resident(self.area / "state", adapter_root=self.usage.root))

    def spawn(self, name, *, ok=True):
        return self.core.run("spawn", name, "--tier", "opus", "--cwd", self.area,
                             "--parent", "lead", "--task", "Owned admission fixture", ok=ok)

    def test_spawn_fresh_choice_overrides_requested_tier_and_has_no_claude_seat_cap(self):
        with self.core.stopped():
            self.core.seed_meta("snapshot:capacity.json", {"claude": 1, "paused": False})
        self.usage.set(fable=22, case="below")
        first = self.spawn("below")
        self.assertEqual(first["outcome"], "spawn_admitted")
        self.usage.set(fable=23, case="boundary")
        second = self.spawn("boundary")
        self.assertEqual(second["outcome"], "spawn_admitted")
        agents = self.core.meta("snapshot:agents.json")
        self.assertEqual(agents["below"]["model"], MYTHOS)
        self.assertEqual(agents["boundary"]["model"], OPUS)
        self.assertEqual([row["case"] for row in self.usage.captures()], ["below", "boundary"])
        self.assertEqual(self.usage.preparations(), 2)
        self.assertEqual(self.core.sql("SELECT count(*) FROM sessions")[0][0], 0)
        board = self.core.run("board")
        self.assertEqual(board["limits"]["claude"]["model"], OPUS)
        self.assertEqual(board["limits"]["concierge_model"], OPUS)
        self.assertEqual(board["limits"]["buckets"]["opus"]["status"], "not reported")
        self.assertAlmostEqual(board["limits"]["claude"]["target"], 75, delta=.01)

    def test_failed_reads_admit_without_discarding_the_previous_observation(self):
        self.usage.set(fail=True)
        self.assertEqual(self.spawn("outage")["outcome"], "spawn_admitted")
        first = self.core.run("limits", "--refresh")
        self.assertFalse(first["last_refresh"]["ok"])
        self.assertIsNone(first["usage"])
        self.assertEqual(first["claude"]["model"], OPUS)
        self.assertEqual(self.core.meta("snapshot:agents.json")["outage"]["model"], OPUS)

        self.usage.set()
        self.core.run("limits", "--refresh")
        preserved = self.core.meta("snapshot:claude-usage.json")
        for configuration in ({"fail": True}, {"offset": -4501}, {"offset": 1}):
            with self.subTest(configuration=configuration):
                self.usage.set(**configuration)
                result = self.core.callback("claude-admit")
                self.assertTrue(result["refresh_failed"])
                self.assertEqual(result["policy"]["model"], MYTHOS)
                self.assertEqual(self.core.meta("snapshot:claude-usage.json"), preserved)
                self.assertFalse(self.core.meta("claude-usage-refresh")["ok"])

        self.core.callback("limits-observe", {"kind": "mythos", "until": time.time()+3600})
        self.assertIsNone(self.core.callback("claude-admit")["policy"]["model"])
        self.assertEqual(self.spawn("limited", ok=False).returncode, 2)
        self.assertEqual(self.usage.preparations(), 1)

    def test_sonnet_pin_preflights_its_own_allowance_before_brief_preparation(self):
        sonnet = "claude-sonnet-5-5"
        for name in ("pinned", "held"):
            self.core.run("model", name, f"claude:{sonnet}", "--pin")
        self.usage.set(fable=22, mythos=100)
        self.assertEqual(self.spawn("pinned")["model"], sonnet)
        self.usage.set(session=100)
        self.assertEqual(self.spawn("held", ok=False).returncode, 2)
        self.assertEqual(self.usage.preparations(), 1)
        self.assertEqual(len(list((self.core.state / "briefs").iterdir())), 1)
        self.assertNotIn("held", self.core.meta("snapshot:agents.json"))

    def test_missing_and_exhausted_observations_create_no_spawn_or_brief(self):
        cases = [
            {"omit": ["fable"]},
            {"session": 100},
            {"weekly": 100},
            {"mythos": 100},
            {"fable": 23, "opus": 100},
        ]
        for number, configuration in enumerate(cases):
            with self.subTest(configuration=configuration):
                self.usage.set(**configuration)
                result = self.spawn(f"held-{number}", ok=False)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIsNone(self.core.run("limits")["claude"]["model"])
                self.assertEqual(self.usage.preparations(), 0)
                self.assertFalse((self.core.state / "briefs").exists())
                self.assertEqual(self.core.meta("snapshot:agents.json", {}), {})
        self.usage.set()
        self.assertEqual(self.core.callback("claude-admit")["policy"]["model"], MYTHOS)

    def test_provider_notice_hold_rest_freeze_and_offline_core_prevent_admission(self):
        self.core.callback("limits-observe", {"kind": "mythos", "until": time.time()+3600, "by": "fixture"})
        self.assertEqual(self.spawn("limited", ok=False).returncode, 2)
        self.assertEqual(self.usage.preparations(), 0)
        self.core.callback("limits-observe", {"kind": "mythos", "until": 0, "by": "fixture"})
        self.core.run("hold", "on")
        count = len(self.usage.captures())
        self.assertEqual(self.spawn("held", ok=False).returncode, 2)
        self.assertEqual(len(self.usage.captures()), count)
        self.core.run("hold", "off")
        self.core.callback("limits-observe", {"kind": "session", "until": time.time()+3600, "by": "fixture"})
        count = len(self.usage.captures())
        self.assertEqual(self.spawn("resting", ok=False).returncode, 2)
        self.assertEqual(len(self.usage.captures()), count)
        self.core.callback("limits-observe", {"kind": "session", "until": 0, "by": "fixture"})
        self.core.run("ledger", "freeze", "--id", "p34")
        count = len(self.usage.captures())
        self.assertEqual(self.spawn("frozen", ok=False).returncode, 2)
        self.assertEqual(len(self.usage.captures()), count)
        self.core.run("ledger", "thaw", "--id", "p34")
        with self.core.stopped():
            self.assertEqual(self.spawn("offline", ok=False).returncode, 2)
            self.assertEqual(len(self.usage.captures()), count)
        self.assertEqual(self.usage.preparations(), 0)

    def test_pace_mail_tracks_decision_changes_across_core_restart(self):
        def pace_mail():
            return [row for row in self.core.mail() if row["id"].startswith("claude-pace:")]

        self.core.run("limits", "--refresh")
        first = pace_mail()
        self.assertEqual(len(first), 1)
        self.assertIn(MYTHOS, first[0]["text"])
        with self.core.stopped():
            pass

        self.usage.set(weekly=21)
        self.core.run("limits", "--refresh")
        self.assertEqual(pace_mail(), first)

        self.usage.set(fable=23)
        self.core.run("limits", "--refresh")
        self.assertEqual(len(pace_mail()), 2)
        self.assertIn(OPUS, pace_mail()[-1]["text"])

        self.usage.set(fail=True)
        self.core.run("limits", "--refresh")
        self.assertEqual(len(pace_mail()), 2)
        self.assertFalse(self.core.run("limits")["last_refresh"]["ok"])
        with self.core.stopped():
            pass
        self.core.run("limits", "--refresh")
        outage = pace_mail()
        self.assertEqual(len(outage), 3)
        self.assertIn("refresh failed", outage[-1]["text"])
        with self.core.stopped():
            pass
        self.core.run("limits", "--refresh")
        self.assertEqual(pace_mail(), outage)

        self.usage.set(fable=23)
        self.core.run("limits", "--refresh")
        recovery = pace_mail()
        self.assertEqual(len(recovery), 4)
        self.assertEqual(recovery[1]["text"], recovery[-1]["text"])


if __name__ == "__main__":
    unittest.main()
