import contextlib
import fcntl
import hashlib
import io
import json
import importlib.util
import os
import socket
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
from tests.m3.support import Resident, cli
spec = importlib.util.spec_from_file_location("chatgpt", ROOT / "browser/chatgpt.py")
chatgpt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(chatgpt)

SUBMIT_FIXTURE_JS = """async page => {
  const submit = """ + chatgpt.SUBMIT_JS + """;
  const first = JSON.parse(await submit(page));
  return first.checkpoint ? submit(page, first.checkpoint) : JSON.stringify(first);
}"""

import browser_pair
import browser_runtime
import browser_transport

FAKE_MCP = """
import json, os, sys, time
from pathlib import Path

tab = Path(os.environ["EVENTS"]).with_name("opened-tab")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    params = request.get("params", {})
    name = params.get("name", request["method"])
    if name == "browser_tabs":
        name = params["arguments"]["action"]
    with open(os.environ["EVENTS"], "a") as events:
        print(name, file=events)
    if name == "browser_run_code_unsafe":
        tab.write_text(os.environ.get("ATTACH_FAIL", "about:blank"))
        time.sleep(float(os.environ.get("CLAIM_DELAY", "0")))
    result = {"content": []}
    if name == "browser_run_code_unsafe" and os.environ.get("ATTACH_FAIL"):
        result["isError"] = True
    if name == "close":
        if os.environ.get("CLOSE_FAIL"):
            result["isError"] = True
        else:
            tab.unlink(missing_ok=True)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"""


