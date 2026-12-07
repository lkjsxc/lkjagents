import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class PackageNotices(unittest.TestCase):
    def test_standalone_package_carries_and_pins_licenses(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            repo = root / "source"
            notices = ("LICENSE", "NOTICE", "web/src/fonts/OFL.txt")
            for name in ("bin/crew-package", *notices):
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / name, path)
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                            "-c", "commit.gpgsign=false", "commit", "-qm", "fixture"], cwd=repo, check=True)
            package = root / "package"
            subprocess.run([repo / "bin/crew-package", "--binary", "/bin/true",
                            "--checkout", repo, "--out", package], check=True, capture_output=True)
            try:
                files = json.loads((package / "pins.json").read_text())["files"]
                for name in notices:
                    original = (repo / name).read_bytes()
                    self.assertEqual((package / name).read_bytes(), original)
                    self.assertEqual(files[name], hashlib.sha256(original).hexdigest())
            finally:
                # Packages are made read-only after freezing.
                package.chmod(0o700)
                for path in package.rglob("*"):
                    if path.is_dir():
                        path.chmod(0o700)
