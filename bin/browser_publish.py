"""Publish explicitly supplied content through a single signed-in crew tab."""

import argparse
import base64
import hashlib
from io import BytesIO
import json
import os
from pathlib import Path, PurePosixPath
import re
import signal
import stat
import subprocess

from browser_client import BrowserTab
from browser_runtime import BASE, atomic_write, locked, private_dir
from browser_transport import BROWSERS, remote_lock, select
from browser_web import bounded_int, interrupt

ORIGINS = {"youtube": "https://studio.youtube.com", "x": "https://x.com"}
SCRIPT = Path(__file__).resolve().parents[1] / "browser/publish.js"
ATTEMPTS = BASE / "publish"
CHANNEL = re.compile(r"UC[A-Za-z0-9_-]{22}\Z")
ACCOUNT = re.compile(r"[A-Za-z0-9_]{1,15}\Z")
IMAGE_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,119}\.(png|jpe?g)\Z", re.ASCII | re.I)
IMAGE_LIMIT = 5 * 1024 * 1024

# Send the staged path through stdin to keep it out of the remote shell command.
REMOTE_HASH = (
    "import hashlib,json,os,stat,sys;"
    'f=open(json.load(sys.stdin),"rb");'
    's=os.fstat(f.fileno());'
    'assert stat.S_ISREG(s.st_mode) and s.st_size;'
    'print(hashlib.file_digest(f,"sha256").hexdigest());'
    't=os.fstat(f.fileno());'
    'assert (s.st_size,s.st_mtime_ns)==(t.st_size,t.st_mtime_ns)'
)


def text_file(path):
    with path.open(encoding="utf-8", newline="") as source:
        return source.read(20000)


def validate_text(parser, value, label, limit, *, empty=False, multiline=True):
    if (not empty and not value.strip()) or len(value) > limit or any(ord(c) < 32 and c != "\n" for c in value):
        parser.error(f"{label} must be valid text up to {limit} characters with LF line endings")
    if not multiline and "\n" in value:
        parser.error(f"{label} must fit on one line")
    return value


def fingerprint(path):
    info = path.stat()
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns


def video_details(path, browser):
    if browser == "remote":
        host = os.environ.get("EDGE_HOST")
        if not host or host.startswith("-"):
            raise RuntimeError("set EDGE_HOST explicitly for the remote browser")
        if not PurePosixPath(path).is_absolute():
            raise RuntimeError("stage the video on remote and supply its absolute path")
        checked = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", host,
             f"python3 -c '{REMOTE_HASH}'"],
            input=json.dumps(path), text=True, capture_output=True, timeout=300,
        )
        digest = checked.stdout.strip()
        if checked.returncode or not re.fullmatch(r"[a-f0-9]{64}", digest):
            raise RuntimeError("could not hash the staged video on remote")
        return path, digest, None

    local = Path(path).expanduser().resolve(strict=True)
    if not local.is_file() or local.stat().st_size == 0:
        raise RuntimeError("the video must be a nonempty file")
    info = fingerprint(local)
    with local.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    if fingerprint(local) != info:
        raise RuntimeError("the video changed while it was being read")
    return str(local), digest, info


