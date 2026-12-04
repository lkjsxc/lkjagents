"""Offline checks for the X publisher and its owned composer."""

from contextlib import nullcontext, redirect_stderr, redirect_stdout
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
from browser_client import BrowserTab
import browser_publish as publish
import browser_runtime


def image_file(path, format="PNG", **options):
    Image.new("RGB", (3, 2), "red").save(path, format=format, **options)
    return hashlib.sha256(path.read_bytes()).hexdigest()


class ValidationTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.image = self.root / "image.png"
        self.digest = image_file(self.image)

    def test_accept_static_png_and_jpeg_with_the_exact_digest(self):
        for name, format, mime in (("image.png", "PNG", "image/png"), ("camera.JPG", "JPEG", "image/jpeg")):
            with self.subTest(name=name):
                path = self.root / name
                digest = image_file(path, format)
                info, data = publish.image_details(path, digest)
                self.assertEqual(data, path.read_bytes())
                self.assertEqual(info, {"name": name, "mimeType": mime, "size": len(data), "sha256": digest})

    def test_reject_nonregular_and_unsafe_filenames(self):
        (self.root / "link.png").symlink_to(self.image)
        (self.root / "directory.png").mkdir()
        os.mkfifo(self.root / "fifo.png")
        for name in ("link.png", "directory.png", "fifo.png", "new line\n.png", "-flag.png", "image.svg"):
            with self.subTest(name=name), self.assertRaises(RuntimeError):
                publish.image_details(self.root / name, self.digest)

    def test_reject_animated_mislabeled_truncated_and_stale_content(self):
        data = self.image.read_bytes()
        animated = self.root / "animated.png"
        image_file(animated, save_all=True, append_images=[Image.new("RGB", (3, 2), "blue")], duration=200)
        mislabeled = self.root / "mislabeled.jpg"
        mislabeled.write_bytes(data)
        truncated = self.root / "truncated.png"
        truncated.write_bytes(data[:33] + data[-12:])
        for path in (animated, mislabeled, truncated):
            with self.subTest(path=path.name), self.assertRaisesRegex(RuntimeError, "static"):
                publish.image_details(path, hashlib.sha256(path.read_bytes()).hexdigest())
        with self.assertRaisesRegex(RuntimeError, "differ from --image-sha256"):
            publish.image_details(self.image, "0" * 64)

    def test_image_requires_local_transport_and_an_explicit_hash(self):
        args = ["post", "--account", "fixture", "--text", "fixture", "--image", str(self.image)]
        for flags, message in (([], "supplied together"),
                               (["--image-sha256", "bad"], "64 hexadecimal"),
                               (["--image-sha256", self.digest, "--browser", "remote"], "require --browser local")):
            with self.subTest(flags=flags), patch.object(publish, "BrowserTab") as browser, redirect_stderr(io.StringIO()) as err:
                with self.assertRaises(SystemExit):
                    publish.command("x", args + flags, nullcontext())
                self.assertIn(message, err.getvalue())
                browser.assert_not_called()

    def test_youtube_keeps_using_the_video_content_key_and_confirmation(self):
        video = self.root / "demo.mp4"
        video.write_bytes(b"fixture video")
        url = "https://youtu.be/0123456789A"
        args = ["upload", str(video), "--browser", "local", "--channel", "UC" + "X" * 22, "--title", "Demo",
                "--description", "", "--visibility", "unlisted", "--made-for-kids", "no"]
        with patch.object(browser_runtime, "BASE", self.root), patch.object(publish, "ATTEMPTS", self.root / "publish"), \
                patch.object(publish, "BrowserTab") as tab, \
                patch.object(publish, "run_step", side_effect=[{"ready": True}, {"url": url}]) as run_step, \
                redirect_stdout(io.StringIO()) as out:
            publish.command("youtube", args, nullcontext())
            publish.command("youtube", args, nullcontext())
        self.assertEqual(out.getvalue().splitlines(), [f"youtube {url}", f"youtube already confirmed {url}"])
        self.assertEqual([call.args[3] for call in run_step.call_args_list], ["prepare", "submit"])
        tab.assert_called_once_with(browser="local", visual=True, client="crew-youtube")


