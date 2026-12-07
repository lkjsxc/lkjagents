"""Collect bounded Gemini evidence before the owned browser tab closes."""
import base64
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import tempfile
import uuid

from browser_requests import write


ORIGINS = {"studio": "https://aistudio.google.com", "web": "https://gemini.google.com", "task": "https://gemini.google.com"}
BROWSER_FAILURES = (OSError, RuntimeError, TimeoutError, ValueError)


ACCOUNT_OVERLAY = r"""
 const accountOverlay = () => /\/(?:sign-?in|login|accounts?|consent|oauth2)(?:\/|$)/i.test(location.pathname) ||
  [...document.querySelectorAll(
   '[role="dialog"], [role="alertdialog"], dialog[open], .glue-cookie-notification-bar.visible'
 )].some(el => el.getClientRects().length && getComputedStyle(el).visibility === "visible" &&
   (el.matches(".glue-cookie-notification-bar.visible") ||
    /\b(?:sign[- ]in|choose an account|switch account|before you continue|terms of service)\b/i.test(el.innerText)));
"""


HEARTBEAT = r"""
 await page.evaluate(expected => {
   if (location.origin !== expected || window.__crewGeminiHeartbeat) return;
   const clock = window.__crewGeminiHeartbeat = {samples:0, hidden_lag_ms:0};
   let previous = performance.now(), hidden = document.hidden;
   setInterval(() => {
     const now = performance.now();
     if (hidden && document.hidden)
       clock.hidden_lag_ms = Math.max(clock.hidden_lag_ms, Math.round(now - previous - 250));
     clock.samples++;
     previous = now;
     hidden = document.hidden;
   }, 250);
 }, __ORIGIN__);
"""


