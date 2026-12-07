"""Status regressions from sanitized page-signal readings, without provider I/O."""
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from tests import test_chatgpt_extension as extension

chatgpt = extension.chatgpt
FIXTURE = json.loads(Path(__file__).with_name("chatgpt_status_readings.json").read_text())


def reading(name, **changes):
    return copy.deepcopy({**FIXTURE["defaults"], **FIXTURE["cases"][name], **changes})


class StatusReadingTests(unittest.TestCase):
    def sample(self, readings, *, submission=None):
        params = {"url": FIXTURE["defaults"]["url"], "submissionPrompt": submission}
        code = chatgpt.STATUS_JS.replace("%READ%", chatgpt.READ_JS).replace("__PARAMS__", json.dumps(params))
        # Run the production status program against recorded read() returns. All
        # navigation and waiting stay local; no browser or provider is contacted.
        harness = """
const fs = require('node:fs');
const input = JSON.parse(fs.readFileSync(0, 'utf8'));
let index = 0;
const page = {
  goto: async () => {},
  waitForTimeout: async () => {},
  evaluate: async () => structuredClone(input.readings[Math.min(index++, input.readings.length - 1)])
};
(async () => console.log(await eval('(' + input.code + ')')(page)))()
  .catch(error => { console.error(error); process.exitCode = 1; });
"""
        run = subprocess.run(["node", "-e", harness], input=json.dumps({"code": code, "readings": readings}),
                             capture_output=True, text=True, timeout=15)
        self.assertEqual(run.returncode, 0, run.stderr)
        return json.loads(run.stdout)

    def status(self, readings):
        result = self.sample(readings)
        args = SimpleNamespace(url=FIXTURE["defaults"]["url"], label="fixture", browser="local-extension")
        with patch.object(chatgpt, "recorded", return_value=[]), \
             patch.object(chatgpt, "session", return_value=(result, None)):
            return chatgpt.conversation_status(args)

    def test_active_turn_does_not_require_rendered_user(self):
        result = self.status([reading("active_without_user")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "working")

    def test_empty_shell_has_specific_missing_evidence_reason(self):
        result = self.status([reading("rendering")])
        self.assertFalse(result["ok"], result)
        self.assertIn("no rendered turn or activity evidence", result["why"])
        self.assertNotEqual(result.get("state"), "stopped")

    def test_hydration_reaches_an_active_turn(self):
        result = self.status([reading("rendering"), reading("active")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "working")

    def test_static_recovery_banner_is_working_without_controls(self):
        result = self.status([reading("recovery_without_controls")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "working")
        self.assertTrue(result["recovering"])

    def test_in_progress_recovery_reading_stays_working(self):
        result = self.status([reading("recovering")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "working")

    def test_unknown_turn_state_is_not_completion(self):
        result = self.status([reading("unknown_turn")])
        self.assertFalse(result["ok"], result)
        self.assertIn("completion", result["why"])

    def test_missing_user_cannot_be_completed(self):
        result = self.status([reading("complete"), reading("complete", user=0)])
        self.assertFalse(result["ok"], result)
        self.assertIn("completion", result["why"])

    def test_completed_turn_remains_stopped(self):
        result = self.status([reading("complete")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "stopped")

    def test_recorded_xhigh_completion_has_a_stable_latest_user_id(self):
        result = self.status([reading("xhigh_complete")])
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["state"], "stopped")
        self.assertEqual(result["user_message_id"], "xhigh-user-fixture")

    def test_recorded_xhigh_load_error_is_explicit_and_never_complete(self):
        result = self.status([reading("xhigh_load_error")])
        self.assertFalse(result["ok"], result)
        self.assertIn("could not be loaded after one retry", result["why"])
        self.assertNotEqual(result.get("state"), "stopped")

    def test_load_limit_after_a_rendered_read_is_a_provider_failure(self):
        result = self.sample([reading("active"), reading("rendering", load_limited=True)])
        self.assertEqual(result, {"ok": False, "load_limited": True, "why": chatgpt.LOAD_LIMIT_WHY})

    def test_no_user_activity_cannot_confirm_submission(self):
        result = self.sample([reading("active_without_user")], submission="Fixture prompt.")
        self.assertFalse(result["ok"], result)
        self.assertIn("exact submitted user turn", result["why"])


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES")
class StopBrowserTests(unittest.TestCase):
    evaluate = extension.XhighBrowserTests.evaluate

    def test_stop_requires_same_completed_turn_after_reload(self):
        project_url = FIXTURE["defaults"]["url"]
        standalone_url = "https://chatgpt.com/c/" + project_url.rsplit("/", 1)[-1]
        for url, scenario, expected in (
            (standalone_url, "stopped", (True, True, 2)),
            (project_url, "stopped", (True, True, 2)),
            (project_url, "already complete", (True, False, 1)),
            (project_url, "disabled", (False, False, 1)),
            (project_url, "transient completion", (False, True, 2)),
            (project_url, "different turn", (False, True, 2)),
        ):
            with self.subTest(url=url, scenario=scenario):
                stop = chatgpt.STOP_JS.replace("%READ%", chatgpt.READ_JS).replace(
                    "__PARAMS__", json.dumps({"url": url}))
                result = self.evaluate(f"""
const url = {json.dumps(url)};
const scenario = {json.dumps(scenario)};
let loads = 0;
await page.route(url, async route => {{
  loads++;
  const complete = scenario === 'already complete' ||
    (loads > 1 && scenario !== 'transient completion');
  const user = loads > 1 && scenario === 'different turn' ? 'fixture-next' : 'fixture-user';
  const control = complete ? '' : '<button type="button" data-testid="stop-button" aria-label="Stop generating"' +
    (scenario === 'disabled' ? ' disabled' : '') + '>Stop</button>';
  await route.fulfill({{contentType: 'text/html', body: `
    <main><div data-talvt-turn-state="${{complete ? 'complete' : 'in_progress'}}">
      <div data-user-message-bubble data-message-id="${{user}}">Fixture prompt</div>
      <div data-response-body="fixture-answer">Fixture reply</div>
    </div></main>
    <form data-chatgpt-composer>
      <div class="ProseMirror" contenteditable="true"></div>${{control}}
    </form>
    <script>
      document.querySelector('button')?.addEventListener('click', e => {{
        document.querySelector('[data-talvt-turn-state]').dataset.talvtTurnState = 'complete';
        e.currentTarget.remove();
      }});
    </script>`}});
}});
const adapterPage = {{goto: page.goto.bind(page), evaluate: page.evaluate.bind(page),
  waitForTimeout: async () => {{}}}};
const result = JSON.parse(await ({stop})(adapterPage));
return {{...result, loads}};
""")
                self.assertEqual((result["ok"], result.get("clicked", True), result["loads"]), expected)


class LoadBackoffTests(unittest.TestCase):
    def test_provider_notice_defers_other_modes_and_transports_before_browser_io(self):
        broker = """
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    result = {}
    if request.get('params', {}).get('name') == 'browser_run_code_unsafe':
        payload = json.dumps({'ok': False, 'load_limited': True, 'why': 'fixture limit', 'sent': 'clicked'})
        result['content'] = [{'text': '### Result\\n' + json.dumps(payload) + '\\n'}]
    print(json.dumps({'id': request['id'], 'result': result}), flush=True)
"""
        with tempfile.TemporaryDirectory() as temp, patch.object(chatgpt, "STATE", Path(temp)), \
             patch.object(chatgpt, "command", return_value=[sys.executable, "-c", broker]) as command:
            result, problem = chatgpt.session("fixture", 5, "local-extension", mode="xhigh")
            self.assertIsNone(problem)
            self.assertEqual(result["sent"], "clicked")
            path = Path(temp) / "chatgpt" / "load-backoff.json"
            retry_at = json.loads(path.read_bytes())["retry_at"]
            self.assertEqual(result["retry_at"], retry_at)
            self.assertEqual(chatgpt.load_backoff(observed=True), retry_at)

            def unexpected_dispatch():
                self.fail("a deferred write reached its browser fence")

            result, problem = chatgpt.session("fixture", 5, "remote", before_action=unexpected_dispatch)
            self.assertIsNone(result)
            self.assertIsInstance(problem, chatgpt.LoadBackoff)
            self.assertIn(retry_at, problem)
            self.assertEqual(command.call_count, 1)

            path.write_text(json.dumps({"retry_at": "2000-01-01T00:00:00+00:00"}))
            self.assertIsNone(chatgpt.check_load_backoff())


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES")
class StatusDomTests(unittest.TestCase):
    def read_dom(self, html):
        return extension.XhighBrowserTests.evaluate(self,
            "await page.setContent(" + json.dumps(html) + ");"
            "return await page.evaluate(" + chatgpt.READ_JS + ", 'stop|停止');")

    def test_xhigh_load_error_recovers_once_into_two_completed_readings(self):
        # Preserves the observed nonsemantic error page and the xhigh user-bubble
        # structure. Its conversation text and message identifiers are synthetic.
        complete = """<div data-talvt-turn-state="complete">
<div data-chatgpt-search-unit-key="fixture-unit" data-chatgpt-search-message-ids="xhigh-user-fixture">
<div data-user-message-bubble="true">Fixture prompt.</div></div>
<div data-response-body="xhigh-answer-fixture">Fixture complete.</div></div>
<form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div></form>"""
        error = '<div><h2>Unable to load conversation</h2><button>Try again</button></div>'
        url = FIXTURE["defaults"]["url"]
        code = chatgpt.STATUS_JS.replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"url": url}))
        for recovers in (True, False):
            with self.subTest(recovers=recovers):
                fixture = ('<main>' + error + '</main><script>window.retries=0;'
                           'document.querySelector("button").onclick=()=>{window.retries++;'
                           + ('document.querySelector("main").innerHTML=' + json.dumps(complete) + ';' if recovers else '')
                           + '};</script>')
                result = extension.XhighBrowserTests.evaluate(self,
                    'const run=' + code + ';let navigations=0;'
                    'await page.route(' + json.dumps(url) + ',route=>{navigations++;return route.fulfill({contentType:"text/html",body:'
                    + json.dumps(fixture) + '});});page.waitForTimeout=async()=>{};'
                    'const result=JSON.parse(await run(page));return {result,navigations,retries:await page.evaluate(()=>window.retries)};')
                self.assertEqual((result["navigations"], result["retries"]), (1, 1), result)
                if recovers:
                    self.assertTrue(result["result"]["ok"], result)
                    for key in ("first", "second"):
                        sample = result["result"][key]
                        self.assertEqual((sample["turn_state"], sample["latest_user_id"]),
                                         ("complete", "xhigh-user-fixture"))
                else:
                    self.assertFalse(result["result"]["ok"], result)
                    self.assertIn("after one retry", result["result"]["why"])

    def test_authored_load_error_text_is_not_a_provider_load_error(self):
        sample = self.read_dom('<main><div data-talvt-turn-state="complete">'
                               '<div data-user-message-bubble>Unable to load conversation</div>'
                               '<div data-response-body="fixture">Try again.</div></div></main>')
        self.assertFalse(sample["load_error"])

    def test_recovery_banner_outside_message_body(self):
        sample = self.read_dom("""
<main><div data-talvt-turn-state="complete">
  <div data-user-message-bubble>Fixture prompt.</div>
  <div data-response-body="fixture">Fixture answer.</div>
  <div><span>Connection interrupted.</span> <span>Waiting for the complete answer.</span></div>
</div></main>""")
        self.assertTrue(sample["recovering"])

    def test_semantic_recovery_status_outside_assistant_body(self):
        sample = self.read_dom("""
<main><div data-talvt-turn-state="complete">
  <div data-user-message-bubble>Fixture prompt.</div>
  <div data-message-author-role="assistant">
    <div class="markdown">Fixture answer.</div>
    <div role="status">Connection interrupted. Waiting for the complete answer.</div>
  </div>
</div></main>""")
        self.assertTrue(sample["recovering"])

    def test_authored_hidden_and_previous_turn_text_are_not_recovery(self):
        banner = "Connection interrupted. Waiting for the complete answer."
        for content in (
            '<div data-response-body="fixture">' + banner + '</div>',
            '<div data-message-author-role="assistant"><p>' + banner + '</p></div>',
            '<div data-user-message-bubble>' + banner + '</div>',
            '<div class="markdown"><div role="status">' + banner + '</div></div>',
            '<div style="display:none">' + banner + '</div>',
        ):
            with self.subTest(content=content):
                sample = self.read_dom('<main><div data-talvt-turn-state="complete">' + content + '</div></main>')
                self.assertFalse(sample["recovering"])
        sample = self.read_dom('<main><div data-talvt-turn-state="complete"><div>' + banner +
                               '</div></div><div data-talvt-turn-state="complete">Fixture latest.</div></main>')
        self.assertFalse(sample["recovering"])

    def test_main_level_status_can_report_recovery_before_turn_mount(self):
        sample = self.read_dom('<main><div role="status">Connection interrupted. Waiting for the complete answer.</div></main>')
        self.assertEqual(sample["user"], 0)
        self.assertTrue(sample["recovering"])


class WatcherRegressionTests(unittest.TestCase):
    sample = StatusReadingTests.sample
    page_status = StatusReadingTests.status

    def setUp(self):
        import contextlib
        import io
        import runpy
        import tempfile
        from unittest.mock import Mock
        self.core = self.enterContext(extension.Resident(self.enterContext(tempfile.TemporaryDirectory())))
        self.crew = runpy.run_path(str(extension.ROOT / 'bin/crew-adapters'))['main'].__globals__
        self.url = FIXTURE['defaults']['url']
        self.seed()
        transport = self.enterContext(patch.object(extension.browser_runtime, 'automation_extension'))
        transport.side_effect = lambda **_: contextlib.nullcontext()
        self.browser = Mock()
        self.enterContext(patch.dict(self.crew, chatgpt_run=self.browser))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def seed(self, **fields):
        self.core.seed_streams({'fixture': {'state': 'working', 'url': self.url, 'mode': 'project',
            'browser': 'local-extension', 'prompt': 'fixture.md', 'tracking_id': 'fixture-tracking',
            'started': '2020-01-01T00:00:00Z', **fields}})

    def row(self):
        return self.core.streams()['fixture']

    def call(self, operation, **fields):
        result = self.core.callback(operation, {'name': 'fixture', **fields})
        result.pop('request_id', None)
        return result

    def observe(self, page, *, watch=True):
        observed = {**page, 'url': self.url}
        if 'checked' in observed:
            observed['observed_at'] = observed.pop('checked')
        return self.call('stream-observe', observation=observed, watch=watch,
                         tracking_id=self.row()['tracking_id'])

    def completed(self):
        return {'ok': True, 'state': 'stopped', 'turn_state': 'complete', 'stop_button': False,
                'changing': False, 'notices': [], 'recovering': False, 'checked': chatgpt.observed_now()}

    def reserve(self):
        self.assertIsNone(self.observe(self.completed(), watch=False)['action'])
        decision = self.observe(self.completed())
        self.assertEqual(decision['action'], 'continue')
        return decision['action_id']

    def legacy(self, identity, stage, **fields):
        pending = {'id': identity, 'name': 'fixture', 'url': self.url, 'count': 0,
                   'stage': stage, 'spent': True, 'unreachable_ok': True, **fields}
        self.core.sql('INSERT INTO meta(key,value) VALUES(?,?)',
                      ('stream-continuation:' + identity, json.dumps(pending)), write=True)
        self.seed(continuation_request=pending, state='stopped' if stage == 'ready' else 'working',
                  last_check='stopped', last_check_complete=True)
        return identity

    def assert_quiet(self):
        self.assertEqual(self.core.mail(), [])
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='stream_watch'"), [(0,)])

    def test_close_running_turn_before_its_inflight_read_completes(self):
        def complete_after_close(args, **kwargs):
            self.assertEqual(args[0], 'status')
            close = self.core.run('close', 'chatgpt:fixture', ok=False)
            self.assertEqual(close.returncode, 2)
            result = json.loads(close.stdout)
            self.assertEqual(result['outcome'], 'still_running')
            self.assertEqual(result['url'], self.url)
            return {**self.completed(), 'url': self.url, 'answer_path': 'fixture-answer.md'}

        self.browser.side_effect = complete_after_close
        self.crew['watch_streams']([])
        self.assertEqual(self.row()['state'], 'closed')
        self.assertEqual(self.row()['last_check'], 'stopped')
        self.assertEqual([call.args[0][0] for call in self.browser.call_args_list], ['status'])
        self.browser.reset_mock()
        with self.core.stopped():
            pass
        self.crew['watch_streams']([])
        self.crew['watch_streams'](['fixture'])
        self.browser.assert_not_called()
        self.assertNotIn('continuation_request', self.row())
        self.assert_quiet()

    def test_close_idle_stream_skips_browser_and_continuation(self):
        for state in ('stopped', 'done'):
            with self.subTest(state=state):
                self.seed(state=state, last_check='stopped', last_check_complete=True)
                self.core.run('close', 'chatgpt:fixture')
                self.assertEqual(self.row()['state'], 'closed')
                self.crew['watch_streams']([])
                self.crew['watch_streams'](['fixture'])
                self.browser.assert_not_called()
                self.assert_quiet()

    def test_close_after_watch_decision_blocks_submit_and_draft(self):
        from crew_stream_worker import execute
        action = self.reserve()
        stale = self.row()
        self.core.run('close', 'chatgpt:fixture')
        self.browser.side_effect = AssertionError('Closed stream reached browser submit')
        execute('fixture', stale, {'action': 'continue', 'action_id': action},
                'local-extension', self.crew, {})
        self.browser.assert_not_called()
        self.assertEqual(self.row()['state'], 'closed')
        self.assertEqual(self.core.meta('stream-continuation:' + action)['stage'], 'refused')
        self.assert_quiet()

    def test_stale_recorded_recovering_turn_only_reads_status(self):
        self.browser.return_value = self.page_status([reading('recovering')])
        self.crew['watch_streams']([])
        self.assertEqual([call.args[0][0] for call in self.browser.call_args_list], ['status'])
        self.assertEqual(self.row()['state'], 'working')
        self.assertNotIn('continuation_request', self.row())
        self.assert_quiet()

    def test_stale_empty_shell_never_reserves_a_replacement(self):
        self.seed(state='stopped')
        self.browser.return_value = self.page_status([reading('rendering')])
        self.crew['watch_streams']([])
        self.crew['watch_streams']([])
        self.assertEqual([call.args[0][0] for call in self.browser.call_args_list], ['status', 'status'])
        self.assertEqual(self.row()['last_check'], 'unknown')
        self.assertNotIn('continuation_request', self.row())
        self.assert_quiet()

    def test_inconsistent_stopped_with_activity_or_recovery_cannot_continue(self):
        for signal in ({'turn_state': 'in_progress'}, {'stop_button': True},
                       {'changing': True}, {'recovering': True}):
            with self.subTest(signal=signal):
                self.seed(state='stopped', last_check='stopped', last_check_complete=True)
                self.assertIsNone(self.observe({**self.completed(), **signal})['action'])
                self.assertNotIn('continuation_request', self.row())
                self.assert_quiet()

    def test_unknown_breaks_consecutive_completion_checks(self):
        self.observe(self.completed(), watch=False)
        self.observe({'ok': False, 'why': 'no rendered turn or activity evidence'})
        self.assertIsNone(self.observe(self.completed())['action'])
        action = self.observe(self.completed())['action_id']
        self.assertTrue(self.call('stream-continue', action_id=action)['permit'])
        self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
        self.assert_quiet()

    def test_active_or_unknown_check_retires_ready_even_when_held(self):
        for page, guard in (({'ok': True, 'state': 'working', 'turn_state': 'in_progress',
                             'recovering': True}, {'hold': True}),
                            ({'ok': False, 'why': 'missing turn'}, {'beat': self.crew['now']()})):
            with self.subTest(page=page):
                self.seed()
                action = self.reserve()
                self.core.sql('UPDATE streams SET row=? WHERE name=?',
                              (json.dumps({**self.row(), **guard}), 'fixture'), write=True)
                self.assertIsNone(self.observe(page, watch=False)['action'])
                self.assertEqual(self.core.meta('stream-continuation:' + action)['stage'], 'refused')
                self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
                self.assert_quiet()

    def test_heartbeat_between_decision_and_dispatch_blocks_send(self):
        action = self.reserve()
        # A committed heartbeat updates beat without changing the stopped row.
        self.core.sql("UPDATE streams SET row=json_set(row,'$.beat',?) WHERE name='fixture'",
                      (self.crew['now'](),), write=True)
        self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
        self.assertEqual(self.core.meta('stream-continuation:' + action)['stage'], 'refused')
        self.assert_quiet()

    def test_late_stop_results_do_not_authorize_or_alarm(self):
        for index, result in enumerate(({'ok': False, 'reachable': False, 'why': 'missing turn'},
                                        {'ok': True, 'stopped': True})):
            with self.subTest(result=result):
                action = self.legacy('legacy-stop-' + str(index), 'needs_stop')
                response = self.call('stream-stop-result', action_id=action, result=result)
                self.assertIsNone(response['action'])
                self.assertEqual(self.row()['state'], 'working')
                self.assertEqual(self.call('stream-stop-result', action_id=action, result=result), response)
                self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
                self.assert_quiet()

    def test_legacy_spent_or_isolated_grants_are_denied_before_new_observation(self):
        for index, fields in enumerate(({'spent': True}, {'spent': False, 'isolated': True})):
            with self.subTest(fields=fields):
                action = self.legacy('legacy-ready-' + str(index), 'ready', **fields)
                self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
                self.assertEqual(self.core.meta('stream-continuation:' + action)['stage'], 'refused')
                self.assert_quiet()

    def test_old_completion_cannot_override_newer_activity_for_admission(self):
        import datetime
        stamp = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(seconds=1)
        self.observe({'ok': True, 'state': 'working', 'turn_state': 'in_progress', 'stop_button': True,
                      'checked': stamp.isoformat()}, watch=False)
        old = {**self.completed(), 'checked': (stamp - datetime.timedelta(minutes=1)).isoformat()}
        self.assertIsNone(self.observe(old)['action'])
        self.assertIsNone(self.observe(old)['action'])
        self.assertNotIn('continuation_request', self.row())
        self.assert_quiet()

    def test_cached_old_stop_acknowledgement_cannot_grant_a_send(self):
        import hashlib
        action = self.legacy('cached-old-stop', 'ready')
        stop = {'ok': True, 'stopped': True}
        response = {'outcome': 'stream_stopped', 'action': 'continue', 'action_id': action}
        key = 'stream-continuation:' + action
        pending = self.core.meta(key)
        pending['stop_result_hash'] = hashlib.sha256(json.dumps(stop, separators=(',', ':')).encode()).hexdigest()
        pending['stop_response'] = response
        self.core.sql('UPDATE meta SET value=? WHERE key=?', (json.dumps(pending), key), write=True)
        self.assertEqual(self.call('stream-stop-result', action_id=action, result=stop), response)
        self.assertFalse(self.call('stream-continue', action_id=action)['permit'])
        current = self.row()
        self.assertEqual(self.call('stream-stop-result', action_id=action, result=stop), response)
        self.assertEqual(self.row(), current)
        self.assert_quiet()

    def test_older_completion_cannot_replace_newer_recovery_without_capacity_proof(self):
        import datetime
        for notices in ([], ['Connection interrupted. Waiting for the complete answer.']):
            with self.subTest(notices=notices):
                self.seed()
                stamp = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(seconds=1)
                self.observe({'ok': True, 'state': 'working', 'turn_state': 'complete',
                              'recovering': True, 'stop_button': False, 'changing': False,
                              'notices': notices, 'checked': stamp.isoformat()}, watch=False)
                current = self.row()
                old = {**self.completed(), 'checked': (stamp - datetime.timedelta(minutes=1)).isoformat()}
                self.assertIsNone(self.observe(old)['action'])
                self.assertIsNone(self.observe(old)['action'])
                self.assertEqual(self.row(), current)
                self.assertNotIn('continuation_request', self.row())
                self.assert_quiet()
