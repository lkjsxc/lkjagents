"""Same-conversation mail delivery and durable exact-user readback regressions."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from tests import test_chatgpt_extension as extension
from tests.test_chatgpt_status import reading

chatgpt = extension.chatgpt


class ReplyEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(chatgpt, "OUT", str(self.home)))
        self.enterContext(patch.object(chatgpt, "STATE", self.home))
        self.enterContext(patch.object(chatgpt, "LOG", str(self.home / "submissions.jsonl")))
        self.output = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.url = "https://chatgpt.com/c/" + "f" * 32
        message = "Crew mail batch fixture\n\nFrom lead:\nContinue the assigned work.\n[End of crew mail batch fixture]"
        self.args = SimpleNamespace(url=self.url, label="fixture", mode="xhigh", message=message,
                                    launch="mail-fixture", prompt_sha256=hashlib.sha256(message.encode()).hexdigest(),
                                    browser="local-extension")
        chatgpt.record({"ok": True, "url": self.url, "label": "fixture", "mode": "xhigh",
                        "message": "Original task.", "started": "2020-01-01T00:00:00Z",
                        "model": "GPT-6.2", "thinking_level": "Extra High", "meta_requested": True})

    def result(self):
        return json.loads(self.output.getvalue().splitlines()[-1])

    def dispatched(self):
        return [r for r in chatgpt.recorded() if r.get("reply_dispatch") and not r.get("readback")]

    def run_reply(self, result, problem=None):
        def session(*args, before_action, **kwargs):
            before_action()
            self.assertEqual(len(self.dispatched()), 1)
            return result, problem
        with patch.object(chatgpt, "session", side_effect=session):
            return chatgpt.reply(self.args)

    def page(self, user_id="user-mail", **changes):
        return reading("complete", **({"url": self.url, "user": 2, "latest_user_id": user_id,
                                      "submitted_user_id": user_id} | changes))

    def test_positive_reply_has_exact_fingerprint_and_saved_user_id(self):
        code = self.run_reply({"ok": True, "sent": True, "url": self.url,
                              "user_message_id": "user-mail", "activity": "working",
                              "observed_at": "2026-11-29T00:00:00Z"})
        self.assertEqual(code, 0)
        result = self.result()
        self.assertEqual((result["url"], result["user_message_id"], result["prompt_sha256"]),
                         (self.url, "user-mail", self.args.prompt_sha256))
        self.assertEqual(len(self.dispatched()), 1)
        self.assertFalse(chatgpt.pending_send("reply", self.args.message, self.url).exists())
        self.assertTrue(chatgpt.recorded()[-1]["readback"])

    def test_crash_before_callback_retains_dispatch_for_read_only_reconcile(self):
        def interrupted(*args, before_action, **kwargs):
            before_action()
            raise KeyboardInterrupt
        with patch.object(chatgpt, "session", side_effect=interrupted):
            with self.assertRaises(KeyboardInterrupt):
                chatgpt.reply(self.args)
        self.assertEqual(len(self.dispatched()), 1)
        self.assertTrue(chatgpt.pending_send("reply", self.args.message, self.url).exists())
        page = self.page()
        with patch.object(chatgpt, "session", return_value=({"ok": True, "first": page, "second": page}, None)) as session:
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            code = session.call_args.args[0]
            self.assertIn('"latestSubmission": true', code)
            self.assertNotIn("bs[0].click()", code)
        self.assertEqual(self.result()["user_message_id"], "user-mail")
        self.assertEqual(self.result()["prompt_sha256"], self.args.prompt_sha256)
        self.assertFalse(chatgpt.pending_send("reply", self.args.message, self.url).exists())

    def test_unconfirmed_reply_is_fenced_and_cannot_resend(self):
        self.assertEqual(self.run_reply({"ok": True, "sent": True, "url": self.url}), 1)
        self.assertEqual(self.result()["why"], "uncertain")
        with patch.object(chatgpt, "session") as session:
            self.assertEqual(chatgpt.reply(self.args), 1)
            session.assert_not_called()

    def test_busy_pre_send_is_a_definite_refusal_in_the_wrapper(self):
        self.assertEqual(self.run_reply({"ok": True, "sent": False, "busy": True,
                                        "why": "turn is still active"}), 1)
        result = self.result()
        self.assertIs(result["ok"], False)
        self.assertIs(result["sent"], False)
        self.assertIs(result["busy"], True)
        self.assertFalse(chatgpt.pending_send("reply", self.args.message, self.url).exists())
        self.assertIs(chatgpt.recorded()[-1]["sent"], False)

    def test_refused_reply_releases_pending_and_cannot_be_reconciled_as_sent(self):
        self.assertEqual(self.run_reply({"ok": False, "sent": False, "why": "not complete"}), 1)
        self.assertFalse(chatgpt.pending_send("reply", self.args.message, self.url).exists())
        with patch.object(chatgpt, "session") as session:
            self.assertEqual(chatgpt.reconcile(self.args), 1)
            session.assert_not_called()
        self.assertIn("refused before sending", self.result()["why"])

    def test_transport_refusal_after_preserving_draft_retires_its_dispatch(self):
        calls = 0
        def session(*args, before_action, **kwargs):
            nonlocal calls
            calls += 1
            if calls == 1:
                before_action()
                return {"ok": False, "sent": False, "why": "preserve composer draft",
                        "draft": {"url": self.url, "text": "Existing draft."}}, None
            return None, chatgpt.PreSendFailure("browser unavailable")
        with patch.object(chatgpt, "session", side_effect=session):
            self.assertEqual(chatgpt.reply(self.args), 1)
        self.assertFalse(self.result()["sent"])
        self.assertEqual(calls, 2)
        self.assertIs(chatgpt.recorded()[-1]["sent"], False)
        with patch.object(chatgpt, "session") as browser:
            self.assertEqual(chatgpt.reconcile(self.args), 1)
            browser.assert_not_called()
        self.assertIn("refused before sending", self.result()["why"])

    def test_reply_rejects_mismatched_batch_before_browser(self):
        self.args.prompt_sha256 = "0" * 64
        with patch.object(chatgpt, "session") as session:
            self.assertEqual(chatgpt.reply(self.args), 1)
            session.assert_not_called()
        self.assertFalse(self.result()["sent"])

    def test_reconcile_requires_exact_latest_user_and_recorded_hash(self):
        self.run_reply({"ok": False, "sent": "clicked", "why": "uncertain", "url": self.url})
        for first, second in ((self.page(), self.page("other-user")),
                              (self.page(submitted_user_id=None), self.page(submitted_user_id=None))):
            with self.subTest(first=first.get("submitted_user_id")), patch.object(
                    chatgpt, "session", return_value=({"ok": True, "first": first, "second": second}, None)):
                self.assertEqual(chatgpt.reconcile(self.args), 1)
        altered = SimpleNamespace(**(vars(self.args) | {"message": self.args.message + " changed"}))
        with patch.object(chatgpt, "session") as session:
            self.assertEqual(chatgpt.reconcile(altered), 1)
            session.assert_not_called()

    def test_status_confirms_current_xhigh_reply_without_original_meta(self):
        self.run_reply({"ok": True, "sent": True, "url": self.url,
                        "user_message_id": "user-mail", "activity": "working"})
        args = SimpleNamespace(url=self.url, label="fixture", mode="xhigh",
                               browser="local-extension", collect_meta=True)
        page = self.page(research={"id": "original-answer", "metaLine": "META: Original research lesson."})
        with patch.object(chatgpt, "session", return_value=({"ok": True, "first": page, "second": page}, None)) as session:
            result = chatgpt.conversation_status(args)
            self.assertIn('"latestSubmission": true', session.call_args.args[0])
            self.assertIn(json.dumps(self.args.message), session.call_args.args[0])
        self.assertTrue(result["ok"])
        self.assertEqual(result["user_message_id"], "user-mail")
        self.assertIs(result["research_complete"], True)
        self.assertNotIn("meta", result)
        self.assertNotIn("meta_label", result)
        for sample in (self.page(turn_state="in_progress", stop=1),
                       self.page(turn_state=None), self.page(dialogs=["Fixture notice."])):
            with patch.object(chatgpt, "session", return_value=({"ok": True, "first": sample, "second": sample}, None)):
                result = chatgpt.conversation_status(args)
            self.assertNotIn("research_complete", result)
        old = self.page("user-original")
        with patch.object(chatgpt, "session", return_value=({"ok": True, "first": old, "second": old}, None)):
            result = chatgpt.conversation_status(args)
        self.assertFalse(result["ok"])


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES")
class ReplyBrowserTests(unittest.TestCase):
    evaluate = extension.XhighBrowserTests.evaluate
    url = "https://chatgpt.com/c/" + "f" * 32
    message = "Crew mail batch fixture\n\nFrom lead:\nContinue the work.\n[End of crew mail batch fixture]"

    def run_case(self, **settings):
        config = {"state": "complete", "recovering": False, "missingId": False,
                  "wrongPrompt": False, "changeSavedId": False, "resumeBeforeClick": False,
                  "preexisting": False, "preexistingState": "complete", "message": self.message,
                  "hydrate": False, "keepChanging": False, "changeUser": False,
                  "batchDuringRecheck": False, "vanishBatch": False, "notice": None, **settings}
        fixture = r"""<main>
