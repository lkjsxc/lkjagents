"""Shared Gemini transport for one owned browser tab."""
from contextlib import nullcontext
from datetime import datetime, timezone
import fcntl
import json
import re
import time

from browser_client import BrowserTab
from browser_runtime import automation_extension, gemini_browser_ready, plain_extension_ready, private_dir, private_open
from browser_requests import (Attempt, DISPATCH_CLICK, dispatch_turn, observe_result,
                              request_counts as count_requests, save_result, stopped, write)
from gemini_evidence import BROWSER_FAILURES, HEARTBEAT, ORIGINS, capture
from gemini_turn import (CONVERSATION_URL, WEB_ORIGIN, WebSlotTimeout, prompt_digest, save_turn,
                         turn_lock, web_slot)
from provider_meta import TERMINAL_PARAGRAPH, from_markdown, original, plain


APPS = ("task", "web", "studio")
WEB_APPS = ("task", "web")
MODELS = ("neon", "hydrogen", "argon")
REQUEST_INTERRUPTS = (*BROWSER_FAILURES, KeyboardInterrupt)
PROVIDER_REFUSAL = re.compile(r"permission denied|not authorized|quota|resource exhausted|rate limit|"
                              r"too many requests|billing|(?:reached|exceeded|hit).*limit|"
                              r"(?:not (?:yet )?available|unsupported).*(?:country|region|location)", re.IGNORECASE)
PREVIEW_REDACTIONS = (
    (r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]", ""),
    (r"(?:https?://|www\.)[^\s<>\"']+", "[url]"),
    (r"(?a:\b[\w.+-]+@[\w.-]+\.[a-z]{2,}\b)", "[email]"),
    (r"""(?a:\b)(?:bearer|api[-_ ]?key|token|password|secret)["']?\s*[:=]?\s*(?:"[^"]*"|'[^']*'|[^\s,;]+)""", "[credential]"),
    (r"[a-z0-9_-]{24,}(?:\.[a-z0-9_-]{8,})*", "[long value]"),
    (r"\?[^\s<>\"']*=[^\s<>\"']*", "[query]"),
)


def request_counts(base, date):
    return {**count_requests(base, date, ("studio", "web")), **count_requests(base / "task", date, ("task",))}


def prompt_preview(prompt):
    text = prompt[:4096]
    if len(text) < len(prompt):
        boundary = max((i for i, char in enumerate(text) if char.isspace()), default=0)
        text = text[:boundary]
    for pattern, replacement in PREVIEW_REDACTIONS:
        text = re.sub(pattern, replacement, text, flags=re.IGNORECASE)
    text = text.strip()
    return text if len(text) <= 650 else text[:649] + "…"


ACCOUNT_GATE = r'''
 const accountGate = async () => {
   const origin = new URL(page.url()).origin;
   if (origin === "https://accounts.google.com")
     return {state:"refused",stage:"sign_in",reason:"Google Accounts requires sign-in"};
   if (origin === "https://consent.google.com")
     return {state:"refused",stage:"consent",reason:"Google requires a consent decision"};
   if (origin !== "https://aistudio.google.com" && origin !== "https://gemini.google.com") return null;
   const cookies = page.locator(".glue-cookie-notification-bar.visible:visible");
   if (await cookies.count()) {
     const notice = cookies.locator(".glue-cookie-notification-bar__text:visible").first();
     const reason = await notice.count() ? (await notice.innerText({timeout:1500})).trim() : "Google requires a cookie consent decision";
     return {state:"refused",stage:"consent",reason};
   }
   const modal = page.locator('[role="dialog"]:visible, [role="alertdialog"]:visible, dialog[open]:visible');
   const signIn = modal.getByText(/^(?:Sign in|Sign in to (?:Google|Google AI Studio|Gemini))(?: to continue)?[.!]?$/i);
   const consent = modal.getByText(/^(?:Before you continue(?: to Google)?|(?:Review|Accept|Agree to) (?:the |our )?terms(?: of service)?|Terms of Service)[.!]?$/i);
   for (const [stage, notice] of [["sign_in",signIn],["consent",consent]]) {
     const visible = notice.filter({visible:true}).first();
     if (await visible.count()) return {state:"refused",stage,reason:(await visible.innerText({timeout:1500})).trim()};
   }
   return null;
 };
'''


