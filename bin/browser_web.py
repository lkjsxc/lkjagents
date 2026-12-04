"""Bounded text reads and one cropped screenshot from the crew browser."""

import argparse
import codecs
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import signal
import subprocess
import tempfile
from urllib.parse import urlsplit

from browser_client import BrowserTab
from browser_runtime import BASE, private_dir

DEFAULT_TEXT_LIMIT = 4000
MAX_HTML_BYTES = 1024 * 1024
CURL_SELECTOR = re.compile(r"(?:[.#][\w-]+|[a-zA-Z][\w-]*)\Z")
SHELL_TEXT = re.compile(r"(?:loading[.… ]*|please wait[.… ]*|enable javascript.*)", re.I)
AUTH_PATH = re.compile(r"/(?:login|sign-?in|log_in|oauth2?/authorize)(?:/|$)", re.I)
BLOCK_ELEMENTS = frozenset("""
    address article aside blockquote br dd details dialog div dl dt fieldset figcaption figure footer form
    h1 h2 h3 h4 h5 h6 header hr li main menu nav ol p pre section summary table td th tr ul
""".split())
VOID_ELEMENTS = frozenset("area base br col embed hr img input link meta param source track wbr".split())
HIDDEN_ELEMENTS = frozenset("head script style template noscript title".split())


def normalize(text, maximum):
    lines = (" ".join(line.split()) for line in text.splitlines())
    return "\n".join(line for line in lines if line)[:maximum].rstrip()


class StaticText(HTMLParser):
    """Recognize plain HTML and simple selectors. Use Chrome when styles or scripts determine the result."""

    def __init__(self, selector):
        super().__init__()
        self.selector = selector
        self.stack = []
        self.parts = []
        self.needs_browser = False
        self.scripted = False

    def handle_starttag(self, tag, pairs):
        attrs = dict(pairs)
        if tag == "script":
            self.scripted = True
        if (tag == "style" or tag == "link" and "stylesheet" in (attrs.get("rel") or "").lower().split()
                or tag == "meta" and (attrs.get("http-equiv") or "").lower() == "refresh"
                or tag == "input" and (attrs.get("type") or "").lower() == "password"
                or "style" in attrs):
            self.needs_browser = True

        hidden = (tag in HIDDEN_ELEMENTS or "hidden" in attrs or tag == "dialog" and "open" not in attrs
                  or bool(self.stack and self.stack[-1][1]))
        matched = (not self.selector or self.matches(tag, attrs) or bool(self.stack and self.stack[-1][2]))
        if matched and not hidden and tag in BLOCK_ELEMENTS:
            self.parts.append("\n")
        if tag not in VOID_ELEMENTS:
            self.stack.append((tag, hidden, matched))

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        if tag not in VOID_ELEMENTS:
            self.handle_endtag(tag)

    def handle_endtag(self, tag):
        for index in reversed(range(len(self.stack))):
            element, hidden, matched = self.stack[index]
            if element == tag:
                if matched and not hidden and tag in BLOCK_ELEMENTS:
                    self.parts.append("\n")
                del self.stack[index:]
                break

    def handle_data(self, data):
        if (not self.stack and not self.selector) or (self.stack and self.stack[-1][1:] == (False, True)):
            self.parts.append(data)

    def matches(self, tag, attrs):
        if self.selector[0] == "#":
            return attrs.get("id") == self.selector[1:]
        if self.selector[0] == ".":
            return self.selector[1:] in (attrs.get("class") or "").split()
        return tag == self.selector.lower()