SNAPSHOT = r"""async page => {
 const task = __TASK__;
 return JSON.stringify(await page.evaluate(task => {
   const origins = {
     "https://aistudio.google.com": "studio", "https://gemini.google.com": "web",
     "https://accounts.google.com": "google_accounts", "https://consent.google.com": "google_consent",
   };
   const origin = origins[location.origin] ?? (location.origin === "null" ? "opaque" : "foreign");
   if (origin !== task.app) return {origin};
   __ACCOUNT_OVERLAY__
   if (accountOverlay()) return {origin, account_overlay:true};
   const studio = task.app === "studio";
   const visible = el => !!(el?.getClientRects().length && getComputedStyle(el).visibility === "visible");
   const all = (selector, root = document) => [...root.querySelectorAll(selector)].filter(visible);
   const label = el => (el.getAttribute("aria-label") || el.innerText || "").trim();
   const buttons = all('button,[role="button"]');
   const active = buttons.map(label).find(text => studio ? /gemini-4-(?:neon|argon|hydrogen|carbon)/i.test(text) :
     /^(?:Open mode picker,\s*)?currently\s+(?:Gemini\s+)?(?:4\s+)?(?:Neon|Argon|Hydrogen|Carbon)\b/i.test(text));
   const model = active?.match(/\b(neon|argon|hydrogen|carbon)\b/i)?.[1].toLowerCase() ?? null;
   const depth = active && /\b(?:high|deep(?:er)?|thinking)\b/i.test(active) ? "high_or_deep" : null;
   const thinking = studio && all('[role="combobox"][aria-label="Thinking Level"]')[0];
   const level = thinking && ["minimal", "low", "medium", "high"].find(name =>
     new RegExp("\\b" + name + "\\b", "i").test(thinking.innerText));
   const stop = buttons.some(el => /^(?:Stop(?: response| generation| generating)?|Cancel Run)(?:\s|$)/i.test(label(el)));
   const queries = all(studio ? 'ms-chat-turn [data-turn-role="User"]' : "user-query");
   const replies = all(studio ? 'ms-chat-turn [data-turn-role="Model"]' :
     'model-response, [data-message-author-role="assistant"]');
   const turn = replies.length === 1 && queries.length <= 1 &&
     (!queries.length || queries[0].compareDocumentPosition(replies[0]) & Node.DOCUMENT_POSITION_FOLLOWING)
     ? replies[0] : null;
   const busy = !!(turn && (turn.closest('[aria-busy="true"]') || all('[aria-busy="true"]', turn).length));
   const primary = studio ? turn : turn && all(".model-response-text, message-content", turn)[0];
   const completion = turn && all('button,[role="button"]', studio ? turn.closest("ms-chat-turn") : turn)
     .find(el => /^(?:Copy(?: response| text| to clipboard)?|Good response|Bad response|Regenerate(?: response)?|Open options|コピー|良い回答|悪い回答|やり直す)[.!]?$/i.test(label(el)));
   const completed = !!turn && !stop && !busy &&
     (studio ? buttons.some(el => /^Run(?:\s|$)/i.test(label(el))) : !!completion);
   const problem = /quota|rate limit|(?:reached|hit|exceeded).*limit|too many requests|try again|failed|unavailable|resource exhausted|permission denied|not authorized/i;
   const alert = task.mayHaveDispatched && all(
     '[role="alert"], mat-snack-bar-container, ms-error-message, ms-error, error-message, snack-bar-container'
   ).find(el => problem.test(el.innerText));
   // Evidence never contains the prompt, raw URL, account controls, code widgets, or the page shell.
   const redact = text => text.replace(/(?:https?:\/\/|www\.)[^\s<>"']+/gi, "[url]")
     .replace(/\b[\w.+-]+@[\w.-]+\.[a-z]{2,}\b/gi, "[email]")
     .replace(/\b(?:bearer|api[-_ ]?key|token|password|secret)\s*[:=]?\s*[^\s,;]+/gi, "[credential]")
     .replace(/\b[\w-]{24,}(?:\.[\w-]{8,})*\b/g, "[long value]")
     .replace(/\?[^\s<>"']*=[^\s<>"']*/g, "[query]")
     .replace(/[\u0000-\u0008\u000b-\u001f\u007f\u202a-\u202e\u2066-\u2069]/g, "").trim();
   const excerptOf = text => {
     const safe = redact(text);
     return safe.length > 650 ? safe.slice(0, 430) + "\n…\n" + safe.slice(-210) : safe;
   };
   const body = primary || (completed && all('.markdown, [role="article"]', turn)[0]);
   const owned = task.submitted || task.mayHaveDispatched && queries.length === 1;
   const excerpt = alert ? excerptOf(alert.innerText) : owned && body ? excerptOf(body.innerText) : "";
   const safeWidget = el => visible(el) && !el.closest('aside,header,nav,[role="navigation"],[role="dialog"]') &&
     el.innerText.trim() && redact(el.innerText) === el.innerText.trim();
   const notice = alert && [alert, ...alert.children].find(el => safeWidget(el) && problem.test(el.innerText));
   const response = owned && body && [...all("pre", body), body].find(safeWidget);
   const crop = notice || response || (owned && completed && safeWidget(completion) && completion);
   const cropKind = crop ? (crop === notice ? "provider_notice" : crop === response ? "owned_response" :
     "completion_control") : null;
   if (crop && task.id) {
     crop.setAttribute("data-crew-gemini-evidence", task.id);
     crop.__crewEvidenceText = crop.innerText;
   }
   const visibleAnswer = task.verify && body && completed ?
     [...all("pre, code", body).map(el => el.innerText), body.innerText]
       .filter(text => text.length > 0 && text.length <= 65536).slice(-8) : [];
   const clock = window.__crewGeminiHeartbeat;
   return {origin, visibility:document.visibilityState, focused:document.hasFocus(),
     active_model:model, thinking_level:level || depth, stop, aria_busy:busy, user_turns:queries.length,
     model_turns:replies.length, answer_selector:!!primary, completion_control:completed,
     timer_samples:clock?.samples ?? 0, hidden_timer_lag_ms:clock?.hidden_lag_ms ?? 0,
     excerpt, excerpt_kind:alert ? "provider_notice" : excerpt ? "owned_response" : null,
     crop_target:cropKind,
     ...(task.verify ? {visible_answer:visibleAnswer} : {})};
 },task));
}""".replace("__ACCOUNT_OVERLAY__", ACCOUNT_OVERLAY)