STUDIO_CONTROLS = r'''
 __ACCOUNT_GATE__
 const atStudio = () => new URL(page.url()).origin === "https://aistudio.google.com";
 const composer = page.getByRole("textbox",{name:"Enter a prompt",exact:true});
 const pill = page.getByRole("button").filter({hasText:/gemini-4-(argon|hydrogen|carbon|neon)/i});
 const modelIsActive = async () => (await pill.innerText({timeout:3000}))
   .split(/\s*\n\s*/).includes(task.id);
 const billing = page.getByRole("dialog").filter({visible:true,hasText:/enable billing|paid api key|unlock.*paid/i});
 const run = page.getByRole("button",{name:/^Run(?:\s|$)/}).filter({visible:true});
 const thinking = page.getByRole("combobox",{name:"Thinking Level",exact:true}).filter({visible:true});
 const thinkingMatches = async () => !task.thinking || await thinking.count() === 1 &&
   (await thinking.innerText({timeout:2500})).trim().toLowerCase() === task.thinking;
 const studioProblem = async () => {
   const alerts = await page.locator('[role="alert"]:visible, mat-snack-bar-container:visible, ms-error-message:visible, ms-error:visible').allInnerTexts();
   return alerts.flatMap(text => text.split("\n")).map(text => text.trim())
     .find(text => /quota|resource exhausted|billing|unavailable|failed to generate|rate limit|try again|too many requests|permission denied|not authorized|not (?:yet )?available.*(?:country|region|location)/i.test(text));
 };
'''.replace("__ACCOUNT_GATE__", ACCOUNT_GATE)


STUDIO_PREPARE = r'''async page => {
 const task = __TASK__;
 const fail = reason => JSON.stringify({state:"refused",reason});
 __CONTROLS__
 let step = "opening a new AI Studio chat";
 const refusal = async reason => {
   const gate = await accountGate();
   if (gate) return JSON.stringify(gate);
   return fail(atStudio() && await studioProblem() || reason);
 };
 try {
   await page.goto("https://aistudio.google.com/prompts/new_chat",
                   {waitUntil:"domcontentloaded",timeout:18000});
   if (!atStudio()) return await refusal("the AI Studio tab changed origin");
   await composer.waitFor({timeout:15000});
   const gate = await accountGate();
   if (gate) return JSON.stringify(gate);
   const problem = await studioProblem();
   if (problem) return fail(problem);
   if (await composer.inputValue() || await page.locator("ms-chat-turn:visible").count())
     return fail("the new AI Studio chat already contains a draft or conversation");

   step = "selecting " + task.label;
   await pill.waitFor({timeout:8000});
   if (!await modelIsActive()) {
     await pill.evaluate(button => button.click());
     const choice = page.getByRole("button").filter({has:page.getByText(task.label,{exact:true})})
       .filter({hasText:task.id,visible:true});
     await choice.waitFor({timeout:6000});
     if (await choice.isDisabled() || /paid api key|enable billing|unlock with|upgrade to/i.test(await choice.innerText()))
       return fail(task.label + " requires payment or is disabled");
     await choice.evaluate(button => button.click());
     for (let i=0; i<12 && !await modelIsActive(); i++) await page.waitForTimeout(250);
     if (!await modelIsActive()) return fail(task.label + " did not become active");
   }

   step = "preparing the prompt";
   if (await billing.count()) return fail(await billing.first().innerText());
   if (!await thinkingMatches()) {
     step = "setting the AI Studio thinking level";
     if (await thinking.count() !== 1) return fail("AI Studio did not show a thinking level control");
     await thinking.evaluate(control => control.click(),null,{timeout:2500});
     const level = page.getByRole("option",{name:new RegExp("^" + task.thinking + "$","i")}).filter({visible:true});
     await level.evaluate(option => option.click(),null,{timeout:2500});
     if (!await thinkingMatches()) return fail("AI Studio did not confirm the required thinking level");
     step = "preparing the prompt";
   }
   // For large packets, update a textarea with one input event instead of Playwright's keyboard insertion.
   const filled = task.prompt.length >= 16384 && await composer.evaluate((editor, prompt) => {
     if (!(editor instanceof HTMLTextAreaElement) || editor.disabled || editor.readOnly) return false;
     const value = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value");
     value.set.call(editor, prompt);
     editor.dispatchEvent(new InputEvent("input", {bubbles:true, composed:true, inputType:"insertReplacementText"}));
     return true;
   },task.prompt,{timeout:25000});
   if (!filled) await composer.fill(task.prompt,{timeout:25000});
   if (await composer.inputValue({timeout:5000}) !== task.prompt)
     return fail("the AI Studio composer did not retain the whole prompt");
   await run.waitFor({timeout:5000});
   if (await run.isDisabled()) return fail("the AI Studio Run button is disabled");
   return JSON.stringify({state:"prepared",url:page.url()});
 } catch (error) {
   return await refusal(step + " failed (" + error.name + ")");
 }
}'''.replace("__CONTROLS__", STUDIO_CONTROLS)


