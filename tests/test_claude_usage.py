from datetime import datetime
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


BIN = Path(__file__).resolve().parents[1] / "bin"
sys.path.insert(0, str(BIN))
from crew_claude_usage import MYTHOS_MODEL, OPUS_MODEL, SUBSCRIPTION, describe, pace, parse_screen, usage_auth_refused
from crew_seat import Cooldowns


SCREEN = """
  Current session
  ████████                  48% used
  Resets 10am (Asia/Tokyo)

  Current week (all models)
  ███████████               60% used
  Resets Nov 28, 11pm (Asia/Tokyo)

  Current week (Fable)
  ███                       19% used
  Resets Nov 27, 8:30pm (Asia/Tokyo)

  Usage credits
  Usage credits are off
"""
OBSERVED = datetime.fromisoformat("2026-11-23T08:36:00+09:00").timestamp()


class ClaudeUsage(unittest.TestCase):
    def test_subscription_banner_accepts_only_known_same_line_plan(self):
        for banner in ("Mythos 5.2 · Claude Max",
                       "Mythos 5.2 · CVP: Defense Access · Claude Max"):
            with self.subTest(banner=banner):
                self.assertIsNotNone(SUBSCRIPTION.search(banner))
        for banner in ("Mythos 5.2 · CVP: Defense Access · Claude API",
                       "Mythos 5.2 · CVP: Unknown · Claude Max",
                       "Mythos 5.2 · CVP: Defense Access ·\nClaude Max",
                       "Mythos 5.2 ·\nClaude Max",
                       "Opus 5.5 · CVP: Defense Access · Claude Max"):
            with self.subTest(banner=banner):
                self.assertIsNone(SUBSCRIPTION.search(banner))

    def test_pinned_runtime_completes_usage_with_system_service_path(self):
        with TemporaryDirectory() as directory:
            directory = Path(directory)
            runtime = directory / "runtime"
            runtime.write_text(r"""#!/usr/bin/python3
from datetime import datetime, timedelta, timezone
import os
from pathlib import Path
import time
counter = Path(os.environ["CAPTURE_ATTEMPTS"])
attempt = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(attempt))
assert not list(Path.cwd().iterdir())
case = os.environ["CAPTURE_CASE"]
if case == "trust-and-retry" and attempt == 2:
    print("Is this a project you created or one you trust?", flush=True)
    print("❯  No, exit\n   Yes, I trust this folder", flush=True)
    import sys
    import termios
    import tty
    settings = termios.tcgetattr(sys.stdin)
    try:
        tty.setraw(sys.stdin)
        assert sys.stdin.read(3) in ("\x1b[B", "\x1bOB")
        print("\r\n\033[2J\033[HIs this a project you created or one you trust?", end="\r\n")
        print("   No, exit\r\n❯  Yes, I trust this folder", end="\r\n", flush=True)
        assert sys.stdin.read(1) == "\r"
    finally:
        termios.tcsetattr(sys.stdin, termios.TCSANOW, settings)
    print("\033[2J\033[H", end="")
if case in ("cvp-banner", "trust-and-retry"):
    print("Mythos 5.2 · CVP: Defense Access · Claude Max", flush=True)
else:
    print("Mythos 5.2 · Claude Max", flush=True)
assert input() == "/usage"
if case == "exhausted" or (case == "trust-and-retry" and attempt == 1):
    raise SystemExit(1)
if case in ("host-revoked", "host-rotated", "manual-revoked"):
    if case == "host-rotated" and attempt == 2:
        credential = Path.home() / ".claude/.credentials.json"
        replacement = credential.with_suffix(".new")
        replacement.write_text("synthetic replacement")
        replacement.replace(credential)
    print("Couldn't load usage data", flush=True)
    print('{"type":"error","error":{"type":"authentication_error",', flush=True)
    print('"message":"OAuth token has been revoked. synthetic diagnostic"}}', flush=True)
    time.sleep(10)
    raise SystemExit(1)
now = datetime.now(timezone.utc)
session = (now + timedelta(hours=1)).strftime("%I:%M%p").lower()
week = (now + timedelta(days=2)).strftime("%b %d, %I:%M%p").replace("AM", "am").replace("PM", "pm")
for label, reset in (("Current session", session), ("Current week (all models)", week),
                     ("Current week (Fable)", week)):
    print(label, "25% used", f"Resets {reset} (UTC)", sep="\n")
print("Usage credits", flush=True)
time.sleep(10)
""")
            runtime.chmod(0o700)
            for case, attempts, exit_code in (("healthy", 1, 0), ("cvp-banner", 1, 0),
                                              ("trust-and-retry", 2, 0),
                                              ("exhausted", 2, 75), ("host-rotated", 2, 75),
                                              ("host-revoked", 2, 75), ("manual-revoked", 2, 75)):
                with self.subTest(case=case):
                    counter = directory / case
                    home = directory / f"home-{case}"
                    state = directory / f"state-{case}"
                    credentials = home / ".claude/.credentials.json"
                    credentials.parent.mkdir(parents=True)
                    credentials.write_text("synthetic login")
                    env = dict(os.environ, PATH="/usr/bin:/bin",
                               HOME=str(home),
                               CREW_CLAUDE_USAGE_RUNTIME=str(runtime),
                               CREW_STATE=str(state),
                               CAPTURE_ATTEMPTS=str(counter), CAPTURE_CASE=case)
                    command = ["/usr/bin/python3", "-I", BIN / "crew_claude_usage.py"]
                    if case.startswith("host-"):
                        command = ["/usr/bin/python3", "-I", "-c", """
import sys
sys.path.insert(0, sys.argv[1])
from crew_claude_usage import capture_local, CaptureAuthRefused
try:
    capture_local(record_host_auth=True)
except CaptureAuthRefused:
    raise SystemExit(75)
""", str(BIN)]
                    result = subprocess.run(command, env=env, capture_output=True, text=True,
                                            timeout=60)
                    self.assertEqual(result.returncode, exit_code, result.stderr)
                    self.assertEqual(counter.read_text(), str(attempts))
                    self.assertNotIn("synthetic diagnostic", result.stderr + result.stdout)
                    if exit_code == 0:
                        self.assertEqual(set(json.loads(result.stdout)["buckets"]),
                                         {"session", "weekly", "fable"})
                    cooldowns = Cooldowns(state)
                    self.assertEqual(cooldowns.path.exists(), case == "host-revoked")
                    if case == "host-revoked":
                        with patch.dict(os.environ, HOME=str(home)):
                            self.assertGreater(cooldowns.snapshot()["claude"], 0)
                            replacement = credentials.with_suffix(".new")
                            replacement.write_text("synthetic renewed login")
                            replacement.replace(credentials)
                            self.assertNotIn("claude", cooldowns.snapshot())

    def test_buckets_keep_independent_resets(self):
        sample = parse_screen(SCREEN, OBSERVED)
        rows = sample["buckets"]
        self.assertEqual({key: row["used"] for key, row in rows.items()},
                         {"session": 48, "weekly": 60, "fable": 19})
        self.assertEqual(rows["fable"]["resets_at"],
                         datetime.fromisoformat("2026-11-27T20:30:00+09:00").timestamp())
        self.assertEqual(rows["weekly"]["resets_at"],
                         datetime.fromisoformat("2026-11-28T23:00:00+09:00").timestamp())
        self.assertIn("  opus: not reported", describe(sample, OBSERVED))
        self.assertIn("  mythos: not reported", describe(sample, OBSERVED))

    def test_partial_or_unsettled_render_cannot_overwrite_a_sample(self):
        for screen in (SCREEN + "Refreshing usage…", SCREEN + "Failed to refresh usage",
                       SCREEN + "Showing last-known usage (couldn't refresh)",
                       SCREEN.replace("60% used", "101% used"),
                       SCREEN.replace("Nov 28, 11pm", "Nov 21, 11pm")):
            with self.subTest(screen=screen):
                self.assertIsNone(parse_screen(screen, OBSERVED))

    def test_authentication_requires_an_explicit_refusal(self):
        self.assertTrue(usage_auth_refused("  ⎿ API Error: 401 Unauthorized"))
        self.assertTrue(usage_auth_refused("API Error: 403 OAuth token has been revoked"))
        for screen in ("Couldn't load usage data", "API Error: 403 workspace access denied",
                       '{"type":"authentication_error"}', "Select login method"):
            self.assertFalse(usage_auth_refused(screen))

    def test_expired_windows_are_distinguished_from_utilization(self):
        sample = parse_screen(SCREEN, OBSERVED)
        display = describe(sample, OBSERVED + 7200)
        self.assertIn("(stale)", display[0])
        self.assertTrue(any(row.startswith("  session: expired") for row in display))

    def test_three_point_lead_switches_worker_model(self):
        sample = parse_screen(SCREEN, OBSERVED)
        policy = pace(sample, OBSERVED)
        self.assertEqual(policy["model"], MYTHOS_MODEL)
        self.assertEqual(policy["weekly_at_fable_end"], 100.5)
        self.assertIn("reduce", policy["intensity"])
        sample["buckets"]["fable"]["used"] = 62
        self.assertEqual(pace(sample, OBSERVED)["model"], MYTHOS_MODEL)
        sample["buckets"]["fable"]["used"] = 63
        self.assertEqual(pace(sample, OBSERVED)["model"], OPUS_MODEL)

    def test_exhaustion_and_stale_or_missing_provider_rows_hold(self):
        sample = parse_screen(SCREEN, OBSERVED)
        sample["buckets"]["fable"]["used"] = 100
        sample["buckets"]["weekly"]["used"] = 99
        self.assertEqual(pace(sample, OBSERVED)["model"], OPUS_MODEL)
        sample["buckets"]["weekly"]["used"] = 100
        self.assertIsNone(pace(sample, OBSERVED)["model"])
        self.assertIsNone(pace(sample, OBSERVED + 7200))
        del sample["buckets"]["fable"]
        self.assertIsNone(pace(sample, OBSERVED))