SCREENSHOT = r"""async page => {
 const task = __TASK__;
 const ready = await page.evaluate(task => {
   __ACCOUNT_OVERLAY__
   if (location.origin !== task.origin) return "origin_changed";
   if (accountOverlay()) return "account_overlay";
   if (task.crop) return "ready";
   const panel = document.createElement("pre");
   panel.setAttribute("data-crew-gemini-evidence", task.id);
   panel.style.cssText = "position:fixed;inset:0 auto auto 0;z-index:2147483647;width:680px;" +
     "height:280px;margin:0;padding:16px;background:white;color:black;white-space:pre-wrap;" +
     "overflow-wrap:anywhere;font:14px/1.4 monospace;pointer-events:none";
   panel.textContent = task.text;
   document.documentElement.append(panel);
   return "ready";
 },task);
 if (ready !== "ready") return JSON.stringify({state:ready});
 const selector = '[data-crew-gemini-evidence="' + task.id + '"]';
 const widget = await page.$(selector);
 if (!widget) return JSON.stringify({state:"no_widget"});
 let navigationRequested = false;
 const holdDocument = route => {
   const request = route.request();
   if (!request.isNavigationRequest() || request.frame() !== page.mainFrame()) return route.fallback();
   navigationRequested = true;
   // A 204 keeps the current document in place until the evidence decision has finished.
   return route.fulfill({status:204});
 };
 let guarded = false;
 try {
   await page.route("**/*", holdDocument);
   guarded = true;
   const mask = await widget.evaluate((target, task) => {
     __ACCOUNT_OVERLAY__
     if (location.origin !== task.origin || !target.isConnected) return "origin_changed";
     if (accountOverlay()) return "account_overlay";
     if (task.crop && target.innerText !== target.__crewEvidenceText) return "widget_changed";
     const excluded = 'img,svg,canvas,video,audio,iframe,object,embed,input,textarea,select,[contenteditable="true"],' +
       'aside,header,nav,[role="navigation"],[role="dialog"],[role="menu"],user-query,[data-turn-role="User"]';
     const old = [];
     const changes = new MutationObserver(() => { target.__crewEvidenceChanged = true; });
     changes.observe(target,{childList:true,characterData:true,subtree:true});
     const set = (node, key, value) => {
       old.push([node, key, node.style.getPropertyValue(key), node.style.getPropertyPriority(key)]);
       node.style.setProperty(key,value,"important");
     };
     target.__crewRestoreEvidence = () => {
       for (const [node,key,value,priority] of old.reverse()) {
         if (value) node.style.setProperty(key,value,priority);
         else node.style.removeProperty(key);
       }
       changes.disconnect();
       delete target.__crewRestoreEvidence;
     };
     // Keep the provider widget in its original layout and mask everything outside its subtree.
     for (const node of document.querySelectorAll("body, body *")) {
       if (node.style && (!target.contains(node) || node.closest(excluded)))
         set(node,"visibility","hidden");
     }
     for (const [key,value] of Object.entries({
       visibility:"visible", "min-width":"0", "min-height":"0",
       "max-width":Math.min(innerWidth,680)+"px", "max-height":Math.min(innerHeight,280)+"px",
       "box-sizing":"border-box", overflow:"hidden",
     })) set(target,key,value);
     target.scrollIntoView({block:"nearest",inline:"nearest",behavior:"instant"});
     return "ready";
   },task);
   if (mask !== "ready") return JSON.stringify({state:mask});
   const clip = await widget.evaluate((target, expected) => {
     if (location.origin !== expected || !target.isConnected) return null;
     const box = target.getBoundingClientRect();
     const x = Math.max(0, Math.ceil(box.left)), y = Math.max(0, Math.ceil(box.top));
     return {x,y,width:Math.min(680, Math.floor(Math.min(innerWidth,box.right)) - x),
       height:Math.min(280, Math.floor(Math.min(innerHeight,box.bottom)) - y)};
   },task.origin);
   if (navigationRequested) return JSON.stringify({state:"origin_changed"});
   if (!clip || clip.width < 1 || clip.height < 1)
     return JSON.stringify({state:"unbounded_widget"});
   // The element screenshot API waits for animation frames that are suspended in hidden tabs.
   const pixels = await page.screenshot({clip,scale:"css",timeout:6000,
     style:"* {background-image:none !important} *::before, *::after {visibility:hidden !important}" +
       "body *:not(" + selector + "):not(" + selector + " *) {visibility:hidden !important}"});
   const verified = await widget.evaluate((target, task) => {
     __ACCOUNT_OVERLAY__
     if (!target.isConnected || location.origin !== task.origin) return "origin_changed";
     if (accountOverlay()) return "account_overlay";
     if (target.__crewEvidenceChanged || task.crop && target.innerText !== target.__crewEvidenceText)
       return "widget_changed";
     return "saved";
   },task).catch(() => "origin_changed");
   if (navigationRequested) return JSON.stringify({state:"origin_changed"});
   return JSON.stringify(verified === "saved" ? {state:verified,png:pixels.toString("base64")} : {state:verified});
 } finally {
   await widget.evaluate((target, crop) => {
     target.__crewRestoreEvidence?.();
     if (crop) {
       target.removeAttribute("data-crew-gemini-evidence");
       delete target.__crewEvidenceText;
       delete target.__crewEvidenceChanged;
     }
     else target.remove();
   },task.crop).catch(() => {});
   await widget.dispose().catch(() => {});
   if (guarded) await page.unroute("**/*", holdDocument).catch(() => {});
 }
}""".replace("__ACCOUNT_OVERLAY__", ACCOUNT_OVERLAY)