def curl_text(url, selector, maximum):
    args = ["curl", "--disable", "--globoff", "--fail", "--silent", "--location", "--max-redirs", "5",
            "--proto", "=http,https", "--proto-redir", "=http,https", "--connect-timeout", "3",
            "--max-time", "8", "--max-filesize", str(MAX_HTML_BYTES), "--compressed",
            "--write-out", "\n%{content_type}\n%{url_effective}", "--", url]
    with subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as request:
        try:
            data = request.stdout.read(MAX_HTML_BYTES + 1)
        except BaseException:
            request.kill()
            raise
        if len(data) > MAX_HTML_BYTES:
            request.kill()
            return None
        if request.wait() or selector and not CURL_SELECTOR.fullmatch(selector):
            return None
    raw, content_type, effective_url = data.rsplit(b"\n", 2)

    final = urlsplit(effective_url.decode("utf-8", errors="replace"))
    if final.hostname == "accounts.google.com" or AUTH_PATH.search(final.path):
        return None
    mime = content_type.split(b";", 1)[0].strip().lower()
    if mime not in (b"text/html", b"application/xhtml+xml", b"text/plain"):
        return None
    charset = re.search(rb"""charset\s*=\s*["']?([-\w.]+)""", content_type, re.I)
    if charset is None and mime != b"text/plain":
        charset = re.search(rb"""<meta\b[^>]*\bcharset\s*=\s*["']?([-\w.]+)""", raw[:1024], re.I)
    encoding = charset[1].decode() if charset else "utf-8"
    try:
        text = raw.decode(codecs.lookup(encoding).name, errors="strict")
    except (LookupError, UnicodeError):
        return None
    if mime == b"text/plain":
        return (normalize(text, maximum) or None) if not selector else None

    reader = StaticText(selector)
    reader.feed(text)
    reader.close()
    visible = "".join(reader.parts)
    if reader.needs_browser or reader.scripted and any(SHELL_TEXT.fullmatch(line.strip()) for line in visible.splitlines()):
        return None
    if reader.scripted and not selector and re.search(r'<(?:div|main)\b[^>]*\bid=["\'](?:app|root|__next)["\'][^>]*>\s*</', text, re.I):
        return None
    return normalize(visible, maximum) or None


NAVIGATE = r"""
  let response;
  try {
    response = await page.goto(task.url, {waitUntil: "domcontentloaded", timeout: 15000});
  } catch {
    return fail("could not load the page");
  }
  if (response && response.status() >= 400) return fail("HTTP " + response.status());
  const url = new URL(page.url());
  if (url.hostname === "accounts.google.com" || /\/(?:login|sign-?in|log_in|oauth2?\/authorize)(?:\/|$)/i.test(url.pathname))
    return fail("sign-in is required in the crew browser");
"""


READ_TEXT = r"""async page => {
  const task = __TASK__;
  const fail = error => JSON.stringify({error});
  if (task.selector) {
    const valid = await page.evaluate(selector => {
      try { document.querySelector(selector); return true; } catch { return false; }
    }, task.selector);
    if (!valid) return fail("invalid CSS selector");
  }
""" + NAVIGATE + r"""
  const extract = ({selector, maximum}) => {
    if (!document.body) return "";
    const isShell = text => /^(?:loading[.… ]*|please wait[.… ]*|enable javascript.*)$/i.test(text);
    if (!selector) {
      for (const region of document.querySelectorAll("main, #app, #root, #__next")) {
        if (region.getClientRects().length && isShell((region.innerText ?? "").trim())) return "";
      }
    }
    const elements = selector ? document.querySelectorAll(selector) : [document.body];
    const parts = [];
    const included = new Set();
    let length = 0;
    for (const element of elements) {
      let skip = false;
      for (let ancestor = element; ancestor; ancestor = ancestor.parentElement) {
        const style = getComputedStyle(ancestor);
        if (included.has(ancestor) || style.display === "none" || style.contentVisibility === "hidden" ||
            style.opacity === "0") {
          skip = true;
          break;
        }
      }
      if (skip) continue;
      const text = (element.innerText ?? "").trim();
      if (!text || isShell(text)) continue;
      parts.push(text);
      included.add(element);
      for (const character of text) {
        if (++length >= maximum) break;
      }
      if (length >= maximum) break;
    }
    const text = parts.join("\n").replace(/[^\S\n]+/g, " ").replace(/ *\n[ \n]*/g, "\n");
    let end = 0;
    let count = 0;
    for (const character of text) {
      end += character.length;
      if (++count === maximum) break;
    }
    return text.slice(0, end);
  };
  try {
    const ready = await page.waitForFunction(extract, task, {timeout: 6500, polling: 150});
    return JSON.stringify({text: await ready.jsonValue()});
  } catch {
    return fail(task.selector ? "no visible text matches the CSS selector" : "the page has no visible text");
  }
}"""