<div id="old" data-talvt-turn-state="complete">
 <div data-message-author-role="user" data-message-id="user-original"><div data-user-message-bubble>Original prompt.</div></div>
 <div data-response-body="answer-original">Original completed answer.</div>
</div>
<form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div><button type="submit" aria-label="Send">Send</button></form>
</main>
<script>
const config=CONFIG;
if(config.notice) {const notice=document.createElement('div'); notice.textContent=config.notice; document.querySelector('form').before(notice);}
document.querySelector('#old').setAttribute('data-talvt-turn-state',config.state);
if(config.recovering) document.querySelector('#old').insertAdjacentHTML('beforeend','<div role="status">Connection interrupted. Waiting for the complete answer.</div>');
if(config.state==='in_progress') document.querySelector('form').insertAdjacentHTML('beforeend','<button type="button" data-testid="stop-button">Stop</button>');
function renderPosted() {
 const text=sessionStorage.posted;
 if(!text) return;
 const turn=document.createElement('div');turn.dataset.talvtTurnState=config.preexisting ? config.preexistingState : 'in_progress';
 const user=document.createElement('div');user.dataset.messageAuthorRole='user';
 if(!config.missingId) user.dataset.messageId='user-mail';
 const bubble=document.createElement('div');bubble.dataset.userMessageBubble='true';
 for(const paragraph of (config.wrongPrompt ? 'Different posted prompt.' : text).split('\n\n')) {
  const p=document.createElement('p');
  paragraph.split('\n').forEach((line,i)=>{if(i)p.append(document.createElement('br'));p.append(document.createTextNode(line));});
  bubble.append(p);
 }
 user.append(bubble);turn.append(user);
 const answer=document.createElement('div');answer.dataset.responseBody='answer-mail';answer.textContent='Fixture progress.';turn.append(answer);
 document.querySelector('form').before(turn);
}
if(config.preexisting)sessionStorage.posted=config.message;
renderPosted();
document.querySelector('form').addEventListener('submit',e=>{
 e.preventDefault();sessionStorage.sends=Number(sessionStorage.sends||0)+1;
 sessionStorage.posted=[...document.querySelector('.ProseMirror').childNodes].map(n=>n.textContent).join('\n');
 renderPosted();
});
</script>"""
        fixture = fixture.replace("CONFIG", json.dumps(config))
        js = chatgpt.REPLY_JS.replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"url": self.url, "message": self.message}))
        return self.evaluate(f"""
