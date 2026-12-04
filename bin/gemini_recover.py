"""Read one recorded Gemini Web conversation in its original local browser."""
from functools import partial
import json
import os
import re
import stat
import subprocess
import time

from browser_client import BrowserTab
from browser_extension import Desktop, lease_records, owns_window
from browser_requests import readable_answer, save_result, write
from browser_runtime import (
    BASE, check_desktop_idle, desktop_guard_environment, gemini_browser_ready, plain_browser_record,
    private_dir,
)
from crew_private import read_bytes
from gemini_brief import MAX_EXACT_ANSWER, parse_brief
from gemini_evidence import ACCOUNT_OVERLAY, browser_call, verified_web_readback
from gemini_session import MODELS
from gemini_web import WEB_BRIEF_TEXT
from gemini_turn import CONVERSATION_URL, TURN_FILE, WEB_ORIGIN, WEB_PROMPT_MATCH, turn_lock


OPEN = r"""async page => {
 const {url} = __TASK__;
 const entry = url + "?hl=en";
 let blocked = false, fetched = false;
 await page.route("**/*", async route => {
   const request = route.request();
   const origin = new URL(request.url()).origin;
   if (origin === "https://accounts.google.com" || origin === "https://consent.google.com")
     return route.abort("blockedbyclient");
   if (!request.isNavigationRequest()) return route.continue();
   if (fetched || request.method() !== "GET" || request.url() !== entry || request.frame() !== page.mainFrame())
     return route.abort("blockedbyclient");
   fetched = true;
   try {
     // Browser navigation could follow a redirect before a page route sees its target.
     const response = await route.fetch({maxRedirects:0, timeout:12000});
     try {
       if (response.status() >= 300) {
         blocked = true;
         return await route.abort("blockedbyclient");
       }
       return await route.fulfill({response});
     } finally { await response.dispose(); }
   } catch {
     await route.abort("failed").catch(() => {});
   }
 });
 try {
   await page.goto(entry,{waitUntil:"domcontentloaded",timeout:18000});
   return JSON.stringify({state:"opened"});
 } catch {
   return JSON.stringify({state:blocked ? "navigation_blocked" : "navigation_unavailable"});
 }
}"""


READ = r"""async page => {
 const task = __TASK__;
 return JSON.stringify(await page.evaluate(async task => {
   __PROMPT_MATCH__
   __ACCOUNT_OVERLAY__
   const locationState = () => {
     if (conversationURL() !== task.url) return "origin_or_link_changed";
     if (accountOverlay()) return "account_gate";
     if (document.visibilityState !== "visible" || !document.hasFocus()) return "foreground_lost";
     return null;
   };
   const blocked = locationState();
   if (blocked) return {state:blocked};
   const matched = await exactQuery(task.url);
   const changed = locationState();
   if (changed) return {state:changed};
   if (!matched) return {state:"unmatched"};
   const {query,text} = matched;
   const [reply, extra] = document.querySelectorAll("model-response");
   if (!reply || extra || !visible(reply) || query.contains(reply) ||
       !(query.compareDocumentPosition(reply) & Node.DOCUMENT_POSITION_FOLLOWING))
     return {state:"waiting"};
   const body = [...reply.querySelectorAll(".model-response-text, message-content")].find(visible);
   if ([...reply.querySelectorAll('error-message, [data-test-id*="error"]')].some(visible))
     return {state:"provider_error"};
   const label = el => (el.getAttribute("aria-label") || el.innerText || "").trim();
   const buttons = root => [...root.querySelectorAll('button,[role="button"]')].filter(visible);
   const stop = buttons(document).some(el => /^Stop(?: (?:response|generation|generating)\b|$)/i.test(label(el)));
   const busy = !!(reply.closest('[aria-busy="true"]') || reply.querySelector('[aria-busy="true"]'));
   const completion = buttons(reply).some(el => !body?.contains(el) &&
     /^(?:Copy(?: response| text| to clipboard)?|Good response|Bad response|Regenerate(?: response)?|コピー|良い回答|悪い回答|やり直す)[.!]?$/i.test(label(el)));
   return {state:"owned", visibility:document.visibilityState, focused:document.hasFocus(),
     stop, aria_busy:busy, completion_control:completion, answer:stop || busy || !body ? "" : task.format === "brief" ? (__BRIEF_TEXT__)(body) : body.innerText,
     final_line_in_prompt:!!task.final_line && text.includes(task.final_line.replace(/\s+/g, " "))};
 },task));
}""".replace("__PROMPT_MATCH__", WEB_PROMPT_MATCH).replace("__ACCOUNT_OVERLAY__", ACCOUNT_OVERLAY).replace("__BRIEF_TEXT__", WEB_BRIEF_TEXT)


