"""Install the Web Store extension and pair it on the private crew desktop."""
from contextlib import contextmanager
import csv
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess

from browser_extension import Desktop, EXTENSION, wait_for_window
from browser_runtime import BASE, PROFILE, TOKEN_PATTERN, binary, login, plain_browser_record
from browser_runtime import save_pairing_token, wait_until

MANAGE = f"chrome-extension://{EXTENSION}/manage.html"
MANAGE_APP = f"{EXTENSION}__manage.html".encode()
WEB_STORE_UPDATE = "https://clients2.google.com/service/update2/crx"
TOKEN_PREFIX = "PLAYWRIGHT_MCP_EXTENSION_TOKEN="


def installed():
    directory = PROFILE / "Default" / "Extensions" / EXTENSION
    return any(directory.glob("*/manifest.json"))


def plain_chrome():
    ready = plain_browser_record()
    if not ready:
        raise RuntimeError("start the crew Chrome Beta in plain mode before pairing")
    if ready["channel"] != "chrome-beta":
        raise RuntimeError(f"the crew plain browser is using {ready['channel']}; pairing requires Chrome Beta")
    return ready


def install_extension(executable):
    # Chrome's executable-relative external-extension directory is inside the crew's extracted Beta bundle.
    directory = Path(executable).parent / "extensions"
    if not directory.resolve().is_relative_to(BASE / "channels" / "chrome-beta"):
        raise RuntimeError("Chrome Beta is outside the crew bundle")
    directory.mkdir(mode=0o700, exist_ok=True)
    registration = directory / f"{EXTENSION}.json"
    settings = {"external_update_url": WEB_STORE_UPDATE}
    try:
        with registration.open("x") as stream:
            json.dump(settings, stream)
            stream.write("\n")
    except FileExistsError:
        if json.loads(registration.read_text()) != settings:
            raise RuntimeError("the crew Chrome Beta extension source is already configured differently")
    login(False, restart=True)
    wait_until(installed, 70)


def xdo(env, *args):
    return subprocess.check_output(["xdotool", *map(str, args)], env=env,
                                   stderr=subprocess.DEVNULL, text=True, timeout=4).strip()


def token_heading(desktop, window, env):
    from PIL import ImageGrab

    if int(xdo(env, "getactivewindow")) != window:
        return None
    origin = desktop.origin(window)
    geometry = xdo(env, "getwindowgeometry", window)
    width, height = map(int, re.search(r"Geometry: (\d+)x(\d+)", geometry).groups())
    left, top = origin
    shot = ImageGrab.grab(bbox=(left, top, left + width, top + height), xdisplay=env["DISPLAY"])
    stream = io.BytesIO()
    shot.resize((width * 2, height * 2)).save(stream, format="PNG")
    # OCR identifies the heading only. The image and OCR output stay in memory.
    result = subprocess.check_output(["tesseract", "stdin", "stdout", "-l", "eng", "--psm", "11", "tsv"],
                                     input=stream.getvalue(), stderr=subprocess.DEVNULL, timeout=9)
    lines = {}
    for word in csv.DictReader(io.StringIO(result.decode()), delimiter="\t"):
        if word["text"]:
            key = tuple(word[name] for name in ("block_num", "par_num", "line_num"))
            lines.setdefault(key, []).append(word)
    headings = [line[0] for line in lines.values() if len(line) == 1 and line[0]["text"] == "Token"]
    managed = any("Connected clients" == " ".join(word["text"] for word in line) for line in lines.values())
    if len(headings) != 1 or not managed:
        return None
    word = headings[0]
    return (left + (2 * int(word["left"]) + int(word["width"])) // 4,
            top + (2 * int(word["top"]) + int(word["height"])) // 4)


@contextmanager
def setup_window(desktop, pid, executable, env):
    before = desktop.apps(pid, MANAGE_APP)
    subprocess.run([executable, f"--user-data-dir={PROFILE}", "--profile-directory=Default", f"--app={MANAGE}"],
                   env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, timeout=7, check=True)
    window = wait_for_window(desktop, pid, before, app=MANAGE_APP)
    try:
        yield window
    finally:
        if window in desktop.apps(pid, MANAGE_APP):
            desktop.close(window)
            wait_until(lambda: window not in desktop.apps(pid, MANAGE_APP), 5)


def capture_pairing_value(window, env, point):
    if int(xdo(env, "getactivewindow")) != window:
        raise RuntimeError("the crew pairing window lost focus")
    # The extension's tab order places Copy to clipboard after its Token heading.
    xdo(env, "mousemove", *point, "click", 1, "key", "Tab", "Return")
    xclip = ["xclip", "-selection", "clipboard"]
    copied = subprocess.run([*xclip, "-out"], env=env, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, timeout=3).stdout
    value = re.fullmatch(TOKEN_PREFIX.encode() + TOKEN_PATTERN.encode() + rb"\s*", copied)
    if not value:
        raise RuntimeError("the extension's Copy to clipboard action did not return a pairing value")
    try:
        save_pairing_token(copied.decode().strip().removeprefix(TOKEN_PREFIX))
    finally:
        subprocess.run([*xclip, "-in", "-loops", "1"], env=env, input=b"",
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=3, check=True)


def provision():
    ready = plain_chrome()
    for command in ("xdotool", "xclip", "tesseract"):
        if not shutil.which(command):
            raise RuntimeError(f"install {command} to pair the extension on the crew desktop")
    executable = binary("chrome-beta")
    if not installed():
        install_extension(executable)
        ready = plain_chrome()
    env = {**os.environ, "DISPLAY": ready["display"], "XAUTHORITY": str(BASE / "Xauthority")}
    old_authority = os.environ.get("XAUTHORITY")
    os.environ["XAUTHORITY"] = env["XAUTHORITY"]
    pid = int(os.readlink(PROFILE / "SingletonLock").rsplit("-", 1)[1])

    def interrupted(*_):
        raise RuntimeError("crew extension pairing interrupted")

    previous = signal.signal(signal.SIGTERM, interrupted)
    try:
        with Desktop(ready["display"]) as desktop, setup_window(desktop, pid, executable, env) as window:
            point = wait_until(lambda: token_heading(desktop, window, env), 12)
            capture_pairing_value(window, env, point)
    finally:
        signal.signal(signal.SIGTERM, previous)
        if old_authority is None:
            os.environ.pop("XAUTHORITY", None)
        else:
            os.environ["XAUTHORITY"] = old_authority
