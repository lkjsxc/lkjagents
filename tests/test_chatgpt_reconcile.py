"""Exact launch recovery: synthetic browser pages and disposable adapter state."""
import contextlib
import hashlib
import io
import json
import os
import runpy
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from tests import test_chatgpt_extension as fixtures

chatgpt = fixtures.chatgpt
PROJECT = 'https://chatgpt.com/g/g-p-' + 'a' * 32 + '-fixture/project'
URL = PROJECT.replace('/project', '/c/' + 'b' * 32)
MESSAGE = 'You are crew member chatgpt:fixture. Follow the exact launch instructions.'


class ReconcileTests(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(chatgpt, 'OUT', self.home))
        self.enterContext(patch.object(chatgpt, 'STATE', self.home))
        self.enterContext(patch.object(chatgpt, 'LOG', str(self.home / 'submitted.jsonl')))
        self.output = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.args = SimpleNamespace(message=MESSAGE, project='fixture', label='fixture', mode='project',
            launch='command:fixture', prompt_sha256='c' * 64, browser='local-extension', again=False, url=None)

    def sent_without_url(self):
        def dispatch(*_, before_action, **kwargs):
            before_action()
            saved = json.loads(chatgpt.pending_send('submit', MESSAGE).read_text())
            self.assertEqual(saved['message'], MESSAGE)
            self.assertEqual(saved['message_sha256'], hashlib.sha256(MESSAGE.encode()).hexdigest())
            self.assertEqual(saved['prompt_sha256'], self.args.prompt_sha256)
            return {'ok': False, 'sent': 'clicked', 'url': None, 'project_url': PROJECT}, None
        with patch.object(chatgpt, 'session', side_effect=dispatch):
            self.assertEqual(chatgpt.submit(self.args), 1)
        result = json.loads(self.output.getvalue().splitlines()[-1])
        self.assertEqual(result['message_sha256'], hashlib.sha256(MESSAGE.encode()).hexdigest())

    @staticmethod
    def matched():
        reading = {'submitted_user_id': 'saved-user', 'latest_user_id': 'saved-user', 'user': 1,
            'reply_length': 1, 'reply_tail': 'x', 'statuses': [], 'stop': 1,
            'turn_state': 'in_progress', 'dialogs': [], 'url': URL}
        return {'ok': True, 'url': URL, 'first': reading, 'second': reading,
            'discovery': {'project_url': PROJECT, 'listed': 3, 'candidates': 1, 'complete': True}}

    def test_one_exact_match_binds_original_attempt_and_never_resends(self):
        self.sent_without_url()
        original, = chatgpt.recorded()
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)) as browser:
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            self.assertNotIn('before_action', browser.call_args.kwargs)
            self.assertIn('const listed = new Map()', browser.call_args.args[0])
            self.assertEqual(chatgpt.submit(self.args), 1)
            browser.assert_called_once()
        self.assertTrue(json.loads(self.output.getvalue().splitlines()[-1])['already_submitted'])
        before, recovered = chatgpt.recorded()
        self.assertEqual(before, original)
        self.assertIsNone(before['url'])
        self.assertEqual(recovered['url'], URL)
        self.assertEqual(recovered['readback']['user_message_id'], 'saved-user')
        self.assertFalse(chatgpt.pending_send('submit', MESSAGE).exists())
        from browser_requests import chatgpt_prompt_counts
        self.assertEqual(chatgpt_prompt_counts(chatgpt.LOG, original['started'][:10])['Pro'], [1, 0])

    def test_uncertain_submit_retains_the_checkpoint_url_for_readback(self):
        self.args.mode, self.args.project = 'xhigh', None
        url = 'https://chatgpt.com/c/' + 'b' * 32

        def dispatch(*_, before_action, on_checkpoint, **kwargs):
            before_action()
            on_checkpoint({'out': {'url': url, 'sent': 'clicked', 'clicked_at': '2026-12-07T00:00:00Z'}})
            return None, 'browser disconnected after the checkpoint'

        with patch.object(chatgpt, 'session', side_effect=dispatch), \
             patch('crew_callbacks.call', side_effect=RuntimeError('Core unavailable')):
            self.assertEqual(chatgpt.submit(self.args), 1)
        result = json.loads(self.output.getvalue().splitlines()[-1])
        self.assertEqual((result['ok'], result['why'], result['url']), (False, 'uncertain', url))
        self.assertEqual(chatgpt.recorded()[0]['url'], url)
        self.assertEqual(json.loads(chatgpt.pending_send('submit', MESSAGE).read_text())['url'], url)
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)) as browser:
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertIn('"url": "' + url + '"', browser.call_args.args[0])
        self.assertEqual(chatgpt.recorded()[-1]['readback']['url'], url)

    def test_uncertain_dispatch_outputs_browser_evidence_when_settlement_is_unacknowledged(self):
        adapter = runpy.run_path(str(fixtures.ROOT / 'bin/crew-adapters'))['main'].__globals__
        observed = {'ok': False, 'why': 'uncertain', 'url': URL, 'message_sha256': 'd' * 64}

        def callback(operation, body):
            if operation == 'stream-begin':
                return {'outcome': 'stream_reserved', 'launch': body['request_id']}
            if operation == 'stream-dispatch':
                return {'outcome': 'stream_dispatch', 'launch': body['launch'], 'permit': True}
            self.assertEqual(operation, 'stream-result')
            raise RuntimeError('Core unavailable')

        with patch.dict(adapter, crew_callbacks=SimpleNamespace(call=callback),
                        chatgpt_run=lambda *args, **kwargs: observed):
            result, code = adapter['chatgpt_dispatch']('command:fixture', {'prompt_sha256': 'c' * 64}, [],
                                                       browser='local-extension')
        self.assertEqual(code, 2)
        self.assertFalse(result['ok'])
        self.assertEqual((result['url'], result['message_sha256']), (URL, observed['message_sha256']))

    def test_two_none_and_incomplete_matches_keep_the_original_fence(self):
        self.sent_without_url()
        for matches, reason in [([], 'no exact match'), ([URL, URL[:-1] + 'c'], 'multiple matches'),
                                ([URL], 'incomplete inventory')]:
            with self.subTest(reason=reason), patch.object(chatgpt, 'session', return_value=(
                    {'ok': False, 'why': reason, 'matches': matches}, None)) as browser:
                self.assertEqual(chatgpt.reconcile(self.args), 1)
                result = json.loads(self.output.getvalue().splitlines()[-1])
                self.assertEqual(result['matches'], matches)
                self.assertTrue(result['uncertain'])
                self.assertEqual(chatgpt.submit(self.args), 1)
                browser.assert_called_once()
            self.assertEqual(len(chatgpt.recorded()), 1)
            self.assertTrue(chatgpt.pending_send('submit', MESSAGE).exists())

    def test_interrupted_dispatch_has_recoverable_exact_metadata(self):
        def interrupt(*_, before_action, **kwargs):
            before_action()
            raise KeyboardInterrupt
        with patch.object(chatgpt, 'session', side_effect=interrupt):
            with self.assertRaises(KeyboardInterrupt):
                chatgpt.submit(self.args)
        self.assertEqual(chatgpt.recorded(), [])
        pending = chatgpt.pending_send('submit', MESSAGE)
        self.assertEqual(pending.stat().st_mode & 0o777, 0o600)
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            # A lost Core callback must be able to repeat the same readback.
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertFalse(pending.exists())
        self.assertEqual(chatgpt.recorded()[-1]['url'], URL)
        self.assertEqual(len(chatgpt.recorded()), 2)

    def test_changed_exact_message_hash_refuses_before_browser_read(self):
        self.sent_without_url()
        row, = chatgpt.recorded()
        row['message'] += ' changed'
        Path(chatgpt.LOG).write_text(json.dumps(row) + '\n')
        with patch.object(chatgpt, 'session') as browser:
            self.assertEqual(chatgpt.reconcile(self.args), 1)
            browser.assert_not_called()

    def test_crash_between_dispatch_and_confirmation_does_not_duplicate_evidence(self):
        def interrupt(*_, before_action, **kwargs):
            before_action()
            raise KeyboardInterrupt
        with patch.object(chatgpt, 'session', side_effect=interrupt), self.assertRaises(KeyboardInterrupt):
            chatgpt.submit(self.args)
        record = chatgpt.record
        def interrupted_record(row, **kwargs):
            if kwargs.get('readback'):
                raise OSError('fixture interrupted confirmation')
            return record(row, **kwargs)
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            with patch.object(chatgpt, 'record', side_effect=interrupted_record), self.assertRaises(OSError):
                chatgpt.reconcile(self.args)
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertEqual(len(chatgpt.recorded()), 2)

    def test_public_cli_reports_both_conflicting_urls_without_binding(self):
        adapter = runpy.run_path(str(fixtures.ROOT / 'bin/crew-adapters'))['main'].__globals__
        other = URL[:-1] + 'c'
        errors = io.StringIO()
        with patch.dict(adapter, chatgpt_reconcile=lambda _: {
                'ok': False, 'why': 'multiple exact matches', 'matches': [URL, other]}), \
             contextlib.redirect_stderr(errors), self.assertRaises(SystemExit):
            adapter['cmd_chatgpt'](['reconcile', 'fixture'])
        self.assertIn(URL, errors.getvalue())
        self.assertIn(other, errors.getvalue())

    def test_older_launch_cannot_own_a_new_attempt_even_with_the_same_exact_prompt(self):
        self.sent_without_url()
        dispatch, = chatgpt.recorded()
        alias = URL.replace('-fixture/c/', '/c/')
        old = {**dispatch, 'launch': 'command:older', 'label': 'older', 'mode': 'xhigh',
               'ok': True, 'url': alias, 'started': '2026-01-01T00:00:00Z'}
        chatgpt.record(old)
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 1)
        result = json.loads(self.output.getvalue().splitlines()[-1])
        self.assertTrue(result['uncertain'])
        self.assertEqual(result['matches'], [URL])
        self.assertEqual(len(chatgpt.recorded()), 2)
        self.assertTrue(chatgpt.pending_send('submit', MESSAGE).exists())
        # Mail action IDs legitimately share the launch's conversation.
        Path(chatgpt.LOG).write_text(json.dumps(dispatch) + '\n')
        chatgpt.record({**old, 'kind': 'reply'})
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)

    def test_core_previous_conversation_is_refused_before_recording_recovery(self):
        self.sent_without_url()
        self.args.previous_url = URL.replace('-fixture/c/', '/c/')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 1)
        self.assertEqual(len(chatgpt.recorded()), 1)
        self.assertTrue(chatgpt.pending_send('submit', MESSAGE).exists())

    def test_project_url_does_not_hide_a_saved_readback_on_replay_or_slug_change(self):
        self.sent_without_url()
        dispatch, = chatgpt.recorded()
        dispatch['url'] = PROJECT
        Path(chatgpt.LOG).write_text(json.dumps(dispatch) + '\n')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.args.url = URL.replace('-fixture/c/', '/c/')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)) as browser:
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            self.assertNotIn('const listed = new Map()', browser.call_args.args[0])
        confirmation = chatgpt.recorded()[-1]
        confirmation['url'] = self.args.url
        confirmation['readback']['url'] = self.args.url
        self.assertTrue(chatgpt.record(confirmation, readback=True))
        self.assertEqual(len(chatgpt.recorded()), 2)

    def test_old_recovery_never_removes_a_new_attempts_pending_metadata(self):
        self.sent_without_url()
        dispatch, = chatgpt.recorded()
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            pending = chatgpt.pending_send('submit', MESSAGE)
            successor = {**dispatch, 'submission_dispatch': True, 'launch': 'command:newer',
                         'started': '2026-02-01T00:00:00Z'}
            chatgpt.mark_pending(pending, successor)
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertEqual(json.loads(pending.read_text()), successor)

    def test_legacy_empty_pending_fence_is_preserved_without_an_owner(self):
        self.sent_without_url()
        pending = chatgpt.pending_send('submit', MESSAGE)
        pending.write_text('')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertTrue(pending.exists())
        self.args.launch = 'command:new-after-legacy-recovery'
        self.args.again = True
        with patch.object(chatgpt, 'session') as browser:
            self.assertEqual(chatgpt.submit(self.args), 1)
            self.assertIs(json.loads(self.output.getvalue().splitlines()[-1])['sent'], False)
            browser.assert_not_called()

    def test_new_attempt_duplicate_refusal_is_positive_before_browser_dispatch(self):
        self.sent_without_url()
        pending = chatgpt.pending_send('submit', MESSAGE)
        self.args.launch = 'command:newly-admitted'
        self.args.again = True
        original = chatgpt.recorded()
        with patch.object(chatgpt, 'session') as browser:
            self.assertEqual(chatgpt.submit(self.args), 1)
            self.assertIs(json.loads(self.output.getvalue().splitlines()[-1])['sent'], False)
            self.assertTrue(pending.exists())
            self.assertEqual(chatgpt.recorded(), original)
            # If only the original unresolved ledger row remains, the new
            # request is still positively refused without changing that row.
            pending.unlink()
            self.assertEqual(chatgpt.submit(self.args), 1)
            self.assertIs(json.loads(self.output.getvalue().splitlines()[-1])['sent'], False)
            self.assertEqual(chatgpt.recorded(), original)
            browser.assert_not_called()

    def test_confirmed_dispatch_id_is_retained_and_readback_does_not_double_count(self):
        self.sent_without_url()
        dispatch, = chatgpt.recorded()
        dispatch.update(ok=True, url=URL, user_message_id='saved-user')
        dispatch.pop('why')
        Path(chatgpt.LOG).write_text(json.dumps(dispatch) + '\n')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        changed = self.matched()
        changed['first'] = {**changed['first'], 'submitted_user_id': 'different-id'}
        changed['second'] = {**changed['second'], 'submitted_user_id': 'different-id'}
        with patch.object(chatgpt, 'session', return_value=(changed, None)):
            self.assertEqual(chatgpt.reconcile(self.args), 1)
        self.assertEqual(len(chatgpt.recorded()), 2)
        from browser_requests import chatgpt_prompt_counts
        self.assertEqual(chatgpt_prompt_counts(chatgpt.LOG, dispatch['started'][:10])['Pro'], [1, 0])

    def test_recovery_uses_the_inflight_submits_lock_with_or_without_a_url(self):
        self.sent_without_url()
        pending = chatgpt.pending_send('submit', MESSAGE)
        for url in (None, URL.replace('-fixture/c/', '/c/')):
            argv = ['chatgpt.py', '--browser', 'local-extension', 'reconcile', '--launch',
                    self.args.launch, '--label', self.args.label, '--mode', self.args.mode]
            if url:
                argv += ['--url', url]
            with self.subTest(url=url), patch.object(chatgpt.sys, 'argv', argv), \
                 patch.object(chatgpt, 'command'), patch.object(chatgpt, 'select', return_value='local-extension'), \
                 patch.object(chatgpt.signal, 'signal'), patch.object(chatgpt, 'session') as browser, \
                 chatgpt.locked(pending.name, directory=self.home / 'locks', blocking=False):
                self.assertEqual(chatgpt.main(), 1)
                browser.assert_not_called()
                self.assertTrue(json.loads(self.output.getvalue().splitlines()[-1])['skipped'])

    def test_public_reconcile_forwards_the_previous_conversation_fence(self):
        adapter = runpy.run_path(str(fixtures.ROOT / 'bin/crew-adapters'))['main'].__globals__
        binding = {'kind': 'launch', 'attempt': self.args.launch, 'label': self.args.label,
                   'mode': 'project', 'url': None, 'previous_url': URL, 'prompt_sha256': 'c' * 64,
                   'browser': 'local-extension'}
        calls = []
        def check(args, **kwargs):
            calls.append(args)
            return {'ok': False, 'why': 'fixture no readback'}
        with patch.dict(adapter, crew_callbacks=SimpleNamespace(call=lambda *a: binding),
                        chatgpt_check=check, chatgpt_browser=lambda browser: browser):
            self.assertFalse(adapter['chatgpt_reconcile']('fixture')['ok'])
        self.assertEqual(calls[0][calls[0].index('--previous-url') + 1], URL)

    def test_interruption_after_success_keeps_the_pre_dispatch_identity(self):
        pending = chatgpt.pending_send('submit', MESSAGE)
        unlink = Path.unlink
        def interrupt_unlink(path, *args, **kwargs):
            if path == pending:
                raise KeyboardInterrupt
            return unlink(path, *args, **kwargs)
        def success(*_, before_action, **kwargs):
            before_action()
            return {'ok': True, 'url': URL, 'user_message_id': 'saved-user',
                    'clicked_at': '2030-01-01T00:00:01Z'}, None
        with patch.object(chatgpt, 'session', side_effect=success), \
             patch.object(Path, 'unlink', interrupt_unlink), self.assertRaises(KeyboardInterrupt):
            chatgpt.submit(self.args)
        dispatch, = chatgpt.recorded()
        saved = json.loads(pending.read_text())
        self.assertEqual(chatgpt.submission_identity(dispatch), chatgpt.submission_identity(saved))
        self.assertEqual(dispatch['clicked_at'], '2030-01-01T00:00:01Z')
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        self.assertFalse(pending.exists())

    def test_reconciled_research_status_keeps_mode_and_prompt_across_a_slug_change(self):
        self.sent_without_url()
        dispatch, = chatgpt.recorded()
        dispatch.update(ok=True, url=URL, mode='xhigh', model='GPT-6.2', thinking_level='Extra High',
                        meta_requested=True, user_message_id='saved-user')
        dispatch.pop('why')
        Path(chatgpt.LOG).write_text(json.dumps(dispatch) + '\n')
        self.args.mode = 'xhigh'
        with patch.object(chatgpt, 'session', return_value=(self.matched(), None)):
            self.assertEqual(chatgpt.reconcile(self.args), 0)
        view = {**self.matched()['first'], 'stop': 0, 'turn_state': 'complete', 'times': [],
                'title': 'Fixture', 'composer': 1, 'turns': 1,
                'research': {'id': 'answer', 'metaLine': None}}
        checked = SimpleNamespace(url=URL.replace('-fixture/c/', '/c/'), browser='local-extension', collect_meta=True)
        with patch.object(chatgpt, 'session', return_value=({'ok': True, 'first': view, 'second': view}, None)) as browser:
            result = chatgpt.conversation_status(checked)
        self.assertTrue(result['ok'], result)
        self.assertTrue(result['research_complete'])
        self.assertEqual(browser.call_args.kwargs['mode'], 'xhigh')
        self.assertIn('"researchPrompt": ' + json.dumps(MESSAGE), browser.call_args.args[0])


