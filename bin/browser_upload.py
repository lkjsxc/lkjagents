"""Send one host file through the local Chrome extension or DevTools."""
from functools import partial
import json
import os
import stat
import time
from urllib.parse import urlsplit

from websocket import WebSocketException

from browser_client import BrowserTab
from browser_runtime import LOGIN, LockBusy, browser_ready, devtools_ready, operation_lock, plain_extension_ready
from browser_tabs import CDP


CHOOSER = "Page.fileChooserOpened"
LOCATE = r"""(url, query, allowText) => {
    if (location.href !== url || document.readyState === "loading") return null;
    if (query === null) return {x: innerWidth / 2, y: innerHeight / 2};

    function point(element) {
        if (!element.getClientRects().length) return null;
        element.scrollIntoView({block: "center", inline: "center", behavior: "instant"});
        const rect = element.getBoundingClientRect();
        const x = (Math.max(rect.left, 0) + Math.min(rect.right, innerWidth)) / 2;
        const y = (Math.max(rect.top, 0) + Math.min(rect.bottom, innerHeight)) / 2;
        return element.contains(document.elementFromPoint(x, y)) ? {x, y} : null;
    }

    let matches = [];
    try { matches = document.querySelectorAll(query); } catch (error) {
        if (error.name !== "SyntaxError") throw error;
    }
    for (const element of matches) {
        const position = point(element);
        if (position) return position;
    }
    if (!allowText) return null;
    const normalize = text => text.trim().replace(/\s+/g, " ");
    const wanted = normalize(query);
    for (const element of document.querySelectorAll("button, a, label, [role], span, div, li")) {
        // Menu items can append a shortcut hint on a second line (Google Drive does).
        const text = element.innerText || "";
        if (!element.getClientRects().length
            || (normalize(text) !== wanted && normalize(text.split("\n")[0]) !== wanted)) continue;
        const position = point(element);
        if (position) return position;
    }
    return null;
}"""

EXTENSION_UPLOAD = r"""async page => {
    const {url, controls} = __UPLOAD__;
    let chooser = false;
    let notify;
    const first = new Promise(resolve => { notify = resolve; });
    const opened = () => { chooser = true; notify(); };
    page.on("filechooser", opened);
    try {
        await page.goto(url, {waitUntil: "domcontentloaded", timeout: 15000});
        for (const control of controls) {
            const end = Date.now() + 8000;
            let point;
            do {
                point = await page.evaluate(([url, control]) => (__LOCATE__)(url, control, true), [url, control]);
                if (point) break;
                await page.waitForTimeout(100);
            } while (Date.now() < end && page.url() === url);
            if (!point || page.url() !== url) throw new Error("target page or control did not become ready");
            await page.mouse.click(point.x, point.y);
            if (chooser) break;
        }
        await Promise.race([first, page.waitForTimeout(4000)]);
    } finally {
        page.off("filechooser", opened);
    }
}"""


class UploadError(RuntimeError):
    pass


def web_url(url):
    parts = urlsplit(url)
    if parts.scheme in ("http", "https") and parts.hostname and "@" not in parts.netloc:
        return parts._replace(path=parts.path or "/").geturl()
    return None


def locate(call, url, query, *, allow_text=False):
    arguments = ", ".join(json.dumps(value) for value in (url, query, allow_text))
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        response = call("Runtime.evaluate", expression=f"({LOCATE})({arguments})", returnByValue=True)
        if "exceptionDetails" in response:
            break
        if point := response["result"].get("value"):
            return point
        time.sleep(0.1)
    raise UploadError("target page or control did not become ready")