def browser_call(tab, code, task, *, timeout=9):
    return tab.browser(code.replace("__TASK__", json.dumps(task), 1), timeout=timeout)


def classify(view, result):
    if view.get("origin") not in (None, result["app"]):
        return "account_or_origin"
    if view.get("account_overlay") or result.get("stage") in ("sign_in", "consent"):
        return "account_or_origin"
    if result["state"] == "readable":
        return "complete"
    if result["state"] in ("provider_error", "provider_refused"):
        return "provider_error"
    if view.get("stop") or view.get("aria_busy"):
        return "response_running"
    if view.get("completion_control"):
        return "observer_drift"
    if view.get("hidden_timer_lag_ms", 0) >= 750:
        return "background_timer_delay"
    if not view.get("origin"):
        return "browser_unavailable"
    return "undetermined"


def answer_fingerprint(text):
    text = text.strip()
    fence = re.fullmatch(r"```(?:json)?\s*\n(.*)\n```", text, flags=re.DOTALL | re.IGNORECASE)
    try:
        value = json.loads(fence[1] if fence else text)
    except ValueError:
        kind, canonical = "text", " ".join(text.split())
    else:
        kind, canonical = "json", json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return {"format": kind, "sha256": hashlib.sha256(canonical.encode()).hexdigest(), "characters": len(canonical)}


def verified_web_readback(view, *, parse_answer=None, final_line=None):
    """Verify and describe the same owned DOM sample that will be saved."""
    answer = view.get("answer", "")
    if (view.get("state") != "owned" or view.get("visibility") != "visible"
            or view.get("focused") is not True or view.get("stop") is not False
            or view.get("aria_busy") is not False or not answer.strip()):
        return None
    parsed = None
    if parse_answer is not None:
        try:
            parsed = parse_answer(answer)
        except ValueError:
            return None
        signal = "exact_json"
    elif view.get("completion_control") is True:
        signal = "completion_control"
    elif final_line and view.get("final_line_in_prompt") is True and answer.rstrip().splitlines()[-1] == final_line:
        signal = "final_line"
    else:
        return None
    try:
        fingerprint = answer_fingerprint(answer)
    except (ValueError, RecursionError):
        return None
    return {"readback": {**fingerprint, "matches_visible_owned_turn": True,
                         "completion_signal": signal}, "brief": parsed}


