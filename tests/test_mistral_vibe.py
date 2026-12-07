"""Qualify the Rust command against a disposable Vibe CLI and billing boundary."""
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest


ROOT = Path(__file__).resolve().parents[1]
CREW = Path(os.environ.get("CREW_TEST_BINARY", ROOT / "target/debug/crew"))


class TestVibeCommand(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.state = self.root / "crew-state"
        local = self.root / ".local"
        self.install = local / "share/crew-vibe/3.2.0/bin"
        self.install.mkdir(parents=True)
        crew_home = local / "state/crew"
        self.profile = crew_home / "vibe-cli"
        self.profile.mkdir(parents=True, mode=0o700)
        self.key = crew_home / "secrets/mistral-vibe.key"
        self.key.parent.mkdir(mode=0o700)
        self.key.write_text("MISTRAL_API_KEY=synthetic\n")
        self.key.chmod(0o600)
        (self.profile / ".env").symlink_to(self.key)
        self.prompt = self.root / "prompt.md"
        self.prompt.write_text("A tiny draft.\nKeep   spacing.\n")
        self.account = dict(version="3.2.0", scope="chat", plan="EDU", billing_plan="EDU",
                            subscription_payg=False, budget_payg=None, budget=150, used_percent=1)
        self.script("vibe", """
from pathlib import Path
import os
import sys
assert set(p.name for p in Path.cwd().iterdir()) == {'prompt.md', 'system.md'}
assert 'MISTRAL_API_KEY' not in os.environ and 'VIBE_ACTIVE_MODEL' not in os.environ
assert os.environ['VIBE_ENABLE_MCP'] == os.environ['VIBE_ENABLE_CONNECTORS'] == 'false'
assert sys.argv[1:] == [
    '--prompt-file', str(Path.cwd() / 'prompt.md'), '--system-prompt-file', str(Path.cwd() / 'system.md'),
    '--enabled-tools', 're:^$', '--thinking', 'low', '--max-turns', '1', '--output', 'text',
]
assert Path('prompt.md').read_bytes() == b'A tiny draft.\\nKeep   spacing.\\n'
print('Draft answer.\\n\\nSecond line.')
""")

    def script(self, name, body):
        path = self.install / name
        path.write_text("#!/usr/bin/python3\n" + body)
        path.chmod(0o700)

    def run_vibe(self, *, timeout=10):
        self.script("python", f"print({json.dumps(self.account)!r})\n")
        return subprocess.run(
            [CREW, "mistral", "vibe", "--prompt", self.prompt, "--timeout", str(timeout)],
            cwd=ROOT, text=True, capture_output=True, timeout=10,
            env={**os.environ, "HOME": str(self.root), "CREW_STATE": str(self.state),
                 "CREW_ADAPTER_ROOT": str(ROOT), "MISTRAL_API_KEY": "ignored", "VIBE_ACTIVE_MODEL": "ignored"},
        )

    def attempts(self):
        return [json.loads(p.read_text()) for p in (self.state / "mistral/attempts").glob("*/*.json")]

    def test_answer_and_separate_mistral_counter(self):
        result = self.run_vibe()
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "Draft answer.\n\nSecond line.\n", ""))
        [record] = self.attempts()
        self.assertEqual((record["app"], record["status"]), ("vibe", "readable"))
        [artifact] = (self.state / "mistral").glob("vibe-*/01.raw.md")
        self.assertEqual(artifact.read_text(), result.stdout)
        self.assertEqual(artifact.stat().st_mode & 0o777, 0o600)
        observations = subprocess.check_output(["/usr/bin/python3", "-c",
            "import json,sys; from pathlib import Path; from crew_observe import counts; "
            "print(json.dumps(counts(Path(sys.argv[1]))['mistral']))", self.state],
            cwd=ROOT, env={**os.environ, "PYTHONPATH": str(ROOT / "bin")}, text=True)
        counters = json.loads(observations)
        self.assertEqual((counters["vibe"]["attempts"], counters["web"]["attempts"]), (1, 0))

    def test_unverified_allowance_refuses_before_runner_launch(self):
        self.script("vibe", f"from pathlib import Path\nPath({str(self.root / 'unexpected-launch')!r}).touch()\n")
        original = self.account.copy()
        cases = (
            {"scope": "api"}, {"plan": "PRO"}, {"billing_plan": None}, {"used_percent": 100},
            {"subscription_payg": None}, {"budget_payg": True}, {"version": "3.2.1"},
        )
        for change in cases:
            with self.subTest(change=change):
                self.account = original | change
                result = self.run_vibe()
                self.assertEqual((result.returncode, result.stdout), (1, ""))
                self.assertIn("could not confirm Education Vibe allowance", result.stderr)
        self.assertFalse((self.root / "unexpected-launch").exists())
        self.assertEqual([row["status"] for row in self.attempts()], ["refused"] * len(cases))

    def test_timeout_keeps_attempt_unconfirmed_and_suppresses_partial_output(self):
        self.script("vibe", "import time\nprint('Partial', flush=True)\ntime.sleep(20)\n")
        result = self.run_vibe(timeout=1)
        self.assertEqual((result.returncode, result.stdout), (124, ""))
        self.assertEqual([record["status"] for record in self.attempts()], ["dispatch_unconfirmed"])

    def test_provider_exit_code_is_preserved_without_partial_output(self):
        self.script("vibe", "print('Partial')\nraise SystemExit(3)\n")
        result = self.run_vibe()
        self.assertEqual((result.returncode, result.stdout), (3, ""))
        self.assertEqual([record["status"] for record in self.attempts()], ["provider_error"])


if __name__ == "__main__":
    unittest.main()