def in_tab(cdp, args, path, result, url, target, *, navigate):
    session = cdp.call("Target.attachToTarget", targetId=target, flatten=True)["sessionId"]
    call = partial(cdp.call, session=session)
    call("Page.enable")  # Chromium can accept interception before it emits Page events.
    call("Page.bringToFront")
    if navigate and call("Page.navigate", url=url).get("errorText"):
        raise UploadError("could not open the target page")
    call("Page.setInterceptFileChooserDialog", enabled=True)

    for control in args.click:
        point = locate(call, url, control, allow_text=True)
        call("Input.dispatchMouseEvent", type="mouseMoved", **point)
        call("Input.dispatchMouseEvent", type="mousePressed", button="left", clickCount=1, **point)
        call("Input.dispatchMouseEvent", type="mouseReleased", button="left", clickCount=1, **point)

    chooser = cdp.wait_event(CHOOSER, session, 4 if args.click else 0)
    if chooser is None:
        point = locate(call, url, args.drop_target)
        # The coordinate query can receive a chooser that arrived at the deadline.
        chooser = cdp.wait_event(CHOOSER, session, 0)
    if chooser is not None:
        node = chooser.get("backendNodeId")
        frame = call("Page.getFrameTree")["frameTree"]["frame"]
        if not node or chooser.get("frameId") != frame["id"]:
            raise UploadError("the chooser did not identify a file input in the target page")
        if cdp.call("Target.getTargetInfo", targetId=target)["targetInfo"]["url"] != url:
            raise UploadError("the target page navigated before file selection")
        result.update(route="chooser", outcome="uncertain")
        call("DOM.setFileInputFiles", files=[str(path)], backendNodeId=node)
    else:
        result.update(route="drop", outcome="uncertain")
        data = {"items": [], "files": [str(path)], "dragOperationsMask": 1}
        call("Input.dispatchDragEvent", type="dragEnter", data=data, **point)
        call("Input.dispatchDragEvent", type="dragOver", data=data, **point)
        call("Input.dispatchDragEvent", type="drop", data=data, **point)
    result["outcome"] = "dispatched"


def cdp_upload(args, path, result, url, ready):
    with CDP(ready, watch=(CHOOSER,)) as cdp:
        matches = [(key, page["url"]) for key, page in cdp.targets().items()
                   if page["url"] == url or (url is None and web_url(page["url"]))]
        if len(matches) > 1 or (not matches and url is None):
            raise UploadError("select one web tab by its URL")
        if matches:
            target, url = matches[0]
            in_tab(cdp, args, path, result, url, target, navigate=False)
        else:
            target = cdp.call("Target.createTarget", url="about:blank")["targetId"]
            try:
                in_tab(cdp, args, path, result, url, target, navigate=True)
            finally:
                cdp.call("Target.closeTarget", targetId=target)


def extension_upload(args, path, result, url):
    if url is None or not args.click:
        raise UploadError("plain mode needs --url and --click controls that open a file chooser")
    code = EXTENSION_UPLOAD.replace("__LOCATE__", LOCATE).replace(
        "__UPLOAD__", json.dumps({"url": url, "controls": args.click}))
    with BrowserTab(browser="local-extension", client="crew-browser-upload", host_upload=True) as tab:
        ready = tab.tool("browser_run_code_unsafe", {"code": code}, timeout=22 + 8 * len(args.click))
        if ready.get("isError"):
            raise UploadError("target page or control did not become ready")
        result.update(route="chooser", outcome="uncertain")
        response = tab.tool("crew_file_upload", {"url": url, "file": str(path)}, timeout=20)
        outcome = response.get("outcome")
        if outcome == "dispatched":
            result["outcome"] = outcome
        else:
            if outcome == "failed":
                result.update(route=None, outcome="failed")
            raise UploadError(response.get("reason") or "the extension did not confirm file selection")


def upload(args, path, result):
    url = web_url(args.url) if args.url else None
    if args.url is not None and url is None:
        raise UploadError("--url must be an HTTP or HTTPS page URL")
    with operation_lock():
        if LOGIN.exists():
            raise UploadError("owner sign-in mode has browser uploads disabled")
        if ready := browser_ready() or devtools_ready():
            cdp_upload(args, path, result, url, ready)
            return
        if not plain_extension_ready():
            raise UploadError("upload needs paired plain Chrome Beta or an active local CDP browser")
    # The extension launcher takes its own lock against a mode change and rechecks plain Chrome.
    extension_upload(args, path, result, url)


def command(args):
    result = {"outcome": "failed", "route": None, "name": args.file.name, "size": None}
    try:
        path = args.file.expanduser().absolute()
        info = path.stat()
        if not stat.S_ISREG(info.st_mode) or not os.access(path, os.R_OK):
            raise UploadError("FILE must be a readable regular file")
        result.update(name=path.name, size=info.st_size)
        upload(args, path, result)
    except UploadError as exc:
        result["reason"] = str(exc)
    except LockBusy:
        result["reason"] = "the crew browser lifecycle is busy"
    except (OSError, RuntimeError, ValueError, WebSocketException, KeyboardInterrupt):
        result["reason"] = "could not complete the local browser upload command"
    print(json.dumps(result))
    return int("reason" in result)