class ExampleProjectDraftTests(unittest.TestCase):
    url = "https://chatgpt.com/g/g-p-" + "a" * 32 + "-example-project/c/" + "b" * 32
    project_url = url.split("/c/")[0] + "/project"

    def test_unrecognized_draft_is_saved_before_submit_or_reply_edit(self):
        for kind in ("submit", "reply"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as raw_home:
                home = Path(raw_home)
                draft = "unrecognized fixture draft\n字幕"
                location = self.project_url if kind == "submit" else self.url
                snapshot = {"text": draft, "url": location}
                args = SimpleNamespace(project="example-project", mode="project", label="fixture", url=self.url,
                                       message="new prompt", again=False, browser="local-extension")
                attempts = []

                def session(code, timeout, browser, *, before_action, mode, **kwargs):
                    before_action()
                    attempts.append(code)
                    if len(attempts) == 1:
                        self.assertNotIn(draft, code)
                        return {"sent": False, "why": "preserve composer draft", "draft": snapshot}, None
                    backup, = (home / "chatgpt/runs/fixture").glob(f"{kind}-*/composer-draft.txt")
                    self.assertEqual(backup.read_text(), draft)
                    self.assertEqual(backup.stat().st_mode & 0o777, 0o600)
                    self.assertEqual(backup.parent.stat().st_mode & 0o777, 0o700)
                    self.assertIn(json.dumps({"savedDraft": snapshot}, ensure_ascii=False)[1:-1], code)
                    return {"ok": True, "sent": True, "url": self.url, "user_message_id": "reply-user-fixture"}, None

                output = io.StringIO()
                with patch.object(chatgpt, "STATE", home), patch.object(chatgpt, "OUT", home), \
                     patch.object(chatgpt, "recorded", return_value=[{"url": self.url}]), \
                     patch.object(chatgpt, "record"), patch.object(chatgpt, "session", side_effect=session), \
                     contextlib.redirect_stdout(output):
                    self.assertEqual(getattr(chatgpt, kind)(args), 0)
                self.assertEqual(len(attempts), 2)
                result = json.loads(output.getvalue())
                self.assertEqual(Path(result["draft_backup"]).read_text(), draft)
                self.assertNotIn("unrecognized fixture draft", output.getvalue())

    def test_backup_failure_refuses_before_any_edit(self):
        for kind in ("submit", "reply"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as raw_home:
                home = Path(raw_home)
                args = SimpleNamespace(project="example-project", mode="project", label="fixture", url=self.url,
                                       message="new prompt", again=False, browser="local-extension")

                def session(code, timeout, browser, *, before_action, mode, **kwargs):
                    before_action()
                    return {"sent": False, "why": "preserve composer draft",
                            "draft": {"url": self.project_url, "text": "private fixture"}}, None

                output = io.StringIO()
                with patch.object(chatgpt, "OUT", home), patch.object(chatgpt, "preserve_draft", side_effect=OSError), \
                     patch.object(chatgpt, "recorded", return_value=[{"url": self.url}]), \
                     patch.object(chatgpt, "session", side_effect=session) as browser, contextlib.redirect_stdout(output):
                    self.assertEqual(getattr(chatgpt, kind)(args), 1)
                self.assertEqual(browser.call_count, 1)
                self.assertEqual(list(home.glob("pending/*")), [])
                self.assertFalse(json.loads(output.getvalue())["sent"])
                self.assertNotIn("private fixture", output.getvalue())


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES")
class XhighBrowserTests(unittest.TestCase):
    def evaluate(self, code):
        harness = """
const fs = require('node:fs');
const { chromium } = require(process.env.CREW_TEST_MCP_MODULES + '/playwright');
(async () => {
    const browser = await chromium.launch({executablePath: process.env.CREW_TEST_CHROME,
        args: ['--disable-background-networking']});
    try {
        const page = await browser.newPage({offline: true, serviceWorkers: 'block'});
        // Tests explicitly fulfill their synthetic routes. An unmatched
        // request must never reach a provider or the owner's browser.
        await page.route('**/*', route => route.abort());
        console.log(JSON.stringify(await eval(fs.readFileSync(0, 'utf8'))(page)));
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(["node", "-e", harness], input="(async page => {" + code + "})",
                                text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_formatted_saved_user_bubble_matches_submission_and_research(self):
        fixture = """<main><div data-talvt-turn-state="complete">
  <div data-chatgpt-search-unit-key="unit" data-chatgpt-search-message-ids="user-fixture">
    <div data-user-message-bubble><div data-search-result-target>
      <div dir="auto"><p>Review <strong>this</strong> <a href="https://example.com/one">link</a><br>next line.</p></div>
      <div dir="auto"><ul><li>First <code><span>name</span></code></li><li>Second</li></ul></div>
    </div></div>
  </div>
  <div data-response-body="answer-fixture"><p>Full answer.</p><p>META: One lesson.</p></div>
</div></main>"""
        prompt = "Review **this** [link](https://example.com/one)\nnext line.\n\n- First `name`\n- Second"
        wrong = [
            prompt.replace("/one", "/two"),
            prompt.replace("**this**", "this"),
            prompt.replace("next line.", "next line"),
            prompt.replace("- Second", "- first"),
            prompt.split("\n\n")[0],
        ]
        outcomes = self.evaluate(f"""
await page.setContent({json.dumps(fixture)});
const read = p => page.evaluate(prompt => ({chatgpt.READ_JS})('stop', prompt, prompt), p);
const expected = await read({json.dumps(prompt)});
const negatives = await Promise.all({json.dumps(wrong)}.map(read));
await page.locator('[data-chatgpt-search-unit-key]').evaluate(e => e.dataset.messageStatus = 'error');
const error = await read({json.dumps(prompt)});
return [expected.submitted_user_id, expected.research?.id,
        negatives.map(r => [r.submitted_user_id ?? null, r.research ?? null]), error.submitted_user_id ?? null];
""")
        self.assertEqual(outcomes, ["user-fixture", "answer-fixture", [[None, None]] * len(wrong), None])

    def test_full_answer_is_only_the_latest_completed_assistant_body(self):
        url = "https://chatgpt.com/c/" + "f" * 32
        paragraph = "Middle content " * 40 + "end of middle."
        latest = f"""<div data-response-body="answer-new">
  <h2>Entire answer</h2><p>Start.</p><p>{paragraph}</p>
  <ul><li><a href="https://example.com/docs">Docs</a></li><li>Use <code>example</code>.</li></ul>
  <div><button data-code-block-controls>Copy</button><pre><code class="language-python">print(1)\nprint(2)</code></pre></div>
  <p hidden>Hidden content</p><p>The end.</p>
</div>"""
        fixture = f"""<main>
  <div data-talvt-turn-state="complete"><div data-user-message-bubble>Old question</div>
    <div data-response-body="answer-old"><p>Earlier answer.</p></div></div>
  <div data-talvt-turn-state="complete"><div data-user-message-bubble>Latest question</div>
    {latest}<button>Rate this answer</button>
  </div>
  <form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div></form>
</main>"""
        status = chatgpt.STATUS_JS.replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"url": url, "collectAnswer": True}))
        outcomes = self.evaluate(f"""
const read = {status};
let fixture = {json.dumps(fixture)};
await page.route({json.dumps(url)}, route => route.fulfill({{contentType: 'text/html', body: fixture}}));
page.waitForTimeout = async () => {{}};
const complete = JSON.parse(await read(page));
fixture = fixture.replace('data-response-body="answer-new"', 'data-response-body="answer-new" aria-busy="true"');
const busy = JSON.parse(await read(page));
return [complete.answer, complete.second.reply_tail.length, busy.answer];
""")
        expected = ("## Entire answer\n\nStart.\n\n" + paragraph
                    + "\n\n- [Docs](https://example.com/docs)\n- Use `example`.\n\n"
                    + "```python\nprint(1)\nprint(2)\n```\n\nThe end.")
        self.assertEqual(outcomes, [{"id": "answer-new", "text": expected}, 300, None])

    @staticmethod
    def status_fixture(text=None, *, state="complete", stop=False, status="", user_id="user-fixture"):
        reply = "" if text is None else (
            f'<div data-talvt-turn-state="{state}"><div data-response-body="answer-fixture">'
            f'<p>{text}</p><p>META: One lesson.</p></div></div>')
        button = '<button data-testid="stop-button">Stop</button>' if stop else ""
        return (f'<div data-message-author-role="user" data-message-id="{user_id}">Exact prompt.</div>'
                + reply + f'<div role="status">{status}</div>'
                + '<form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div>'
                + button + '</form>')

    def status_samples(self, code, url, samples):
        # Advance real DOM fixtures at sampling boundaries, without wall-clock
        # sleeps or an authenticated browser. Fail if the sampler exceeds its cap.
        return self.evaluate(f"""
const read = {code};
const samples = {json.dumps(samples)};
await page.route({json.dumps(url)}, route => route.fulfill({{
    contentType: 'text/html', body: '<main>' + samples[0] + '</main>'
}}));
const waits = [];
page.waitForTimeout = async ms => {{
    const next = samples[waits.length];
    waits.push(ms);
    if (next === undefined) throw new Error('unexpected extra sample');
    await page.locator('main').evaluate((main, html) => main.innerHTML = html, next);
}};
const result = JSON.parse(await read(page));
return {{result, waits}};
""")

    def test_status_read_and_reconcile_settle_delayed_completed_turn(self):
        url = "https://chatgpt.com/c/" + "a" * 32
        first = self.status_fixture()
        final = self.status_fixture("Final response.", status="Finished")
        dispatch = {"ok": True, "mode": "xhigh", "model": "GPT-6 Thinking",
                    "thinking_level": "Extra High", "message": "Exact prompt.",
                    "label": "fixture", "url": url, "meta_requested": True,
                    "launch": "command:fixture"}
        args = SimpleNamespace(url=url, browser="local", mode="xhigh", label="fixture",
                               collect_meta=True, out=None, raw=False, message=None,
                               launch=dispatch["launch"])

        def session(code, *_, **kwargs):
            observed = self.status_samples(code, url, [first, final, final])
            self.assertEqual(observed["waits"], [1000, 6000, 6000])
            return observed["result"], None

        with tempfile.TemporaryDirectory() as root, \
             patch.object(chatgpt, "STATE", Path(root)), \
             patch.object(chatgpt, "OUT", Path(root)), \
             patch.object(chatgpt, "recorded", return_value=[dispatch]), \
             patch.object(chatgpt, "session", side_effect=session), \
             contextlib.redirect_stdout(io.StringIO()) as output:
            self.assertEqual(chatgpt.status(args), 0)
            result = json.loads(output.getvalue().splitlines()[-1])
            self.assertEqual((result["state"], result["changing"], result["turn_state"],
                              result["stop_button"], result["research_complete"], result["meta"]),
                             ("stopped", False, "complete", False, True, "One lesson."))
            self.assertEqual(Path(result["answer_path"]).read_text(),
                             "Final response.\n\nMETA: One lesson.\n")
            self.assertEqual(chatgpt.read(args), 0)
            self.assertEqual(json.loads(output.getvalue().splitlines()[-1])["state"], "stopped")
            self.assertEqual(chatgpt.reconcile(args), 0)
            reconciled = json.loads(output.getvalue().splitlines()[-1])
            self.assertEqual((reconciled["state"], reconciled["user_message_id"]),
                             ("stopped", "user-fixture"))

    def test_status_preserves_active_or_persistently_changing_generation(self):
        url = "https://chatgpt.com/c/" + "b" * 32
        initial = self.status_fixture()
        complete = self.status_fixture("One")
        long_tail = "x" * 350
        cases = {
            "stop": ([initial, self.status_fixture("One", stop=True)], False),
            "in-progress": ([initial, self.status_fixture("One", state="in_progress")], False),
            "changing": ([initial, complete, self.status_fixture("Two words")], True),
            "changing-status": ([initial, complete, self.status_fixture("One", status="Thinking")], True),
            "resumed": ([initial, complete, self.status_fixture("One", state="in_progress")], True),
            "same-length-and-tail": ([initial, self.status_fixture("A" + long_tail),
                                      self.status_fixture("B" + long_tail)], True),
        }
        args = SimpleNamespace(url=url, browser="local", mode="xhigh", label="fixture")
        for name, (samples, confirms) in cases.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as root:
                def session(code, *_, **kwargs):
                    observed = self.status_samples(code, url, samples)
                    self.assertEqual(observed["waits"], [1000, 6000] + ([6000] if confirms else []))
                    return observed["result"], None

                with patch.object(chatgpt, "STATE", Path(root)), \
                     patch.object(chatgpt, "recorded", return_value=[]), \
                     patch.object(chatgpt, "session", side_effect=session):
                    result = chatgpt.conversation_status(args)
                self.assertTrue(result["ok"], result)
                self.assertEqual(result["state"], "working")
                self.assertNotIn("answer_path", result)
                if name in ("changing", "changing-status", "same-length-and-tail"):
                    self.assertTrue(result["changing"])

    def test_reconcile_reopens_unhydrated_saved_conversation(self):
        url = "https://chatgpt.com/c/" + "d" * 32
        code = chatgpt.STATUS_JS.replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"url": url, "submissionPrompt": "Exact prompt."}))
        final = self.status_fixture("Final response.")
        observed = self.evaluate(f"""
const status = {code};
const url = {json.dumps(url)};
const final = {json.dumps(final)};
let opens = 0;
const waits = [];
await page.route(url, route => route.fulfill({{
  contentType: 'text/html', body: '<main>' + (++opens === 1 ? '' : final) + '</main>'
}}));
page.waitForTimeout = async ms => {{ waits.push(ms); }};
const result = JSON.parse(await status(page));
return {{result, opens, waits}};
""")
        self.assertEqual(observed["opens"], 2)
        self.assertTrue(observed["result"]["ok"], observed)
        self.assertEqual([observed["result"][key]["submitted_user_id"] for key in ("first", "second")],
                         ["user-fixture", "user-fixture"])
        self.assertEqual(observed["waits"], [1000] * 26 + [6000])

    def test_status_confirmation_does_not_discard_submission_identity(self):
        url = "https://chatgpt.com/c/" + "c" * 32
        code = chatgpt.STATUS_JS.replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"url": url, "submissionPrompt": "Exact prompt."}))
        before = self.status_fixture()
        complete = self.status_fixture("Final response.")
        replaced = self.status_fixture("Final response.", user_id="different-user")
        for samples in ([before, replaced], [before, complete, replaced]):
            with self.subTest(samples=len(samples)):
                observed = self.status_samples(code, url, samples)
                self.assertEqual(observed["waits"], [1000, 6000] + ([6000] if len(samples) == 3 else []))
                pair = observed["result"]
                self.assertTrue(pair["ok"], pair)
                self.assertEqual(pair["first"]["submitted_user_id"], "user-fixture")
                self.assertEqual(pair["second"]["submitted_user_id"], "different-user")

    def test_xhigh_moves_only_power_on_the_checked_model_and_restores_it(self):
        fixture = """
<button aria-label="Select ChatGPT model" aria-expanded="false"
        data-selected-reasoning-effort="medium">INITIAL_LABEL</button>
<div role="menu" data-state="closed" hidden>
  <div role="menuitem" aria-label="Select model" aria-expanded="false">6</div>
  <div class="models" style="COLLAPSED">
    <div role="menuitemradio" aria-checked="true"><span>MODEL</span>
      <span class="sr-only">Locked, opens access options</span></div>
    <div role="menuitemradio" aria-checked="false">Alternate</div>
  </div>
  <div role="menuitem" aria-label="Power"></div>
  <div role="slider" aria-valuemin="0" aria-valuemax="MAXIMUM" aria-valuenow="INITIAL_POSITION"></div>
  <div role="status" aria-live="polite">INITIAL_STATUS</div>
</div>
<script>
(() => {
  const picker = document.querySelector('button');
  const menu = document.querySelector('[role=menu]');
  const slider = menu.querySelector('[role=slider]');
  const status = menu.querySelector('[role=status]');
  window.positions = [Number(slider.getAttribute('aria-valuenow'))];
  document.body.dataset.modelClicks = '0';
  picker.addEventListener('pointerdown', () => {
    menu.hidden = !menu.hidden;
    menu.dataset.state = menu.hidden ? 'closed' : 'open';
    picker.setAttribute('aria-expanded', String(!menu.hidden));
  });
  for (const model of menu.querySelectorAll('[role=menuitemradio]')) {
    model.addEventListener('click', () => {
      document.body.dataset.modelClicks++;
      menu.querySelector('[aria-checked=true]').setAttribute('aria-checked', 'false');
      model.setAttribute('aria-checked', 'true');
    });
  }
  menu.querySelector('[aria-label=Power]').addEventListener('keydown', event => {
    const position = Number(slider.getAttribute('aria-valuenow')) + (event.key === 'ArrowRight' ? 1 : -1);
    window.positions.push(position);
    slider.setAttribute('aria-valuenow', String(position));
    const label = ['Low', 'Medium', 'High', 'Extra High', 'Pro'][position];
    picker.innerText = PREFIX + label;
    picker.setAttribute('data-selected-reasoning-effort', ['low', 'medium', 'high', 'max', 'medium'][position]);
    status.textContent = label + ', ' + (position + 1) + ' of ' + (Number(slider.getAttribute('aria-valuemax')) + 1) + '.';
  });
})();
</script>
"""
        cases = [
            ("Latest", 4, "opacity:0", 4, "6 "),
            ("GPT-6.2", 4, "display:none", 4, "6.2\n"),
            ("GPT-6", 3, "visibility:hidden", 1, "6 "),
            ("GPT-5.6 Sol", 4, "opacity:0", 4, "6 "),
        ]
        pages = [
            fixture.replace("MODEL", model).replace("MAXIMUM", str(maximum)).replace("COLLAPSED", collapsed)
            .replace("INITIAL_POSITION", str(initial))
            .replace("INITIAL_LABEL", prefix.replace("\n", "<br>") + ("Pro" if initial == 4 else "Medium"))
            .replace("INITIAL_STATUS", "Pro, 5 of 5." if initial == 4 else "Medium, 2 of 4.")
            .replace("PREFIX", json.dumps(prefix))
            for model, maximum, collapsed, initial, prefix in cases
        ]
        results = self.evaluate(chatgpt.PICKER_JS + f"const pages = {json.dumps(pages)};" + """
const read = () => page.evaluate(() => ({
    model: document.querySelector('[aria-checked=true] span')?.textContent,
    position: Number(document.querySelector('[role=slider]').getAttribute('aria-valuenow')),
    label: document.querySelector('button').innerText,
    code: document.querySelector('button').dataset.selectedReasoningEffort,
    status: document.querySelector('[role=status]').textContent,
    open: document.querySelector('button').getAttribute('aria-expanded'),
    clicks: Number(document.body.dataset.modelClicks),
}));
const results = [];
for (const html of pages) {
    await page.setContent(html);
    await togglePicker();
    const modelHidden = await page.locator('[role=menuitemradio][aria-checked=true] span').first()
        .evaluate(e => !e.checkVisibility({visibilityProperty: true, opacityProperty: true}));
    await togglePicker();
    let previous;
    let refused;
    const before = await selectEffort('xhigh', false, undefined, reason => { refused = reason; });
    const selected = await selectEffort('xhigh', true, state => { previous = state; });
    const verified = await selectEffort('xhigh', false);
    const active = await read();
    const restored = selected && await restoreXhigh(previous);
    results.push({before, refused, selected, verified, active, restored, final: await read(), modelHidden,
                  positions: await page.evaluate(() => positions)});
}
return results;
""")
        for (model, maximum, _, position, prefix), result in zip(cases, results, strict=True):
            with self.subTest(model=model, maximum=maximum):
                initial = {"model": model, "position": position, "code": "medium", "open": "false", "clicks": 0,
                           "label": prefix + ("Pro" if position == 4 else "Medium"),
                           "status": "Pro, 5 of 5." if position == 4 else "Medium, 2 of 4."}
                self.assertTrue(result["modelHidden"])
                self.assertIsNone(result["before"])
                self.assertEqual(result["final"], initial)
                if model == "GPT-5.6 Sol":
                    self.assertEqual(result["refused"], "checked model is outside the allowed model list")
                    self.assertIsNone(result["selected"])
                    self.assertIsNone(result["verified"])
                    self.assertEqual(result["active"], initial)
                    self.assertEqual(result["positions"], [position])
                else:
                    self.assertEqual(result["refused"], "expected Extra High at slider position 3")
                    self.assertEqual(result["selected"]["model"], model)
                    self.assertEqual(result["selected"]["effort"], "Extra High")
                    self.assertEqual(result["verified"], result["selected"])
                    self.assertEqual(result["active"], {**initial, "position": 3, "label": prefix + "Extra High",
                                                        "code": "max", "status": f"Extra High, 4 of {maximum + 1}."})
                    self.assertIs(result["restored"], True)
                    self.assertEqual(result["positions"], [4, 3, 4] if position == 4 else [1, 2, 3, 2, 1])

    def test_xhigh_submit_reports_the_failed_predicate_before_editing(self):
        cases = [
            ("picker.remove()", "expected one model picker"),
            ("picker.hidden = true", "model picker is hidden from the accessibility tree"),
            ("picker.style.cssText = 'width:0;height:0;padding:0;border:0;overflow:hidden'", "model picker is hidden"),
            ("picker.after(picker.cloneNode(true))", "expected one model picker"),
            ("menu.remove()", "expected one open model menu"),
            ("power.remove()", "expected one Power item in the open model menu"),
            ("slider.remove()", "expected one slider in the open model menu"),
            ("status.remove()", "expected one polite status in the open model menu"),
            ("slider.setAttribute('aria-valuemin', '1')", "expected slider aria-valuemin=0"),
            ("slider.setAttribute('aria-valuemax', '5')", "expected slider aria-valuemax=3 or 4"),
            ("slider.removeAttribute('aria-valuenow')", "slider aria-valuenow is not an integer within its range"),
            ("slider.setAttribute('aria-valuenow', ' ')", "slider aria-valuenow is not an integer within its range"),
            ("slider.setAttribute('aria-valuenow', '5')", "slider aria-valuenow is not an integer within its range"),
            ("model.removeAttribute('aria-checked')", "expected one checked model"),
            ("model.after(model.cloneNode(true))", "expected one checked model"),
            ("model.textContent = 'Other model'", "checked model is outside the allowed model list"),
            ("model.innerHTML = 'GPT-5.6 Sol <span class=sr-only>Latest</span>'",
             "checked model is outside the allowed model list"),
            ("model.innerHTML = '<span class=sr-only>Latest</span>'", "checked model is outside the allowed model list"),
            ("slider.setAttribute('aria-valuenow', '2')", "slider did not move to Extra High at position 3"),
            ("slider.setAttribute('aria-valuenow', '2'); power.onkeydown = () => {"
             "slider.setAttribute('aria-valuenow', '3'); model.textContent = 'GPT-6'; }",
             "checked model or slider range changed while selecting Extra High"),
            ("picker.textContent = '6 High'", "picker label does not show Extra High (極高)"),
            ("picker.textContent = 'GPT-5.6 Extra High'", "picker label does not show Extra High (極高)"),
            ("status.textContent = 'High'", "polite status does not announce the picker label at position 3"),
            ("status.textContent = 'Extra High, 5 of 5.'",
             "polite status does not announce the picker label at position 3"),
            ("status.textContent = 'Extra High, 4 of 4.'",
             "polite status does not announce the picker label at position 3"),
            ("status.textContent = 'Extra High unavailable'",
             "polite status does not announce the picker label at position 3"),
            ("picker.removeAttribute('data-selected-reasoning-effort')", "expected picker data-selected-reasoning-effort=max"),
            ("picker.dataset.selectedReasoningEffort = 'medium'", "expected picker data-selected-reasoning-effort=max"),
            ("holdOpen = true", "picker did not close"),
        ]
        fixture = """
<main>
  <form data-chatgpt-composer><div class="ProseMirror" contenteditable="true"></div>
    <button type="submit" aria-label="Send">Send</button></form>
</main>
<button aria-label="Select ChatGPT model" aria-expanded="false"
        data-selected-reasoning-effort="max">6 Extra High</button>
<div role="menu" data-state="closed" hidden>
  <div style="opacity:0"><div role="menuitemradio" aria-checked="true">Latest</div></div>
  <div role="menuitem" aria-label="Power"></div>
  <div role="slider" aria-valuemin="0" aria-valuemax="4" aria-valuenow="3"></div>
  <div role="status" aria-live="polite">Extra High, 4 of 5.</div>
</div>
<script>
  const picker = document.querySelector('button[aria-expanded]');
  const menu = document.querySelector('[role=menu]');
  const power = menu.querySelector('[role=menuitem]');
  const slider = menu.querySelector('[role=slider]');
  const status = menu.querySelector('[role=status]');
  const model = menu.querySelector('[role=menuitemradio]');
  let holdOpen = false;
  window.edits = 0;
  window.sends = 0;
  document.querySelector('.ProseMirror').addEventListener('input', () => window.edits++);
  document.querySelector('form').addEventListener('submit', e => { e.preventDefault(); window.sends++; });
  picker.addEventListener('pointerdown', () => {
    if (holdOpen && !menu.hidden) return;
    menu.hidden = !menu.hidden;
    menu.dataset.state = menu.hidden ? 'closed' : 'open';
    picker.setAttribute('aria-expanded', String(!menu.hidden));
  });
  MUTATION;
</script>
"""
        submit = SUBMIT_FIXTURE_JS.replace("%FIND%", chatgpt.FIND_JS).replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"mode": "xhigh", "message": "Synthetic prompt"})
        )
        pages = [fixture.replace("MUTATION", mutation) for mutation, _ in cases]
        results = self.evaluate(f"const submit = {submit}; const pages = {json.dumps(pages)};" + """
let html;
await page.route('https://chatgpt.com/', route => route.fulfill({contentType: 'text/html', body: html}));
const results = [];
for (html of pages) {
  const {ok, stage, sent, why} = JSON.parse(await submit(page));
  const composer = await page.evaluate(() => [edits, sends, document.querySelector('.ProseMirror').innerText]);
  results.push({ok, stage, sent, why, composer});
}
return results;
""")
        for (_, reason), result in zip(cases, results, strict=True):
            with self.subTest(reason=reason):
                self.assertEqual(result, {"ok": False, "stage": "model", "sent": False, "composer": [0, 0, ""],
                                          "why": f"could not verify Extra High (極高): {reason}"})

    def test_xhigh_submit_reverifies_the_picker_and_checks_its_full_label_at_click(self):
        fixture = """
<button aria-label="Select ChatGPT model" aria-expanded="false"
        data-selected-reasoning-effort="max">6<br>Extra High</button>
<div role="menu" data-state="closed" hidden>
  <div hidden><div role="menuitemradio" aria-checked="true">Latest</div></div>
  <div role="menuitem" aria-label="Power"></div>
  <div role="slider" aria-valuemin="0" aria-valuemax="4" aria-valuenow="3"></div>
  <div role="status" aria-live="polite">Extra High, 4 of 5.</div>
</div>
<main><form data-chatgpt-composer>
  <div class="ProseMirror" contenteditable="true"></div>
  <button type="submit" aria-label="Send">Send</button>
</form></main>
<script>
  const picker = document.querySelector('button[aria-expanded]');
  const menu = document.querySelector('[role=menu]');
  const editor = document.querySelector('.ProseMirror');
  picker.addEventListener('pointerdown', () => {
    menu.hidden = !menu.hidden;
    menu.dataset.state = menu.hidden ? 'closed' : 'open';
    picker.setAttribute('aria-expanded', String(!menu.hidden));
  });
  editor.textContent = sessionStorage.draft || '';
  editor.addEventListener('input', () => {
    if (!editor.innerText.trim()) sessionStorage.removeItem('draft');
    MUTATION
  });
  editor.closest('form').addEventListener('submit', event => {
    event.preventDefault();
    sessionStorage.sends = Number(sessionStorage.sends || 0) + 1;
    sessionStorage.draft = editor.innerText;
    history.pushState(null, '', '/c/01234567-abcd-ef01-2345-6789abcdef01');
    document.querySelector('main').innerHTML = 'TRANSCRIPT';
  });
</script>
"""
        message = "Synthetic **strong** [link](https://example.com/one) `probe` prompt"
        user = ('<div data-chatgpt-search-unit-key="fixture-key" data-chatgpt-search-message-ids="fixture-user">'
                '<div data-user-message-bubble><div data-search-result-target>'
                '<div dir="auto">Synthetic <strong>strong</strong> <a href="https://example.com/one">link</a> '
                '<code><span>probe</span></code> prompt</div></div></div></div>')
        fast = f'<article>{user}<div data-message-author-role="assistant">Response</div></article>'
        tool = f'<article>{user}<button>Approve tool call</button></article>'
        legacy = ('<article data-talvt-turn-state="complete">'
                  '<div data-message-author-role="user" data-message-id="fixture-user">'
                  f'<div data-user-message-bubble>{message}</div></div>Response</article>')
        wrong = ('<article data-talvt-turn-state="complete">'
                 + user.replace("https://example.com/one", "https://example.com/two") + 'Unrelated response</article>')
        cases = [
            ("", fast, fast, False, True, "clicked", None),
            ("", tool, tool, False, True, "clicked", None),
            ("", legacy, legacy, False, True, "clicked", None),
            # A new route can be visible before its optimistic transcript is
            # mounted, or the optimistic ID can differ from the saved ID.
            ("", "", fast, False, True, "clicked", None),
            ("", fast.replace("fixture-user", "optimistic-user"), fast, False, True, "clicked", None),
            # The first saved navigation can be an unhydrated shell; a second
            # navigation, never another click, must read the persisted turn.
            ("", fast, ["", fast], False, True, "clicked", None),
            ("", fast, {"first": "", "hydrate": fast}, False, True, "clicked", None),
            # Once saved evidence exists, a different ID (even with identical
            # text) or a vanished/mismatched turn cannot confirm this attempt.
            ("", fast, {"first": fast, "second": fast.replace("fixture-user", "changed-user")},
             False, False, "clicked", "uncertain"),
            ("", fast, {"first": fast, "second": wrong}, False, False, "clicked", "uncertain"),
            ("", fast, {"first": fast, "second": ""}, False, False, "clicked", "uncertain"),
            ("", fast, "", False, False, "clicked", "uncertain"),
            ("", fast, fast.replace("fixture-user", ""), False, False, "clicked", "uncertain"),
            ("", fast, fast + fast, False, False, "clicked", "uncertain"),
            ("", wrong, wrong, False, False, "clicked", "uncertain"),
            ("", user.replace('data-chatgpt-search-message-ids="fixture-user"', ""), "",
             False, False, "clicked", "uncertain"),
            ("menu.querySelector('[aria-checked=true]').textContent = 'GPT-6';", fast, fast,
             False, False, False, "checked model changed before sending"),
            ("menu.querySelector('[role=slider]').setAttribute('aria-valuenow', '2');", fast, fast, False, False, False,
             "could not reverify Extra High (極高) before sending: expected Extra High at slider position 3"),
            ("", fast, fast, True, False, False, "thinking level changed just before sending (a draft may remain)"),
        ]
        submit = SUBMIT_FIXTURE_JS.replace("%FIND%", chatgpt.FIND_JS).replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"mode": "xhigh", "message": message})
        )
        pages = [[fixture.replace("MUTATION", mutation).replace("TRANSCRIPT", transcript), saved, at_click]
                 for mutation, transcript, saved, at_click, *_ in cases]
        results = self.evaluate(f"const submit = {submit}; const pages = {json.dumps(pages)};" + """
const evaluate = page.evaluate.bind(page);
let html, saved, atClick, navigations, samples;
await page.route('https://chatgpt.com/', route => route.fulfill({contentType: 'text/html', body: html}));
await page.route('https://chatgpt.com/c/**', route => {
  const content = Array.isArray(saved) ? saved[Math.min(navigations, saved.length - 1)] : saved.first ?? saved;
  navigations++;
  return route.fulfill({contentType: 'text/html', body: '<main>' + content + '</main>'});
});
page.waitForTimeout = async ms => {
  if (!navigations || !page.url().includes('/c/')) return;
  const next = ms === 6000 ? saved.second : ms === 1000 && ++samples === 20 ? saved.hydrate : undefined;
  if (next !== undefined) await evaluate(html => document.querySelector('main').innerHTML = html, next);
};
page.evaluate = async (fn, arg) => {
  if (atClick && arg?.[2]?.picker) {
    await evaluate(() => { document.querySelector('button[aria-expanded]').innerText = '6 Pro'; });
  }
  return evaluate(fn, arg);
};
const results = [];
for ([html, saved, atClick] of pages) {
  navigations = samples = 0;
  const {ok, sent, why, selection, draft_left} = JSON.parse(await submit(page));
  const [sends, draft] = await evaluate(() => {
    const result = [Number(sessionStorage.sends || 0), !!sessionStorage.draft];
    sessionStorage.removeItem('sends');
    sessionStorage.removeItem('draft');
    return result;
  });
  results.push({ok, sent, why, effort: selection?.effort, sends, draft, draft_left, navigations});
}
return results;
""")
        for (_, _, saved, _, ok, sent, why), result in zip(cases, results, strict=True):
            with self.subTest(why=why, saved=saved):
                navigations = result.pop("navigations")
                if isinstance(saved, list):
                    self.assertEqual(navigations, 2)
                elif ok or isinstance(saved, dict):
                    self.assertEqual(navigations, 1)
                self.assertEqual(result, {"ok": ok, "sent": sent, "effort": "Extra High",
                                          "sends": int(sent == "clicked"), "draft": sent == "clicked" and not ok,
                                          **({"draft_left": False} if ok else {}), **({"why": why} if why else {})})


    def test_pro_first_move_with_deferred_caption_and_menu_mount(self):
        cases = [
            (1, 0, "", None),
            (3, 0, "", None),
            (1, 80, "", None),
            (3, 80, "", None),
            (1, 0, "caption = '6 Medium';", "picker label does not show Pro"),
            (3, 0, "status.textContent = 'Medium, 2 of 5.';",
             "polite status does not announce the picker label at position 4"),
            (3, 0, "picker.dataset.selectedReasoningEffort = 'max';",
             "expected picker data-selected-reasoning-effort=medium"),
            (3, 0, "window.openCaption = 'Thinking effort\\n6 Extra High';",
             "picker label does not show Pro"),
        ]
        fixture = self.deferred_picker_fixture()
        pages = [fixture.replace("INITIAL", str(initial)).replace("DELAY", str(delay))
                 .replace("MUTATION", mutation) for initial, delay, mutation, _ in cases]
        results = self.evaluate(chatgpt.PICKER_JS + f"const pages = {json.dumps(pages)};" + """
const results = [];
for (const html of pages) {
  await page.setContent(html);
  const reasons = [];
  const chosen = await selectEffort('project', true, undefined, reason => reasons.push(reason));
  const verified = chosen && await selectEffort('project', false, undefined, reason => reasons.push(reason));
  results.push({chosen, verified, reasons, final: await page.evaluate(() => readPicker())});
}
return results;
""")
        for (initial, delay, mutation, reason), result in zip(cases, results, strict=True):
            with self.subTest(initial=initial, delay=delay, mutation=mutation):
                if reason is None:
                    self.assertEqual(result["reasons"], [])
                    self.assertEqual(result["chosen"], {
                        "picker": "Select ChatGPT model", "model": "Latest",
                        "effort": "Pro", "text": "6 Pro", "code": "medium",
                    })
                    self.assertEqual(result["verified"], result["chosen"])
                    self.assertEqual(result["final"], [4, "6 Pro", "medium", "Pro, 5 of 5.", "false", 0])
                else:
                    self.assertIsNone(result["chosen"])
                    self.assertIsNone(result["verified"])
                    self.assertEqual(result["reasons"], [reason])
                    self.assertEqual(result["final"][-2:], ["false", 0])
                    if "openCaption" in mutation:
                        self.assertEqual(result["final"], [4, "6 Pro", "medium", "Pro, 5 of 5.", "false", 0])

    def test_pro_generic_open_hint_already_selected_and_readonly(self):
        fixture = self.deferred_picker_fixture().replace("DELAY", "0").replace("MUTATION", "")
        cases = [
            (4, True, "", None),
            (4, False, "", None),
            (3, False, "", "expected Pro at slider position 4"),
            (4, True, "window.openCaption = 'Thinking effort 6 Medium';", "picker label does not show Pro"),
            (4, False, "window.openCaption = '6 High';", "picker label does not show Pro"),
            (4, False, "window.closeTransient = '6 Medium';", "picker label does not show Pro"),
            (4, True, "document.querySelector('[role=status]').textContent = 'Medium, 2 of 5.';",
             "polite status does not announce the picker label at position 4"),
            (4, False, "document.querySelector('button').dataset.selectedReasoningEffort = 'max';",
             "expected picker data-selected-reasoning-effort=medium"),
            (4, False, "document.querySelector('[role=menuitemradio]').textContent = 'GPT-5.6';",
             "checked model is outside the allowed model list"),
            (3, False, "document.querySelector('[role=slider]').setAttribute('aria-valuemax', '3');",
             "slider has no Pro stop"),
        ]
        pages = [(fixture.replace("INITIAL", str(initial)), choose, mutation)
                 for initial, choose, mutation, _ in cases]
        results = self.evaluate(chatgpt.PICKER_JS + f"const pages = {json.dumps(pages)};" + """
// Stable fixture captions; omit real wall-clock polling for negative cases.
page.waitForTimeout = async () => {};
const results = [];
for (const [html, choose, mutation] of pages) {
  await page.setContent(html);
  await page.evaluate(mutation => {
    delete window.openCaption;
    delete window.closeTransient;
    delete window.finishPickerClose;
    window.forceGeneric = true;
    window.moves = 0;
    document.querySelector('[aria-label=Power]').addEventListener('keydown', () => window.moves++);
    (0, eval)(mutation);
  }, mutation);
  let reason;
  const selected = await selectEffort('project', choose, undefined, r => { reason = r; });
  results.push([selected, reason, await page.evaluate(() => readPicker()), await page.evaluate(() => window.moves)]);
}
return results;
""")
        for (_, choose, mutation, reason), result in zip(cases, results, strict=True):
            with self.subTest(choose=choose, mutation=mutation, reason=reason):
                selected, refused, final, moves = result
                self.assertEqual(refused, reason)
                self.assertEqual(final[-2:], ["false", 0])
                self.assertEqual(moves, 0)
                if reason is None:
                    self.assertEqual(selected, {
                        "picker": "Select ChatGPT model", "model": "Latest",
                        "effort": "Pro", "text": "6 Pro", "code": "medium",
                    })
                    self.assertEqual(final, [4, "6 Pro", "medium", "Pro, 5 of 5.", "false", 0])
                else:
                    self.assertIsNone(selected)

    def test_xhigh_restores_pro_closed_caption_after_delayed_mount_and_close(self):
        fixture = self.deferred_picker_fixture().replace("INITIAL", "4").replace("DELAY", "80").replace("MUTATION", "")
        results = self.evaluate(chatgpt.PICKER_JS + f"const fixture = {json.dumps(fixture)};" + """
const results = [];
for (const initiallyOpen of [false, true]) {
  await page.setContent(fixture);
  if (initiallyOpen) {
    await togglePicker();
    await page.locator('[role=menu][data-state=open]').waitFor();
  }
  let previous;
  const selected = await selectEffort('xhigh', true, state => { previous = state; });
  const active = await page.evaluate(() => readPicker());
  const restored = selected && await restoreXhigh(previous);
  results.push({previous, selected, active, restored, final: await page.evaluate(() => readPicker())});
}
return results;
""")
        for result in results:
            self.assertEqual(result["previous"]["text"], "6 Pro")
            self.assertEqual(result["selected"]["effort"], "Extra High")
            self.assertEqual(result["active"], [3, "6 Extra High", "max", "Extra High, 4 of 5.", "false", 0])
            self.assertIs(result["restored"], True)
            self.assertEqual(result["final"], [4, "6 Pro", "medium", "Pro, 5 of 5.", "false", 0])

    def test_xhigh_waits_for_localized_closed_caption_and_restores(self):
        fixture = (self.deferred_picker_fixture().replace("INITIAL", "4").replace("DELAY", "0")
                   .replace("MUTATION", "").replace("Select ChatGPT model", "ChatGPT のモデルを選択")
                   .replace("Power", "パワー").replace("Thinking effort", "思考の深さ")
                   .replace("Extra High", "極高"))
        results = self.evaluate(chatgpt.PICKER_JS + f"const fixture = {json.dumps(fixture)};" + """
const results = [];
// Hold the transitional caption until pickerText actually polls. Unlike a
// wall-clock delay this cannot accidentally settle before the first sample.
page.waitForTimeout = async ms => {
  if (ms === 250) await page.evaluate(() => {
    window.finishPickerClose?.();
    delete window.finishPickerClose;
  });
};
for (const transient of ['思考の深さ\\n6 Pro', '', '思考の深さ']) {
  await page.setContent(fixture);
  await togglePicker();
  await page.evaluate(text => { window.closeTransient = text; }, transient);
  let previous;
  const selected = await selectEffort('xhigh', true, state => { previous = state; });
  const active = await page.evaluate(() => readPicker());
  const restored = selected && await restoreXhigh(previous);
  results.push({previous, selected, active, restored, final: await page.evaluate(() => readPicker())});
}
return results;
""")
        for transient, result in zip(["multiline hint", "empty", "single-line hint"], results, strict=True):
            with self.subTest(transient=transient):
                self.assertEqual(result["previous"]["text"], "6 Pro")
                self.assertEqual(result["selected"]["effort"], "極高")
                self.assertEqual(result["active"], [3, "6 極高", "max", "極高, 4 of 5.", "false", 0])
                self.assertIs(result["restored"], True)
                self.assertEqual(result["final"], [4, "6 Pro", "medium", "Pro, 5 of 5.", "false", 0])

    def test_close_picker_returns_false_when_detached(self):
        fixture = self.deferred_picker_fixture().replace("INITIAL", "4").replace("DELAY", "0").replace("MUTATION", "")
        result = self.evaluate(chatgpt.PICKER_JS + f"const fixture = {json.dumps(fixture)};" + """
await page.setContent(fixture);
await togglePicker();
await page.evaluate(() => document.querySelector('button').remove());
page.setDefaultTimeout(15000);
const start = Date.now();
const closed = await closePicker();
return {closed, elapsed: Date.now() - start};
""")
        self.assertIs(result["closed"], False)
        self.assertLess(result["elapsed"], 6000)

    def test_restore_xhigh_slider_timeout_returns_false_and_closes(self):
        fixture = self.deferred_picker_fixture().replace("INITIAL", "4").replace("DELAY", "0").replace("MUTATION", "")
        result = self.evaluate(chatgpt.PICKER_JS + f"const fixture = {json.dumps(fixture)};" + """
await page.setContent(fixture);
let previous;
const selected = await selectEffort('xhigh', true, state => { previous = state; });
await page.evaluate(() => document.querySelector('[aria-label=Power]').addEventListener(
  'keydown', event => event.stopImmediatePropagation(), {capture: true}));
const restored = selected && await restoreXhigh(previous);
return {restored, final: await page.evaluate(() => readPicker())};
""")
        self.assertEqual(result, {"restored": False, "final": [3, "6 Extra High", "max", "Extra High, 4 of 5.", "false", 0]})

    @staticmethod
    def deferred_picker_fixture():
        # The open caption remains generic on the first move to Pro. Only a
        # close settles it; a subsequent open shows the full Pro caption.
        return """
<button aria-label="Select ChatGPT model" aria-expanded="false"></button>
<div role="menu" data-state="closed" hidden>
  <div role="menuitemradio" aria-checked="true">Latest</div>
  <div role="menuitem" aria-label="Power"></div>
  <div role="slider" aria-valuemin="0" aria-valuemax="4" aria-valuenow="INITIAL"></div>
  <div role="status" aria-live="polite"></div>
</div>
<script>
(() => {
  const picker = document.querySelector('button');
  const menu = document.querySelector('[role=menu]');
  const slider = menu.querySelector('[role=slider]');
  const status = menu.querySelector('[role=status]');
  let position = INITIAL;
  let caption = '';
  let deferred = false;
  const delay = DELAY;
  const update = () => {
    const effort = ['Low', 'Medium', 'High', 'Extra High', 'Pro'][position];
    caption = '6 ' + effort;
    picker.dataset.selectedReasoningEffort = ['low', 'medium', 'high', 'max', 'medium'][position];
    status.textContent = effort + ', ' + (position + 1) + ' of 5.';
    slider.setAttribute('aria-valuenow', String(position));
  };
  const render = () => {
    const open = picker.getAttribute('aria-expanded') === 'true';
    picker.innerText = open ? (window.openCaption ?? (deferred || window.forceGeneric ? 'Thinking effort' : 'Thinking effort\\n' + caption)) : caption;
  };
  const later = fn => delay ? setTimeout(fn, delay) : fn();
  picker.addEventListener('pointerdown', () => {
    const opening = picker.getAttribute('aria-expanded') === 'false';
    if (opening) {
      picker.setAttribute('aria-expanded', 'true');
      render();
      later(() => { menu.hidden = false; menu.dataset.state = 'open'; });
    } else {
      later(() => {
        menu.hidden = true;
        menu.dataset.state = 'closed';
        picker.setAttribute('aria-expanded', 'false');
        deferred = false;
        if (window.closeTransient !== undefined) {
          picker.innerText = window.closeTransient;
          window.finishPickerClose = render;
        } else later(render);
      });
    }
  });
  menu.querySelector('[aria-label=Power]').addEventListener('keydown', event => {
    position += event.key === 'ArrowRight' ? 1 : -1;
    update();
    deferred = position === 4;
    if (position === 4) { MUTATION }
    render();
  });
  update();
  render();
  window.readPicker = () => [
    Number(slider.getAttribute('aria-valuenow')), picker.innerText, picker.dataset.selectedReasoningEffort,
    status.textContent, picker.getAttribute('aria-expanded'),
    document.querySelectorAll('[role=menu][data-state=open]').length,
  ];
})();
</script>
"""

    def test_example_project_selects_pro_and_checks_all_evidence_before_sending(self):
        project = ExampleProjectDraftTests.project_url
        conversation = ExampleProjectDraftTests.url
        message = "Synthetic engineering request"
        fixture = """
<button aria-label="Select ChatGPT model" aria-expanded="false"
        data-selected-reasoning-effort="medium"><span class="hint" hidden>Thinking effort<br></span><span class="caption">6 Medium</span></button>
<div role="menu" data-state="closed" hidden>
  <div hidden><div role="menuitemradio" aria-checked="true">Latest<span class="sr-only">Selected</span></div></div>
  <div role="menuitem" aria-label="Power"></div>
  <div role="slider" aria-valuemin="0" aria-valuemax="4" aria-valuenow="1"></div>
  <div role="status" aria-live="polite">Medium, 2 of 5.</div>
</div>
<main><h1>example-project</h1><form data-chatgpt-composer>
  <div class="ProseMirror" contenteditable="true"></div>
  <button type="submit" aria-label="Send">Send</button>
</form></main>
<script>
  const picker = document.querySelector('button');
  const menu = document.querySelector('[role=menu]');
  const power = menu.querySelector('[aria-label=Power]');
  const slider = menu.querySelector('[role=slider]');
  const status = menu.querySelector('[role=status]');
  const editor = document.querySelector('.ProseMirror');
  const hint = picker.querySelector('.hint');
  const caption = picker.querySelector('.caption');
  picker.addEventListener('pointerdown', () => {
    menu.hidden = !menu.hidden;
    hint.hidden = menu.hidden;
    if (window.genericOpen) caption.hidden = !menu.hidden;
    if (menu.hidden && caption.textContent === '6 Pro') {
      hint.hidden = false;
      window.finishPickerClose = () => { hint.hidden = true; delete window.finishPickerClose; };
    }
    menu.dataset.state = menu.hidden ? 'closed' : 'open';
    picker.setAttribute('aria-expanded', String(!menu.hidden));
  });
  power.addEventListener('keydown', event => {
    const position = Number(slider.getAttribute('aria-valuenow')) + (event.key === 'ArrowRight' ? 1 : -1);
    slider.setAttribute('aria-valuenow', String(position));
    const effort = ['Low', 'Medium', 'High', 'Extra High', 'Pro'][position];
    caption.innerText = '6 ' + effort;
    picker.dataset.selectedReasoningEffort = ['low', 'medium', 'high', 'max', 'medium'][position];
    status.textContent = effort + ', ' + (position + 1) + ' of 5.';
    ON_MOVE
  });
  editor.addEventListener('input', () => { ON_TYPE });
  editor.closest('form').addEventListener('submit', event => {
    event.preventDefault();
    sessionStorage.selected = JSON.stringify([slider.getAttribute('aria-valuenow'),
      picker.innerText, picker.dataset.selectedReasoningEffort, status.textContent]);
    history.pushState(null, '', CONVERSATION);
    document.querySelector('main').innerHTML = TRANSCRIPT;
  });
</script>
"""
        transcript = ('<article><div data-message-author-role="user" data-message-id="fixture-pro-user">'
                      f'<div data-user-message-bubble>{message}</div></div>Response</article>')
        cases = [
            ("", "", False, "clicked", None),
            ("window.genericOpen = true; caption.hidden = true;", "", False, "clicked", None),
            ("", "window.genericOpen = true;", False, "clicked", None),
            ("caption.innerText = '6 Medium';", "", False, False,
             "could not verify Pro: picker label does not show Pro"),
            ("hint.textContent = 'Different setting ';", "", False, False,
             "could not verify Pro: picker label does not show Pro"),
            ("status.textContent = 'Medium, 2 of 5.';", "", False, False,
             "could not verify Pro: polite status does not announce the picker label at position 4"),
            ("picker.dataset.selectedReasoningEffort = 'max';", "", False, False,
             "could not verify Pro: expected picker data-selected-reasoning-effort=medium"),
            ("", "slider.setAttribute('aria-valuenow', '1');", False, False,
             "could not reverify Pro before sending: expected Pro at slider position 4"),
            ("", "", True, False, "thinking level changed just before sending (a draft may remain)"),
        ]
        pages = [[fixture.replace("CONVERSATION", json.dumps(conversation))
                  .replace("TRANSCRIPT", json.dumps(transcript)).replace("ON_MOVE", move)
                  .replace("ON_TYPE", typed), at_click] for move, typed, at_click, *_ in cases]
        submit = SUBMIT_FIXTURE_JS.replace("%FIND%", chatgpt.FIND_JS).replace("%READ%", chatgpt.READ_JS).replace(
            "__PARAMS__", json.dumps({"mode": "project", "project": "example-project", "message": message})
        )
        results = self.evaluate(f"""const submit = {submit}; const pages = {json.dumps(pages)};
const project = {json.dumps(project)}; const conversation = {json.dumps(conversation)};
const transcript = {json.dumps('<main>' + transcript + '</main>')};""" + """
const evaluate = page.evaluate.bind(page);
let html, atClick;
await page.route('https://chatgpt.com/', route => route.fulfill({contentType: 'text/html', body:
  '<li><span>example-project</span><button aria-label="New chat example-project" onclick="history.pushState(null, &quot;&quot;, ' +
  '&quot;' + project + '&quot;)">Open</button></li>'}));
await page.route(project, route => route.fulfill({contentType: 'text/html', body: html}));
await page.route(conversation, route => route.fulfill({contentType: 'text/html', body: transcript}));
page.waitForTimeout = async ms => {
  if (ms === 250) await evaluate(() => window.finishPickerClose?.());
};
page.evaluate = async (fn, arg) => {
  if (atClick && arg?.[2]?.picker) await evaluate(() => {
    document.querySelector('button[aria-expanded] .caption').innerText = '6 Medium';
  });
  return evaluate(fn, arg);
};
const results = [];
for ([html, atClick] of pages) {
  const {ok, sent, why, typed} = JSON.parse(await submit(page));
  const selected = await evaluate(() => {
    const selected = JSON.parse(sessionStorage.selected || 'null');
    sessionStorage.removeItem('selected');
    return selected;
  });
  results.push({ok, sent, why: why ?? null, typed: typed ?? false, selected});
}
return results;
""")
        for (_, _, _, sent, why), result in zip(cases, results, strict=True):
            with self.subTest(why=why):
                self.assertEqual(result, {
                    "ok": sent == "clicked", "sent": sent, "why": why,
                    "typed": sent == "clicked" or "before sending" in why,
                    "selected": ["4", "6 Pro", "medium", "Pro, 5 of 5."]
                    if sent == "clicked" else None,
                })

    def test_submit_edits_only_after_the_exact_draft_was_saved(self):
        origin = "https://chatgpt.com/"
        saved = {"savedDraft": {"text": "owner draft", "url": origin}}
        cases = [
            ("owner draft", {}, [False, "preserve composer draft", "owner draft", "owner draft", 0, 0]),
            ("new request", {}, [False, "preserve composer draft", "new request", "new request", 0, 0]),
            ("changed draft", saved, [False, "composer changed since the draft backup", None, "changed draft", 0, 0]),
            ("owner draft", saved, ["clicked", "uncertain", None, "new request", 2, 1]),
        ]
        fixture = """<main><form data-chatgpt-composer>
  <div class="ProseMirror" contenteditable="true">DRAFT</div>
  <button type="submit" aria-label="Send">Send</button>
</form></main>
<script>
  window.edits = window.sends = 0;
  document.querySelector('.ProseMirror').addEventListener('input', () => window.edits++);
  document.querySelector('form').addEventListener('submit', e => { e.preventDefault(); window.sends++; });
</script>"""
        submissions = []
        for draft, saved, _ in cases:
            params = {"mode": "project", "message": "new request", **saved}
            code = SUBMIT_FIXTURE_JS.replace("%FIND%", chatgpt.FIND_JS).replace("%READ%", chatgpt.READ_JS)
            submissions.append(f"[{json.dumps(fixture.replace('DRAFT', draft))}, {code.replace('__PARAMS__', json.dumps(params))}]")
        results = self.evaluate(f"const cases = [{','.join(submissions)}];" + """
let html;
await page.route('https://chatgpt.com/', route => route.fulfill({contentType: 'text/html', body: html}));
page.waitForTimeout = async () => {};
const results = [];
for (const [content, submit] of cases) {
  html = content;
  const {sent, why, draft} = JSON.parse(await submit(page));
  const observed = await page.evaluate(() => [document.querySelector('.ProseMirror').innerText, edits, sends]);
  results.push([sent, why, draft?.text ?? null, ...observed]);
}
return results;
""")
        self.assertEqual(results, [expected for _, _, expected in cases])

    def test_reply_preserves_the_exact_draft_at_the_recorded_address(self):
        url = "https://chatgpt.com/c/" + "a" * 32
        draft = "original reply draft"
        replacement = "new reply"
        params = {"url": url, "message": replacement}
        fixture = """<main>
  <div data-talvt-turn-state="complete">
    <p data-message-author-role="user">Original question</p><p>Completed answer</p>
  </div>
  <form data-chatgpt-composer>
    <div class="ProseMirror" contenteditable="true">DRAFT</div>
    <button type="submit" aria-label="Send">Send</button>
  </form>
</main>
<script>
  window.sends = Number(sessionStorage.replySends || 0);
  const appendSaved = () => {
    if (!sessionStorage.replyPrompt) return;
    const marker = document.createElement('p');
    marker.dataset.messageAuthorRole = 'user';
    marker.dataset.messageId = 'saved-reply-user';
    marker.textContent = sessionStorage.replyPrompt;
    document.querySelector('main').appendChild(marker);
    document.querySelector('.ProseMirror').textContent = sessionStorage.replyPrompt;
  };
  appendSaved();
  document.querySelector('form').addEventListener('submit', e => {
    e.preventDefault();
    sessionStorage.replySends = ++window.sends;
    sessionStorage.replyPrompt = document.querySelector('.ProseMirror').innerText;
    appendSaved();
  });
</script>"""
        js = chatgpt.REPLY_JS.replace("%READ%", chatgpt.READ_JS)
        probe = js.replace("__PARAMS__", json.dumps(params))
        saved = js.replace("__PARAMS__", json.dumps({**params, "savedDraft": {"url": url, "text": draft}}))
        result = self.evaluate(
            f"const probe = {probe}; const saved = {saved}; const fixture = {json.dumps(fixture)};"
            f"const url = {json.dumps(url)}; let draft = {json.dumps(draft)};"
            + """
await page.route(url, route => route.fulfill({contentType: 'text/html', body: fixture.replace('DRAFT', draft)}));
page.waitForTimeout = async () => {};
const first = JSON.parse(await probe(page));
const read = () => page.evaluate(() => [document.querySelector('.ProseMirror').innerText, sends]);
const before = await read();
draft = 'concurrent edit';
const changed = JSON.parse(await saved(page));
const preserved = await read();
draft = first.draft.text;
const succeeded = JSON.parse(await saved(page));
return [first.draft, before, changed.why, preserved, succeeded.sent, await read()];
""")
        self.assertEqual(result, [{"url": url, "text": draft}, [draft, 0],
                                  "composer changed since the draft backup", ["concurrent edit", 0],
                                  True, [replacement, 1]])

    def test_submit_reads_url_widgets_without_losing_real_line_breaks(self):
        old = "Open https://example.test/old then proceed"
        new = "Open https://example.test/new then proceed"
        base = {"mode": "project", "message": new}
        code = SUBMIT_FIXTURE_JS.replace("%FIND%", chatgpt.FIND_JS).replace("%READ%", chatgpt.READ_JS)
        probe = code.replace("__PARAMS__", json.dumps(base))
        replace = code.replace("__PARAMS__", json.dumps({**base, "savedDraft": {"text": old, "url": "https://chatgpt.com/"}}))
        fixture = """<main><form data-chatgpt-composer>
  <div class="ProseMirror" contenteditable="true" style="white-space:pre-wrap">DRAFT</div>
  <button type="submit" aria-label="Send">Send</button>
</form></main>
<script>
  window.sends = 0;
  const editor = document.querySelector('.ProseMirror');
  editor.addEventListener('input', () => {
    if (editor.textContent === 'Open https://example.test/new then proceed') {
      editor.innerHTML = '<p>Open <span style="display:block">https://example.test/new</span> then proceed</p>';
    }
  });
  document.querySelector('form').addEventListener('submit', e => { e.preventDefault(); window.sends++; });
</script>"""
        results = self.evaluate(
            f"const probe = {probe}; const replace = {replace}; const fixture = {json.dumps(fixture)};" + """
let draft;
await page.route('https://chatgpt.com/', route => route.fulfill({
  contentType: 'text/html', body: fixture.replace('DRAFT', draft)
}));
page.waitForTimeout = async () => {};
draft = '<p>Open <span style="display:block">https://example.test/old</span> then proceed</p>';
const saved = JSON.parse(await probe(page));
const initial = await page.locator('.ProseMirror').innerText();
const replaced = JSON.parse(await replace(page));
const final = await page.evaluate(() => {
  const editor = document.querySelector('.ProseMirror');
  return [editor.innerText, editor.textContent, sends];
});
const refused = [];
for (const multiline of [
  '<p>Open <br>https://example.test/old then proceed</p>',
  '<p>Open </p><p>https://example.test/old then proceed</p>'
]) {
  draft = multiline;
  const result = JSON.parse(await probe(page));
  refused.push([result.why, await page.evaluate(() => sends)]);
}
return [saved.why, saved.draft.text, initial, replaced.sent, final, refused];
""")
        self.assertEqual(results[:2], ["preserve composer draft", old])
        self.assertIn("\n", results[2])
        self.assertEqual(results[3], "clicked")
        self.assertIn("\n", results[4][0])
        self.assertEqual(results[4][1:], [new, 1])
        self.assertEqual(results[5], [["preserve composer draft", 0]] * 2)

    def test_visually_hidden_templates_do_not_count_as_notices(self):
        results = self.evaluate(chatgpt.COMMON_JS + """
await page.setContent(`
  <style>.sr-only {position:absolute;width:1px;height:1px;overflow:hidden;clip-path:inset(50%)}</style>
  <main><div>
    <form data-chatgpt-composer><div class="ProseMirror" contenteditable="true">verify the fixture</div></form>
    <span class="sr-only">Locked, opens access options</span>
    <div role="alert"><span class="sr-only">Usage limit reached</span></div>
    <div role="dialog" class="sr-only">Upgrade to continue</div>
  </div></main>`);
const hidden = await look();
await page.locator('[role=alert]').evaluate(e => e.append('Usage limit reached'));
const visible = await look();
return [hidden, visible].map(s => ({near: NOTICE.test(s.near), alerts: s.alerts, dialogs: s.dialogs}));
""")
        self.assertEqual(results, [{"near": False, "alerts": [], "dialogs": []},
                                   {"near": True, "alerts": ["Usage limit reached"], "dialogs": []}])


class EdgeCleanupTests(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.home = Path(directory)
        self.events = self.home / "events"
        self.tab = self.home / "opened-tab"
        self.state = self.home / ".local/state/edge-mcp"
        self.state.mkdir(parents=True)
        self.pending = self.state / "crew-attach-pending"
        self.pause = self.state / "crew-opens-paused"
        self.next_id = 0

    def start(self, **env):
        self.process = subprocess.Popen(
            [sys.executable, str(ROOT / "browser/edge_mcp_close_on_exit.py"),
             sys.executable, "-c", FAKE_MCP],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            env={**os.environ, "HOME": str(self.home), "EVENTS": str(self.events), **env},
        )
        self.addCleanup(self.finish, self.process)

    def finish(self, process):
        with process:
            process.stdin.close()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)

    def request(self, name, *, receive=True):
        self.next_id += 1
        request = {"jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
                   "params": {"name": name, "arguments": {}}}
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()
        if receive:
            return json.loads(self.process.stdout.readline())

    def test_explicit_close_and_eof_remove_one_owned_tab(self):
        self.start()
        self.assertIn("result", self.request("browser_navigate"))
        self.assertIn("result", self.request("browser_close"))
        self.process.stdin.close()
        self.assertEqual(self.process.wait(timeout=3), 0)
        self.assertEqual(self.events.read_text().splitlines(),
                         ["browser_run_code_unsafe", "browser_navigate", "close", "browser_close"])
        self.assertFalse(self.tab.exists())
        self.assertFalse(self.pending.exists())

    def test_eof_also_removes_the_claimed_tab(self):
        self.start()
        self.assertIn("result", self.request("browser_navigate"))
        self.process.stdin.close()
        self.assertEqual(self.process.wait(timeout=3), 0)
        self.assertEqual(self.events.read_text().splitlines()[-2:], ["close", "browser_close"])
        self.assertFalse(self.tab.exists())
        self.assertFalse(self.pending.exists())

    def test_failed_attach_blocks_cleanup_reopen_and_later_connections(self):
        for orphan in ("connect page", "about:blank"):
            with self.subTest(orphan=orphan):
                self.start(ATTACH_FAIL=orphan)
                self.assertIn("error", self.request("browser_navigate"))
                self.assertIn("error", self.request("browser_navigate"))
                close = self.request("browser_close")
                self.process.stdin.close()
                first_exit = self.process.wait(timeout=3)

                self.start()
                self.assertIn("pending", self.request("browser_navigate")["error"]["message"])
                self.process.stdin.close()
                self.assertEqual(self.process.wait(timeout=3), 0)
                self.assertIn("error", close)
                self.assertEqual(first_exit, 1)
                self.assertEqual(self.pending.stat().st_mode & 0o777, 0o600)
                self.assertEqual(self.events.read_text().splitlines(), ["browser_run_code_unsafe"])
                self.assertEqual(self.tab.read_text(), orphan)
                self.pending.unlink()
                self.events.unlink()

    def test_second_broker_cannot_open_while_first_owns_tab(self):
        self.start()
        first = self.process
        self.assertIn("result", self.request("browser_navigate"))
        self.start()
        self.assertIn("pending", self.request("browser_navigate")["error"]["message"])
        self.assertIn("result", self.request("browser_close"))
        self.assertTrue(self.tab.is_file())
        self.assertTrue(self.pending.is_file())
        self.process = first
        self.assertIn("result", self.request("browser_close"))
        self.assertFalse(self.tab.exists())
        self.assertFalse(self.pending.exists())

    def test_failed_close_keeps_the_pending_marker(self):
        self.start(CLOSE_FAIL="1")
        self.assertIn("result", self.request("browser_navigate"))
        self.assertIn("error", self.request("browser_close"))
        self.process.stdin.close()
        self.assertEqual(self.process.wait(timeout=3), 1)
        self.assertTrue(self.pending.is_file())
        self.assertTrue(self.tab.is_file())

    def test_pause_added_after_broker_start_refuses_before_attach(self):
        self.start()
        self.pause.touch()
        self.assertIn("paused", self.request("browser_navigate")["error"]["message"])
        self.assertIn("result", self.request("browser_close"))
        self.assertFalse(self.events.exists())
        self.assertFalse(self.pending.exists())
        self.assertTrue(self.pause.is_file())

    def test_recent_or_unknown_input_refuses_before_the_opener_runs(self):
        self.start(CREW_EDGE_INPUT_IDLE_CHECK="/usr/bin/false")
        result = self.request("browser_navigate")
        self.assertIn("requires confirmed owner input inactivity", result["error"]["message"])
        self.assertIn("result", self.request("browser_close"))
        self.process.stdin.close()
        self.assertEqual(self.process.wait(timeout=3), 0)
        self.assertFalse(self.events.exists())
        self.assertFalse(self.pending.exists())

    def test_ssh_hangup_during_attach_waits_and_releases_without_dispatch(self):
        self.start(CLAIM_DELAY="0.5")
        self.request("browser_navigate", receive=False)
        deadline = time.monotonic() + 2
        while not self.events.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertTrue(self.events.exists())
        self.process.send_signal(signal.SIGHUP)
        self.assertEqual(self.process.wait(timeout=3), 0)
        self.assertEqual(self.events.read_text().splitlines(),
                         ["browser_run_code_unsafe", "close", "browser_close"])
        self.assertFalse(self.pending.exists())

    def test_remote_browser_requires_an_explicit_destination(self):
        with patch.dict(os.environ, {"CREW_STATE": str(self.state)}, clear=True):
            with self.assertRaisesRegex(ValueError, "EDGE_HOST"):
                browser_transport.command("remote")

    def test_local_marker_stops_edge_transport_before_ssh(self):
        env = {"CREW_STATE": str(self.state), "CREW_BROWSER": "remote", "EDGE_HOST": "remote"}
        with patch.dict(os.environ, env):
            self.assertEqual(browser_transport.command()[0], "ssh")
            local_pause = self.state / "edge-opens-paused"
            local_pause.touch(mode=0o600)
            for browser in (None, "remote"):
                with self.assertRaisesRegex(ValueError, "opening paused"):
                    browser_transport.command(browser)
            self.assertEqual(browser_transport.command("local")[0], "node")
            self.assertEqual(browser_transport.command("local-extension")[-1], "--extension")
            with patch.object(chatgpt.subprocess, "Popen") as popen:
                result, error = chatgpt.session("", 0, "remote")
            popen.assert_not_called()
            self.assertIsNone(result)
            self.assertIn("opening paused", error)


class SendGuardTests(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(patch.object(chatgpt, "OUT", directory))
        self.enterContext(patch.object(chatgpt, "LOG", str(Path(directory) / "submissions.jsonl")))
        self.output = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.args = SimpleNamespace(message="fixture prompt", project="example-project", label="fixture",
                                    browser="local-extension", again=False)

    def test_interrupt_after_dispatch_blocks_the_same_prompt_even_with_again(self):
        def interrupted(*_, before_action, mode, **kwargs):
            before_action()
            raise KeyboardInterrupt

        with patch.object(chatgpt, "session", side_effect=interrupted) as session:
            with self.assertRaises(KeyboardInterrupt):
                chatgpt.submit(self.args)
            self.args.again = True
            self.assertEqual(chatgpt.submit(self.args), 1)
        self.assertEqual(session.call_count, 1)
        self.assertIn("unresolved send", self.output.getvalue())

    def test_attach_failure_does_not_reserve_a_prompt(self):
        with patch.object(chatgpt, "session", return_value=(None, chatgpt.PreSendFailure("cannot reach browser: fixture"))):
            self.assertEqual(chatgpt.submit(self.args), 1)
        self.assertIs(json.loads(self.output.getvalue())["sent"], False)
        self.assertFalse(chatgpt.pending_send("submit", self.args.message).exists())

    def test_confirmed_pre_send_refusal_releases_the_guard(self):
        def refused(*_, before_action, mode, **kwargs):
            before_action()
            return {"ok": False, "sent": False, "why": "fixture"}, None

        with patch.object(chatgpt, "session", side_effect=refused):
            self.assertEqual(chatgpt.submit(self.args), 1)
        self.assertIs(json.loads(self.output.getvalue())["sent"], False)
        self.assertFalse(chatgpt.pending_send("submit", self.args.message).exists())

    def test_missing_send_proof_does_not_release_the_guard(self):
        def unreadable(*_, before_action, mode, **kwargs):
            before_action()
            return {"ok": False, "why": "fixture"}, None

        with patch.object(chatgpt, "session", side_effect=unreadable):
            self.assertEqual(chatgpt.submit(self.args), 1)
        self.assertNotIn("sent", json.loads(self.output.getvalue()))
        self.assertTrue(chatgpt.pending_send("submit", self.args.message).exists())

    def test_project_send_records_verified_pro_selection(self):
        self.args.mode = "project"

        def sent(*_, before_action, **kwargs):
            before_action()
            return {
                "ok": True, "sent": "clicked", "url": ExampleProjectDraftTests.url,
                "selection": {"model": "Latest", "effort": "Pro"},
            }, None

        with patch.object(chatgpt, "session", side_effect=sent):
            self.assertEqual(chatgpt.submit(self.args), 0)
        row, = chatgpt.recorded()
        self.assertEqual((row["mode"], row["model"], row["thinking_level"]), ("project", "Latest", "Pro"))
        self.assertNotIn("meta_requested", row)

    def test_verified_research_send_uses_the_separate_counter(self):
        self.args.project = None
        self.args.mode = "xhigh"
        url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"

        def sent(code, *_, before_action, mode, **kwargs):
            self.assertIn('"mode": "xhigh"', code)
            self.assertIn("embedded prompts out of META.", code)
            before_action()
            return {
                "ok": True, "sent": "clicked", "url": url,
                "selection": {"model": "Latest", "effort": "Extra High"},
            }, None

        with patch.object(chatgpt, "session", side_effect=sent):
            self.assertEqual(chatgpt.submit(self.args), 0)
        row, = chatgpt.recorded()
        self.assertEqual((row["mode"], row["model"], row["thinking_level"]), ("xhigh", "Latest", "Extra High"))
        self.assertTrue(row["meta_requested"])
        chatgpt.record({"started": row["started"], "ok": True})
        chatgpt.record({"started": row["started"], "mode": "xhigh", "ok": False, "why": "uncertain"})
        chatgpt.record({"started": row["started"], "kind": "reply", "ok": True})
        board=cli(Path(chatgpt.OUT)/"counter-state","board",env={"CREW_CHATGPT_SUBMITTED":str(chatgpt.LOG)})
        self.assertEqual(board["provider_counts"]["chatgpt"], {"Pro": [1, 0], "xhigh": [1, 1]})

    def test_unverified_research_result_cannot_be_confirmed_or_retried(self):
        self.args.project = None
        self.args.mode = "xhigh"
        url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"

        def missing_selection(*_, before_action, mode, **kwargs):
            before_action()
            return {"ok": True, "sent": "clicked", "url": url}, None

        with patch.object(chatgpt, "session", side_effect=missing_selection) as session:
            self.assertEqual(chatgpt.submit(self.args), 1)
            self.args.again = True
            self.assertEqual(chatgpt.submit(self.args), 1)
        self.assertEqual(session.call_count, 1)
        row, = chatgpt.recorded()
        self.assertEqual((row["mode"], row["why"]), ("xhigh", "uncertain"))

    def test_reconcile_requires_stable_exact_user_message_and_records_one_send(self):
        self.args.project = None
        self.args.mode = "xhigh"
        self.args.url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"

        def uncertain(*_, before_action, mode, **kwargs):
            before_action()
            return {"ok": False, "sent": "clicked", "url": self.args.url}, None

        with patch.object(chatgpt, "session", side_effect=uncertain):
            self.assertEqual(chatgpt.submit(self.args), 1)
        pending = chatgpt.pending_send("submit", self.args.message)
        original, = chatgpt.recorded()
        first = {"submitted_user_id": "user-fixture", "reply_length": 15, "reply_tail": "Research answer",
                 "statuses": [], "turn_state": "complete", "stop": 0, "dialogs": [],
                 "research": {"id": "answer-fixture", "metaLine": None}}
        for other in (None, "different-id", "user-fixture"):
            response = {"ok": True, "first": first, "second": {**first, "submitted_user_id": other}}
            with patch.object(chatgpt, "session", return_value=(response, None)) as session:
                self.assertEqual(chatgpt.reconcile(self.args), int(other != "user-fixture"))
                self.assertNotIn("before_action", session.call_args.kwargs)
                self.assertIn(json.dumps(original["message"]), session.call_args.args[0])
            self.assertEqual(pending.exists(), other != "user-fixture")
        expected = {"ok": True, "url": self.args.url, "user_message_id": "user-fixture", "state": "stopped"}
        reply = json.loads(self.output.getvalue().splitlines()[-1])
        self.assertEqual({k: reply[k] for k in expected}, expected)
        self.assertTrue(reply["observed_at"])
        with patch.object(chatgpt, "session", return_value=({"ok": True, "first": first, "second": first}, None)) as session:
            self.assertEqual(chatgpt.reconcile(self.args), 0)
            self.assertEqual(chatgpt.submit(self.args), 1)
            session.assert_called_once()
        self.assertTrue(json.loads(self.output.getvalue().splitlines()[-1])["already_submitted"])
        first_row, recovered = chatgpt.recorded()
        self.assertEqual(first_row, original)
        self.assertTrue(recovered["ok"])
        board = cli(Path(chatgpt.OUT) / "counter-state", "board", env={"CREW_CHATGPT_SUBMITTED": chatgpt.LOG})
        self.assertEqual(board["provider_counts"]["chatgpt"]["xhigh"], [1, 0])

    def test_readback_uses_attempt_and_prompt_binding_before_navigation(self):
        self.args.project = None
        self.args.mode = "xhigh"
        self.args.launch = "command:fixture-owned"
        self.args.prompt_sha256 = "3" * 64
        owned_url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
        with patch.object(chatgpt, "session", return_value=({"ok": False, "sent": "clicked", "url": owned_url}, None)):
            self.assertEqual(chatgpt.submit(self.args), 1)
        probe = SimpleNamespace(launch=self.args.launch, label=self.args.label, mode="xhigh",
            url=None, message=None, browser=self.args.browser, prompt_sha256=self.args.prompt_sha256)
        with patch.object(chatgpt, "session") as browser:
            for field, value in (("launch", "command:fixture-other"), ("prompt_sha256", "f" * 64)):
                altered = SimpleNamespace(**(vars(probe) | {field: value}))
                self.assertEqual(chatgpt.reconcile(altered), 1)
            browser.assert_not_called()

        view = {"submitted_user_id": "user-owned", "reply_length": 0, "reply_tail": "",
                "statuses": [], "turn_state": "in_progress", "stop": 1, "dialogs": []}
        with patch.object(chatgpt, "session", return_value=({"ok": True, "first": view, "second": view}, None)) as browser:
            self.assertEqual(chatgpt.reconcile(probe), 0)
            self.assertIn(owned_url, browser.call_args.args[0])
        result = json.loads(self.output.getvalue().splitlines()[-1])
        self.assertEqual((result["url"], result["state"], result["prompt_sha256"]),
                         (owned_url, "working", self.args.prompt_sha256))

    def test_status_harvests_only_a_stable_complete_matching_research_turn(self):
        url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
        dispatch = {"ok": True, "mode": "xhigh", "model": "GPT-6 Thinking", "thinking_level": "Extra High",
                    "message": "Exact dispatched prompt.", "label": "fixture", "url": url, "meta_requested": True}
        chatgpt.record(dispatch)
        read = {"reply_length": 50, "reply_tail": "Final response.", "statuses": [], "stop": 0, "turn_state": "complete",
                "user": 1, "turns": 1, "composer": 1, "times": [], "title": "Fixture", "dialogs": [],
                "research": {"id": "first-answer", "metaLine": "META: Group similar tasks."}}
        checked = SimpleNamespace(url=url, browser="local", collect_meta=True)

        def status(first, second, *, ok=True):
            with patch.object(chatgpt, "session", return_value=({"ok": True, "first": first, "second": second}, None)):
                self.assertEqual(chatgpt.status(checked), 0 if ok else 1)
            return json.loads(self.output.getvalue().splitlines()[-1])

        result = status(read, read)
        self.assertEqual((result["research_complete"], result["meta_label"], result["meta"]),
                         (True, "fixture", "Group similar tasks."))
        for other in ({**read, "turn_state": "in_progress"}, {**read, "dialogs": ["Usage limit"]},
                      {**read, "research": None}, {**read, "research": {**read["research"], "id": "regenerated"}}):
            self.assertNotIn("meta", status(read, other, ok=not other["dialogs"]))
        checked.collect_meta = False
        self.assertNotIn("meta", status(read, read))

    def test_status_and_read_atomically_publish_a_completed_answer(self):
        url = "https://chatgpt.com/c/" + "b" * 32
        label = "answer-fixture"
        text = "# Answer\n\n" + "A complete reply. " * 60 + "End."
        view = {"reply_length": len(text), "reply_tail": text[-300:], "statuses": [], "stop": 0,
                "turn_state": "complete", "user": 1, "turns": 1, "composer": 1,
                "times": [], "title": "Fixture", "dialogs": []}
        root = Path(chatgpt.OUT)
        chatgpt.record({"url": url, "label": label, "mode": "xhigh"})
        args = SimpleNamespace(url=url, browser="local", out=None, raw=False)
        with patch.object(chatgpt, "STATE", root), patch.object(chatgpt, "session") as session:
            session.return_value = ({"ok": True, "first": view, "second": view,
                                     "answer": {"id": "answer-fixture", "text": text}}, None)
            self.assertEqual(chatgpt.status(args), 0)
            status = json.loads(self.output.getvalue().splitlines()[-1])
            answer = root / "chatgpt" / "runs" / label / "answer.md"
            self.assertEqual(Path(status["answer_path"]), answer)
            self.assertEqual(answer.read_text(), text + "\n")
            self.assertEqual(answer.stat().st_mode & 0o777, 0o600)
            self.assertEqual(list(answer.parent.iterdir()), [answer])

            args.out = root / "copy.md"
            self.assertEqual(chatgpt.read(args), 0)
            self.assertEqual(args.out.read_bytes(), answer.read_bytes())
            read = json.loads(self.output.getvalue().splitlines()[-1])
            self.assertNotIn("tail", read)
            self.assertNotIn(text, self.output.getvalue())

            session.return_value[0]["second"] = {**view, "turn_state": "in_progress"}
            session.return_value[0]["answer"]["text"] = "a new partial answer"
            self.assertEqual(chatgpt.status(args), 0)
            self.assertNotIn("answer_path", json.loads(self.output.getvalue().splitlines()[-1]))
            self.assertEqual(chatgpt.read(args), 1)
            self.assertEqual(answer.read_text(), text + "\n")

    def test_crew_read_resolves_core_before_the_recorded_label_and_supports_raw(self):
        crew = runpy.run_path(str(ROOT / "bin/crew-adapters"))["main"].__globals__
        label = "answer-fixture"
        url = "https://chatgpt.com/c/" + "c" * 32
        tracked_url = "https://chatgpt.com/c/" + "d" * 32
        answer = Path(chatgpt.OUT) / "answer.md"
        answer.write_text("Full fixture answer.\n")
        output = SimpleNamespace(buffer=io.BytesIO())
        with patch.object(crew["crew_callbacks"], "streams") as tracks, patch.dict(crew, {
            "chatgpt_records": Mock(return_value=[{"url": url, "label": label, "mode": "xhigh",
                "browser": "local-extension"}]),
            "chatgpt_check": Mock(return_value={"ok": True, "answer_path": str(answer)}),
        }):
            tracks.return_value = {label: {"url": tracked_url, "mode": "project", "browser": "remote"}}
            crew["cmd_chatgpt"](["read", label])
            self.assertEqual(crew["chatgpt_check"].call_args.args[0],
                             ["read", "--url", tracked_url, "--label", label, "--mode", "project"])
            crew["chatgpt_records"].assert_not_called()
            tracks.return_value = {}
            with patch.object(sys, "stdout", output):
                crew["cmd_chatgpt"](["read", label, "--out", str(answer), "--raw"])
            self.assertEqual(output.buffer.getvalue(), answer.read_bytes())
            self.assertEqual(crew["chatgpt_check"].call_args.args[0],
                             ["read", "--url", url, "--label", label, "--mode", "xhigh", "--out", str(answer)])

    def test_watch_emits_one_lead_wake_for_complete_exact_xhigh_only(self):
        with Resident(Path(chatgpt.OUT)/"watch-state") as core:
            crew=runpy.run_path(str(ROOT/"bin/crew-adapters"))["main"].__globals__
            url="https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
            stream={"url":url,"mode":"xhigh","state":"working","browser":"local","parent":"lead",
                    "tracking_id":"fixture-conversation"}
            complete={"ok":True,"state":"stopped","turn_state":"complete","url":url,
                      "research_complete":True,"meta_label":"fixture","meta":"Group similar tasks."}
            core.seed_streams({"fixture":stream})
            check=Mock()
            with patch.dict(crew,chatgpt_run=check,chatgpt_route=contextlib.nullcontext):
                for result in ({**complete,"turn_state":"in_progress"},{**complete,"notices":["Usage limit"]},
                               {**complete,"url":url+"f"},complete,complete):
                    check.return_value=result
                    crew["watch_streams"]([])
            message,=core.mail()
            self.assertEqual(message["from"],"chatgpt:fixture")
            self.assertEqual(message["sender_conversation"],"fixture-conversation")
            self.assertEqual(core.sql("SELECT delivery FROM mail WHERE id=?", (message["id"],)), [("admitted",)])
            self.assertEqual(check.call_args.args[0],["status","--url",url,"--label","fixture","--mode","xhigh","--collect-meta"])
            self.assertEqual(core.sql("SELECT count(*) FROM events WHERE kind='research_complete'")[0][0],1)


class TrackTests(unittest.TestCase):
    standalone = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
    project = "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcdef-example-project/c/0123456789abcdef0123"

    def setUp(self):
        state = self.enterContext(tempfile.TemporaryDirectory())
        self.core = self.enterContext(Resident(state))

    def test_track_defaults_by_url_and_accepts_explicit_mode(self):
        cases = [
            ("standalone", self.standalone, [], "xhigh"),
            ("example-project", self.project, [], "project"),
            ("project-research", self.project, ["--mode", "xhigh"], "xhigh"),
            ("standalone-project", self.standalone, ["--mode", "project"], "project"),
        ]
        for stream, url, args, expected in cases:
            with self.subTest(stream=stream):
                self.core.run("chatgpt", "track", stream, "--url", url, "--browser", "local-extension",
                              *args, json_output=False)
                row = self.core.streams()[stream]
                self.assertEqual((row["url"], row["mode"], row["state"]), (url, expected, "working"))
                self.core.run("done", "--from", f"chatgpt:{stream}", "disposable completion")
        result = self.core.run("chatgpt", "track", "invalid-mode", "--url", self.standalone,
                               "--mode", "unrecognized", ok=False)
        self.assertIn("invalid choice", result.stderr)
        self.assertNotIn("invalid-mode", self.core.streams())

    def test_example_project_submit_receipt_confirms_the_owned_launch(self):
        admitted = self.core.callback("stream-begin", {
            "name": "example-project", "mode": "project", "browser": "local-extension",
            "prompt": "fixture.md", "prompt_sha256": "f" * 64, "parent": "lead",
        })
        launch = admitted["launch"]
        self.assertTrue(self.core.callback("stream-dispatch", {"launch": launch})["permit"])
        response = self.core.callback("stream-result", {
            "launch": launch, "result": {"ok": True, "url": self.project, "sent": "clicked"},
        })
        row = self.core.streams()["example-project"]
        self.assertEqual((row["url"], row["state"], row["hold"]), (self.project, "working", False))
        self.assertEqual(response["state"], "working")
        self.assertNotIn("launch_pending", row)
        self.assertEqual(self.core.meta(f"stream-launch:{launch}")["stage"], "confirmed")

    def test_reconcile_settles_only_the_bound_launch_and_preserves_original_callbacks(self):
        raw = b"Review this fixture.\n"
        prompt = self.core.state / "research.md"
        prompt.write_bytes(raw)
        fingerprint = hashlib.sha256(raw).hexdigest()
        admitted = self.core.callback("stream-begin", {
            "name": "research", "mode": "xhigh", "browser": "local-extension",
            "prompt": str(prompt), "prompt_sha256": fingerprint, "parent": "lead",
        })
        launch = admitted["launch"]
        self.assertTrue(self.core.callback("stream-dispatch", {"launch": launch})["permit"])
        result = {"launch": launch, "result": {"ok": False, "url": self.standalone, "why": "uncertain"}}
        original = self.core.callback("stream-result", result)
        self.assertEqual(original["stage"], "uncertain")
        inbox_fence = {"state": "claimed", "mail_id": "unrelated"}
        self.core.seed_meta("mail-output:unrelated", inbox_fence)
        readback = {"url": self.standalone, "user_message_id": "user-fixture", "state": "stopped"}
        callback = {"name": "research", "launch": launch, "prompt_sha256": fingerprint, "readback": readback}
        for invalid in ({**callback, "prompt_sha256": "f" * 64},
                        {**callback, "readback": {**readback, "url": self.project}},
                        {**callback, "readback": {**readback, "user_message_id": "user!"}}):
            refusal = self.core.run("_callback", "stream-reconcile", input=json.dumps(invalid), ok=False)
            self.assertNotEqual(refusal.returncode, 0)
            self.assertEqual(json.loads(refusal.stdout)["reason"], "stream_readback_binding")
            self.assertEqual(self.core.streams()["research"]["state"], "unconfirmed")

        crew = runpy.run_path(str(ROOT / "bin/crew-adapters"))["main"].__globals__
        output = io.StringIO()
        with patch.dict(crew, chatgpt_check=Mock(return_value={"ok": True, "prompt_sha256": fingerprint, **readback})), \
             contextlib.redirect_stdout(output):
            crew["cmd_chatgpt"](["reconcile", "research"])
            crew["chatgpt_check"].assert_called_once_with(
                ["reconcile", "--launch", launch, "--label", "research", "--mode", "xhigh",
                 "--url", self.standalone, "--prompt-sha256", fingerprint],
                timeout=430, browser="local-extension")
        self.assertEqual(json.loads(output.getvalue())["outcome"], "stream_reconciled")
        row = self.core.streams()["research"]
        self.assertEqual((row["state"], row["hold"]), ("stopped", True))
        self.assertNotIn("launch_pending", row)
        self.assertEqual(self.core.meta("mail-output:unrelated"), inbox_fence)
        attempt = self.core.meta(f"stream-launch:{launch}")
        self.assertEqual((attempt["stage"], attempt["readback"]), ("confirmed", readback))
        self.assertFalse(self.core.callback("stream-dispatch", {"launch": launch})["permit"])
        self.core.run("chatgpt", "track", "research", "--url", self.project, "--mode", "xhigh", json_output=False)
        retracked = self.core.streams()["research"]
        self.assertEqual(retracked["url"], self.project)
        replay = self.core.callback("stream-result", result)
        self.assertNotEqual(replay["request_id"], original["request_id"])
        self.assertEqual({k: v for k, v in replay.items() if k != "request_id"},
                         {k: v for k, v in original.items() if k != "request_id"})
        self.assertEqual(self.core.callback("stream-reconcile", callback)["outcome"], "stream_reconciled")
        self.assertEqual(self.core.streams()["research"], retracked)

    def test_watcher_recovers_owned_attempt_with_missing_prompt_and_no_core_url(self):
        fingerprint = "b" * 64
        admitted = self.core.callback("stream-begin", {
            "name": "owned", "mode": "xhigh", "browser": "local-extension",
            "prompt": str(self.core.state / "missing.md"), "prompt_sha256": fingerprint, "parent": "lead",
        })
        launch = admitted["launch"]
        self.assertTrue(self.core.callback("stream-dispatch", {"launch": launch})["permit"])
        uncertain = {"launch": launch, "result": {"ok": False, "why": "response missing"}}
        original = self.core.callback("stream-result", uncertain)
        self.assertIsNone(self.core.streams()["owned"].get("url"))
        # Start the real Core scheduler with the normal worker and a synthetic
        # browser response. No fixture has a live profile, URL or native receipt.
        adapter = self.core.state / "fixture-adapter"
        (adapter / "bin").mkdir(parents=True)
        script = adapter / "bin/crew_maintenance.py"
        script.write_text(f"""import json, os, runpy, sys
from pathlib import Path
if sys.argv[1] == "watch:owned":
    loader = runpy.run_path
    maintenance = loader({str(ROOT / 'bin/crew_maintenance.py')!r})
    def load_adapter(path):
        loaded = loader({str(ROOT / 'bin/crew-adapters')!r})
        namespace = loaded["main"].__globals__
        def browser(args, *, timeout, browser):
            witness = Path(os.environ["CREW_STATE"]) / "probe-witness.json"
            witness.write_text(json.dumps([args, timeout, browser]))
            return {{"ok": True, "url": {self.standalone!r}, "user_message_id": "owned-fixture",
                "state": "working", "observed_at": namespace["now"](), "prompt_sha256": {fingerprint!r}}}
        namespace["chatgpt_check"] = browser
        return loaded
    runpy.run_path = load_adapter
    maintenance["main"]()
""")
        self.core.stop()
        self.core.config.write_text(json.dumps({"version": 1, "sessions": [], "units": [],
            "automation": {"enabled": True, "workspace_open": True,
                "adapter_root": str(adapter), "storage_pool": str(self.core.state)}}))
        self.core.start()
        self.core.wait(lambda: self.core.streams()["owned"]["state"] == "working")
        witness = json.loads((self.core.state / "probe-witness.json").read_text())
        self.assertEqual(witness, [
            ["reconcile", "--launch", launch, "--label", "owned", "--mode", "xhigh", "--prompt-sha256", fingerprint],
            430, "local-extension"])
        row = self.core.streams()["owned"]
        self.assertEqual((row["url"], row["state"], row["hold"]), (self.standalone, "working", True))
        self.assertEqual(self.core.run("status")["xhigh"]["occupied"], 1)
        self.assertEqual(self.core.callback("stream-result", uncertain)["stage"], original["stage"])
        self.assertFalse(self.core.callback("stream-dispatch", {"launch": launch})["permit"])

    def test_submit_distinguishes_verified_and_suspect_working_blockers(self):
        self.core.seed_meta("snapshot:capacity.json", {"xhigh": 1})
        self.core.seed_streams({
            "live-fixture": {"mode": "xhigh", "url": self.standalone, "state": "working",
                "liveness": {"url": self.standalone, "until_ms": int(time.time() * 1000) + 60_000}},
            "stale-fixture": {"mode": "xhigh", "url": self.project, "state": "working",
                "liveness": {"url": self.project, "until_ms": 1}},
        })
        crew = runpy.run_path(str(ROOT / "bin/crew-adapters"))["main"].__globals__
        prompt = self.core.state / "research.md"
        prompt.write_text("Synthetic research prompt.")
        output = io.StringIO()
        with patch.dict(crew, chatgpt_route=lambda *_args, **_kwargs: contextlib.nullcontext(),
                        chatgpt_run=Mock()), contextlib.redirect_stdout(output):
            self.assertEqual(crew["cmd_chatgpt"](["submit", "another", "--mode", "xhigh", "--prompt", str(prompt)]), 1)
            crew["chatgpt_run"].assert_not_called()
        result = json.loads(output.getvalue())
        self.assertEqual(
            [(entry["name"], entry["reason"]) for entry in result["blockers"]],
            [("live-fixture", "verified_live"), ("stale-fixture", "suspect_working")],
        )
        self.assertIn("live-fixture (provider confirmed a running turn)", result["why"])



class WatchResumeTests(unittest.TestCase):
    def setUp(self):
        state = self.enterContext(tempfile.TemporaryDirectory())
        self.core=self.enterContext(Resident(state))
        self.crew=runpy.run_path(str(ROOT/"bin/crew-adapters"))["main"].__globals__
        self.old_url = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
        self.new_url = self.old_url[:-1] + "2"
        self.persist({"state": "stopped", "last_check": "stopped", "last_check_complete": True, "url": self.old_url, "browser": "local-extension", "prompt": "prompt.md"})
        self.watch = lambda: self.crew["watch_streams"]([])
        self.transport = self.enterContext(patch.object(browser_runtime, "automation_extension"))
        self.transport.side_effect = lambda **_: contextlib.nullcontext()
        self.run_browser = Mock()
        self.enterContext(patch.dict(self.crew, chatgpt_run=self.run_browser))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def persist(self, record):
        self.core.seed_streams({"fixture":record})

    def read(self):
        return self.core.streams()["fixture"]

    def test_stale_research_does_not_use_capacity_and_accepts_late_proof(self):
        self.persist({"state":"working","mode":"xhigh","hold":True,"url":self.old_url,
                      "browser":"local-extension","parent":"lead","started":self.crew["now"]()})
        self.core.sql("CREATE TRIGGER stop_alarm BEFORE INSERT ON mail BEGIN SELECT RAISE(ABORT,'owned interruption'); END",write=True)
        stale={**self.read(),"started":"2020-01-01T00:00:00Z"}
        self.core.sql("UPDATE streams SET row=? WHERE name='fixture'",(json.dumps(stale),),write=True)
        self.core.wait(lambda:'storage' in (self.core.state/"fixture-core.log").read_text())
        self.assertNotIn("suspect_at",self.read().get("research_watch",{}))
        self.assertEqual(self.core.run("status")["xhigh"]["occupied"],0)
        self.core.sql("DROP TRIGGER stop_alarm",write=True)
        self.core.wait(lambda:len(self.core.mail())==1)
        self.assertEqual(self.core.run("status")["xhigh"]["occupied"],0)
        with self.core.stopped():pass
        self.assertEqual(len(self.core.mail()),1)
        self.run_browser.assert_not_called()
        page={"ok":True,"url":self.old_url,"state":"stopped","turn_state":"complete"}
        self.core.callback("stream-observe",{"name":"fixture","observation":page})
        self.assertEqual(self.read()["state"],"working")
        self.core.callback("stream-observe",{"name":"fixture","observation":{**page,"research_complete":True}})
        self.assertEqual(self.read()["state"],"stopped")
        self.assertEqual(self.core.run("status")["xhigh"]["occupied"],0)

    def test_reopened_watcher_adopts_exact_already_sent_continuation(self):
        self.run_browser.side_effect = [
            {"ok": True, "url": self.old_url, "state": "stopped", "turn_state": "complete"},
            {"ok": False, "already_submitted": True, "url": self.new_url},
        ]
        self.watch()
        self.assertEqual([call.kwargs["writer"] for call in self.transport.call_args_list], [False, True])
        self.assertEqual([call.args[0][0] for call in self.run_browser.call_args_list], ["status", "submit"])
        submit = self.run_browser.call_args.args[0]
        message = submit[submit.index("--message") + 1]
        self.assertIn("Continue the task in prompt.md", message)
        self.assertIn(".crew-progress.md", message)
        for prompt in (message, (ROOT / "charters/chatgpt.md").read_text()):
            self.assertNotIn("crew inbox", prompt)
        record = self.read()
        self.assertIn(record["tracking_id"], message)
        self.assertEqual((record["url"], record["state"], record["continuations"], [row["url"] for row in record["history"]]),
                         (self.new_url, "working", 1, [self.old_url]))

    def test_unresolved_send_stays_parked_across_watcher_runs(self):
        self.run_browser.side_effect = [{"ok": True, "url": self.old_url, "state": "stopped", "turn_state": "complete"},
                                        {"ok": False, "why": "uncertain"}]
        self.run_browser.side_effect = [
            *self.run_browser.side_effect,
            {"ok": False, "why": "no matching saved conversation"},
        ]
        self.watch()
        self.watch()
        self.assertEqual([call.args[0][0] for call in self.run_browser.call_args_list],
                         ["status", "submit", "reconcile"])
        self.assertEqual(self.read()["state"], "unconfirmed")

    def test_stale_working_page_does_not_stop_or_submit(self):
        self.persist({**self.read(), "state": "working", "started": "2026-01-01T10:00:00Z"})
        self.run_browser.return_value = {"ok": True, "url": self.old_url, "state": "working",
                                         "turn_state": "in_progress", "stop_button": True, "changing": False}
        self.watch()
        self.assertEqual([call.args[0][0] for call in self.run_browser.call_args_list], ["status"])
        self.assertNotIn("continuation_request", self.read())
        self.assertEqual(self.core.mail(), [])

    def test_unknown_status_with_recent_work_only_updates_readback(self):
        self.persist({**self.read(), "state": "working", "started": self.crew["now"](),
                      "beat": "2026-01-01T10:00:00Z"})
        current = self.read()
        self.run_browser.return_value = {"ok": False, "why": "browser unavailable"}
        import crew_stream_worker
        crew_stream_worker.step("fixture",current,self.crew)
        self.assertEqual([call.args[0][0] for call in self.run_browser.call_args_list], ["status"])
        self.assertEqual((self.read()["state"], self.read()["last_check"]), ("working", "unknown"))

    def test_stale_unknown_repeats_reads_without_replacement(self):
        self.persist({**self.read(), "state": "unknown", "started": "2026-01-01T10:00:00Z"})
        self.run_browser.return_value = {"ok": False, "why": "status unavailable"}
        self.watch()
        self.watch()
        self.assertEqual([call.args[0][0] for call in self.run_browser.call_args_list], ["status", "status"])
        self.assertEqual(self.read()["last_check"], "unknown")
        self.assertNotIn("continuation_request", self.read())
        self.assertEqual(self.core.mail(), [])

    def test_stale_extension_unavailable_does_not_reserve_continuation(self):
        self.persist({**self.read(), "state": "working", "started": "2026-01-01T10:00:00Z"})
        self.transport.side_effect = OSError("extension unavailable")
        self.watch()
        self.run_browser.assert_not_called()
        self.assertEqual((self.read()["state"], self.read()["browser"]), ("working", "local-extension"))
        self.assertNotIn("continuation_request", self.read())
        self.assertEqual(self.core.mail(), [])

    def test_stale_extension_on_operator_hold_cannot_continue(self):
        self.persist({**self.read(), "state": "working", "started": "2026-01-01T10:00:00Z", "hold": True})
        self.transport.side_effect = OSError("extension unavailable")
        self.watch()
        self.transport.assert_called_once_with(allow_recent_input=False, writer=False)
        self.run_browser.assert_not_called()
        self.assertTrue(self.read()["hold"])
        self.assertEqual(self.read()["last_check"], "unknown")
        self.assertNotIn("continuation_request", self.read())


class PlainStatusTests(unittest.TestCase):
    def setUp(self):
        base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.multiple(browser_runtime, READY=base / "ready.json",
                                         LOGIN=base / "login-mode", PROFILE=base / "profile"))
        self.enterContext(patch.object(browser_runtime, "browser_ready", return_value=None))
        self.enterContext(patch.object(browser_runtime, "enabled_channel", return_value="chrome-beta"))
        self.output = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        browser_runtime.LOGIN.write_text("chrome-beta\n")
        browser_runtime.READY.write_text(json.dumps({
            "channel": "chrome-beta", "display": ":42", "cdp_port": None, "cdp_path": None,
        }))

    def test_ready_plain_desktop_reports_up(self):
        with patch.object(browser_runtime, "novnc_ready", return_value=True):
            self.assertEqual(browser_runtime.command(["status"]), 0)
        self.assertIn("plain mode, debugging port off", self.output.getvalue())

    def test_stale_record_with_no_desktop_reports_down(self):
        with patch.object(browser_runtime, "novnc_ready", return_value=False):
            self.assertEqual(browser_runtime.command(["status"]), 1)
        self.assertIn("down", self.output.getvalue())


class AutomaticBrowserTests(unittest.TestCase):
    def test_browser_dir_override_uses_the_same_lifecycle_unit_across_state_roots(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        env = {**os.environ, "HOME": str(root)}

        def settings(state, browser_dir=""):
            result = subprocess.check_output(
                [sys.executable, "-c", "import browser_runtime as runtime; print(runtime.BASE); print(runtime.UNIT)"],
                cwd=ROOT / "bin", text=True,
                env={**env, "CREW_STATE": str(state), "CREW_BROWSER_DIR": browser_dir},
            )
            base, unit = result.splitlines()
            return Path(base), unit

        original = root / ".local/state/crew"
        isolated = root / "isolated"
        default = settings(original)
        fallback = settings(isolated)
        self.assertEqual(default[0], original / "browser")
        self.assertEqual(fallback[0], isolated / "browser")
        self.assertNotEqual(default[1], fallback[1])
        self.assertEqual(settings(isolated, str(default[0])), default)
        self.assertEqual(settings(original, str(fallback[0])), fallback)

    def test_pairing_reports_the_running_plain_channel(self):
        with patch.object(browser_pair, "plain_browser_record", return_value={"channel": "auto"}):
            with self.assertRaisesRegex(RuntimeError, "plain browser is using auto; pairing requires Chrome Beta"):
                browser_pair.plain_chrome()

    def test_denied_system_unit_stop_preserves_browser_state(self):
        base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        enabled = base / "enabled"
        ready = base / "ready.json"
        login = base / "login-mode"
        enabled.write_text("auto\n")
        ready.write_text("running\n")
        unit = browser_runtime.UNIT

        def run(argv, **kwargs):
            statuses = {
                ("systemctl", "--user", "is-active", "--quiet", unit): (1, "no user bus"),
                ("systemctl", "is-active", "--quiet", unit): (0, ""),
                ("sudo", "-n", "systemctl", "stop", unit): (1, "stop permission denied"),
            }
            status, error = statuses.get(tuple(argv), (1, "unexpected privileged command"))
            return subprocess.CompletedProcess(argv, status, "", error)

        with patch.multiple(browser_runtime, BASE=base, ENABLED=enabled, READY=ready, LOGIN=login), \
                patch.object(browser_runtime.subprocess, "run", side_effect=run), \
                patch.object(browser_runtime, "wait_until", side_effect=RuntimeError("unexpected wait")), \
                patch.object(browser_runtime, "launch_unit") as launch:
            for command in (["login"], ["stop"]):
                with self.subTest(command=command):
                    with self.assertRaisesRegex(RuntimeError, "stop permission denied"):
                        browser_runtime.command(command)
                    self.assertFalse(login.exists())
                    self.assertEqual(enabled.read_text(), "auto\n")
                    self.assertEqual(ready.read_text(), "running\n")
            launch.assert_not_called()

    def test_transient_unit_can_finish_collecting_after_mode_switch(self):
        with patch.object(browser_runtime, "binary"), patch.object(browser_runtime.socket, "socket"), \
                patch.object(browser_runtime, "user_manager_available", return_value=True), \
                patch.object(browser_runtime.time, "sleep"), patch.object(browser_runtime, "systemd", side_effect=[
                    RuntimeError("Failed to start transient service unit: Unit was already loaded or has a fragment file."),
                    None,
                ]) as systemd:
            browser_runtime.launch_unit("chrome-beta")
        self.assertEqual(len(systemd.call_args_list), 2)
        self.assertEqual(systemd.call_args_list[0], systemd.call_args_list[1])
        self.assertIn(f"--setenv=CREW_BROWSER_DIR={browser_runtime.BASE}", systemd.call_args.args)

    def test_transports_only_change_with_all_leases_released(self):
        base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        with patch.multiple(browser_runtime, BASE=base, INSTANCE=None), \
                patch.object(browser_runtime, "browser_ready", return_value={"channel": "chrome-beta"}), \
                patch("browser_tabs.CDP"), patch("browser_tabs.records", return_value=[{"target": "active"}]), \
                patch("browser_extension.window_leases", return_value=[]) as windows:
            with self.assertRaisesRegex(RuntimeError, "active or retained tabs"), browser_runtime.mode_change():
                self.fail("active CDP targets allowed a browser mode change")
            windows.return_value = [{"window": 10}]
            with self.assertRaisesRegex(RuntimeError, "active or retained extension"), browser_runtime.mode_change():
                self.fail("retained extension windows allowed a browser mode change")


class LifecycleLockTests(unittest.TestCase):
    def setUp(self):
        base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.lock_path = base / "lifecycle.lock"
        token = base / "extension-token"
        token.touch()
        self.holder = self.enterContext(self.lock_path.open("a"))
        fcntl.flock(self.holder, fcntl.LOCK_EX)
        launcher = self.enterContext(socket.socket(socket.AF_UNIX))
        endpoint = base / "extension-launch.sock"
        launcher.bind(str(endpoint))
        self.enterContext(patch.multiple(browser_runtime, BASE=base, PAIRING_TOKEN=token,
                                         EXTENSION_SOCKET=endpoint))
        self.enterContext(patch.object(browser_runtime, "enabled_channel", return_value="chrome-beta"))
        self.enterContext(patch.object(browser_runtime, "plain_browser_record", return_value={"channel": "chrome-beta"}))
        self.enterContext(patch.object(browser_runtime, "check_desktop_idle", return_value="a" * 32))

    def test_send_waits_for_preflight_and_releases_lifecycle_before_dispatch(self):
        def release(_):
            fcntl.flock(self.holder, fcntl.LOCK_UN)

        with patch.object(browser_runtime.time, "sleep", side_effect=release) as sleep:
            with browser_runtime.automation_extension(allow_recent_input=True, writer=True):
                fcntl.flock(self.holder, fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(self.holder, fcntl.LOCK_UN)
            sleep.assert_called_once()
        fcntl.flock(self.holder, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_send_timeout_is_a_positive_pre_send_refusal_and_status_skips_the_wait(self):
        crew = runpy.run_path(str(ROOT / "bin/crew-adapters"))["main"].__globals__
        with patch.object(browser_runtime.time, "sleep") as sleep:
            skipped = crew["chatgpt_check"](["status"], timeout=1, browser="local-extension")
            self.assertTrue(skipped["skipped"])
            sleep.assert_not_called()
        with patch.object(browser_runtime, "EXTENSION_LOCK_SECONDS", 0.15), \
                patch.object(subprocess, "run") as browser_command:
            started = time.monotonic()
            with self.assertRaisesRegex(browser_runtime.LockTimeout, "timed out waiting for crew browser lifecycle.lock"):
                with crew["chatgpt_route"]("local-extension", writer=True):
                    self.fail("a writer cannot proceed after its lifecycle deadline")
            elapsed = time.monotonic() - started
            browser_command.assert_not_called()
        self.assertGreaterEqual(elapsed, 0.15)
        self.assertLess(elapsed, 2)


if __name__ == "__main__":
    unittest.main()
