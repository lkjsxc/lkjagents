"""One Gemini web request in the selected owned browser tab."""

from gemini_session import ACCOUNT_GATE
from gemini_turn import WEB_PROMPT_MATCH


WEB_CONTROLS = r'''
 __ACCOUNT_GATE__
 const pack = value => JSON.stringify(value);
 const fail = reason => pack({state:"refused",reason});
 const atGemini = () => new URL(page.url()).origin === "https://gemini.google.com";
 const picker = page.locator('[data-test-id="bard-mode-menu-button"]:visible')
   .or(page.getByRole("button",{name:/^Open mode picker,\s*currently\b|^Currently\b|^Gemini(?: models?)?$/i})
     .filter({visible:true}));
 const editor = page.getByRole("textbox",{name:"Enter a prompt for Gemini",exact:true});
 // Quill stores each logical line in a paragraph; textContent alone drops
 // the line boundaries. Do not fold whitespace, case or punctuation.
 const composerMatches = expected => editor.evaluate((element, expected) => {
   if (!element.classList.contains("ql-editor")) return element.textContent === expected;
   const lines = [...element.childNodes];
   if (!lines.every(line => line.nodeType === Node.ELEMENT_NODE && line.tagName === "P")) return false;
   if (lines.some(line => line.querySelector("p,div,li,pre,blockquote") ||
       (line.querySelector("br") && !(line.childNodes.length === 1 && line.firstChild.tagName === "BR"))))
     return false;
   return lines.map(line => line.textContent).join("\n") === expected;
 },expected,{timeout:5000});
 const responses = page.locator("model-response");
 const send = page.getByRole("button",{name:/^Send (?:message|prompt)$/i}).filter({visible:true});
 const taskMode = page.getByRole("button",{name:"Task",exact:true}).filter({visible:true});
 const chatMode = page.getByRole("button",{name:"Chat",exact:true}).filter({visible:true});
 const selected = async control => await control.count() === 1 && await control.getAttribute("aria-pressed") === "true";
 const modeMatches = async task => task ? await selected(taskMode) : !await taskMode.count() || await selected(chatMode);

 const depth = "(?:deep(?:er)?(?:\\s+(?:think(?:ing)?|reasoning))?|thinking|high(?:\\s+(?:thinking|reasoning))?)";
 const namedModel = new RegExp("^(?:Gemini\\s+)?(?:4\\s+)?(Neon|Hydrogen|Argon|Carbon)" +
   "(?:\\s*(?:[-·–—]\\s*|\\(\\s*)?(" + depth + ")\\s*\\)?)?[.!]?$","i");
 const parseModel = label => {
   const text = label?.trim();
   if (!text) return null;
   const declared = text.match(/^(?:Open mode picker,\s*)?currently\s+(.+?)\s*[.!]?$/i);
   const match = (declared?.[1] || text).match(namedModel);
   if (match) return {model:match[1].toLowerCase(),deep:!!match[2]};
   return declared ? {model:declared[1].toLowerCase(),deep:false} : null;
 };
 const activeModel = async () => {
   if (await picker.count() !== 1) return null;
   return parseModel(await picker.getAttribute("aria-label",{timeout:2500})) ||
     parseModel((await picker.innerText({timeout:2500})).split("\n")[0]);
 };

 const providerProblem = async () => {
   const notices = await page.locator(
     '[role="alert"]:visible, [role="alertdialog"]:visible, error-message:visible, mat-snack-bar-container:visible, ' +
     'snack-bar-container:visible, [data-test-id*="quota"]:visible, model-response [data-test-id*="error"]:visible'
   ).allInnerTexts();
   return notices.map(text => text.trim()).find(text =>
     /quota|rate limit|(?:reached|hit|exceeded).*limit|too many requests|try again|failed|unavailable|resource exhausted|permission denied|not (?:yet )?available.*(?:country|region|location)/i.test(text));
 };
 const preflightNotice = async () => {
   const gate = await accountGate();
   if (gate) return gate;
   const reason = atGemini() && await providerProblem();
   return reason ? {state:"provider_error",reason} : null;
 };
 const problemOrFail = async reason => {
   const notice = await preflightNotice();
   return notice ? pack(notice) : fail(reason);
 };
'''.replace("__ACCOUNT_GATE__", ACCOUNT_GATE)