@unittest.skipUnless(os.environ.get('CREW_TEST_CHROME') and os.environ.get('CREW_TEST_MCP_MODULES'),
                     'set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES')
class ReconcileBrowserTests(unittest.TestCase):
    evaluate = fixtures.XhighBrowserTests.evaluate

    def test_pro_uses_saved_turn_when_navigation_outlives_dom_or_optimistic_id(self):
        fixture = '''<main><h1>fixture</h1><form data-chatgpt-composer>
<div class="ProseMirror" contenteditable="true"></div><button type="submit" aria-label="Send">Send</button></form></main>
<script>
const ed=document.querySelector('.ProseMirror');
if (!sessionStorage.initialized) {sessionStorage.initialized='yes';sessionStorage.draft='Previously confirmed prompt';}
ed.textContent=sessionStorage.draft || '';
ed.addEventListener('input',()=>sessionStorage.draft=ed.innerText);
ed.closest('form').addEventListener('submit', e=>{
 e.preventDefault();sessionStorage.sends=JSON.stringify([...(JSON.parse(sessionStorage.sends || '[]')),ed.innerText]);
 window.sent=true;
 document.querySelector('main').insertAdjacentHTML('afterbegin','<div data-message-author-role="user" data-message-id="optimistic">'+ed.innerText+'</div>');
});
</script>'''
        home = ('<div role="button"><span>fixture</span><button aria-label="New chat fixture" '
                + "onclick='history.pushState(null, \"\", " + json.dumps(PROJECT)
                + ")'>New chat</button></div>")
        saved_url = URL.replace('-fixture/c/', '/c/')
        saved = (f'<main><div data-message-author-role="user" data-message-id="persisted">{MESSAGE}</div>'
                 '<form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div></form></main>')
        code = chatgpt.SUBMIT_JS.replace('%FIND%', chatgpt.FIND_JS).replace('%READ%', chatgpt.READ_JS).replace(
            '__PARAMS__', json.dumps({'mode': 'project', 'project': 'fixture', 'message': MESSAGE,
                'savedDraft': {'url': PROJECT, 'text': 'Previously confirmed prompt'}}))
        result = self.evaluate(f'''
const submit={code}, fixture={json.dumps(fixture)}, home={json.dumps(home)};
const project={json.dumps(PROJECT)}, url={json.dumps(saved_url)};
let reopened=false, waits=0, failures=0;
await page.route('https://chatgpt.com/',r=>r.fulfill({{contentType:'text/html',body:home}}));
await page.route(project,r=>r.fulfill({{contentType:'text/html',body:fixture}}));
await page.route(url,r=>{{reopened=true;return r.fulfill({{contentType:'text/html',body:{json.dumps(saved)}}});}});
const evaluate=page.evaluate.bind(page);
page.waitForTimeout=async ms=>{{
 if(await evaluate(()=>window.sent===true) && ++waits===3)
   await evaluate(u=>history.pushState(null,'',u),url);
}};
page.evaluate=async (fn,arg)=>{{
 if(!reopened && page.url().includes('/c/') && Array.isArray(arg) && arg[1]==={json.dumps(MESSAGE)}) {{
   failures++;throw new Error('transient hydration read failure');
 }}
 return evaluate(fn,arg);
}};
const checkpoint=JSON.parse(await submit(page)).checkpoint;
const atCheckpoint={{url:checkpoint?.out.url,reopened,waits,failures}};
const result=JSON.parse(await submit(page,checkpoint));
return {{result,atCheckpoint,failures,sends:await evaluate(()=>JSON.parse(sessionStorage.sends || '[]')),
         draft:await evaluate(()=>sessionStorage.draft)}};
''')
        self.assertTrue(result['result']['ok'], result)
        self.assertEqual(result['result']['url'], saved_url)
        self.assertEqual(result['result']['user_message_id'], 'persisted')
        self.assertEqual(result['atCheckpoint'], {'url': saved_url, 'reopened': False, 'waits': 3, 'failures': 0})
        self.assertEqual(result['failures'], 0)
        self.assertEqual(result['sends'], [MESSAGE])
        self.assertEqual(result['draft'].strip(), '')

    def test_discovery_counts_only_exact_saved_launches_and_never_edits_or_sends(self):
        cases = [
            (['exact'], True, 1), (['exact', 'exact'], False, 2), (['wrong'], False, 0),
            (['exact', 'wrong'], True, 1), (['exact', 'unreadable'], False, 1),
            (['later'], False, 0), (['changed'], False, 0),
        ]
        code = chatgpt.DISCOVER_JS.replace('%FIND%', chatgpt.FIND_JS).replace('%READ%', chatgpt.READ_JS).replace(
            '__PARAMS__', json.dumps({'project': 'fixture', 'projectUrl': PROJECT, 'submissionPrompt': MESSAGE}))
        result = self.evaluate(f'''
const discover={code}, cases={json.dumps(cases)}, project={json.dumps(PROJECT)}, prompt={json.dumps(MESSAGE)};
let variants=[], writes=0, visits=[], samples=0;
const urls=[{json.dumps(URL)}, {json.dumps(URL[:-1] + 'c')}];
const turn=(text,id='saved-user')=>'<div data-message-author-role="user" data-message-id="'+id+'">'+text+'</div>';
await page.route(project,r=>r.fulfill({{contentType:'text/html',body:'<main><h1>fixture</h1><ol>'+variants.map((v,i)=>
 '<li><a href="'+urls[i]+'"><div>Identical title</div><div class="truncate">'+prompt+'</div></a></li>').join('')+'</ol></main>'}}));
await page.route(/\\/c\\//,r=>{{
 const index=urls.indexOf(r.request().url()), v=variants[index];visits.push(index);samples=0;
 const text=v==='unreadable'?'':v==='wrong'?turn(prompt+' extra'):
   v==='later'?turn('Earlier unrelated launch')+turn(prompt,'followup'):turn(prompt);
 return r.fulfill({{contentType:'text/html',body:'<main>'+text+'</main>'}});
}});
await page.addInitScript(()=>{{
 for(const event of ['input','keydown','click']) document.addEventListener(event,()=>window.fixtureWrites=(window.fixtureWrites||0)+1);
}});
const evaluate=page.evaluate.bind(page);
page.waitForTimeout=async ms=>{{
 if(ms===6000 && variants[urls.indexOf(page.url())]==='changed')
  await evaluate(()=>document.querySelector('[data-message-id]').setAttribute('data-message-id','changed-id'));
}};
const results=[];
for(const [input] of cases){{
 variants=input;visits=[];
 const result=JSON.parse(await discover(page));
 results.push({{result,visits,writes:await evaluate(()=>window.fixtureWrites||0)}});
}}
return results;
''')
        for (variants, ok, count), observed in zip(cases, result, strict=True):
            with self.subTest(variants=variants):
                self.assertEqual(observed['result']['ok'], ok, observed)
                self.assertEqual(observed['writes'], 0)
                if ok:
                    self.assertEqual(observed['result']['url'], URL)
                    self.assertTrue(observed['result']['discovery']['complete'])
                else:
                    self.assertEqual(len(observed['result']['matches']), count)
                    self.assertTrue(observed['result']['uncertain'])

    def test_document_scroll_loads_the_second_exact_match_and_aliases_count_once(self):
        second = URL[:-1] + 'c'
        alias = URL.replace('-fixture/c/', '/c/')
        code = chatgpt.DISCOVER_JS.replace('%FIND%', chatgpt.FIND_JS).replace('%READ%', chatgpt.READ_JS).replace(
            '__PARAMS__', json.dumps({'project': 'fixture', 'projectUrl': PROJECT, 'submissionPrompt': MESSAGE}))
        listing = ('<style>body{margin:0}main{min-height:1800px}</style><main><h1>fixture</h1>'
            + f'<a href="{URL}"><div class="truncate">{MESSAGE}</div></a>'
            + f'<a href="{alias}"><div class="truncate">{MESSAGE}</div></a></main>')
        result = self.evaluate(f'''
const discover={code}, project={json.dumps(PROJECT)}, second={json.dumps(second)}, prompt={json.dumps(MESSAGE)};
let added=false, visits=0;
await page.route(project,r=>r.fulfill({{contentType:'text/html',body:{json.dumps(listing)}}}));
await page.route(/\\/c\\//,r=>{{visits++;return r.fulfill({{contentType:'text/html',body:
 '<main><div data-message-author-role="user" data-message-id="exact-user">'+prompt+'</div></main>'}});}});
page.waitForTimeout=async()=>{{
 if(page.url()===project && !added && await page.evaluate(()=>document.scrollingElement.scrollTop>0)){{
   added=true;
   await page.evaluate(([url,text])=>{{const a=document.createElement('a');a.href=url;
     const preview=document.createElement('div');preview.className='truncate';preview.textContent=text;
     a.append(preview);document.querySelector('main').append(a);}},[second,prompt]);
 }}
}};
return {{result:JSON.parse(await discover(page)),visits,added}};
''')
        self.assertTrue(result['added'])
        self.assertFalse(result['result']['ok'])
        self.assertEqual(set(result['result']['matches']), {alias, second})
        self.assertEqual(result['visits'], 2)

    def test_provider_loading_limit_is_uncertain_without_retry_clicks(self):
        status = chatgpt.STATUS_JS.replace('%READ%', chatgpt.READ_JS).replace('__PARAMS__',
            json.dumps({'url': URL, 'submissionPrompt': MESSAGE, 'launchSubmission': True}))
        result = self.evaluate(f'''
const status={status};let navigations=0;
await page.route({json.dumps(URL)},r=>{{navigations++;return r.fulfill({{contentType:'text/html',body:
 '<main><div>A temporary limit is preventing this chat from loading. Try again later.</div>'+
 '<button onclick="window.retryClicks=(window.retryClicks||0)+1">Try again</button></main>'}});}});
page.waitForTimeout=async()=>{{}};
return {{result:JSON.parse(await status(page)),navigations,clicks:await page.evaluate(()=>window.retryClicks||0)}};
''')
        self.assertEqual(result['navigations'], 1)
        self.assertEqual(result['clicks'], 0)
        self.assertFalse(result['result']['ok'])
        self.assertIn('temporarily limiting', result['result']['why'])
