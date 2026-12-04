"""Exercise real holder entrypoints across one atomic adapter release pin."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

BIN = Path(__file__).resolve().parents[1] / "bin"
HOLDERS = ("lead-holder", "concierge-holder", "agy-worker")
MODULES = ("crew_seat", "crew_lead", "crew_fuel", "crew_claude_usage")
ASSETS = (*HOLDERS, "crew-adapters", *(name + ".py" for name in MODULES))


class HolderReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.stable = self.root / "bin"
        self.stable.mkdir()
        for name in HOLDERS:
            shutil.copy2(BIN / name, self.stable / name)
        # Any stale import must fail loudly, even if a selected release is incomplete.
        for name in MODULES:
            (self.stable / (name + ".py")).write_text('raise AssertionError("stale installed module")\n')
        self.releases = []
        for name in ("a", "b"):
            directory = self.root / "releases" / name / "libexec/crew/bin"
            directory.mkdir(parents=True)
            for asset in ASSETS:
                shutil.copy2(BIN / asset, directory / asset)
            self.releases.append(directory)
        self.env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "PYTHONPATH": str(self.stable),
                    "CREW_STATE": str(self.root / "must-not-create")}

    def switch(self, directory):
        temp = self.stable / "adapter.next"
        # Relative target as well as atomic replacement mirrors normal symlink semantics.
        temp.symlink_to(os.path.relpath(directory / "crew-adapters", self.stable))
        temp.replace(self.stable / "crew-adapters")

    def probe(self, holder, directory=None, *, source=None):
        result = subprocess.run([str((source or self.stable) / holder), "--check-imports"],
                                env=self.env, cwd=self.root, capture_output=True, text=True, timeout=10)
        if directory is None:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertNotIn("stale installed module", result.stderr)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), {name: str(directory / (name + ".py")) for name in MODULES})
        self.assertFalse((self.root / "must-not-create").exists())

    def test_atomic_upgrade_and_rollback_ignore_stale_modules(self):
        before = {p.name: (p.read_bytes(), p.stat().st_ino) for p in self.stable.iterdir()}
        for directory in (*self.releases, self.releases[0]):
            self.switch(directory)
            for holder in HOLDERS:
                with self.subTest(directory=directory, holder=holder):
                    self.probe(holder, directory)
        self.assertEqual(before, {p.name: (p.read_bytes(), p.stat().st_ino)
                                 for p in self.stable.iterdir() if not p.is_symlink()})

    def test_broken_or_incomplete_pin_fails_closed(self):
        for holder in HOLDERS:
            self.probe(holder)
        self.switch(self.root / "missing")
        for holder in HOLDERS:
            self.probe(holder)
        self.switch(self.releases[0])
        (self.releases[0] / "crew_fuel.py").unlink()
        for holder in HOLDERS:
            self.probe(holder)
        self.switch(self.releases[1])
        for holder in HOLDERS:
            (self.releases[1] / holder).unlink()
            self.probe(holder)

    def test_checkout_regular_adapter_uses_checkout_modules(self):
        self.assertFalse((BIN / "crew-adapters").is_symlink())
        for holder in HOLDERS:
            self.probe(holder, BIN, source=BIN)

    def test_entrypoint_comes_from_release_not_stable_copy(self):
        # Observe release-specific entrypoint bytes, not just import origins.
        for directory in self.releases:
            for holder in HOLDERS:
                path = directory / holder
                content = path.read_text()
                path.write_text(content.replace('if __name__ == "__main__":',
                    f'if __name__ == "__main__":\n    print({str(directory)!r}, file=sys.stderr)'))
            self.switch(directory)
            for holder in HOLDERS:
                result = subprocess.run([str(self.stable / holder), "--check-imports"],
                    env=self.env, cwd=self.root, capture_output=True, text=True, timeout=10, check=True)
                self.assertEqual(result.stderr.strip(), str(directory))


if __name__ == "__main__":
    unittest.main()