WEB_MODEL = r'''
 const modelError = message => Object.assign(new Error(message), {name:"GeminiModelError"});
 const modelOptions = page.locator('[role="menuitemradio"]:visible,[role="option"]:visible,[role="menuitem"]:visible');
 const activate = async control => {
   await control.waitFor({timeout:5000});
   if (await control.isDisabled()) throw modelError("a model control is disabled");
   await control.evaluate(button => button.click(),null,{timeout:5000});
 };
 const openPicker = async () => {
   await activate(picker);
   await modelOptions.first().waitFor({timeout:5000});
 };
 const paid = text => /\b(?:paid|upgrade|unlock|subscribe|subscription|purchase)\b/i.test(text);
 const dismiss = async () => {
   if (await modelOptions.count()) await page.keyboard.press("Escape");
 };

 const readTaskModel = async () => {
   const active = await activeModel();
   if (!active || !await modeMatches(true)) return null;
   await openPicker();
   try {
     const checked = page.locator('[role="menuitemradio"][aria-checked="true"]:visible');
     if (await checked.count() !== 1) return null;
     const lines = (await checked.innerText({timeout:2500})).split("\n").map(line => line.trim());
     const modelLabel = lines.find(line => parseModel(line)?.model === active.model);
     if (!modelLabel) return null;
     const level = lines.find(line => /^(?:Deeper analysis|Everyday help|High|Medium|Low|Thinking)$/i.test(line));
     return {mode:"task",active_model:active.model,model_label:modelLabel,thinking_level:level || null};
   } finally {
     await dismiss();
   }
 };

 const chooseHighThinking = async () => {
   const level = page.getByRole("menuitem",{name:/^Thinking level$/i}).filter({visible:true});
   if (!await level.count()) return;
   await activate(level);
   const high = page.getByRole("menuitemradio",{name:/^High(?:\s|$)/i}).filter({visible:true});
   if (!await high.waitFor({timeout:4000}).then(()=>true,()=>false)) return;
   if (await high.isDisabled() || paid(await high.innerText())) return;
   if (await high.getAttribute("aria-checked") !== "true") await activate(high);
 };

 const selectModel = async () => {
   step = "reading the current Gemini web model";
   const active = await activeModel();
   if (active?.model === task.model && (task.task_mode || task.model !== "neon" || active.deep)) return;
   step = "opening the Gemini web model picker";
   await openPicker();
   step = "reading the free Gemini web model choices";
   const choices = [];
   for (const option of await modelOptions.all()) {
     const text = await option.innerText({timeout:2500});
     const mode = parseModel(await option.getAttribute("aria-label")) ||
       text.split("\n").map(parseModel).find(Boolean);
     if (mode?.model === task.model && !await option.isDisabled() && !paid(text))
       choices.push({option,...mode});
   }
   const deeper = choices.filter(choice => choice.deep);
   const candidates = task.model === "neon" && deeper.length ? deeper : choices;
   if (candidates.length > 1) throw modelError("the requested model has ambiguous picker choices");
   const choice = candidates[0];
   if (!choice && active?.model !== task.model)
     throw modelError("the picker offers no free " + task.model + " choice");

   if (choice && (active?.model !== task.model || active.deep !== choice.deep)) {
     step = "activating " + task.model + " in Gemini web";
     await activate(choice.option);
     for (let i=0; i<12; i++) {
       const model = await activeModel();
       if (model?.model === task.model && model.deep === choice.deep) break;
       if (i === 11) throw modelError("the picker did not confirm " + task.model);
       await page.waitForTimeout(250);
     }
   }
   if (!task.task_mode && task.model === "neon" && !choice?.deep) {
     step = "checking Gemini web thinking level";
     if (!await modelOptions.count()) await openPicker();
     await chooseHighThinking();
   }
   await dismiss();
 };

'''


