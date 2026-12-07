"""Read an owned Gemini Web Task through its terminal goal status."""

from gemini_turn import WEB_PROMPT_MATCH
from gemini_web import WEB_BRIEF_TEXT, WEB_CONTROLS


TASK_OBSERVE = r'''async page => {
 const task = __TURN__;
 __CONTROLS__
 const account = await accountGate();
 if (account) return pack({...account,state:"provider_refused"});
 if (!atGemini()) return fail("the Gemini Web Task tab changed origin");
 __HEARTBEAT__
 const exactTurn = () => page.evaluate(async task => {
   __PROMPT_MATCH__
   const url = conversationURL();
   return url && await exactQuery(url) ? url : null;
 },task);
 const turn_url = await exactTurn();
 const waiting = () => pack({state:"waiting",turn_url,submitted:!!turn_url});
 const problem = await providerProblem();
 if (problem) return pack({state:"provider_error",reason:problem,turn_url});
 if (!turn_url || await responses.count() !== 1) return waiting();
 const response = responses.first();
 const done = response.locator('remy-goal-status-footer[data-test-id="remy-goal-status-footer"] ' +
   '[data-test-id="status-footer"].status-done:visible');
 const stop = page.getByRole("button",{name:"Stop response",exact:true}).filter({visible:true});
 const terminal = async () => await done.count() === 1 && !await stop.count() &&
   await response.getAttribute("aria-busy",{timeout:2500}) !== "true" &&
   !await response.locator('[aria-busy="true"]:visible').count();
 if (!await terminal()) return waiting();
 const body = response.locator(".model-response-text:visible");
 if (await body.count() !== 1) return waiting();
 const raw = task.brief ? await body.evaluate(__BRIEF_TEXT__,null,{timeout:2500}) :
   await body.innerText({timeout:2500});
 if (!raw.trim()) return waiting();
 const active = await activeModel();
 if (!active) return waiting();
 if (active.model !== task.model) return fail("Gemini Web Task did not confirm " + task.model + " for the answer");
 const metaLine = __CAPTURE_META__ ? await body.evaluate(__TERMINAL_PARAGRAPH__,null,{timeout:2000}).catch(()=>null) : null;
 if (!await terminal() || await exactTurn() !== turn_url) return waiting();
 const answer = task.exact ? raw : raw.trim();
 const task_completion = {state:"done",witness:"remy-goal-status-footer/status-done",active_model:active.model};
 return pack({state:"readable",answer,owned:__CAPTURE_META__,turn_url,task_completion,
   metaLine:metaLine && answer.trimEnd().endsWith(metaLine) ? metaLine : null});
}'''.replace("__CONTROLS__", WEB_CONTROLS).replace("__PROMPT_MATCH__", WEB_PROMPT_MATCH).replace("__BRIEF_TEXT__", WEB_BRIEF_TEXT)