COMPOSER = """<!doctype html>
<a data-testid="AppTabBar_Profile_Link" href="/fixture">Profile</a>
<main><section id="composer">
  <div data-testid="tweetTextarea_0" contenteditable="true"></div>
  <input type="file" data-testid="fileInput" hidden>
  <button data-testid="tweetButtonInline" disabled>Post</button>
</section></main>
<div data-testid="toast"><a href="/fixture/status/99?old=1">Old post</a></div>
<script>
const scenario = SCENARIO;
const composer = document.querySelector('#composer');
const field = composer.querySelector('[contenteditable]');
const input = composer.querySelector('input');
const button = composer.querySelector('button');
window.selections = 0;
window.clicks = 0;
const alert = () => '<div data-testid="toast"><div role="alert">Upload failed</div></div>';
const addPreview = (group, live = false) => {
  const preview = group.appendChild(document.createElement('div'));
  if (live) preview.setAttribute('role', 'group');
  else preview.dataset.testid = 'mediaPreview';
  return preview.appendChild(document.createElement('img'));
};
const addGroup = () => {
  const group = composer.appendChild(document.createElement('div'));
  group.dataset.testid = 'attachments';
  return group;
};
if (scenario === 'existing') addPreview(addGroup());
if (scenario === 'draft') field.innerText = 'Keep this draft';
if (scenario === 'multiple-inputs') composer.append(input.cloneNode());
field.addEventListener('input', () => { button.disabled = !field.innerText.trim(); });
input.addEventListener('change', () => {
  window.selections++;
  if (scenario === 'alert') {
    document.body.insertAdjacentHTML('beforeend', alert());
    return;
  }
  const file = input.files[0];
  input.value = '';
  const live = scenario.startsWith('live-');
  const render = async () => {
    const group = addGroup();
    const photo = addPreview(group, live);
    if (scenario.endsWith('drift')) {
      // Trailing bytes keep the visual preview but change the attachment bytes.
      const buffer = await file.arrayBuffer();
      photo.src = URL.createObjectURL(new Blob([buffer, 'different'], {type: file.type}));
    } else {
      photo.src = URL.createObjectURL(file);
    }
    if (scenario === 'two') addPreview(group).src = photo.src;
    if (scenario === 'live-two')
      group.appendChild(document.createElement('div')).setAttribute('role', 'group');
    if (live) setTimeout(() => { button.disabled = false; }, 40);
  };
  if (live) {
    button.disabled = true;
    setTimeout(render, 500);
  } else {
    render();
  }
});
button.onclick = () => {
  window.clicks++;
  const status = scenario === 'stale' ? '99/' : '100';
  const outcome = scenario === 'post-alert' ? alert() :
    `<div data-testid="toast"><a href="/fixture/status/${status}?view=1">View</a></div>`;
  document.body.insertAdjacentHTML('beforeend', outcome);
};
</script>"""


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES for isolated Chrome tests")
class ComposerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.state = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        base = cls.state / "browser"
        (base / "node").mkdir(parents=True)
        (base / "node/node_modules").symlink_to(os.environ["CREW_TEST_MCP_MODULES"], target_is_directory=True)
        cls.enterClassContext(patch.dict(os.environ, {"CREW_STATE": str(cls.state)}))
        cls.enterClassContext(patch.object(browser_runtime, "BASE", base))
        cls.chrome = subprocess.Popen(
            [os.environ["CREW_TEST_CHROME"], "--headless", "--no-sandbox", "--disable-background-networking",
             "--no-proxy-server", "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost",
             "--remote-debugging-port=0", f"--user-data-dir={cls.state / 'profile'}", "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        cls.addClassCleanup(cls.stop_chrome)
        port_file = cls.state / "profile/DevToolsActivePort"
        deadline = time.monotonic() + 15
        while not port_file.exists():
            if cls.chrome.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("fixture Chrome failed to start")
            time.sleep(0.1)
        port, path = port_file.read_text().splitlines()
        (base / "ready.json").write_text(json.dumps({"cdp_port": int(port), "cdp_path": path}))

    @classmethod
    def stop_chrome(cls):
        cls.chrome.terminate()
        try:
            cls.chrome.wait(timeout=10)
        except subprocess.TimeoutExpired:
            cls.chrome.kill()
            cls.chrome.wait()

    def setUp(self):
        self.folder = Path(self.enterContext(tempfile.TemporaryDirectory(dir=self.state)))
        self.attempts = self.folder / "publish"
        self.enterContext(patch.object(publish, "ATTEMPTS", self.attempts))
        self.image = self.folder / "image.png"
        self.digest = image_file(self.image)
        self.counts = []

    def post(self, scenario="normal", *, image=True, replace_source=False):
        fixture = self

        class FixtureTab(BrowserTab):
            def __enter__(self):
                tab = super().__enter__()
                body = COMPOSER.replace("SCENARIO", json.dumps(scenario))
                try:
                    tab.browser("async page => { await page.route('**/*', route => "
                                "route.request().url() === 'https://x.com/home?lang=en' ? "
                                f"route.fulfill({{contentType:'text/html',body:{json.dumps(body)}}}) : "
                                "route.abort()); return JSON.stringify(true); }")
                    if replace_source:
                        fixture.image.write_bytes(b"a different file after validation")
                except (OSError, RuntimeError, TimeoutError, KeyboardInterrupt):
                    super().__exit__()
                    raise
                return tab

            def __exit__(self, *error):
                try:
                    fixture.counts.append(self.browser("async page => JSON.stringify([await page.evaluate(() => "
                                                       "window.selections), await page.evaluate(() => window.clicks)])"))
                finally:
                    super().__exit__(*error)

        args = ["post", "--browser", "local-cdp", "--account", "@Fixture", "--text", "A progress question?", "--timeout", "5"]
        if image:
            args.extend(["--image", str(self.image), "--image-sha256", self.digest])
        with patch.object(publish, "BrowserTab", FixtureTab), redirect_stdout(io.StringIO()) as out:
            publish.command("x", args, nullcontext())
        return out.getvalue()

    def record(self):
        files = list(self.attempts.glob("*.json"))
        self.assertEqual(len(files), 1)
        return json.loads(files[0].read_text())

    def test_pinned_image_confirms_once_and_keeps_the_legacy_text_key(self):
        original = self.image.read_bytes()
        self.assertIn("https://x.com/fixture/status/100", self.post(replace_source=True))
        self.assertEqual(self.record(), {"state": "confirmed", "url": "https://x.com/fixture/status/100",
                                         "image_sha256": self.digest})
        self.image.write_bytes(original)
        self.assertIn("already confirmed", self.post())
        with self.assertRaisesRegex(RuntimeError, "different media"):
            self.post(image=False)
        self.assertEqual(self.counts, [[1, 1]])

    def test_text_only_question_retains_the_old_attempt_and_confirmation(self):
        self.assertIn("https://x.com/fixture/status/100", self.post(image=False))
        self.assertEqual(self.record(), {"state": "confirmed", "url": "https://x.com/fixture/status/100"})
        self.assertIn("already confirmed", self.post(image=False))
        with self.assertRaisesRegex(RuntimeError, "different media"):
            self.post()
        self.assertEqual(self.counts, [[0, 1]])

    def test_delayed_role_group_preview_confirms_once(self):
        url = "https://x.com/fixture/status/100"
        self.assertIn(url, self.post("live-preview"))
        self.assertEqual(self.record(), {"state": "confirmed", "url": url, "image_sha256": self.digest})
        self.assertEqual(self.counts, [[1, 1]])

    def test_existing_draft_or_media_or_multiple_inputs_refuses_before_reservation(self):
        for scenario, message in (("draft", "already contains a draft"), ("existing", "already contains media"),
                                  ("multiple-inputs", "exactly one usable image input")):
            with self.subTest(scenario=scenario), self.assertRaisesRegex(RuntimeError, message):
                self.post(scenario)
        self.assertEqual(self.counts, [[0, 0], [0, 0], [0, 0]])
        self.assertEqual(list(self.attempts.glob("*.json")), [])

    def test_drift_extra_attachment_and_alerts_refuse_or_keep_the_record_pending(self):
        for scenario, message, clicks in (("drift", "preview bytes differ", 0), ("two", "exactly one attachment", 0),
                                           ("live-drift", "preview bytes differ", 0),
                                           ("live-two", "exactly one attachment", 0),
                                           ("alert", "displayed an alert", 0), ("post-alert", "after clicking Post", 1)):
            with self.subTest(scenario=scenario):
                with self.assertRaisesRegex(RuntimeError, message):
                    self.post(scenario)
                self.assertEqual(self.counts[-1], [1, clicks])
                self.assertEqual(self.record(), {"state": "pending", "image_sha256": self.digest})
                with self.assertRaisesRegex(RuntimeError, "earlier attempt may have submitted"):
                    self.post(image=False)
                next(self.attempts.glob("*.json")).unlink()

    def test_existing_status_link_never_confirms_another_click(self):
        with self.assertRaisesRegex(RuntimeError, "could not confirm the new X post link"):
            self.post("stale", image=False)
        self.assertEqual(self.counts, [[0, 1]])
        self.assertEqual(self.record(), {"state": "pending"})


if __name__ == "__main__":
    unittest.main()