WEB_PREPARE = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 __CHOOSE_MODEL__
 let step = task.task_mode ? "opening a new Gemini Web Task" : "opening a new Gemini web chat";
 let wrotePrompt = false;
 let writeURL;
 const fresh = async () => atGemini() && !await responses.count() &&
   !await page.locator("user-query:visible").count();
 const empty = () => editor.evaluate(element => element.textContent === "" && !element.innerText.trim(),
   null,{timeout:5000});
 const clearFailedPrompt = async () => {
   // Never edit a different chat, including one reached by navigation while filling.
   if (page.url() !== writeURL || !await fresh()) return false;
   if (!await empty()) {
     // A native edit notifies Quill's input/draft listeners without replaying a
     // potentially expensive large fill. Select only within the leased editor.
     const cleared = await editor.evaluate((element, url) => {
       if (location.href !== url || !element.isContentEditable) return false;
       element.focus();
       if (document.activeElement !== element) return false;
       const selection = getSelection();
       const range = document.createRange();
       range.selectNodeContents(element);
       selection.removeAllRanges();
       selection.addRange(range);
       document.execCommand("delete");
       return !element.textContent && !element.innerText.trim();
     },writeURL,{timeout:10000}).catch(()=>false);
     if (!cleared && page.url() === writeURL && await fresh() && !await empty())
       await editor.fill("",{timeout:10000});
   }
   // Let the provider persist the empty draft before releasing the tab.
   await page.waitForTimeout(3000);
   return page.url() === writeURL && await fresh() && await empty();
 };
 const prepare = async () => {
   try {
     await page.goto("https://gemini.google.com/app?hl=en",{waitUntil:"domcontentloaded",timeout:18000});
     if (!atGemini()) return await problemOrFail("the Gemini web tab changed origin");
     const notice = await preflightNotice();
     if (notice) return pack(notice);
     if (task.task_mode && (!await taskMode.waitFor({timeout:10000}).then(()=>true,()=>false) ||
         await taskMode.count() !== 1 || await taskMode.isDisabled()))
       return await problemOrFail("Gemini Web Task control is unavailable");
     await editor.waitFor({timeout:15000});
     if (!await fresh() || !await empty())
       return fail("a fresh Gemini web chat with an empty composer is required");
     if (task.task_mode) {
       step = "selecting Gemini Web Task mode";
       if (!await selected(taskMode)) await taskMode.evaluate(button => button.click(),null,{timeout:5000});
       if (!await modeMatches(true)) return await problemOrFail("Gemini Web did not confirm Task mode");
     } else if (!await modeMatches(false)) {
       if (await chatMode.count() !== 1 || await chatMode.isDisabled()) return fail("Gemini Web Chat control is unavailable");
       await chatMode.evaluate(button => button.click(),null,{timeout:5000});
       if (!await modeMatches(false)) return fail("Gemini Web did not confirm Chat mode");
     }
     const freshURL = page.url();

     step = "selecting " + task.model + " in Gemini web";
     const pickerVisible = await picker.first().waitFor({timeout:20000}).then(()=>true,()=>false);
     if (!pickerVisible) return await problemOrFail("Gemini web did not show a picker for " + task.model);
     await selectModel();
     if ((await activeModel())?.model !== task.model) return fail("Gemini web did not confirm " + task.model);
     const route = task.task_mode ? await readTaskModel() : null;
     if (task.task_mode && route?.active_model !== task.model)
       return await problemOrFail("Gemini Web Task did not confirm the selected " + task.model + " model");
     if (task.required_thinking && route.thinking_level?.toLowerCase() !== task.required_thinking.toLowerCase())
       return await problemOrFail("Gemini Web Task did not confirm the requested thinking level " + task.required_thinking);

     step = "preparing the Gemini web prompt";
     // The picker may have re-rendered or restored a draft while we selected it.
     if (page.url() !== freshURL || !await fresh() || !await empty())
       return fail("a fresh Gemini web chat with an empty composer is required");
     writeURL = freshURL;
     const large = task.prompt.length >= 16384;
     // Gemini interprets clipboard text as Markdown: e.g. numbered and
     // bulleted diff lines become OL/UL children and lose their literal
     // prefixes. Use a native edit, not a paste (which can also create a
     // provider-generated file chip). Keep the in-page draft guard for the
     // large edit; do not emulate list markers or normalize away differences.
     let inserted = "unsupported";
     if (large) {
       wrotePrompt = true;
       inserted = await editor.evaluate((element, {url,prompt}) => {
         const unchanged = () => location.href === url && element.isConnected &&
           element.textContent === "" && !element.innerText.trim();
         if (!unchanged()) return "changed";
         if (!element.classList.contains("ql-editor") || !element.isContentEditable ||
             element.closest('[aria-disabled="true"],[inert]'))
           return "unsupported";
         element.focus();
         if (!unchanged()) return "changed";
         if (document.activeElement !== element) return "unsupported";
         const selection = getSelection();
         const range = document.createRange();
         range.selectNodeContents(element);
         range.collapse(true);
         selection.removeAllRanges();
         selection.addRange(range);
         // Chromium emits native input events and Quill updates its model.
         // This preserves literal Markdown, whitespace and line boundaries.
         const edited = document.execCommand("insertText", false, prompt);
         return edited || element.textContent !== "" ? "handled" : "unsupported";
       },{url:writeURL,prompt:task.prompt},{timeout:90000});
     }
     if (inserted === "changed") {
       wrotePrompt = false;
       return fail("a fresh Gemini web chat with an empty composer is required");
     }
     if (inserted !== "handled") {
       // Unsupported native edit made no observed change. Recheck ownership
       // before the normal Playwright fill path.
       wrotePrompt = false;
       if (page.url() !== writeURL || !await fresh() || !await empty())
         return fail("a fresh Gemini web chat with an empty composer is required");
       wrotePrompt = true;
       await editor.fill(task.prompt,{timeout:large ? 90000 : 10000});
     }
     await send.waitFor({timeout:5000});
     // Large packets are checked at both boundaries, even in nonexact asks.
     if ((large || task.exact) && !await composerMatches(task.prompt))
       return fail("the Gemini web composer did not retain the whole prompt");
     if (page.url() !== writeURL || !await fresh() || !await modeMatches(!!task.task_mode))
       return fail("the Gemini web chat changed while preparing the prompt");
     if (await send.isDisabled()) return fail("the Gemini web Send button is disabled");
     return pack({state:"prepared",url:page.url(),route,...(large ? {verify_prompt:true} : {})});
   } catch (error) {
     const action = error.message.match(/^locator\.(\w+)/)?.[1];
     const detail = error.name === "GeminiModelError" ? ": " + error.message :
       " (" + (action ? action + ": " : "") + error.name + ")";
     return await problemOrFail(step + " failed" + detail);
   }
 };
 let result;
 try {
   result = await prepare();
 } finally {
   if (wrotePrompt && (!result || JSON.parse(result).state !== "prepared")) {
     const cleared = await clearFailedPrompt().catch(()=>false);
     if (!cleared && result) result = pack({...JSON.parse(result),draft_cleanup_failed:true});
   }
 }
 return result;
}'''.replace("__CONTROLS__", WEB_CONTROLS).replace("__CHOOSE_MODEL__", WEB_MODEL)


WEB_DISPATCH = r'''async page => {
 const task = __TASK__;
 __CONTROLS__
 __CHOOSE_MODEL__
 __DISPATCH__
 return await click(send, async () => page.url() === task.url && (await activeModel())?.model === task.model &&
   await modeMatches(!!task.task_mode) && (!task.task_mode ||
     JSON.stringify(await readTaskModel()) === JSON.stringify(task.route)) &&
   (!task.exact || await composerMatches(task.prompt)),
   task.task_mode ? "Gemini Web Task mode, model, thinking or composer changed before dispatch" : undefined,
   false, {url:task.url,taskMode:!!task.task_mode});
}'''.replace("__CONTROLS__", WEB_CONTROLS).replace("__CHOOSE_MODEL__", WEB_MODEL)


# A JSON fence is rendered as a code widget, not literal Markdown. Read only
# the code payload of a sole block; never discard surrounding answer prose.
WEB_BRIEF_TEXT = r"""body => {
 const visible = el => !!el.getClientRects().length && getComputedStyle(el).visibility !== "hidden";
 const blocks = [...body.querySelectorAll("code-block, pre")].filter(el => [...el.querySelectorAll("code")].some(visible))
   .filter(el => !body.contains(el.parentElement.closest("code-block, pre")));
 if (blocks.length !== 1) return body.innerText;
 const block = blocks[0];
 const codes = [...block.querySelectorAll("code")].filter(visible);
 if (codes.length !== 1) return body.innerText;
 for (let node = block; node !== body; node = node.parentElement) {
   for (const sibling of node.parentNode.childNodes) {
     if (sibling === node) continue;
     if (sibling.nodeType === Node.TEXT_NODE && sibling.textContent.trim()) return body.innerText;
     if (sibling.nodeType === Node.ELEMENT_NODE && visible(sibling) && (sibling.innerText || "").trim()) return body.innerText;
   }
 }
 return "```json\n" + codes[0].textContent.trim() + "\n```";
}"""

WEB_OBSERVE = r'''async page => {
 const model = __MODEL__;
 const exact = __EXACT__;
 const briefing = __BRIEFING__;
 const identity = __TURN__;
 __CONTROLS__
 const gate = await accountGate();
 if (gate) return pack({...gate,state:"provider_refused"});
 if (!atGemini()) return fail("the Gemini web tab changed origin");
 __HEARTBEAT__
 const turn_url = await page.evaluate(async task => {
   __PROMPT_MATCH__
   const url = conversationURL();
   return url && await exactQuery(url) ? url : null;
 },identity);
 const waiting = async () => pack({state:"waiting",turn_url,submitted:!!await page.locator("user-query:visible").count()});
 const problem = await providerProblem();
 if (problem) return pack({state:"provider_error",reason:problem,turn_url});

 const stop = page.getByRole("button",{name:/^Stop(?: (?:response|generation|generating)\b|$)/i})
   .filter({visible:true});
 if (await stop.count()) return waiting();
 const count = await responses.count();
 if (!count) return waiting();
 const response = responses.last();
 const busy = () => response.evaluate(turn => !!turn.closest('[aria-busy="true"]') ||
   !!turn.querySelector('[aria-busy="true"]'),null,{timeout:2000});
 if (!await response.isVisible() || await busy()) return waiting();
 const body = response.locator(".model-response-text:visible, message-content:visible").first();
 const raw = await body.count() ? (briefing ? await body.evaluate(__BRIEF_TEXT__,null,{timeout:2500}) :
   await body.innerText({timeout:2500})) : "";
 if (!raw.trim()) return waiting();
 const submitted = await page.locator("user-query:visible").count();
 if (exact && (count !== 1 || submitted !== 1)) return waiting();
 const answer = exact ? raw : raw.trim();

 // The host schedules the next DOM read if the picker is between renders.
 const active = await activeModel();
 if (!active) return waiting();
 if (active.model !== model)
   return pack({state:"refused",reason:"Gemini web did not confirm " + model + " for the answer",turn_url});
 const owned = __CAPTURE_META__ && count === 1 && submitted === 1;
 const metaLine = owned ? await body.evaluate(__TERMINAL_PARAGRAPH__,null,{timeout:2000}).catch(()=>null) : null;
 if (await stop.count() || await busy()) return waiting();
 return pack({state:"readable",answer,owned,turn_url,metaLine:metaLine && answer.trimEnd().endsWith(metaLine) ? metaLine : null});
}'''.replace("__CONTROLS__", WEB_CONTROLS).replace("__PROMPT_MATCH__", WEB_PROMPT_MATCH).replace("__BRIEF_TEXT__", WEB_BRIEF_TEXT)