def image_details(path, approved_digest):
    name = path.name
    match = IMAGE_NAME.fullmatch(name)
    if not match:
        raise RuntimeError("use a simple PNG or JPEG filename with ASCII letters, numbers, dots, hyphens or underscores")
    if not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError("the image must be a regular file")
    # Read a bounded snapshot once. The browser receives these exact bytes, even if the path later changes.
    with open(path, "rb", opener=lambda name, flags: os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK)) as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= IMAGE_LIMIT:
            raise RuntimeError("the image must be a nonempty regular file of at most 5 MiB")
        data = source.read(IMAGE_LIMIT + 1)
    if len(data) != info.st_size or hashlib.sha256(data).hexdigest() != approved_digest:
        raise RuntimeError("the image bytes differ from --image-sha256")

    try:
        from PIL import Image
    except ImportError as error:
        raise RuntimeError("X image validation requires Pillow (python3-pil)") from error
    expected = "PNG" if match[1].lower() == "png" else "JPEG"
    trailer = b"\x00\x00\x00\x00IEND\xaeB\x60\x82" if expected == "PNG" else b"\xff\xd9"
    try:
        with Image.open(BytesIO(data), formats=[expected]) as image:
            if (image.get_format_mimetype() not in {"image/png", "image/jpeg"} or
                    getattr(image, "is_animated", False) or image.width * image.height > 24_000_000 or
                    not data.endswith(trailer)):
                raise RuntimeError("use a complete static PNG or JPEG of at most 24 megapixels")
            image.verify()
        with Image.open(BytesIO(data), formats=[expected]) as image:
            image.load()
    except (OSError, SyntaxError, TypeError, ValueError, Image.DecompressionBombError) as error:
        raise RuntimeError("the file contents must be a valid static image matching the filename extension") from error
    return {"name": name, "mimeType": "image/png" if expected == "PNG" else "image/jpeg",
            "size": len(data), "sha256": approved_digest}, data


def attempt_path(provider, account, content):
    private_dir(ATTEMPTS)
    key = hashlib.sha256(json.dumps([provider, account, content]).encode()).hexdigest()
    return ATTEMPTS / f"{provider}-{key}.json"


def read_attempt(path, image_digest=None):
    if not path.exists():
        return None
    entry = json.loads(path.read_text())
    if entry["state"] == "confirmed":
        if entry.get("image_sha256") != image_digest:
            raise RuntimeError(f"this X post text already has a confirmed submission with different media ({entry['url']})")
        return entry["url"]
    raise RuntimeError(f"an earlier attempt may have submitted. Check the provider before retrying ({path})")


def write_attempt(path, state, **data):
    atomic_write(path, json.dumps({"state": state, **data}) + "\n")
    # Persist the record before any action that can outlive this process.
    with path.open("rb") as saved:
        os.fsync(saved.fileno())
    directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def run_step(tab, script, task, phase, timeout):
    data = {**task, "phase": phase, "timeout": timeout}
    result = tab.browser(script.replace("__TASK__", json.dumps(data), 1), timeout=timeout + 25)
    if result.get("error"):
        raise RuntimeError(result["error"])
    return result


def run(provider, args, browser):
    check = args.action == "check"
    task = {"provider": provider, "origin": ORIGINS[provider], "check": check}
    account = args.channel if provider == "youtube" else args.account
    task["channel" if provider == "youtube" else "account"] = account
    info = None
    path = None
    image_bytes = None
    image_digest = None
    if not check:
        if provider == "youtube":
            video, content, info = video_details(args.video, browser)
            task.update(video=video, title=args.title, description=args.description,
                        visibility=args.visibility, kids=args.made_for_kids == "yes")
        else:
            content = args.text
            task["text"] = content
            if args.image is not None:
                image_digest = args.image_sha256
                task["image"], image_bytes = image_details(args.image.expanduser(), image_digest)
        path = attempt_path(provider, account, content)
        with locked("publish.lock"):
            prior = read_attempt(path, image_digest)
        if prior:
            print(f"{provider} already confirmed {prior}")
            return

    script = SCRIPT.read_text()
    with BrowserTab(browser=browser, visual=provider == "youtube", client=f"crew-{provider}") as tab:
        prepared = run_step(tab, script, task, "prepare", 45)
        if prepared.get("ready") is not True:
            raise RuntimeError("the provider did not confirm the account and fields are ready")
        if check:
            print(f"{provider} signed in and {'upload dialog' if provider == 'youtube' else 'composer'} ready")
            return
        if info is not None and fingerprint(Path(task["video"])) != info:
            raise RuntimeError("the video changed before attachment")
        media = {"image_sha256": image_digest} if image_digest else {}
        with locked("publish.lock"):
            prior = read_attempt(path, image_digest)
            if not prior:
                write_attempt(path, "pending", **media)
        if prior:
            print(f"{provider} already confirmed {prior}")
            return
        try:
            if image_bytes is not None:
                attached = run_step(tab, script, {**task, "imageData": base64.b64encode(image_bytes).decode("ascii")},
                                    "attach", 45)
                if attached.get("attached") is not True:
                    raise RuntimeError("the browser did not confirm image selection")
            url = run_step(tab, script, task, "submit", args.timeout).get("url")
            pattern = (r"https://youtu\.be/[A-Za-z0-9_-]{11}" if provider == "youtube"
                       else rf"{re.escape(ORIGINS['x'])}/{re.escape(account)}/status/[0-9]+")
            if not url or not re.fullmatch(pattern, url, re.I):
                raise RuntimeError("the provider did not confirm a submission URL")
            with locked("publish.lock"):
                write_attempt(path, "confirmed", url=url, **media)
        except (OSError, RuntimeError, ValueError, TimeoutError, KeyboardInterrupt) as error:
            detail = str(error).strip() or "interrupted"
            raise RuntimeError(f"{detail}. The submission is unconfirmed. Check the provider before retrying ({path})") from error
    print(f"{provider} {url}")


