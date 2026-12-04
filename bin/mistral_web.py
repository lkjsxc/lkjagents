"""Send one low-stakes prompt against an included allowance in Mistral's web chat."""
import json
import time

from browser_client import BrowserTab
from browser_requests import Attempt, DISPATCH_CLICK, dispatch_turn, observe_result, save_result


PROVIDER = "Mistral web"
SUMMARY_LIMIT = 350

CONTROLS = r'''
 const origin = "https://chat.mistral.ai";
 const pack = value => JSON.stringify(value);
 const atChat = () => new URL(page.url()).origin === origin;
 const fresh = () => atChat() && /^(?:\/|\/(?:chat|work)(?:\/new)?\/?)$/.test(new URL(page.url()).pathname);
 const refused = (reason, stage) => ({state:"refused",reason,stage});
 const editor = page.locator('form .ProseMirror[contenteditable="true"]:visible, textarea:visible, ' +
   '[contenteditable="true"][role="textbox"]:visible');
 const send = page.getByRole("button",{name:/^(?:Send(?: (?:a )?(?:message|prompt))?|Submit prompt)$/i}).filter({visible:true});
 const stop = page.getByRole("button",{name:/^Stop(?: (?:response|generating|generation|task))?$/i})
   .filter({visible:true});
 const roleSelector = role => `[data-message-author-role="${role}"], [data-message-role="${role}"], [data-role="${role}"]`;
 const assistant = page.locator(roleSelector("assistant")).filter({visible:true});
 const user = page.locator(roleSelector("user")).filter({visible:true});
 const copyName = /^Copy(?: (?:message|response|text|to clipboard))?$/i;
 const copy = page.getByRole("button",{name:copyName}).filter({visible:true});
 const modal = page.locator('[role="dialog"]:visible, [role="alertdialog"]:visible, dialog[open]:visible');
 const freeLabel = /^(?:Free(?: plan| mode)?|(?:Current )?Plan:\s*Free)$/i;
 const free = page.locator('[data-testid="current-plan"]:visible, [aria-label="Current plan"]:visible')
   .filter({hasText:freeLabel});
 const account = page.getByRole("button",{name:/^(?:Open )?(?:account|user|profile|workspace|organization) menu$/i})
   .filter({visible:true});
 const value = async () => editor.evaluate(el => {
   if ("value" in el) return el.value;
   const paragraphs = [...el.children];
   if (el.classList.contains("ProseMirror") && paragraphs.every(p => p.tagName === "P"))
     return paragraphs.map(p => p.textContent).join("\n");
   return el.innerText;
 },null,{timeout:2500});
 const visibleText = async (within, text) => !!await within.getByText(text).filter({visible:true}).count();
 const accountGate = async () => {
   const url = new URL(page.url());
   if (/(?:^|\.)(?:auth|account|accounts)\.mistral\.ai$/.test(url.hostname) ||
       (atChat() && /\/(?:login|sign-in|signin|auth)(?:\/|$)/i.test(url.pathname)))
     return refused("Mistral requires sign-in","sign_in");
   if (!atChat()) return refused("the Mistral tab changed origin","navigation");
   if (await page.getByRole("heading",{name:/^(?:Just a moment|Verify you are human|Attention Required)/i}).count())
     return refused("Mistral requires a browser verification step","verification");
   if (await visibleText(modal,/^(?:Sign in|Log in)(?: to continue)?[.!]?$/i) ||
       await page.locator('input[type="password"]:visible').count() ||
       await page.getByRole("link",{name:"Sign in",exact:true}).filter({visible:true}).count())
     return refused("Mistral requires sign-in","sign_in");
   if (await visibleText(modal,/(?:cookie preferences|cookie consent|before you continue|terms of (?:service|use))/i))
     return refused("Mistral requires a consent decision","consent");
   return null;
 };
 const problem = async () => {
   const notices = await page.locator('[role="alert"]:visible, [data-sonner-toast]:visible')
     .or(modal).allInnerTexts();
   if (notices.some(text => /quota|rate limit|too many requests|(?:reached|exceeded|hit|usage|message|daily).*limit|upgrade|subscribe|billing/i.test(text)))
     return {state:"provider_refused",reason:"Mistral reported a web quota or plan restriction"};
   if (notices.some(text => /failed|try again|something went wrong|unavailable|permission denied/i.test(text)))
     return {state:"provider_error",reason:"Mistral reported a web chat error"};
   return null;
 };
 const guard = async stage => {
   const gate = await accountGate();
   if (gate) return gate;
   const issue = await problem();
   if (issue) return refused(issue.reason,stage);
   if (await modal.count()) return refused("a Mistral dialog needs attention",stage);
   return null;
 };
 const checkPlan = async () => {
   if (await free.count() === 1) return true;
   if (await account.count() === 1 && !await account.isDisabled()) {
     await account.press("Enter",{timeout:2500});
     const menu = page.getByRole("menu").filter({visible:true});
     const plan = menu.getByText(freeLabel).filter({visible:true});
     try {
       await plan.first().waitFor({timeout:2500});
       if (await plan.count() === 1) return true;
     } catch {
       // Vibe moved subscription information to the Admin Panel.
     } finally {
       await page.keyboard.press("Escape");
     }
   }
   return await checkIncludedAllowance();
 };
 const checkIncludedAllowance = async () => {
   const chatUrl = page.url();
   if (!fresh()) return false;
   const subscription = "https://admin.mistral.ai/subscription";
   const studioLabel = "Pay-as-you-go for Vibe & Studio";
   try {
     await page.goto(subscription,{waitUntil:"domcontentloaded",timeout:16000});
     const studio = page.getByText(studioLabel,{exact:true}).filter({visible:true});
     await studio.waitFor({timeout:10000});
     if (page.url() !== subscription || await studio.count() !== 1) return false;
     // The button says Enable when a billing mode is off. Only inspect the row text.
     return await studio.evaluate((title, studioLabel) => {
       const split = text => (text || "").split(String.fromCharCode(10)).map(s => s.trim()).filter(Boolean);
       const main = document.querySelector("main");
       if (!main) return false;
       const all = split(main.innerText);
       const planLabels = all.flatMap((s, i) => s.toUpperCase() === "CURRENT PLAN" ? [all[i+1]] : []);
       if (planLabels.length !== 1 || planLabels[0] !== "Education") return false;
       for (let block = title.parentElement, level = 0; block && level < 5; block = block.parentElement, level++) {
         const lines = split(block.innerText);
         const api = lines.indexOf("API pay-as-you-go");
         const vibe = lines.indexOf(studioLabel);
         if (api >= 0 && vibe > api)
           return lines[vibe-1] === "Enable" && lines.at(-1) === "Enable" &&
             !lines.some(s => s === "Disable" || s === "Enabled");
       }
       return false;
     },studioLabel,{timeout:5000});
   } catch {
     return false;
   } finally {
     await page.goto(chatUrl,{waitUntil:"domcontentloaded",timeout:16000});
     await editor.first().waitFor({timeout:12000});
   }
 };
'''