STUDIO_DISPATCH = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 __DISPATCH__
 return await click(run, async () => page.url() === task.url && await modelIsActive() &&
   await thinkingMatches() && !await billing.count(), undefined, false, {url:task.url,visibility:task.visibility});
}'''.replace("__CONTROLS__", STUDIO_CONTROLS)


STUDIO_OBSERVE = r'''async page => {
 __CONTROLS__
 const pack = value => JSON.stringify(value);
 const providerError = reason => pack({state:"provider_error",reason});
 const gate = await accountGate();
 if (gate) return pack({...gate,state:"provider_refused"});
 if (!atStudio())
   return pack({state:"refused",reason:"the AI Studio tab changed origin"});
 __HEARTBEAT__
 const waiting = async () => pack({state:"waiting",submitted:!!await page.locator("ms-chat-turn:visible").count()});
 // Read provider alerts separately so literal error text can still be returned as an answer.
 const problem = await studioProblem();
 if (problem) return providerError(problem);

 const reply = page.locator("ms-chat-turn").filter({
   has:page.locator('[data-turn-role="Model"]')
 }).last();
 const body = reply.locator('[data-turn-role="Model"]:visible');
 const stop = page.getByRole("button",{name:/^(?:Stop|Cancel Run)(?:\s|$)/i}).filter({visible:true});
 if (await stop.count() || !await run.count() || !await body.count()) return waiting();
 const busy = () => body.evaluate(turn => !!turn.closest('[aria-busy="true"]') ||
   !!turn.querySelector('[aria-busy="true"]'),null,{timeout:2000});
 if (await busy()) return waiting();
 const displayed = (await body.innerText({timeout:2000})).trim();

 // Studio virtualizes turn text. The model turn's own menu copies the entire answer.
 const copyMarkdown = async () => {
   const options = reply.getByRole("button",{name:"Open options",exact:true});
   if (await options.count() !== 1) return "";
   const copy = page.getByRole("menuitem",{name:/Copy as markdown/i});
   if (!await copy.count()) {
     await options.evaluate(button => button.click(),null,{timeout:2000});
     await copy.waitFor({timeout:2500});
   }
   return await copy.evaluate(async item=>{
     let value=null;
     const clip=navigator.clipboard;
     const cmd=document.execCommand;
     const desc={};
     try{
       if(clip){
         for(const name of ["write","writeText"]){
           desc[name]=Object.getOwnPropertyDescriptor(clip,name);
           Object.defineProperty(clip,name,{configurable:true,value:name==="writeText"?
             async text=>{value=String(text);}:async items=>{for(const record of items)if(record.types.includes("text/plain"))value=await(await record.getType("text/plain")).text();}});
         }
       }
       document.execCommand=function(action,...rest){
         if(action.toLowerCase()!=="copy")return cmd.call(this,action,...rest);
         const active=document.activeElement;
         value=typeof active?.value==="string" && typeof active.selectionStart==="number"?active.value.slice(active.selectionStart,active.selectionEnd):String(window.getSelection());
         return true;
       };
       item.click();
       for(let n=0;n<12&&!value;n++)await new Promise(resolve=>setTimeout(resolve,100));
       return value;
     } finally {
       document.execCommand=cmd;
       if(clip)for(const name of Object.keys(desc)){
         if(desc[name])Object.defineProperty(clip,name,desc[name]);
         else delete clip[name];
       }
     }
   });
 };
 let markdown;
 try { markdown = await copyMarkdown(); } catch {}
 const answer = markdown?.trim() || displayed;
 if (!answer || await stop.count() || await busy()) return waiting();
 const owned = __CAPTURE_META__ && await page.locator('ms-chat-turn [data-turn-role="User"]:visible').count() === 1 &&
   await page.locator('ms-chat-turn [data-turn-role="Model"]:visible').count() === 1;
 const metaLine = owned && !markdown ? await body.evaluate(__TERMINAL_PARAGRAPH__,null,{timeout:2000}).catch(()=>null) : null;
 if (owned && (await stop.count() || await busy())) return waiting();
 return pack({state:"readable",answer,owned,markdown:!!markdown,metaLine:metaLine && answer.endsWith(metaLine) ? metaLine : null});
}'''.replace("__CONTROLS__", STUDIO_CONTROLS)


def run_request(run_dir, attempt, task, prepare, dispatch, observe, max_seconds, *, diagnostics=False,
                meta_format=None, web_turn=None, web_base=None, progress):
    app = attempt.record["app"]
    browser = attempt.record["browser"]
    instance = attempt.record.get("browser_instance")
    model = attempt.record["model"]
    exact = web_turn["exact"] if web_turn is not None else task.get("exact", False)
    observe = observe.replace("__HEARTBEAT__", HEARTBEAT.replace("__ORIGIN__", json.dumps(ORIGINS[app])))
    observe = observe.replace("__CAPTURE_META__", json.dumps(bool(meta_format))).replace(
        "__TERMINAL_PARAGRAPH__", TERMINAL_PARAGRAPH)
    stage = "opening"
    dispatch_state = {}
    route_readback = {}
    preserved = False

    def save_task_evidence(result=None):
        evidence = {"app": app, "origin": ORIGINS[app], "transport": browser, "stage": stage,
                    "attempt": attempt.path.stem if attempt.path else None, **route_readback}
        if result is not None:
            evidence.update(stage=result.get("stage", stage), disposition=result["state"], click=dispatch_state,
                            reason=result.get("reason"), completion=result.get("task_completion"))
        write(run_dir / "02.evidence.json", evidence)

    def observe_turn(view):
        if view.get("submitted") or view["state"] == "readable":
            progress(stage, submitted=True)
        url = view.pop("turn_url", None)
        if web_turn is not None and url and not web_turn.get("url") and CONVERSATION_URL.fullmatch(url):
            web_turn["url"] = url
            save_turn(run_dir, web_turn)

    def finish(result, tab):
        result = {"app": app, **result}
        if instance:
            result["browser_instance"] = instance
        answer = result.get("answer") if diagnostics else None
        status = attempt.status
        terminal = result["state"] in ("provider_refused", "provider_error")
        if tab is not None and (terminal or status == "refused"):
            tab.release_on_exit()
        keep_tab = preserved and status not in (None, "refused") and not terminal
        if keep_tab and result["state"] != "readable":
            result["tab_preserved"] = True
        owned = result.pop("owned", False)
        markdown = result.pop("markdown", False)
        line = result.pop("metaLine", None)
        if meta_format and owned and result["state"] == "readable" and attempt.path:
            if meta_format == "brief":
                from gemini_brief import parse_brief

                try:
                    candidate = from_markdown(parse_brief(result["answer"])["details"])
                except ValueError:
                    candidate = None
            else:
                candidate = from_markdown(result["answer"]) if markdown else plain(line)
            if candidate := original(candidate, task["prompt"]):
                result.update(meta=candidate, meta_turn=attempt.path.stem)
        try:
            if app == "task":
                save_task_evidence(result)
            saved = save_result(run_dir, model, result, exact=exact)
        except REQUEST_INTERRUPTS as error:
            if keep_tab:
                try:
                    write(run_dir / "01.result.json", {"app": app, "model": model, **failure(error),
                                                       "tab_preserved": True})
                except BROWSER_FAILURES:
                    pass  # The lease still preserves the tab if the run directory cannot be written.
            raise
        if tab is not None and result["state"] == "readable":
            tab.release_on_exit()
        if result["state"] in ("provider_refused", "provider_error", "readable"):
            attempt.mark(result["state"])
        full_evidence = diagnostics or result["state"] != "readable"
        if app != "task" and (full_evidence or (app == "studio" and task.get("thinking"))):
            capture(tab, run_dir, {**result, "stage": result.get("stage", stage)}, browser=browser,
                    attempt_status=status, dispatch=dispatch_state, answer=answer, screenshot=full_evidence)
        return saved

    def run(tab, response_seconds, slot):
        nonlocal stage, dispatch_state, preserved
        stage = "prepare"
        progress(stage)
        # Leave room for the web composer's large fill and failure cleanup.
        prepared = tab.browser(prepare.replace("__TASK__", json.dumps(task), 1),
                               timeout=195 if app in WEB_APPS else 100)
        if prepared["state"] != "prepared":
            attempt.mark("refused")
            return prepared

        stage = "dispatch"
        progress(stage)
        verify_prompt = task.get("exact", False) or prepared.get("verify_prompt") is True
        dispatch_task = {key: value for key, value in task.items() if key != "prompt" or verify_prompt}
        if app in WEB_APPS and verify_prompt:
            dispatch_task["exact"] = True
        if app == "task":
            route_readback.update(prepared["route"])
            dispatch_task["route"] = route_readback
        turn = dispatch.replace("__DISPATCH__", DISPATCH_CLICK).replace(
            "__TASK__", json.dumps({**dispatch_task, "url": prepared["url"]}), 1)
        # A broker exit can race the click reply, so persist the lease before sending.
        preserved = tab.preserve(web_slot=slot)
        attempt.mark("dispatch_unconfirmed")
        if web_turn is not None:
            web_turn["attempt"] = attempt.path.stem
            save_turn(run_dir, web_turn)
        if app == "task":
            save_task_evidence()
        dispatch_state = dispatch_turn(tab, turn)
        if dispatch_state["state"] == "refused":
            attempt.mark("refused")
            return dispatch_state
        stage = "response"
        progress(stage)
        provider = "Gemini Web Task" if app == "task" else f"Gemini {app}"
        result = observe_result(tab, observe, time.monotonic() + response_seconds, attempt,
                                provider=provider, on_view=observe_turn)
        if result["state"] == "provider_error" and PROVIDER_REFUSAL.search(result["reason"]):
            result["state"] = "provider_refused"
        if result["state"] in ("provider_refused", "provider_error"):
            result.setdefault("stage", "response")
        return result

    def failure(error):
        if attempt.status is None:
            attempt.mark("refused")
        result = {"state": "interrupted" if isinstance(error, KeyboardInterrupt) else "runtime_error",
                  "stage": stage, "error": type(error).__name__}
        if app == "task":
            result["reason"] = str(error)[:1000]
        return result

    admission = (web_slot(web_base, time.monotonic() + max_seconds)
                 if app in WEB_APPS else nullcontext((max_seconds, None)))
    try:
        with admission as (response_seconds, slot):
            extension = automation_extension(writer=True) if app == "task" else nullcontext(None)
            with extension as env, BrowserTab(front=browser == "remote", browser=browser, client="crew-gemini",
                                              studio=app == "studio", keep_active=app in WEB_APPS,
                                              instance=instance, **({"env": env} if env else {})) as tab:
                try:
                    result = run(tab, response_seconds, slot)
                except REQUEST_INTERRUPTS as error:
                    finish(failure(error), tab)
                    raise
                return finish(result, tab)
    except WebSlotTimeout as error:
        attempt.mark("refused")
        return finish({"state": "deadline", "stage": stage, "reason": str(error)}, None)
    except REQUEST_INTERRUPTS as error:
        if stage == "opening":
            finish(failure(error), None)
        raise


def request(app, model, prompt, run_dir, *, base, max_seconds, browser, thinking=None, visibility=None,
            diagnostics=False, meta_format=None, exact=False, brief_source=None, parent=None):
    if app == "task" and browser not in ("local", "local-extension"):
        raise ValueError("Gemini Web Task requires the primary local Chrome extension")
    attempt = Attempt(base / "task" if app == "task" else base, app, model, browser)
    observation = {"app": app, "model": model, "at": datetime.now(timezone.utc).isoformat(),
                   "prompt": prompt_preview(prompt), "parent": parent}
    if browser == "local":
        if app != "task" and not plain_extension_ready() and gemini_browser_ready():
            observation["browser_instance"] = attempt.record["browser_instance"] = "gemini"
        else:
            attempt.record["browser"] = "local-extension"

    def progress(stage, *, submitted=False):
        if observation.get("stage") != stage or observation.get("submitted") != submitted:
            observation.update(stage=stage, submitted=submitted, updated_at=datetime.now(timezone.utc).isoformat())
            write(run_dir / "00.run.json", observation)

    private_dir(run_dir)
    with open(run_dir / "00.running.lock", "a", opener=private_open) as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        progress("opening")
        return request_turn(app, model, prompt, run_dir, max_seconds, attempt, progress,
                            thinking=thinking, visibility=visibility, diagnostics=diagnostics,
                            meta_format=meta_format, exact=exact, brief_source=brief_source, base=base)


def request_turn(app, model, prompt, run_dir, max_seconds, attempt, progress, *, thinking, visibility,
                 diagnostics, meta_format, exact, brief_source, base):
    if app in WEB_APPS:
        from gemini_web import WEB_DISPATCH, WEB_OBSERVE, WEB_PREPARE

        prompt_match = {"origin": WEB_ORIGIN, "prompt_sha256": prompt_digest(prompt)}
        web_turn = {"version": 1, **prompt_match, "model": model, "exact": exact,
                    "format": "brief" if meta_format == "brief" else "text"}
        if instance := attempt.record.get("browser_instance"):
            web_turn["browser_instance"] = instance
        if brief_source is not None:
            web_turn["source"] = brief_source
        task = {"model": model, "prompt": prompt, "exact": exact}
        if app == "task":
            from gemini_task import TASK_OBSERVE

            web_turn["route"] = "task"
            task.update(task_mode=True, exact=True, required_thinking=thinking)
            observe = TASK_OBSERVE.replace("__TURN__", json.dumps({**prompt_match, "model": model, "exact": exact,
                                                                 "brief": meta_format == "brief"}), 1)
        else:
            observe = WEB_OBSERVE.replace("__MODEL__", json.dumps(model), 1).replace(
                "__EXACT__", json.dumps(exact), 1).replace("__BRIEFING__", json.dumps(meta_format == "brief"), 1).replace(
                "__TURN__", json.dumps(prompt_match), 1)
        with turn_lock(run_dir):
            return run_request(run_dir, attempt, task, WEB_PREPARE, WEB_DISPATCH, observe, max_seconds,
                               diagnostics=diagnostics, meta_format=meta_format, web_turn=web_turn, web_base=base,
                               progress=progress)
    task = {"id": "gemini-4-" + model, "label": "Gemini 4 " + model.capitalize(), "prompt": prompt,
            "thinking": thinking, "visibility": visibility}
    return run_request(run_dir, attempt, task, STUDIO_PREPARE, STUDIO_DISPATCH, STUDIO_OBSERVE, max_seconds,
                       diagnostics=diagnostics, meta_format=meta_format, progress=progress)
