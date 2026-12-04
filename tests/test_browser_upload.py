"""Host upload qualification with real CDP input and a disposable Chrome profile."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from queue import Queue
import subprocess
import sys
import tempfile
from threading import Thread
import time
import unittest
from urllib.parse import quote
from urllib.request import ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parents[1]
PAGE = rb"""<!doctype html>
<button id="new">New</button>
<button id="upload" hidden>File upload</button>
<div id="drop" style="width: 200px; height: 200px">Drop here</div>
<script>
const menu = document.querySelector("#new");
const upload = document.querySelector("#upload");
const drop = document.querySelector("#drop");
const center = location.pathname === "/center";
if (center) drop.style.cssText = "position: fixed; inset: 40%";
const report = (route, file, trusted) => navigator.sendBeacon("/receipt", new Blob([
    JSON.stringify({route, name: file?.name, size: file?.size, trusted}) + "\n", file || ""
]));
menu.onclick = event => { if (event.isTrusted) upload.hidden = false; };
upload.onclick = event => {
    if (!event.isTrusted) return;
    const input = document.createElement("input");
    input.type = "file";
    input.hidden = true;
    input.onchange = change => report("chooser", input.files[0], change.isTrusted);
    document.body.append(input);
    input.click();
};
drop.ondragover = event => event.preventDefault();
drop.ondrop = event => {
    event.preventDefault();
    report("drop", event.dataTransfer.files[0], event.isTrusted && (center || !upload.hidden));
};
</script>"""


class FixturePage(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(PAGE)))
        self.end_headers()
        self.wfile.write(PAGE)

    def do_POST(self):
        if self.path != "/receipt":
            self.send_error(404)
            return
        header, payload = self.rfile.read(int(self.headers["Content-Length"])).split(b"\n", 1)
        self.server.receipts.put((json.loads(header), payload))
        self.send_response(204)
        self.end_headers()


def chrome_binary():
    if override := os.environ.get("CREW_TEST_CHROME"):
        return Path(override)
    cache = Path(os.environ.get("PLAYWRIGHT_BROWSERS_PATH", Path.home() / ".cache/ms-playwright"))
    candidates = sorted(cache.glob("chromium-*/chrome-linux*/chrome"),
                        key=lambda path: int(path.parents[1].name.split("-")[-1]), reverse=True)
    return next((path for path in candidates if os.access(path, os.X_OK)), None)


def invoke_upload(test, state, base, file, *args, code=0, prefix=()):
    binary = os.environ.get("CREW_TEST_BINARY")
    cli = [binary] if binary else [sys.executable, "-I", str(ROOT / "bin/crew-adapters")]
    result = subprocess.run([*prefix, *cli, "browser", "upload", str(file), *args],
                            env={**os.environ, "CREW_STATE": str(state),
                                 "CREW_BROWSER_DIR": str(base), "CREW_ADAPTER_ROOT": str(ROOT)},
                            capture_output=True, text=True, timeout=40)
    test.assertEqual(result.returncode, code, (result.stdout, result.stderr))
    test.assertEqual(result.stderr, "")
    test.assertEqual(len(result.stdout.splitlines()), 1)
    return json.loads(result.stdout)


def assert_received(test, result, receipts, route, *, trusted=True):
    test.assertEqual(result, {"outcome": "dispatched", "route": route,
                              "name": "synthetic deck.pptx", "size": 19})
    test.assertEqual(receipts.get(timeout=5),
                     ({"route": route, "name": "synthetic deck.pptx", "size": 19, "trusted": trusted},
                      b"fixture deck bytes\n"))


class BrowserUploadFixture(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        chrome = chrome_binary()
        if chrome is None:
            raise unittest.SkipTest("install Playwright Chromium or set CREW_TEST_CHROME")
        cls.state = Path(cls.enterClassContext(tempfile.TemporaryDirectory(prefix="crew-upload-test-")))
        cls.base = cls.state / "browser"
        profile = cls.base / "profile"
        profile.mkdir(parents=True)
        cls.ready = cls.base / "ready.json"
        cls.file = cls.state / "synthetic deck.pptx"
        cls.file.write_bytes(b"fixture deck bytes\n")
        cls.chrome = subprocess.Popen(
            [str(chrome), "--headless", "--no-sandbox", "--disable-background-networking",
             "--no-proxy-server", "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
             "--remote-debugging-port=0", f"--user-data-dir={profile}", "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        cls.addClassCleanup(cls.stop_chrome)
        portfile = profile / "DevToolsActivePort"
        deadline = time.monotonic() + 15
        while not portfile.exists():
            if cls.chrome.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("fixture Chrome failed to start")
            time.sleep(0.1)
        port, path = portfile.read_text().splitlines()
        cls.endpoint = f"http://127.0.0.1:{port}"
        cls.record = {"channel": "chromium", "cdp_port": int(port), "cdp_path": path}
        cls.http = build_opener(ProxyHandler({}))

        server = cls.enterClassContext(ThreadingHTTPServer(("127.0.0.1", 0), FixturePage))
        cls.receipts = server.receipts = Queue()
        cls.site = f"http://127.0.0.1:{server.server_port}"
        reader = Thread(target=server.serve_forever)
        reader.start()
        cls.addClassCleanup(cls.stop_server, server, reader)

    @classmethod
    def stop_chrome(cls):
        cls.chrome.terminate()
        try:
            cls.chrome.wait(timeout=5)
        except subprocess.TimeoutExpired:
            cls.chrome.kill()
            cls.chrome.wait()

    @staticmethod
    def stop_server(server, reader):
        server.shutdown()
        reader.join()

    def devtools(self, path, *, method="GET"):
        with self.http.open(Request(self.endpoint + "/json/" + path, method=method), timeout=5) as response:
            return response.read()

    def tab(self, url):
        page = json.loads(self.devtools("new?" + quote(url, safe=""), method="PUT"))
        self.addCleanup(self.devtools, "close/" + page["id"])

    def invoke(self, *args, code=0):
        return invoke_upload(self, self.state, self.base, self.file, *args, code=code)

    def assert_received(self, result, route):
        assert_received(self, result, self.receipts, route)

    def test_hidden_chooser_in_existing_tab(self):
        self.ready.write_text(json.dumps(self.record))
        self.addCleanup(self.ready.unlink)
        url = self.site + "/chooser"
        self.tab(url)
        self.assert_received(self.invoke("--url", url, "--click", "#new", "--click", "File upload"), "chooser")

    def test_drop_when_click_does_not_open_chooser(self):
        self.tab(self.site + "/drop")
        self.assert_received(self.invoke("--click", "New", "--drop-target", "#drop"), "drop")

    def test_direct_drop_at_viewport_center(self):
        url = self.site + "/center"
        self.tab(url)
        self.assert_received(self.invoke("--url", url), "drop")

    def test_missing_tab_is_opened_and_closed(self):
        url = self.site + "/open"
        self.assert_received(self.invoke("--url", url, "--click", "New", "File upload"), "chooser")
        self.assertNotIn(url, {page["url"] for page in json.loads(self.devtools("list"))})

    def test_plain_mode_refuses_without_opening_a_tab(self):
        marker = self.base / "login-mode"
        marker.write_text("chromium\n")
        self.addCleanup(marker.unlink)
        result = self.invoke("--url", self.site + "/disabled", code=1)
        self.assertEqual(result["outcome"], "failed")
        self.assertIn("sign-in mode", result["reason"])
        self.assertNotIn(self.site + "/disabled", {page["url"] for page in json.loads(self.devtools("list"))})


if __name__ == "__main__":
    unittest.main()