PREPARE = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 let stage = "navigation";
 try {
   await page.goto(origin + "/",{waitUntil:"domcontentloaded",timeout:18000});
   let gate = await guard(stage);
   if (gate) return pack(gate);
   if (!fresh()) return pack(refused("Mistral did not open a fresh chat",stage));

   stage = "composer";
   await editor.first().waitFor({timeout:15000});
   gate = await guard(stage);
   if (gate) return pack(gate);
   if (await editor.count() !== 1 || await value() || await user.count() || await assistant.count() || await copy.count())
     return pack(refused("a fresh Mistral chat with one empty composer is required",stage));

   stage = "plan";
   if (!await checkPlan()) return pack(refused("the browser did not confirm Free or an included Education allowance with pay-as-you-go off",stage));
   gate = await guard(stage);
   if (gate) return pack(gate);
   if (!fresh() || await editor.count() !== 1 || await value() || await user.count() || await assistant.count() || await copy.count())
     return pack(refused("the fresh Mistral composer changed during the plan check",stage));

   stage = "composer";
   await editor.fill(task.prompt,{timeout:10000});
   if (await value() !== task.prompt)
     return pack(refused("the Mistral composer did not retain the whole prompt",stage));
   await send.first().waitFor({timeout:5000});
   if (await send.count() !== 1 || await send.isDisabled())
     return pack(refused("the Mistral Send button is unavailable",stage));
   return pack({state:"prepared",url:page.url()});
 } catch {
   return pack(await guard(stage) || refused("Mistral could not prepare a web prompt",stage));
 }
}'''.replace("__CONTROLS__", CONTROLS)

DISPATCH = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 __DISPATCH__
 const gate = await guard("dispatch");
 if (gate) return pack(gate);
 return await click(send, async () => page.url() === task.url && fresh() && !await user.count() &&
   !await assistant.count() && !await copy.count() && await editor.count() === 1 && await value() === task.prompt,
   "the prepared Mistral prompt or Send button changed before dispatch", true);
}'''.replace("__CONTROLS__", CONTROLS).replace("__DISPATCH__", DISPATCH_CLICK)