def save_screenshot(tab, run_dir, task):
    try:
        image = browser_call(tab, SCREENSHOT, task, timeout=11)
        if image["state"] != "saved":
            return {"screenshot": image["state"]}
        pixels = base64.b64decode(image["png"], validate=True)
        if len(pixels) < 24 or not pixels.startswith(b"\x89PNG\r\n\x1a\n"):
            return {"screenshot": "invalid_image"}
        width, height = struct.unpack(">II", pixels[16:24])
        if not (0 < width <= 680 and 0 < height <= 280):
            return {"screenshot": "unbounded_widget"}
        with tempfile.NamedTemporaryFile(dir=run_dir, prefix=".gemini-evidence-", delete=False) as file:
            temporary = Path(file.name)
            try:
                file.write(pixels)
                file.close()
                os.replace(temporary, run_dir / "02.evidence.png")
            finally:
                temporary.unlink(missing_ok=True)
        return {"screenshot": "02.evidence.png", "screenshot_width": width, "screenshot_height": height,
                "screenshot_kind": "provider_crop" if task["crop"] else "redacted_card"}
    except BROWSER_FAILURES:
        return {"screenshot": "unavailable"}


def capture(tab, run_dir, result, *, browser, attempt_status, dispatch, answer=None, screenshot=True):
    app = result["app"]
    stage = result.get("stage", "prepare")
    clicked = dispatch.get("state") == "clicked"
    submitted = attempt_status == "dispatched"
    may_have_dispatched = attempt_status in ("dispatched", "dispatch_unconfirmed")
    snapshot = {}
    account_stage = stage in ("sign_in", "consent")
    capture_id = "crew-evidence-" + uuid.uuid4().hex
    if tab is not None:
        try:
            snapshot = browser_call(tab, SNAPSHOT, {"app": app, "submitted": submitted or clicked,
                                                    "mayHaveDispatched": may_have_dispatched,
                                                    "verify": answer is not None,
                                                    "id": capture_id if screenshot and not account_stage else None})
        except BROWSER_FAILURES:
            pass
    visible_answers = snapshot.pop("visible_answer", [])
    mode = {"local": "cdp", "local-cdp": "cdp", "local-extension": "plain_extension", "remote": "edge"}
    evidence = {"app": app, "transport": browser, "browser_mode": mode.get(browser, "unknown"),
                "utc": datetime.now(timezone.utc).isoformat(), "stage": stage,
                "disposition": result["state"], "click_confirmed": clicked,
                "submission_confirmed": submitted or (may_have_dispatched and snapshot.get("user_turns") == 1),
                "utc_at_click": dispatch.get("utc"), "visibility_at_click": dispatch.get("visibility"),
                "focused_at_click": dispatch.get("focused"),
                "classification": classify(snapshot, result),
                "background_timer_delay": snapshot.get("hidden_timer_lag_ms", 0) >= 750,
                **snapshot}
    if answer is not None:
        fingerprint = answer_fingerprint(answer)
        evidence["readback"] = {**fingerprint, "matches_visible_owned_turn": any(
            fingerprint == answer_fingerprint(text) for text in visible_answers)}
    if not screenshot:
        evidence["screenshot"] = "not_requested"
    elif snapshot.get("origin") != app:
        evidence["screenshot"] = "no_owned_origin"
    elif account_stage or snapshot.get("account_overlay"):
        evidence["screenshot"] = "account_overlay"
    else:
        evidence["screenshot"] = "pending"
    write(run_dir / "02.evidence.json", evidence)
    if evidence["screenshot"] != "pending":
        return evidence
    text = f"{app} • {evidence['classification']}\n"
    text += snapshot.get("excerpt") or "No safe owned-turn text was available."
    task = {"id": capture_id, "origin": ORIGINS[app], "text": text, "crop": True}
    crop = save_screenshot(tab, run_dir, task) if snapshot.get("crop_target") else {"screenshot": "no_safe_widget"}
    evidence.update(crop)
    if crop["screenshot"] not in ("02.evidence.png", "origin_changed", "account_overlay"):
        evidence["crop_status"] = crop["screenshot"]
        evidence.update(save_screenshot(tab, run_dir, {
            **task, "id": "crew-evidence-" + uuid.uuid4().hex, "crop": False,
        }))
    write(run_dir / "02.evidence.json", evidence)
    return evidence