TAKE_SHOT = r"""async page => {
  const task = __TASK__;
  const fail = error => JSON.stringify({error});
  await page.setViewportSize({width: task.width, height: Math.min(1000, Math.round(task.width * 0.75))});
  if (task.selector) {
    const valid = await page.evaluate(selector => {
      try { document.querySelector(selector); return true; } catch { return false; }
    }, task.selector);
    if (!valid) return fail("invalid CSS selector");
  }
""" + NAVIGATE + r"""
  await page.waitForLoadState("load", {timeout: 4000}).catch(() => {});
  const crop = task.selector && page.locator("css=" + task.selector).filter({visible: true}).first();
  try {
    if (crop) {
      const found = await crop.waitFor({timeout: 6500}).then(() => true, () => false);
      if (!found) return fail("no visible element matches the CSS selector");
      await crop.evaluate(el => el.scrollIntoView({block: "center", inline: "nearest", behavior: "instant"}),
                          null, {timeout: 3000});
    }
    const waitForAssets = async region => {
      const images = (region ? [region, ...region.querySelectorAll("img")] : [...document.images])
        .filter(el => el instanceof HTMLImageElement).filter(el => {
          if (region) return true;
          const box = el.getBoundingClientRect();
          return box.bottom > 0 && box.right > 0 && box.top < innerHeight && box.left < innerWidth;
        }).slice(0, 64);
      await Promise.race([
        Promise.allSettled([document.fonts.ready, ...images.map(img => img.decode())]),
        new Promise(resolve => setTimeout(resolve, 3000)),
      ]);
    };
    if (crop) await crop.evaluate(waitForAssets, null, {timeout: 5000});
    else await page.evaluate(waitForAssets, null);
    let clip;
    if (crop) {
      clip = await crop.evaluate(el => {
        const bounds = el.getBoundingClientRect();
        return {x: bounds.left + scrollX, y: bounds.top + scrollY, width: bounds.width, height: bounds.height};
      }, null, {timeout: 3000});
      if (clip.width < 1 || clip.height < 1) return fail("selector matches no visible area");
      if (clip.width * clip.height > 8e6 || Math.max(clip.width, clip.height) > 4096)
        return fail("selector matches a large area. Choose a smaller crop");
    }
    await page.screenshot({
      path: task.path, type: "jpeg", quality: 74, scale: "css", animations: "disabled", timeout: 10000,
      ...(clip ? {clip, fullPage: true} : {}),
    });
    return JSON.stringify({ok: true});
  } catch {
    return fail(crop ? "could not capture the selected element" : "could not capture the viewport");
  }
}"""


def run_page(script, task, *, visual=False):
    with BrowserTab(browser="local", visual=visual, client="crew-web") as tab:
        result = tab.browser(script.replace("__TASK__", json.dumps(task), 1), timeout=60)
    if "error" in result:
        raise RuntimeError(result["error"])
    return result


def shot(args):
    from PIL import Image

    base = BASE / "shots"
    private_dir(base)
    directory = Path(tempfile.mkdtemp(prefix="shot-", dir=base))
    path = directory / "page.jpg"
    try:
        run_page(TAKE_SHOT, {"url": args.url, "selector": args.selector, "width": args.width,
                             "path": str(path)}, visual=True)
        with Image.open(path) as image:
            if image.width > args.width:
                height = max(1, round(image.height * args.width / image.width))
                image.resize((args.width, height), Image.Resampling.LANCZOS).save(path, quality=74, optimize=True)
    except BaseException:
        path.unlink(missing_ok=True)
        directory.rmdir()
        raise
    print(path)


def bounded_int(minimum, maximum):
    def parse(value):
        number = int(value)
        if not minimum <= number <= maximum:
            raise argparse.ArgumentTypeError(f"must be between {minimum} and {maximum}")
        return number
    return parse


def interrupt(signum, frame):
    raise KeyboardInterrupt


def command(argv):
    parser = argparse.ArgumentParser(prog="crew web")
    sub = parser.add_subparsers(dest="action", required=True)
    read = sub.add_parser("text", help="read bounded visible text")
    capture = sub.add_parser("shot", help="save a cropped JPEG and print its path")
    for action in (read, capture):
        action.add_argument("url")
        action.add_argument("--selector", metavar="CSS")
    read.add_argument("--max", type=bounded_int(1, 20000), default=DEFAULT_TEXT_LIMIT, metavar="N")
    capture.add_argument("--width", type=bounded_int(1, 1600), default=800, metavar="N")
    args = parser.parse_args(argv)
    try:
        url = urlsplit(args.url)
        if url.scheme not in ("http", "https") or not url.hostname or url.username is not None:
            raise ValueError
    except ValueError:
        parser.error("URL must be HTTP or HTTPS without embedded credentials")
    if args.selector is not None and not args.selector.strip():
        parser.error("CSS selector must be nonempty")
    signal.signal(signal.SIGTERM, interrupt)
    if args.action == "shot":
        shot(args)
    else:
        try:
            text = curl_text(args.url, args.selector, args.max)
        except (OSError, ValueError, subprocess.SubprocessError):
            text = None
        if text is None:
            result = run_page(READ_TEXT, {"url": args.url, "selector": args.selector, "maximum": args.max})
            text = normalize(result["text"], args.max)
        print(text)