CLEAR_REFUSED_DRAFT = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 if (!fresh() || page.url() !== task.url || await editor.count() !== 1 || await value() !== task.prompt)
   return pack({cleared:false});
 await editor.evaluate(control => {
   control.focus();
   if ("value" in control) {
     control.select();
   } else {
     const range = document.createRange();
     range.selectNodeContents(control);
     const selection = getSelection();
     selection.removeAllRanges();
     selection.addRange(range);
   }
   document.execCommand("delete");
 });
 return pack({cleared:!await value()});
}'''.replace("__CONTROLS__", CONTROLS)

OBSERVE = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 const gate = await accountGate();
 if (gate) return pack({...gate,state:"provider_refused"});
 const issue = await problem();
 if (issue) return pack({...issue,stage:"response"});
 const read = await page.evaluate(({prompt, userRole, assistantRole, copyPattern}) => {
   const visible = el => el.getClientRects().length && getComputedStyle(el).visibility === "visible" &&
     !el.closest('[aria-hidden="true"], [inert]');
   const turns = [...document.querySelectorAll(userRole + ", " + assistantRole)].filter(visible);
   const questions = turns.filter(el => el.matches(userRole));
   if (questions.length !== 1) return {submitted:false};
   const [question] = questions;
   const rich = [...question.querySelectorAll('.ProseMirror[contenteditable="false"]')].filter(visible);
   let text = question.textContent;
   if (question.hasAttribute("data-message-author-role") || rich.length) {
     // The displayed Vibe question stores each submitted line in a paragraph.
     if (rich.length !== 1 || ![...rich[0].children].every(el => el.tagName === "P"))
       return {submitted:false};
     text = [...rich[0].children].map(el => el.textContent).join("\n");
   }
   if (text !== prompt || question.matches('[contenteditable="true"]') ||
       question.querySelector('[contenteditable="true"]')) return {submitted:false};

   const waiting = {submitted:true};
   const reply = turns[1];
   if (turns.length !== 2 || turns[0] !== question || !reply.matches(assistantRole) ||
       question.contains(reply) || reply.closest('[aria-busy="true"]')) return waiting;

   const copyLabel = new RegExp(copyPattern, "i");
   const copies = [...reply.querySelectorAll('button, [role="button"]')].filter(el =>
     visible(el) && !el.closest(':disabled, [aria-disabled="true"]') &&
     copyLabel.test(el.getAttribute("aria-label") || el.textContent.trim()));
   const vibe = reply.getAttribute("data-message-author-role") === "assistant";
   if (vibe) {
     // The turn-level Copy and Rewrite share an action row. Code blocks can also have Copy.
     if (!copies.some(el => [...el.parentElement.querySelectorAll('button[aria-label="Rewrite"]')].some(visible)))
       return waiting;
   } else if (reply.getAttribute("aria-busy") !== "false" && copies.length !== 1) {
     return waiting;
   }

   const body = vibe ? '[data-message-part-type="answer"][data-testid="text-message-part"]' :
     '[data-testid="assistant-content"], .prose, .markdown';
   const blocks = reply.matches(body) ? [reply] : [...reply.querySelectorAll(body)].filter(el =>
     visible(el) && !reply.contains(el.parentElement.closest(body)));
   if (blocks.some(el => el.closest('[aria-busy="true"]') || el.querySelector('[aria-busy="true"]')))
     return waiting;
   return {...waiting,answer:blocks.map(el => el.innerText.trim()).filter(Boolean).join("\n\n")};
 },{prompt:task.prompt,userRole:roleSelector("user"),assistantRole:roleSelector("assistant"),copyPattern:copyName.source});
 if (read.answer && !await stop.count()) return pack({state:"readable",answer:read.answer});
 return pack({state:"waiting",submitted:read.submitted});
}'''.replace("__CONTROLS__", CONTROLS)


def briefing_prompt(prompt):
    return (
        "Answer this request directly in chat using text only. Do not use external tools or take actions. "
        f"Start with a plain one-line summary of at most {SUMMARY_LIMIT} characters, then a blank line "
        "and the full useful answer.\n\n" + prompt
    )


def summary_line(answer):
    summary = next((line.strip() for line in answer.splitlines() if line.strip()), "")
    summary = " ".join(summary.split())
    return summary if len(summary) <= SUMMARY_LIMIT else summary[:SUMMARY_LIMIT - 1].rstrip() + "…"


def request(prompt, run_dir, *, base, max_seconds):
    attempt = Attempt(base, "web", "included", "local")
    task = {"prompt": briefing_prompt(prompt)}
    with BrowserTab(browser="local", client="crew-mistral") as tab:
        prepared = tab.browser(PREPARE.replace("__TASK__", json.dumps(task), 1), timeout=110)
        if prepared["state"] != "prepared":
            attempt.mark("refused")
            return save_result(run_dir, "included", prepared)

        task["url"] = prepared["url"]
        turn = DISPATCH.replace("__TASK__", json.dumps(task), 1)
        attempt.mark("dispatch_unconfirmed")
        result = dispatch_turn(tab, turn)
        if result["state"] == "refused":
            attempt.mark("refused")
            try:
                cleanup = tab.browser(CLEAR_REFUSED_DRAFT.replace("__TASK__", json.dumps(task), 1), timeout=10)
                result["draft_cleared"] = cleanup["cleared"]
            except (OSError, RuntimeError, TimeoutError):
                result["draft_cleared"] = False
        else:
            observe = OBSERVE.replace("__TASK__", json.dumps(task), 1)
            result = observe_result(tab, observe, time.monotonic() + max_seconds, attempt, provider=PROVIDER)
            if result["state"] in ("provider_refused", "provider_error", "readable"):
                attempt.mark(result["state"])
        return save_result(run_dir, "included", result)