const run={js};
const config={json.dumps(config)};
let navigations=0, firstChecks=0;
await page.route({json.dumps(self.url)},route=>{{navigations++;return route.fulfill({{contentType:'text/html',body:{json.dumps(fixture)}}});}});
page.waitForTimeout=async ms=>{{
 if(ms===6000 && navigations===1) {{
   firstChecks++;
   if(config.hydrate && (firstChecks===1 || config.keepChanging)) await page.evaluate(i=>{{
     document.querySelector('#old').dataset.talvtTurnState='complete';
     document.querySelector('[data-testid=stop-button]')?.remove();
     document.querySelector('[data-response-body=answer-original]').textContent='Hydrated answer '+i;
   }},firstChecks);
   if(config.changeUser && firstChecks===1) await page.locator('[data-message-id=user-original]').evaluate(e=>e.dataset.messageId='another-user');
   if(config.batchDuringRecheck && firstChecks===2) await page.evaluate(text=>{{
     sessionStorage.posted=text;renderPosted();
   }},config.message);
   if(config.vanishBatch && firstChecks===1) await page.locator('[data-message-id=user-mail]').evaluate(e=>e.closest('[data-talvt-turn-state]').remove());
 }}
 if(ms===2500 && config.resumeBeforeClick) await page.locator('#old').evaluate(e=>e.dataset.talvtTurnState='in_progress');
 if(ms===6000 && navigations>1 && config.changeSavedId) await page.locator('[data-message-id="user-mail"]').evaluate(e=>e.dataset.messageId='changed-user');
}};
const result=JSON.parse(await run(page));
const sends=await page.evaluate(()=>Number(sessionStorage.sends||0));
return {{result,sends,navigations}};
""")

    def test_pro_notice_refuses_send_and_retains_scope(self):
        text = "GPT-6 Pro usage limit reached. Your limit resets at 9:00 PM."
        result = self.run_case(notice=text)
        self.assertEqual(result["sends"], 0, result)
        self.assertFalse(result["result"]["sent"], result)
        self.assertIn("notice", result["result"]["why"])
        notice = chatgpt.notice_metadata(result["result"])["provider_notices"][0]
        self.assertEqual((notice["kind"], notice["reset"]),
                         ("pro_usage_limit", "Your limit resets at 9:00 PM."))

    def test_done_thread_posts_exact_multiline_mail_once_with_saved_id(self):
        result = self.run_case()
        self.assertTrue(result["result"]["ok"], result)
        self.assertIs(result["result"]["sent"], True)
        self.assertEqual(result["result"]["user_message_id"], "user-mail")
        self.assertEqual(result["sends"], 1)
        self.assertEqual(result["navigations"], 2)

    def test_stopped_turn_hydration_gets_two_stable_completion_readings_before_reply(self):
        # The scheduler's status reader already tolerates this load transition.
        # The writer reopens the same conversation and sees it again.
        for state in ("complete", "in_progress"):
            with self.subTest(state=state):
                result = self.run_case(state=state, hydrate=True)
                self.assertTrue(result["result"]["ok"], result)
                self.assertEqual(result["sends"], 1, result)
                self.assertEqual(result["result"]["user_message_id"], "user-mail")

    def test_hydration_recheck_does_not_chase_changes_or_switch_user_turns(self):
        for config in ({"hydrate": True, "keepChanging": True},
                       {"hydrate": True, "changeUser": True}):
            with self.subTest(config=config):
                result = self.run_case(**config)
                self.assertEqual(result["sends"], 0, result)
                self.assertIs(result["result"]["sent"], False)
                self.assertFalse(result["result"]["ok"], result)

    def test_hydration_recheck_preserves_single_read_batch_evidence(self):
        for config in ({"hydrate": True, "batchDuringRecheck": True},
                       {"preexisting": True, "vanishBatch": True}):
            with self.subTest(config=config):
                result = self.run_case(**config)
                self.assertEqual(result["sends"], 0, result)
                self.assertEqual(result["result"]["sent"], "unknown", result)
                self.assertFalse(result["result"]["ok"], result)

    def test_active_unknown_and_recovering_thread_never_clicks(self):
        for config in ({"state": "in_progress"}, {"state": "unknown"}, {"recovering": True}):
            with self.subTest(config=config):
                result = self.run_case(**config)
                self.assertEqual(result["sends"], 0, result)
                self.assertIs(result["result"]["sent"], False)
                self.assertIs(result["result"]["ok"], False)

    def test_existing_exact_batch_is_read_back_without_another_click(self):
        for state in ("complete", "in_progress"):
            with self.subTest(state=state):
                result = self.run_case(preexisting=True, preexistingState=state)
                self.assertEqual(result["sends"], 0, result)
                self.assertIs(result["result"]["ok"], True, result)
                self.assertIs(result["result"]["sent"], True, result)
                self.assertIs(result["result"]["already_submitted"], True)
                self.assertEqual(result["result"]["user_message_id"], "user-mail")
                self.assertEqual(result["result"]["activity"], "stopped" if state == "complete" else "working")

    def test_existing_exact_batch_without_a_stable_id_stays_uncertain(self):
        result = self.run_case(preexisting=True, missingId=True)
        self.assertEqual(result["sends"], 0, result)
        self.assertIs(result["result"]["ok"], False)
        self.assertEqual(result["result"]["sent"], "unknown")
        self.assertEqual(result["result"]["why"], "uncertain")

    def test_activity_that_resumes_after_typing_blocks_the_final_click(self):
        result = self.run_case(resumeBeforeClick=True)
        self.assertEqual(result["sends"], 0, result)
        self.assertIs(result["result"]["sent"], False)
        self.assertIn("no longer complete", result["result"]["why"])

    def test_user_count_alone_cannot_confirm_a_send(self):
        for config in ({"missingId": True}, {"wrongPrompt": True}, {"changeSavedId": True}):
            with self.subTest(config=config):
                result = self.run_case(**config)
                self.assertEqual(result["sends"], 1, result)
                self.assertFalse(result["result"]["ok"], result)
                self.assertEqual(result["result"]["why"], "uncertain")

    def test_new_user_after_old_completed_turn_is_not_completion(self):
        html = """<main><div data-talvt-turn-state="complete">
<div data-message-author-role="user" data-message-id="old-user">Original prompt.</div>
<div data-response-body="answer-original">Original answer.</div></div>
<div data-message-author-role="user" data-message-id="new-user">Follow-up.</div>
<form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div></form></main>"""
        result = self.evaluate("await page.setContent(" + json.dumps(html) + ");return await page.evaluate("
                               + chatgpt.READ_JS + ", 'stop');")
        self.assertIsNone(result["turn_state"], result)
        self.assertEqual(result["latest_user_id"], "new-user")