def activate_owned_window(tab, desktop, ready):
    display = ready["display"]
    matches = []
    for _, lease in lease_records(BASE):
        if lease["broker_pid"] == tab.process.pid and lease["display"] == display:
            matches.append(lease)
    if len(matches) != 1:
        raise RuntimeError("could not identify one owned extension window")
    lease = matches[0]
    if not owns_window(desktop, lease):
        raise RuntimeError("the owned extension window has closed")
    check_desktop_idle(ready)
    subprocess.run(["xdotool", "windowactivate", "--sync", str(lease["window"])], check=True, timeout=5,
                   env={**os.environ, "DISPLAY": display}, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def recovery_environment():
    # The exact GET uses Playwright's Node HTTP parser. Signed-in Gemini can exceed its default header limit.
    options = f'{os.environ.get("NODE_OPTIONS", "")} --max-http-header-size=65536'.strip()
    return {**os.environ, "NODE_OPTIONS": options}


def read_owned_turn(tab, identity, *, timeout, parse_answer, final_line, check_input):
    opened = browser_call(tab, OPEN, {"url": identity["url"]}, timeout=22)
    if opened["state"] != "opened":
        raise RuntimeError(opened["state"])
    task = {key: identity[key] for key in ("origin", "prompt_sha256", "url")}
    task["final_line"] = final_line
    task["format"] = identity.get("format")
    end = time.monotonic() + timeout
    while (remaining := end - time.monotonic()) > 0:
        check_input()
        view = browser_call(tab, READ, task, timeout=min(8, remaining))
        if view["state"] not in ("waiting", "unmatched", "owned"):
            raise RuntimeError(view["state"])
        if verified := verified_web_readback(view, parse_answer=parse_answer, final_line=final_line):
            check_input()
            return view, verified
        time.sleep(min(1, max(0, end - time.monotonic())))
    raise RuntimeError("no complete response for the exact owned turn before the recovery deadline")


def read_turn(identity, *, timeout, parse_answer, final_line):
    options = {"timeout": timeout, "parse_answer": parse_answer, "final_line": final_line}
    if identity.get("browser_instance") == "gemini":
        if not gemini_browser_ready():
            raise RuntimeError("recovery needs the Gemini browser in CDP mode")
        with BrowserTab(browser="local", instance="gemini", keep_active=True, client="crew-gemini-recovery",
                        env=recovery_environment()) as tab:
            return read_owned_turn(tab, identity, check_input=lambda: None, **options)

    ready = plain_browser_record()
    if not ready or ready["channel"] != "chrome-beta":
        raise RuntimeError("Gemini Web recovery needs the crew's already-plain Chrome Beta")
    os.environ["XAUTHORITY"] = str(BASE / "Xauthority")
    with Desktop(ready["display"]) as desktop:
        generation = check_desktop_idle(ready, wait=15)
        env = desktop_guard_environment(generation, env=recovery_environment())
        with BrowserTab(browser="local-extension", client="crew-gemini-recovery", env=env) as tab:
            activate_owned_window(tab, desktop, ready)
            return read_owned_turn(tab, identity, check_input=partial(check_desktop_idle, ready), **options)


def recover_if_linked(run_dir, *, base):
    try:
        identity = json.loads(read_bytes(run_dir / TURN_FILE, 16384))
    except FileNotFoundError:
        return None
    if not isinstance(identity, dict) or not CONVERSATION_URL.fullmatch(str(identity.get("url"))):
        return None
    return recover(run_dir, base=base)


def recover(run_dir, *, base, timeout=120, final_line=None):
    run_dir = run_dir.resolve(strict=True)
    if not any(root in run_dir.parents for root in (base.resolve(), (base.parent / "council").resolve())):
        raise ValueError("choose a private Gemini or Council run directory")
    info = run_dir.stat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("choose an owner-only run directory")
    with turn_lock(run_dir):
        try:
            identity = json.loads(read_bytes(run_dir / TURN_FILE, 16384))
        except FileNotFoundError as exc:
            raise ValueError("this run has no recorded Gemini Web dispatch identity") from exc
        if (not isinstance(identity, dict) or identity.get("version") != 1 or identity.get("origin") != WEB_ORIGIN
                or identity.get("browser_instance") not in (None, "gemini")
                or not re.fullmatch("[0-9a-f]{64}", str(identity.get("prompt_sha256")))
                or not re.fullmatch("[0-9a-f]{32}", str(identity.get("attempt")))
                or identity.get("model") not in MODELS or identity.get("format") not in ("brief", "text")):
            raise ValueError("invalid Gemini Web dispatch identity")
        if readable_answer(run_dir):
            return run_dir / "01.raw.md"
        directory = run_dir / "readback"
        if readable_answer(directory):
            return directory / "01.raw.md"
        if not CONVERSATION_URL.fullmatch(str(identity.get("url"))):
            raise ValueError("this run has no saved exact-prompt conversation link")

        source = identity.get("source")
        parse_answer = None
        if identity["format"] == "brief":
            packet_hash = source["packet_sha256"] if source else None
            parse_answer = partial(parse_recovery_brief, packet_hash=packet_hash)
        try:
            view, verified = read_turn(identity, timeout=timeout, parse_answer=parse_answer, final_line=final_line)
        except (TimeoutError, subprocess.SubprocessError) as exc:
            raise RuntimeError(f"recovery browser operation failed ({type(exc).__name__})") from exc
        private_dir(directory)
        evidence = {key: view[key] for key in ("visibility", "focused", "stop", "aria_busy", "completion_control")}
        transport = "local-extension"
        if identity.get("browser_instance") == "gemini":
            evidence["browser_instance"] = "gemini"
            transport = "local"
        write(directory / "02.evidence.json", {"app": "web", "origin": "web", "stage": "readback",
                                              "transport": transport, "disposition": "readable",
                                              "attempt": identity["attempt"], "readback": verified["readback"], **evidence})
        if brief := verified["brief"]:
            brief.update(app="web", details=brief["details"].strip())
            if source:
                brief["source"] = source
            write(directory / "brief.json", brief)
        save_result(directory, identity["model"], {"app": "web", "state": "readable", "answer": view["answer"]},
                    exact=identity.get("exact") is True)
        return directory / "01.raw.md"


def parse_recovery_brief(answer, *, packet_hash):
    if packet_hash is not None and len(answer.encode()) > MAX_EXACT_ANSWER:
        raise ValueError("packet summary exceeds the answer limit")
    return parse_brief(answer, packet_sha256=packet_hash, unique_keys=True)