def command(provider, argv, edge_lock):
    parser = argparse.ArgumentParser(prog=f"crew {provider}")
    sub = parser.add_subparsers(dest="action", required=True)
    check = sub.add_parser("check", help="verify sign-in and open an empty form")
    publish = sub.add_parser("upload" if provider == "youtube" else "post")
    account_arg = "--channel" if provider == "youtube" else "--account"
    for child in (check, publish):
        child.add_argument("--browser", choices=BROWSERS)
        child.add_argument(account_arg, required=child is publish)
    publish.add_argument("--timeout", type=bounded_int(1, 7200), default=1800 if provider == "youtube" else 90,
                         metavar="SECONDS")
    if provider == "youtube":
        publish.add_argument("video", metavar="FILE")
        publish.add_argument("--title", required=True)
        description = publish.add_mutually_exclusive_group(required=True)
        description.add_argument("--description")
        description.add_argument("--description-file", type=Path)
        publish.add_argument("--visibility", choices=("private", "unlisted", "public"), required=True)
        publish.add_argument("--made-for-kids", choices=("yes", "no"), required=True)
    else:
        content = publish.add_mutually_exclusive_group(required=True)
        content.add_argument("--text")
        content.add_argument("--text-file", type=Path)
        publish.add_argument("--image", type=Path, metavar="FILE", help="attach one local PNG or JPEG")
        publish.add_argument("--image-sha256", metavar="HEX", help="SHA-256 of the chosen image bytes")

    args = parser.parse_args(argv)
    browser = select(args.browser)
    if provider == "youtube":
        if args.channel is not None and not CHANNEL.fullmatch(args.channel):
            parser.error("--channel must be a YouTube channel ID beginning with UC")
        if args.action != "check":
            validate_text(parser, args.title, "title", 100, multiline=False)
            if args.description_file is not None:
                args.description = text_file(args.description_file)
            validate_text(parser, args.description, "description", 5000, empty=True)
    else:
        if args.account is not None:
            args.account = args.account.removeprefix("@").lower()
            if not ACCOUNT.fullmatch(args.account):
                parser.error("--account must be an X handle")
        if args.action != "check":
            if (args.image is None) != (args.image_sha256 is None):
                parser.error("--image and --image-sha256 must be supplied together")
            if args.image is not None:
                if browser == "remote":
                    parser.error("X image attachments require --browser local")
                if not re.fullmatch(r"[a-fA-F0-9]{64}", args.image_sha256):
                    parser.error("--image-sha256 must be 64 hexadecimal characters")
                args.image_sha256 = args.image_sha256.lower()
            if args.text_file is not None:
                args.text = text_file(args.text_file)
            # X computes the public limit with weighted characters and shortened links.
            validate_text(parser, args.text, "post", 2000)

    signal.signal(signal.SIGTERM, interrupt)
    with remote_lock(browser, edge_lock):
        run(provider, args, browser)
