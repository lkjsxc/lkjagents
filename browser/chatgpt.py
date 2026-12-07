#!/usr/bin/env python3
"""Start and check ChatGPT conversations in the local crew browser or remote Edge example-project (see README.md).

  chatgpt.py submit --project example-project --message "<text>" [--label <stream>] [--again]
  chatgpt.py submit --mode xhigh [--project <research project>] --message "<text>" [--label <stream>]
  chatgpt.py status --url <conversation url recorded by submit>
  chatgpt.py read --url <conversation url> [--label <stream>] [--out <path>] [--raw]
  chatgpt.py reconcile --launch <attempt> --label <stream> --mode project|xhigh
  chatgpt.py reply --url <recorded url> --message "<one line>" [--label <stream>]
      posts into that conversation only when its turn has ended ({"ok":true,"busy":true} otherwise)

Each command is one short browser session in a background tab and closes that tab at the end.
submit sends at most once: a verified pre-send refusal is {"ok":false,"sent":false,"why":...},
every doubt after it is {"ok":false,"why":"uncertain","url":...}. It never retries by itself.
Engineering verifies Pro in example-project. The xhigh mode verifies the Thinking model and effort in a research composer."""
import argparse, datetime, fcntl, hashlib, json, os, queue, re, signal, subprocess, sys, tempfile, threading, time

from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
from browser_runtime import STATE, LockBusy, locked
from browser_transport import CHATGPT_BROWSERS, REMOTE_CLEANUP_TIMEOUT, command, select
from chatgpt_records import LOG, read_records, recorded as read_submissions
from crew_private import artifact_dir, read_bytes, sync_directory, write_artifact
from provider_meta import TERMINAL_PARAGRAPH, closing_request, original, plain

OUT = os.path.join(os.environ.get("CREW_STATE", os.path.expanduser("~/.local/state/crew")), "browser-output")
STANDALONE_CONV = re.compile(r"^https://chatgpt\.com/c/[0-9a-f-]{20,}$")
PROJECT_CONV = re.compile(r"^https://chatgpt\.com/g/g-p-[0-9a-f]{32}[^/]*/c/[0-9a-f-]{20,}$")
CONV = re.compile(r"^https://chatgpt\.com/(?:g/(g-p-[0-9a-f]{32})[^/]*/)?c/([0-9a-f-]{20,})$")
XHIGH = re.compile(r"extra[ -]+high|x[ -]?high|極高", re.I)
XHIGH_MODELS = ("Latest", "GPT-6.2", "GPT-6")
LOAD_BACKOFF_SECONDS = 30 * 60
LOAD_LIMIT_WHY = "the provider is temporarily limiting conversation loading"
LOAD_LIMIT_JS = r"""
  const loadLimit = {ok: false, load_limited: true, why: """ + json.dumps(LOAD_LIMIT_WHY) + r"""};
"""

VISIBLE_TEXT_JS = r"""(root, limit, excluded = null, excludedSelector = null) => {
  const parts = [];
  let length = 0;
  const walk = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  for (let n = walk.nextNode(); n && length < limit; n = walk.nextNode()) {
    const el = n.parentElement;
    if (!el || excluded?.contains(el) || el.closest('.sr-only') ||
        (excludedSelector && el.closest(excludedSelector)) ||
        (el.checkVisibility && !el.checkVisibility({visibilityProperty: true, opacityProperty: true}))) continue;
    const text = n.textContent.trim();
    if (text) {
      parts.push(text);
      length += text.length + 1;
    }
  }
  return parts.join(' ').slice(0, limit);
}"""

# Reporting is independent of the existing NOTICE send guard. Never use
# authored messages, the editable draft, or the model picker's button caption
# as evidence that a provider limit names Pro.
NOTICE_TEXTS_JS = r"""(visibleText) => {
  const authored = '[data-response-body], .markdown, [data-user-message-bubble], [data-message-author-role="user"], [contenteditable=true], .sr-only';
  const excluded = authored + ', button, [role=button]';
  const lastTurn = [...document.querySelectorAll('main [data-talvt-turn-state]')].at(-1);
  const hint = /上限|制限|リセット|利用でき|使用でき|アップグレード|確認が必要|しばらくしてから|limit|quota|reset|unavailable|not (?:currently )?available|isn['’]t available|can(?:not|['’]t) (?:use|access)|利用不可|使用不可|too many|try again|upgrade|verify|verification/i;
  const seen = new Set();
  const add = (text, explicit = false) => {
    if (text && (explicit || hint.test(text))) seen.add(text);
  };
  const ed = document.querySelector('form[data-chatgpt-composer] div.ProseMirror[contenteditable=true]');
  const form = ed?.closest('form');
  // Keep independently exposed banners separate; a reset for an image
  // alert must not be attributed to a neighboring Pro alert.
  if (form) {
    const nearExcluded = excluded + ', [data-talvt-turn-state], [data-message-author-role=assistant], [role=dialog], [role=alertdialog], [role=alert], [role=status]';
    for (const root of [form, ...[...(form.parentElement?.children || [])].filter(e => e !== form)])
      add(visibleText(root, 1200, ed, nearExcluded));
  }
  for (const el of document.querySelectorAll('[role=dialog], [role=alertdialog], [role=alert], [role=status]')) {
    const turn = el.closest('[data-talvt-turn-state]');
    if ((turn && turn !== lastTurn) || el.closest(authored) || el.querySelector(authored) ||
        (el.checkVisibility && !el.checkVisibility({visibilityProperty:true, opacityProperty:true}))) continue;
    add(visibleText(el, 1200, null, excluded), el.getAttribute('role') !== 'status');
  }
  return [...seen].slice(0, 12);
}"""

COMPOSER_TEXT_JS = r"""(editor) => {
  const rendered = (editor.innerText || '').replace(/\n+$/, '');
  const paragraph = editor.firstElementChild;
  const children = [...editor.childNodes];
  // Multiline insertion uses sibling P/DIV blocks. innerText adds a second
  // layout newline around an empty DIV; the editor's block model has one.
  if (children.length > 1 && children.some(n => n.nodeType === Node.ELEMENT_NODE && /^(P|DIV)$/.test(n.tagName)) &&
      children.every(n => n.nodeType === Node.TEXT_NODE || (n.nodeType === Node.ELEMENT_NODE && /^(P|DIV)$/.test(n.tagName)))) {
    const inline = n => n.nodeType === Node.TEXT_NODE ? n.textContent :
      n.tagName === 'BR' ? (n.classList.contains('ProseMirror-trailingBreak') ? '' : '\n') :
      [...n.childNodes].map(inline).join('');
    return children.map(n => n.nodeType === Node.ELEMENT_NODE && n.childNodes.length === 1 && n.firstChild.nodeName === 'BR' ? '' : inline(n))
      .join('\n').replace(/\n+$/, '');
  }
  // ChatGPT's inline URL widget can add a layout newline to innerText.
  // A real line break is retained as text, a BR, or a separate block.
  if (!rendered.includes('\n') || editor.childNodes.length !== 1 ||
      paragraph?.tagName !== 'P' || paragraph.querySelector('br')) return rendered;
  const source = paragraph.textContent;
  return rendered.replace(/\n/g, '') === source ? source : rendered;
}"""

# Everything the page is asked is targeted: the project's row in the sidebar, the composer's form,
# dialogs and alerts. Reconciliation separately reads the exact project conversation list.
COMMON_JS = r"""
  const sleep = (ms) => page.waitForTimeout(ms);
  const look = () => page.evaluate(() => {
    const visibleText = """ + VISIBLE_TEXT_JS + r""";
    const o = {url: location.href, title: document.title.slice(0, 80)};
    o.h1 = [...document.querySelectorAll('main h1')].map(e => (e.textContent || '').trim().slice(0, 80));
    const eds = [...document.querySelectorAll('form[data-chatgpt-composer] div.ProseMirror[contenteditable=true]')];
    o.editors = eds.length;
    if (eds.length === 1) {
      const form = eds[0].closest('form');
      o.text = (""" + COMPOSER_TEXT_JS + r""")(eds[0]);
      o.buttons = [...form.querySelectorAll('button')].map(b => ({aria: b.getAttribute('aria-label'), testid: b.getAttribute('data-testid'), type: b.getAttribute('type'), text: (b.textContent || '').trim().slice(0, 40), disabled: b.disabled}));
      // The composer's own text is not a notice: a prompt that says "verify" or "limit" refused itself (2026-11-22).
      o.near = visibleText(form.parentElement || form, 400, eds[0]);
    }
    o.dialogs = [...document.querySelectorAll('[role=dialog], [role=alertdialog]')].map(e => visibleText(e, 300)).filter(t => t);
    o.alerts = [...document.querySelectorAll('[role=alert]')].map(e => visibleText(e, 300)).filter(t => t);
    o.login = [...document.querySelectorAll('button, a')].filter(e => /^(log in|sign up|ログイン|サインアップ|新規登録)/i.test((e.textContent || '').trim())).length;
    o.notice_texts = (""" + NOTICE_TEXTS_JS + r""")(visibleText);
    return o;
  }).then(rememberNotices);
  // Keep transient evidence through hydration retries and terminal refusals.
  const rememberNotices = snapshot => {
    if (!snapshot || !/^https:\/\/chatgpt\.com(?:\/|$)/.test(snapshot.url)) return snapshot;
    if (typeof out === 'undefined') return snapshot;
    if (typeof P !== 'undefined' && P.url) {
      const identity = u => (u.match(/^https:\/\/chatgpt\.com\/(?:g\/(g-p-[0-9a-f]{32})[^\/]*\/)?c\/([0-9a-f-]{20,})$/) || []).slice(1).join('/');
      if (!identity(P.url) || identity(P.url) !== identity(snapshot.url)) return snapshot;
    } else if (typeof P !== 'undefined' && P.project && typeof projectUrl !== 'undefined') {
      const project = u => (u.match(/^https:\/\/chatgpt\.com\/g\/(g-p-[0-9a-f]{32})[^\/]*\//) || [])[1];
      if (!project(projectUrl) || project(projectUrl) !== project(snapshot.url)) return snapshot;
    }
    for (const text of snapshot.notice_texts || []) {
      if (!text) continue;
      out.notice_texts ??= [];
      if (out.notice_texts.length < 12 && !out.notice_texts.some(n => n.text === text))
        out.notice_texts.push({text, observed_at: new Date().toISOString()});
    }
    return snapshot;
  };
  const ED = 'form[data-chatgpt-composer] div.ProseMirror[contenteditable=true]';
  const inspectDraft = (saved, text, url) => {
    if (saved && (saved.url !== url || (text !== '' && text !== saved.text)))
      return {ok: false, why: 'composer changed since the draft backup'};
    if (!saved && text !== '') return {ok: false, why: 'preserve composer draft', draft: {url, text}};
    return null;
  };
  const clearDraft = async (url, expected) => {
    const cleared = await page.evaluate(([url, sel, expected]) => {
      const editors = document.querySelectorAll(sel);
      if (location.href !== url || editors.length !== 1 || (""" + COMPOSER_TEXT_JS + r""")(editors[0]) !== expected) return false;
      // Editing commands reach the composer in a hidden tab.
      editors[0].focus();
      document.execCommand('selectAll');
      return document.execCommand('delete');
    }, [url, ED, expected]);
    if (!cleared) return false;
    await sleep(1500);
    const state = await look();
    return state.url === url && state.editors === 1 && state.text === '';
  };
  const NOTICE = /上限|制限に達|limit|upgrade|アップグレード|quota|too many|しばらくしてから|verify|確認が必要/i;
  const SEND = /送信|send/i, STOP = /停止|stop/i;
"""

FIND_JS = r"""(name, click) => {
  if (location.hostname !== 'chatgpt.com') return {left: location.hostname};
  const leaves = [...document.querySelectorAll('span, div, a')].filter(e => e.children.length === 0 && !e.closest('main') && (e.textContent || '').trim() === name);
  const btns = [];
  for (const leaf of leaves) {
    const row = leaf.closest('[role=button], li, a');
    if (!row) continue;
    for (const b of row.querySelectorAll('button[aria-label]')) {
      const a = b.getAttribute('aria-label');
      if (a.includes(name) && /新しいチャット|new chat/i.test(a) && !btns.includes(b)) btns.push(b);
    }
  }
  if (click && btns.length === 1) btns[0].click();
  return {rows: btns.length, leaves: leaves.length};
}"""

READ_JS = (r"""(stopSrc, researchPrompt, submissionPrompt, collectAnswer = false, latestSubmission = false, launchSubmission = false, expandLaunchAt = null) => {
  const STOP = new RegExp(stopSrc, 'i');
  const vis = (e) => e.checkVisibility ? e.checkVisibility({visibilityProperty: true, opacityProperty: true}) : true;
  const visibleText = """ + VISIBLE_TEXT_JS + r""";
  const markdown = __MARKDOWN__;
  const o = {url: location.href, title: document.title.slice(0, 80)};
  const form = document.querySelector('form[data-chatgpt-composer]');
  o.composer = document.querySelectorAll('form[data-chatgpt-composer] div.ProseMirror[contenteditable=true]').length;
  o.stop = form ? [...form.querySelectorAll('button')].filter(b => STOP.test(b.getAttribute('aria-label') || '') || b.getAttribute('data-testid') === 'stop-button').length : 0;
  const turns = [...document.querySelectorAll('main [data-talvt-turn-state]')];
  o.turns = turns.length;
  const author = '[data-message-author-role="user"]', bubble = '[data-user-message-bubble]';
  const users = [...new Set([...document.querySelectorAll('main ' + author + ', main ' + bubble)]
    .map(e => e.closest(author) || e.querySelector(author) || e))];
  const user = latestSubmission ? users.at(-1) : launchSubmission ? users[0] : users.length === 1 ? users[0] : null;
  const userId = e => {
    const unit = e?.closest('[data-chatgpt-search-unit-key][data-chatgpt-search-message-ids]');
    const id = e?.getAttribute('data-message-id') || unit?.getAttribute('data-chatgpt-search-message-ids');
    return /^[A-Za-z0-9_-]{1,128}$/.test(id || '') ? id : null;
  };
  o.latest_user_id = userId(users.at(-1));
  const userBody = e => e.matches(bubble) ? e : e.querySelector(bubble) || e;
  const foldSelector = 'button[type="button"][aria-expanded][data-thread-find-skip="true"][data-markdown-copy="exclude"]';
  const userFolds = body => body.matches(bubble) ? [...body.querySelectorAll(foldSelector)] : [];
  const fullyShown = folds => !folds.length || (folds.length === 1 && folds[0].getAttribute('aria-expanded') === 'true');
  const userError = '[data-message-status="error"], [data-testid*="error"]';
  const userUnreadable = userError + ', [aria-busy="true"]';
  const readableUser = e => !!e && vis(e) && vis(userBody(e)) &&
    !e.closest(userError + ', .sr-only') && !e.matches('[aria-busy="true"]') &&
    !userBody(e).querySelector(userUnreadable) && !userBody(e).matches(userUnreadable) &&
    (e.matches(bubble) || e.querySelectorAll(bubble).length <= 1);
  const firstMarker = users[0]?.closest('[data-testid^="conversation-turn-"]')?.getAttribute('data-testid');
  const firstIndex = firstMarker?.match(/^conversation-turn-([0-9]+)$/)?.[1];
  // Zero- and one-based launch ordinals have both been supported. A known
  // later ordinal cannot prove the first turn when earlier history is absent.
  // An absent ordinal is not positive evidence; the exact launch/address/ID
  // checks still apply.
  const firstIsLaunch = firstIndex === undefined || Number(firstIndex) <= 1;
  const literalRoot = (body, fold) => {
    // The literal pre-wrap bubble retains source whitespace, unlike a
    // rendered Markdown paragraph. Walk only an unambiguous wrapper chain;
    // never select a convenient descendant while dropping sibling content.
    const neutral = e => /^(DIV|SPAN|BDI)$/.test(e.tagName);
    let root = body;
    if (!neutral(root)) return null;
    while (!/^(pre|pre-wrap|break-spaces)$/.test(getComputedStyle(root).whiteSpace)) {
      const children = [...root.children].filter(e => e !== fold);
      if (children.length !== 1 ||
          [...root.childNodes].some(n => n.nodeType === Node.TEXT_NODE && n.textContent.trim())) return null;
      root = children[0];
      if (!neutral(root) || !vis(root)) return null;
    }
    return root;
  };
  const literalText = root => {
    // Only literal text/inline wrappers and verbatim links are a lossless
    // representation. Do not flatten semantic markup or block boundaries.
    let unsupported = false, unreadable = false;
    const read = parent => [...parent.childNodes].map(n => {
      if (n.nodeType === Node.TEXT_NODE) return n.textContent;
      if (n.nodeType !== Node.ELEMENT_NODE) return '';
      const display = getComputedStyle(n).display;
      if (!vis(n)) { unreadable = true; return ''; }
      if (n.tagName === 'BR') return '\n';
      if (n.tagName === 'WBR') return '';
      const inline = /^inline(?:-|$)/.test(display);
      if (!inline || !/^(SPAN|DIV|BDI|A)$/.test(n.tagName)) {
        unsupported = true;
        return '';
      }
      const text = read(n);
      if (n.tagName === 'A') {
        const href = n.getAttribute('href');
        if (!href || !/^https?:\/\//i.test(href) || (text !== href && text !== n.href))
          unsupported = true;
      }
      return text;
    }).join('');
    const text = read(root);
    return {text, unsupported, unreadable};
  };
  const userMatches = (e, prompt) => {
    const body = userBody(e);
    const folds = userFolds(body);
    if (!fullyShown(folds)) return false;
    // Direction is inherited independently of search-result ownership. The
    // old closest('[dir="auto"]') test could exclude every inner text unit,
    // and joining units with newlines invented separators between inline
    // fragments. Read the entire bubble instead of treating search targets
    // as paragraphs (or dropping non-target siblings).
    const units = [...body.querySelectorAll('[data-search-result-target] [dir="auto"], [data-search-result-target][dir="auto"]')];
    if (units.some(unit => !vis(unit))) return false;
    const root = literalRoot(body, folds[0]);
    if (root) {
      const raw = literalText(root);
      if (raw.unreadable) return false;
      if (!raw.unsupported) return raw.text === prompt;
    }
    // Reconstruct only the formatting witnessed in the complete bubble.
    // Link destinations and code delimiters must survive the comparison.
    for (const [bullet, strong, emphasis] of [['-', '**', '*'], ['*', '**', '*'], ['+', '**', '*'], ['-', '__', '_']]) {
      for (const paragraph of ['\n\n', '\n']) {
        if (markdown(body, {prompt: true, bullet, paragraph, strong, emphasis}) === prompt) return true;
      }
    }
    return false;
  };
  o.user = users.length;
  const last = turns[turns.length - 1];
  o.turn_state = last ? last.getAttribute('data-talvt-turn-state') : null;
  // A new user bubble can hydrate before its assistant turn. The preceding
  // completed answer never proves that this newly posted turn has ended.
  if (last && users.some(u => !last.contains(u) &&
      (last.compareDocumentPosition(u) & Node.DOCUMENT_POSITION_FOLLOWING))) o.turn_state = null;
  const refusal = '[data-testid*="refusal"], [data-testid*="error"], [data-message-status="error"], [aria-busy="true"]';
  const bodySelector = '[data-response-body], [data-message-author-role="assistant"].markdown, [data-message-author-role="assistant"] .markdown';
  const bodies = last ? [...last.querySelectorAll(bodySelector)].filter(e =>
    vis(e) && !e.parentElement.closest(bodySelector) && !e.closest(bubble + ', ' + author) &&
    !e.closest(refusal) && !e.querySelector(refusal)) : [];
  const answerBody = bodies.length === 1 &&
    !users.some(u => (u.compareDocumentPosition(bodies[0]) & Node.DOCUMENT_POSITION_PRECEDING)) ? bodies[0] : null;
  const answerId = answerBody?.getAttribute('data-response-body') ||
    answerBody?.closest('[data-message-author-role="assistant"]')?.getAttribute('data-message-id');
  let reply = '';
  if (last) {
    reply = last.innerText || '';
    for (const e of users.filter(u => last.contains(u))) reply = reply.replace((userBody(e).innerText || '').trim(), '');
    for (const h of last.querySelectorAll('.sr-only')) for (const t of [(h.textContent || '').trim(), (h.innerText || '').trim()]) if (t) reply = reply.replace(t, '');
    reply = (answerBody?.innerText ?? reply).replace(/\n{2,}/g, '\n').trim();
  }
  o.reply_length = reply.length;
  o.reply_tail = reply.slice(-300);
  o.statuses = [...new Set([...document.querySelectorAll('main [role=status]')].map(e => (e.textContent || '').trim().slice(0, 120)).map(t => t.length % 2 === 0 && t.slice(0, t.length / 2) === t.slice(t.length / 2) ? t.slice(0, t.length / 2) : t).filter(t => t))];
  o.times = [...document.querySelectorAll('main time')].map(t => t.getAttribute('datetime') || t.textContent).slice(-1);
  o.dialogs = [...document.querySelectorAll('[role=dialog], [role=alertdialog], [role=alert]')].map(e => visibleText(e, 300)).filter(t => t);
  o.notice_texts = (""" + NOTICE_TEXTS_JS + r""")(visibleText);
  o.login = [...document.querySelectorAll('button, a')].filter(e => /^(log in|sign up|ログイン|サインアップ|新規登録)/i.test((e.textContent || '').trim())).length;
  const main = document.querySelector('main');
  o.load_error = !o.user && !o.turns && !main?.querySelector('[data-response-body], [data-message-author-role="assistant"]') &&
    /Unable to load/i.test(main?.innerText || '');
  o.load_limited = !o.user && !o.turns && !main?.querySelector('[data-response-body], [data-message-author-role="assistant"]') &&
    /A temporary limit is preventing this chat from loading\. Try again later\./i.test(main?.innerText || '');
  if (o.load_limited) o.notice_texts.push((main.innerText.match(/A temporary limit is preventing this chat from loading\. Try again later\./i) || [])[0]);
  if (launchSubmission || expandLaunchAt) {
    o.first_user_id = userId(user);
    o.first_user_index = firstIndex === undefined ? null : Number(firstIndex);
    const readable = firstIsLaunch && readableUser(user);
    const folds = readable ? userFolds(userBody(user)) : [];
    o.first_user_readable = readable && fullyShown(folds);
    // The saved bubble may mount only a prefix of a long prompt. Expand the
    // display control on the known conversation and read the full turn on a
    // later sample, even when the visible prefix happens to match.
    if (expandLaunchAt && o.first_user_id && !o.login && readable && folds.length === 1) {
      const identity = url => url.match(/^https:\/\/chatgpt\.com\/(?:g\/(g-p-[0-9a-f]{32})[^\/]*\/)?c\/([0-9a-f-]{20,})$/)?.slice(1).join('/');
      const [fold] = folds;
      if (identity(o.url) && identity(o.url) === identity(expandLaunchAt) &&
          fold.getAttribute('aria-expanded') === 'false' && vis(fold) && !fold.disabled) {
        fold.click();
        o.expanded_user_prompt = true;
      }
    }
  }
  if (submissionPrompt && !o.login && readableUser(user) &&
      (latestSubmission || firstIsLaunch) &&
      o.first_user_readable !== false && userMatches(user, submissionPrompt)) {
    o.submitted_user_match = true;
    const id = userId(user);
    if (id) o.submitted_user_id = id;
  }
  // Recovery is provider UI, never a quoted phrase in a prompt or answer.
  // A prior turn's banner says nothing about the latest turn.
  const authored = author + ', ' + bubble + ', [data-response-body], .markdown, form[data-chatgpt-composer]';
  const scope = last || document.querySelector('main');
  const notices = [...(scope?.querySelectorAll('div, p, span, [role=status], [role=alert]') || []),
    ...document.querySelectorAll('main [role=status], main [role=alert]')];
  const recovery = /^(?:Connection interrupted\.?\s*)?Waiting for the complete answer\.?$/i;
  o.recovering = notices.some(e => {
    const turn = e.closest('[data-talvt-turn-state]');
    const assistant = e.closest('[data-message-author-role="assistant"]');
    const status = e.closest('[role=status], [role=alert]');
    return (!turn || turn === last) && (!assistant || (status && assistant.contains(status))) &&
      vis(e) && !e.closest(authored + ', .sr-only') && !e.querySelector(authored) &&
      recovery.test(visibleText(e, 160).replace(/\s+/g, ' ').trim());
  });
  const settled = o.turn_state === 'complete' && !o.stop && !o.recovering && !o.dialogs.length && !o.login;
  if (settled && answerBody && /^[A-Za-z0-9_-]{1,128}$/.test(answerId || '')) {
    if (collectAnswer) {
      const text = markdown(answerBody).trim();
      if (text) o.answer = {id: answerId, text};
    }
    if (researchPrompt && readableUser(user) && firstIsLaunch &&
        userMatches(user, researchPrompt)) {
      o.research = {id: answerId, metaLine: (__TERMINAL_PARAGRAPH__)(answerBody)};
    }
  }
  return o;
}""").replace("__TERMINAL_PARAGRAPH__", TERMINAL_PARAGRAPH).replace(
    "__MARKDOWN__", Path(__file__).with_name("chatgpt_markdown.js").read_text(encoding="utf-8"))

PICKER_JS = r"""
  const pickerName = /^(Select ChatGPT model|ChatGPT のモデルを選択|ChatGPTモデルを選択|ChatGPT モデルを選択)$/;
  const picker = page.getByRole('button', {name: pickerName});
  const xhighModels = """ + json.dumps(XHIGH_MODELS) + r""";
  const xhighEffort = (text) => /^(?:(?:GPT-)?6(?:\.2)? )?(extra[ -]+high|x[ -]?high|極高)$/i
    .exec(text.replace(/\s+/g, ' '))?.[1];
  const openProCaption = (text) => ['Thinking effort 6 Pro', 'Thinking effort'].includes(text.replace(/\s+/g, ' '));
  const closedProCaption = (text) => text === '6 Pro';
  const pickerText = async (matches = () => true) => {
    let text = (await picker.innerText()).trim();
    // The caption settles after the power change or menu close.
    for (let sample = 0; sample < 8 && !matches(text); sample++) {
      await page.waitForTimeout(250);
      text = (await picker.innerText()).trim();
    }
    return text;
  };
  const togglePicker = () => picker.dispatchEvent('pointerdown', {button: 0, pointerType: 'mouse', bubbles: true}, {timeout: 2500});
  const openMenu = page.locator('[role=menu][data-state=open]');
  const closePicker = async () => {
    try {
      if (await picker.getAttribute('aria-expanded', {timeout: 2500}) === 'true') await togglePicker();
      await picker.and(page.locator('[aria-expanded=false]')).waitFor({state: 'attached', timeout: 2500});
      await openMenu.first().waitFor({state: 'detached', timeout: 2500});
      return await picker.getAttribute('aria-expanded', {timeout: 2500}) === 'false' && await openMenu.count() === 0;
    } catch {
      return false;
    }
  };
  const controls = async (refuse = () => null) => {
    const menu = openMenu;
    if (await menu.count() === 0) {
      // The pointer event can return before React mounts the menu.
      try {
        await menu.first().waitFor({state: 'attached', timeout: 2500});
      } catch {
        return refuse('expected one open model menu');
      }
    }
    const power = menu.getByRole('menuitem', {name: /^(Power|パワー)$/});
    const slider = menu.locator('[role=slider]');
    const status = menu.locator('[role=status][aria-live=polite]');
    if (await menu.count() !== 1) return refuse('expected one open model menu');
    if (await power.count() !== 1) return refuse('expected one Power item in the open model menu');
    if (await slider.count() !== 1) return refuse('expected one slider in the open model menu');
    if (await status.count() !== 1) return refuse('expected one polite status in the open model menu');
    const maximum = await slider.getAttribute('aria-valuemax');
    if (await slider.getAttribute('aria-valuemin') !== '0') return refuse('expected slider aria-valuemin=0');
    if (!['3', '4'].includes(maximum)) return refuse('expected slider aria-valuemax=3 or 4');
    const value = await slider.getAttribute('aria-valuenow');
    const position = Number(value);
    if (!/^[0-4]$/.test(value) || position > Number(maximum))
      return refuse('slider aria-valuenow is not an integer within its range');
    const active = menu.locator('[role=menuitemradio][aria-checked=true]');
    if (await active.count() !== 1) return refuse('expected one checked model');
    const model = await active.evaluate(e => {
      // ChatGPT keeps the checked radio mounted inside the collapsed model list.
      if (e.closest('.sr-only')) return '';
      const label = e.cloneNode(true);
      for (const hint of label.querySelectorAll('.sr-only')) hint.remove();
      return label.textContent.trim().replace(/\s+/g, ' ');
    });
    return {menu, power, slider, status, position, maximum: Number(maximum), model};
  };
  const moveSlider = async (state, target) => {
    while (state.position !== target) {
      const direction = state.position < target ? 1 : -1;
      const next = state.position + direction;
      await state.power.dispatchEvent('keydown', {key: direction === 1 ? 'ArrowRight' : 'ArrowLeft', bubbles: true});
      await state.slider.and(state.menu.locator('[aria-valuenow="' + next + '"]')).waitFor({state: 'attached', timeout: 4000});
      state.position = next;
    }
  };
  const selectEffort = async (mode, choose, remember = () => {}, report = () => {}) => {
    const pro = mode === 'project';
    const target = pro ? 4 : 3;
    const requested = pro ? 'Pro' : 'Extra High';
    // Pro and Medium share the medium attribute in the example-project composer.
    const code = pro ? 'medium' : 'max';
    const refuse = reason => { report(reason); return null; };
    const count = await picker.count();
    if (count === 0 && await page.getByRole('button', {name: pickerName, includeHidden: true}).count() === 1)
      return refuse('model picker is hidden from the accessibility tree');
    if (count !== 1) return refuse('expected one model picker');
    if (!await picker.isVisible()) return refuse('model picker is hidden');
    const label = await picker.getAttribute('aria-label');
    let state, announcement, caption, previousText, closed;
    try {
      if (choose && !pro) {
        // Restoration compares closed captions, not the transient open-menu hint.
        if (!await closePicker()) return refuse('picker did not close');
        // Keep recognized closed version/effort captions split over two lines,
        // but not a blank caption or a localized open-menu hint.
        const settled = text => text.length > 0 && !/^(?:Thinking effort|思考の深さ)(?:\s|$)/.test(text) &&
          (!/\n/.test(text) || !!xhighEffort(text) || /^(?:GPT-)?6(?:\.2)?\n(?:Low|Medium|High|Pro)$/i.test(text));
        previousText = await pickerText(settled);
        if (!settled(previousText)) return refuse('picker caption did not settle before selecting Extra High');
      }
      if (await picker.getAttribute('aria-expanded') === 'false') await togglePicker();
      state = await controls(refuse);
      if (!state) return null;
      if (!xhighModels.includes(state.model)) return refuse('checked model is outside the allowed model list');
      if (state.maximum < target) return refuse('slider has no Pro stop');
      if (choose && state.position !== target) {
        const previous = {
          model: state.model, position: state.position, maximum: state.maximum,
          code: await picker.getAttribute('data-selected-reasoning-effort'),
          text: previousText ?? (await picker.innerText()).trim(), announcement: (await state.status.innerText()).trim(),
        };
        remember(previous);
        try {
          await moveSlider(state, target);
        } catch {
          return refuse('slider did not move to ' + requested + ' at position ' + target);
        }
        state = await controls(refuse);
        if (!state) return null;
        if (state.model !== previous.model || state.maximum !== previous.maximum)
          return refuse('checked model or slider range changed while selecting ' + requested);
      }
      if (pro && state.position === target) {
        // The open-menu hint can hide the effort caption even when no slider
        // move occurred. The generic hint is not evidence of Pro: require the
        // independent slider, model, ordinal, closed caption and effort code.
        caption = openProCaption(await pickerText(openProCaption));
        const current = await controls(refuse);
        if (!current) return null;
        if (current.model !== state.model || current.maximum !== state.maximum)
          return refuse('checked model or slider range changed during Pro readback');
        state = current;
      }
      announcement = (await state.status.innerText()).trim();
    } finally {
      closed = await closePicker();
    }
    if (!closed) return refuse('picker did not close');
    const text = await pickerText(pro ? closedProCaption : text => !!xhighEffort(text));
    const effort = pro
      ? (caption && closedProCaption(text) ? 'Pro' : null)
      : xhighEffort(text);
    if (state.position !== target) return refuse('expected ' + requested + ' at slider position ' + target);
    if (!effort) return refuse('picker label does not show ' + (pro ? 'Pro' : 'Extra High (極高)'));
    const ordinal = effort + ', ' + (target + 1) + ' of ' + (state.maximum + 1) + '.';
    if (announcement !== ordinal && (pro || announcement !== effort))
      return refuse('polite status does not announce the picker label at position ' + target);
    if (await picker.getAttribute('data-selected-reasoning-effort') !== code)
      return refuse('expected picker data-selected-reasoning-effort=' + code);
    if (await picker.getAttribute('aria-expanded') !== 'false' || (pro && await openMenu.count() !== 0))
      return refuse('picker did not close');
    return {picker: label, model: state.model, effort, text, code};
  };
  const restoreXhigh = async (previous) => {
    if (await picker.count() !== 1) return false;
    let closed;
    try {
      if (await picker.getAttribute('aria-expanded') === 'false') await togglePicker();
      let state = await controls();
      if (!state || state.model !== previous.model || state.maximum !== previous.maximum) return false;
      if (state.position !== previous.position) {
        if (state.position !== 3) return false;
        try {
          await moveSlider(state, previous.position);
        } catch {
          return false;
        }
        state = await controls();
      }
      if (!state || state.model !== previous.model || state.maximum !== previous.maximum ||
          state.position !== previous.position || (await state.status.innerText()).trim() !== previous.announcement)
        return false;
    } finally {
      closed = await closePicker();
    }
    if (!closed) return false;
    const text = await pickerText(text => text === previous.text);
    return text === previous.text &&
      await picker.getAttribute('data-selected-reasoning-effort') === previous.code &&
      await picker.getAttribute('aria-expanded') === 'false';
  };
"""

# Saved conversations can initially serve an empty shell or a rendered load
# error, particularly in xhigh. Recovery is read-only and bounded to one retry.
# Neither that shell nor its Retry control is evidence of a completed turn.
SAVED_SUBMISSION_JS = LOAD_LIMIT_JS + r"""
  const loadConversation = async (url, read, sameAddress, ready) => {
    let snapshot = null;
    for (let navigation = 0; navigation < 2; navigation++) {
      let retried = false;
      if (navigation && snapshot?.load_error) {
        retried = await page.evaluate(url => {
          if (location.href !== url) return false;
          const main = document.querySelector('main');
          if (!main || main.querySelector('[data-user-message-bubble], [data-message-author-role], [data-talvt-turn-state], [data-response-body]') ||
              !/Unable to load/i.test(main.innerText || '')) return false;
          const buttons = [...main.querySelectorAll('button')].filter(e =>
            /^(Retry|Try again)$/i.test((e.textContent || '').trim()) && !e.disabled &&
            e.checkVisibility({visibilityProperty: true, opacityProperty: true}));
          if (buttons.length !== 1) return false;
          buttons[0].click();
          return true;
        }, url).catch(() => false);
      }
      if (!retried) {
        try {
          await page.goto(url, {waitUntil: 'domcontentloaded', timeout: 10000});
        } catch {
          continue;
        }
      }
      snapshot = null;
      let expanded = false;
      for (let i = 0; i < 25; i++) {
        await sleep(1000);
        snapshot = await read(expanded ? null : url).catch(() => null);
        if (snapshot && (!sameAddress(snapshot) || snapshot.login || snapshot.load_limited)) return snapshot;
        expanded ||= !!snapshot?.expanded_user_prompt;
        if (snapshot && ready(snapshot)) return snapshot;
        if (snapshot?.load_error && navigation === 0) break;
      }
    }
    return snapshot;
  };
  const loadSubmission = (url, read, sameAddress) =>
    loadConversation(url, read, sameAddress, snapshot => !!snapshot.submitted_user_id);
"""

SUBMIT_JS = r"""async (page, resume = null) => {
  const P = __PARAMS__;
  const out = resume?.out || {stage: 'open', sent: false};
""" + COMMON_JS + PICKER_JS + SAVED_SUBMISSION_JS + r"""
  let projectUrl = resume?.projectUrl || 'https://chatgpt.com/';
  const verifyPicker = P.mode === 'xhigh' || (P.mode === 'project' && P.project?.toLowerCase() === 'example-project');
  const requestedEffort = P.mode === 'xhigh' ? 'Extra High (極高)' : 'Pro';
  let previousPicker = resume?.previousPicker || null;
  const done = async (o) => {
    if (previousPicker) {
      try {
        if (page.url() !== projectUrl) {
          await page.goto(projectUrl, {waitUntil: 'domcontentloaded'});
          await picker.waitFor({timeout: 10000});
        }
        out.settings_restored = await restoreXhigh(previousPicker);
      } catch {
        out.settings_restored = false;
      }
    }
    return JSON.stringify(Object.assign(out, o));
  };
  const stopHere = async (why) => done({ok: false, why, snapshot: await look().catch(e => String(e))});
  const CONV = P.project
    ? /^https:\/\/chatgpt\.com\/g\/g-p-[0-9a-f]{32}[^\/]*\/c\/[0-9a-f-]{20,}$/
    : /^https:\/\/chatgpt\.com\/c\/[0-9a-f-]{20,}$/;
  const ownsLocator = url => CONV.test(url) && (!P.project || url.split('/')[4].slice(0, 36) === projectUrl.split('/')[4].slice(0, 36));
  const read = (expandLaunchAt = null) => page.evaluate(([src, prompt, address]) =>
    (%READ%)(src, null, prompt, false, false, false, address),
    [STOP.source, P.message, expandLaunchAt]).then(rememberNotices).catch(() => null);
  try {
    if (!resume) {
    // Open the standalone research composer, or the exact signed-in project.
    await page.goto('https://chatgpt.com/', {waitUntil: 'domcontentloaded'});
    if (P.project) {
      let f = null;
      for (let i = 0; i < 25; i++) {
        f = await page.evaluate(([n]) => (%FIND%)(n, false), [P.project]).catch(() => null);
        if (f && (f.left || f.rows === 1)) break;
        await sleep(1000);
      }
      if (!f) return await stopHere('page did not answer');
      if (f.left) return await stopHere('left chatgpt.com for ' + f.left + ' (login or verification?)');
      if (f.rows !== 1) {
        const s = await look();
        return done({ok: false, why: s.login ? 'not signed in' : (f.rows > 1 ? 'several projects named ' + P.project : 'project ' + P.project + ' not found in the sidebar'), snapshot: s});
      }
      out.stage = 'project';
      await page.evaluate(([n]) => (%FIND%)(n, true), [P.project]);
      const PROJ = /^https:\/\/chatgpt\.com\/g\/g-p-[0-9a-f]{32}[^\/]*\/project$/;
      for (let i = 0; i < 20 && !PROJ.test(page.url()); i++) await sleep(500);
      if (!PROJ.test(page.url())) return await stopHere('the project page did not open');
      projectUrl = page.url();
      out.project_url = projectUrl;
      // 2. Load the project page fresh: a hidden tab keeps the previous view's composer during the transition.
      await page.goto(projectUrl, {waitUntil: 'domcontentloaded'});
    }
    const correctComposer = (s) => s && s.url === projectUrl && s.editors === 1 &&
      (!P.project || (s.h1.length === 1 && s.h1[0] === P.project));
    let s = null;
    for (let i = 0; i < 25; i++) {
      s = await look().catch(() => null);
      if (correctComposer(s)) break;
      await sleep(1000);
    }
    if (!s) return await stopHere('project page did not answer');
    if (s.url !== projectUrl) return done({ok: false, why: 'project page moved to another address', snapshot: s});
    if (s.login) return done({ok: false, why: 'not signed in', snapshot: s});
    if (P.project && !(s.h1.length === 1 && s.h1[0] === P.project)) return done({ok: false, why: 'page heading is not exactly ' + P.project, snapshot: s});
    if (s.editors !== 1) return done({ok: false, why: 'composer missing (found ' + s.editors + ')', snapshot: s});
    if (s.dialogs.length) return done({ok: false, why: 'a dialog is open', snapshot: s});
    if (s.alerts.length) return done({ok: false, why: 'an alert is shown', snapshot: s});
    if (NOTICE.test(s.near)) return done({ok: false, why: 'a notice near the composer (limit, plan or verification)', snapshot: s});
    const conflict = inspectDraft(P.savedDraft, s.text, projectUrl);
    if (conflict) return done(conflict);
    out.defaults = s.buttons.filter(b => b.text).map(b => (b.aria || '') + ': ' + b.text);
    let pickerProblem;
    const reportPicker = reason => { pickerProblem = reason; };
    if (verifyPicker) {
      out.stage = 'model';
      out.selection = await selectEffort(P.mode, true, previous => {
        if (P.mode === 'xhigh') previousPicker = previous;
      }, reportPicker);
      if (!out.selection) return await stopHere('could not verify ' + requestedEffort + ': ' + pickerProblem);
      s = await look();
      if (s.url !== projectUrl || s.editors !== 1 || s.dialogs.length || s.alerts.length || NOTICE.test(s.near))
        return await stopHere('composer changed after model selection');
    }
    // 3. Type after the host has saved the exact text being replaced.
    out.stage = 'type';
    const changedDraft = inspectDraft(P.savedDraft, s.text, projectUrl);
    if (changedDraft) return done(changedDraft);
    if (s.text !== '' && !(await clearDraft(projectUrl, P.savedDraft.text)))
      return await stopHere('composer changed before clearing the saved draft');
    out.typed = await page.evaluate(([url, sel, message]) => {
      const editors = document.querySelectorAll(sel);
      if (location.href !== url || editors.length !== 1 || (""" + COMPOSER_TEXT_JS + r""")(editors[0]) !== '') return false;
      editors[0].focus();
      document.execCommand('insertText', false, message);
      return (""" + COMPOSER_TEXT_JS + r""")(editors[0]) === message;
    }, [projectUrl, ED, P.message]);
    if (!out.typed) return await stopHere('composer changed while typing');
    await sleep(3000);   // lets the page store the draft before the send clears it
    s = await look();
    if (s.text !== P.message) return done({ok: false, why: 'composer does not hold the message exactly (a draft may remain)', snapshot: s});
    if (s.url !== projectUrl || s.editors !== 1) return done({ok: false, why: 'page changed while typing', snapshot: s});
    if (s.dialogs.length || s.alerts.length || NOTICE.test(s.near)) return done({ok: false, why: 'a dialog or notice appeared after typing (a draft may remain)', snapshot: s});
    const sendable = s.buttons.filter(b => b.type === 'submit' && !b.disabled && (SEND.test(b.aria || '') || b.testid === 'send-button'));
    if (sendable.length !== 1) return done({ok: false, why: 'send control not found (a draft may remain)', snapshot: s});
    if (verifyPicker) {
      const verified = await selectEffort(P.mode, false, undefined, reportPicker);
      if (!verified) return await stopHere('could not reverify ' + requestedEffort + ' before sending: ' + pickerProblem);
      if (verified.model !== out.selection.model) return await stopHere('checked model changed before sending');
    }
    // 4. Send, once.
    out.stage = 'send';
    out.sent = 'unknown';
    const clicked = await page.evaluate(([sel, m, selection, url]) => {
      const ed = document.querySelectorAll(sel);
      if (location.href !== url || ed.length !== 1 || (""" + COMPOSER_TEXT_JS + r""")(ed[0]) !== m) return 'composer changed';
      if (selection) {
        const pickers = [...document.querySelectorAll('button[aria-label]')].filter(e =>
          e.checkVisibility() && e.getAttribute('aria-label') === selection.picker);
        if (pickers.length !== 1 || pickers[0].getAttribute('aria-expanded') !== 'false' ||
            pickers[0].getAttribute('data-selected-reasoning-effort') !== selection.code ||
            pickers[0].innerText.trim() !== selection.text) return 'thinking level changed';
      }
      const b = [...ed[0].closest('form').querySelectorAll('button[type=submit]')].filter(b => !b.disabled);
      if (b.length !== 1) return 'send control changed';
      b[0].click();
      return 'clicked';
    }, [ED, P.message, out.selection || null, projectUrl]);
    if (clicked !== 'clicked') { out.sent = false; return await stopHere(clicked + ' just before sending (a draft may remain)'); }
    out.sent = 'clicked';
    out.clicked_at = new Date().toISOString();
    // Return the locator to the host before any saved-turn readback, reload,
    // composer cleanup or model restoration. Even a URL without a mounted
    // user bubble is valuable; it is not confirmation of the send.
    for (let i = 0; i <= 45; i++) {
      const url = page.url();
      if (ownsLocator(url)) {
        out.url = url;
        return JSON.stringify({checkpoint: {out, projectUrl, previousPicker}});
      }
      // Only read the page when no locator is available. Preserve the
      // provider load-limit backoff even if navigation has not happened.
      const w = await read();
      const observed = page.url();
      if (ownsLocator(observed)) {
        out.url = observed;
        return JSON.stringify({checkpoint: {out, projectUrl, previousPicker}});
      }
      if (w?.load_limited) return done({...loadLimit, why: 'uncertain'});
      if (i < 45) await sleep(1000);
    }
    return done({ok: false, why: 'uncertain'});
    }
    // The host has durably recorded the locator before resuming this lease.
    // Reload and prove the exact saved turn, never click Send again.
    const confirmed = saved => {
      out.seen_at = new Date().toISOString();
      if (!saved.dialogs.length) {
        if (saved.stop || saved.turn_state === 'in_progress') out.activity = 'working';
        else if (saved.turn_state === 'complete') out.activity = 'stopped';
      }
    };
    if (out.url) {
      // Pro and Extra High both prove the saved turn. Optimistic IDs can be
      // absent or replaced during hydration; neither that nor a stale draft
      // says whether the single click reached the provider.
      const ids = u => (u.match(/^https:\/\/chatgpt\.com\/(?:g\/(g-p-[0-9a-f]{32})[^\/]*\/)?c\/([0-9a-f-]{20,})$/) || []).slice(1).join('/');
      const sameAddress = s => !!ids(s.url) && ids(s.url) === ids(out.url);
      const first = await loadSubmission(out.url, read, sameAddress);
      if (first?.load_limited) return done({...loadLimit, why: 'uncertain'});
      if (first && sameAddress(first) && !first.login && first.submitted_user_id) {
        await sleep(6000);
        const second = await read();
        if (second?.load_limited) return done({...loadLimit, why: 'uncertain'});
        if (second && sameAddress(second) && !second.login &&
            second.submitted_user_id === first.submitted_user_id) {
          out.url = second.url;
          out.user_message_id = second.submitted_user_id;
          confirmed(second);
        }
      }
    }
    if (out.seen_at) {
      // Leave no draft of the sent message in the project's composer.
      try {
        await page.goto(projectUrl, {waitUntil: 'domcontentloaded'});
        let d = null;
        for (let i = 0; i < 20; i++) { await sleep(1000); d = await look().catch(() => null); if (d && d.url === projectUrl && d.editors === 1) break; }
        await sleep(2000);
        d = await look();
        if (d.url === projectUrl && d.editors === 1 && d.text === P.message) { out.draft_left = !(await clearDraft(projectUrl, P.message)); await sleep(3000); }
        else out.draft_left = false;
      } catch (e) { out.draft_left = 'unknown'; }
      return done({ok: true});
    }
    return done({ok: false, why: 'uncertain'});
  } catch (e) {
    return done({ok: false, why: out.sent ? 'uncertain' : 'error', error: String(e).slice(0, 400), url: out.url || page.url()});
  }
}"""

DISCOVER_JS = r"""async (page) => {
  const P = __PARAMS__;
  const sleep = ms => page.waitForTimeout(ms);
  const deadline = Date.now() + 240000;
  const finish = o => JSON.stringify(o);
  const projectKey = u => (u.match(/^https:\/\/chatgpt\.com\/g\/(g-p-[0-9a-f]{32})[^/]*\/project$/) || [])[1];
  const standalone = !P.project;
  const key = u => (u.match(standalone
    ? /^https:\/\/chatgpt\.com\/c\/([0-9a-f-]{20,})$/
    : /^https:\/\/chatgpt\.com\/g\/(g-p-[0-9a-f]{32})[^/]*\/c\/([0-9a-f-]{20,})$/) || []).slice(1).join('/');
""" + SAVED_SUBMISSION_JS + r"""
  const matches = [];
  const uncertain = (why, extra = {}) => finish({ok: false, why, uncertain: true,
    matches: matches.map(m => m.url), ...extra});
  try {
    let projectUrl = P.projectUrl;
    let project = null, query = null;
    if (standalone) {
      // Search is candidate enumeration, never proof. Use a unique crew
      // probe marker when present; otherwise use the delimited stream name.
      const markers = [...new Set(P.submissionPrompt.match(/\bxhigh-probe-[a-z0-9_-]+\b/g) || [])];
      query = markers.length === 1 ? markers[0] :
        P.submissionPrompt.match(/^You are (?:crew member )?(chatgpt:[a-z][a-z0-9_-]{0,31})(?=[.\s])/)?.[1];
      if (!query) return uncertain('the standalone launch has no searchable crew identity');
      await page.goto('https://chatgpt.com/', {waitUntil: 'domcontentloaded', timeout: 15000});
      const search = page.locator('[data-testid="search-chats-button"]').or(
        page.getByRole('button', {name: /^(Search chats|Search conversations|チャットを検索|チャットの検索)$/i}));
      try {
        await search.first().waitFor({state: 'visible', timeout: 15000});
        if (await search.count() !== 1) return uncertain('the exact conversation search could not be located');
        await search.click();
      } catch {
        return uncertain('the exact conversation search could not be located');
      }
      const dialog = page.getByRole('dialog');
      const input = dialog.locator('input:not([type=hidden])');
      try {
        await input.first().waitFor({state: 'visible', timeout: 10000});
        if (await dialog.count() !== 1 || await input.count() !== 1)
          return uncertain('the conversation search input is ambiguous');
        await input.fill(query);
      } catch {
        return uncertain('the conversation search input could not be read');
      }
    } else {
    if (!projectKey(projectUrl || '')) {
      await page.goto('https://chatgpt.com/', {waitUntil: 'domcontentloaded', timeout: 15000});
      let found;
      for (let i = 0; i < 25; i++) {
        found = await page.evaluate(n => (%FIND%)(n, false), P.project);
        if (found.left || found.rows === 1) break;
        await sleep(1000);
      }
      if (!found || found.left || found.rows !== 1) return uncertain('the exact project could not be located');
      // This existing sidebar control only navigates to the project. No editor
      // or Send control is touched anywhere in discovery.
      await page.evaluate(n => (%FIND%)(n, true), P.project);
      for (let i = 0; i < 20 && !projectKey(page.url()); i++) await sleep(500);
      projectUrl = page.url();
    }
    project = projectKey(projectUrl || '');
    if (!project) return uncertain('the exact project page did not open');
    await page.goto(projectUrl, {waitUntil: 'domcontentloaded', timeout: 15000});
    let ready = false;
    for (let i = 0; i < 25; i++) {
      ready = await page.evaluate(name => {
        const headings = [...document.querySelectorAll('main h1')];
        return headings.length === 1 && headings[0].textContent.trim() === name;
      }, P.project);
      if (ready) break;
      await sleep(1000);
    }
    if (!ready) return uncertain('the project heading could not be confirmed');
    }
    const listed = new Map();
    // DOM-only pagination has no server total. Traverse each viewport and
    // require ten quiet one-second observations at the end. This bounded
    // witness does not establish that arbitrarily delayed future rows cannot
    // appear; any observed loading or further pagination keeps it unsettled.
    const quietSamples = 10;
    let stable = 0, complete = false;
    for (let i = 0; i < 80 && Date.now() < deadline; i++) {
      const view = await page.evaluate(([name, message, reset, query]) => {
        const roots = query ? [...document.querySelectorAll('[role=dialog]')].filter(e => e.checkVisibility()) : [];
        const main = query ? (roots.length === 1 ? roots[0] : null) : document.querySelector('main');
        if (!main || (query ? main.querySelector('input')?.value !== query :
            main.querySelector('h1')?.textContent.trim() !== name)) return null;
        // End-of-preview is not a complete handle boundary: a server can
        // truncate it in the middle. Compare only delimited handles, not the
        // optional wording that precedes them.
        const launch = /^You are (?:crew member )?chatgpt:([a-z][a-z0-9_-]{0,31})(?=[.\s])/;
        const expected = message.match(launch)?.[1];
        if (query && [...main.querySelectorAll('[role=option]')].some(e =>
            e.checkVisibility() && !e.matches('a[href*="/c/"]') && !e.querySelector('a[href*="/c/"]') &&
            !e.closest('a[href*="/c/"]'))) return null;
        const rows = [...main.querySelectorAll('a[href*="/c/"]')].map(a => {
          // The project list shows the first-message preview. Its exact crew
          // addressee only narrows candidates; titles never prove a match.
          // Missing/unrecognized previews are retained for saved-turn readback.
          const preview = a.querySelector('div.truncate')?.textContent.trim();
          const addressee = preview?.match(launch)?.[1];
          return {url: a.href, candidate: !!query || !expected || !addressee || addressee === expected};
        });
        const ancestors = [];
        if (!query) for (let e = main.parentElement; e; e = e.parentElement) ancestors.push(e);
        const scrollers = [...new Set([...(query ? [] : [document.scrollingElement]), main, ...ancestors, ...main.querySelectorAll('*')])]
          .filter(e => e && !e.closest('form[data-chatgpt-composer]') && e.clientHeight > 0 &&
            e.scrollHeight > e.clientHeight + 10 &&
            (e === document.scrollingElement || /(auto|scroll)/.test(getComputedStyle(e).overflowY)));
        let moved = false;
        for (const box of scrollers) {
          const before = box.scrollTop;
          // Start from the top even when Chrome restores a prior scroll. A
          // jump to the bottom skips the middle of a virtualized list.
          box.scrollTop = reset ? 0 : Math.min(box.scrollHeight - box.clientHeight,
            before + Math.max(1, Math.floor(box.clientHeight * 0.8)));
          moved ||= Math.abs(box.scrollTop - before) > 1;
        }
        const more = [...main.querySelectorAll('button')].some(b => !b.disabled && b.checkVisibility() &&
          /^(?:load more|show more|more chats|もっと見る|さらに表示)$/i.test(b.textContent.trim()));
        const busy = [...(query ? main : document).querySelectorAll('[role=progressbar], [aria-busy=true], [data-loading="true"], [data-testid*="skeleton"], [class*="skeleton"], .animate-pulse')]
          .some(e => e.checkVisibility() && !e.closest('form[data-chatgpt-composer]'));
        return {url: location.href, rows, busy, more,
          bottom: !reset && !moved && rows.length > 0 &&
            scrollers.every(e => e.scrollTop + e.clientHeight >= e.scrollHeight - 2)};
      }, [P.project, P.submissionPrompt, i === 0, query]);
      if (!view || (standalone ? view.url !== 'https://chatgpt.com/' : projectKey(view.url) !== project) || view.more)
        return uncertain(standalone ? 'the conversation search results could not be exhausted' : 'the project conversation list could not be exhausted');
      const before = listed.size;
      for (const row of view.rows) {
        const identity = key(row.url);
        if (standalone ? !!identity : identity.startsWith(project + '/')) {
          const prior = listed.get(identity);
          listed.set(identity, {url: row.url, candidate: row.candidate || prior?.candidate || false});
        }
      }
      if (listed.size > 2000) return uncertain('the project conversation scan reached its limit');
      stable = view.bottom && !view.busy && listed.size === before ? stable + 1 : 0;
      if (stable >= quietSamples) { complete = true; break; }
      await sleep(1000);
    }
    if (!complete) return uncertain(standalone ? 'the conversation search results did not settle' : 'the project conversation list did not settle');
    const candidates = [...listed.values()].filter(row => row.candidate);
    if (candidates.length > 24) return uncertain('too many conversation candidates for one complete readback',
      {candidate_count: candidates.length});
    const read = (expandLaunchAt = null) => page.evaluate(([prompt, address]) =>
      (%READ%)('stop|停止', null, prompt, false, false, true, address), [P.submissionPrompt, expandLaunchAt]);
    let unreadable = 0;
    for (const candidate of candidates) {
      if (Date.now() > deadline - 65000) return uncertain('the conversation candidate scan is incomplete');
      const same = s => key(s.url) === key(candidate.url);
      const first = await loadConversation(candidate.url, read, same,
        s => !!s.first_user_id && s.first_user_readable);
      if (first?.load_limited) return uncertain(loadLimit.why, {load_limited: true});
      if (!first || !same(first) || first.login || first.load_error ||
          !first.first_user_id || !first.first_user_readable) {
        unreadable++;
        continue;
      }
      await sleep(6000);
      const second = await read().catch(() => null);
      if (second?.load_limited) return uncertain(loadLimit.why, {load_limited: true});
      if (!second || !same(second) || second.login || second.load_error ||
          !second.first_user_readable || first.first_user_id !== second.first_user_id ||
          first.latest_user_id !== second.latest_user_id ||
          first.submitted_user_id !== second.submitted_user_id) {
        unreadable++;
        continue;
      }
      if (first.submitted_user_id) matches.push({url: second.url, first, second});
    }
    if (matches.length > 1) return uncertain('multiple saved conversations contain the exact launch prompt');
    if (unreadable) return uncertain('a conversation candidate could not be read completely', {unreadable});
    if (!matches.length) return uncertain('no saved conversation contains the exact launch prompt');
    return finish({ok: true, ...matches[0], discovery: {
      project_url: projectUrl, listed: listed.size, candidates: candidates.length, complete: true,
      inventory: standalone ? 'rendered_search_results' : 'rendered_dom', quiet_observations: quietSamples}});
  } catch (e) {
    return uncertain('conversation readback failed: ' + String(e).slice(0, 200));
  }
}"""

STATUS_JS = r"""async (page) => {
  const P = __PARAMS__;
  const out = {};
  const done = (o) => JSON.stringify(Object.assign(out, o));
""" + COMMON_JS + SAVED_SUBMISSION_JS + r"""
  try {
    const read = (expandLaunchAt = null) => page.evaluate(([src, research, submission, answer, latest, launch, address]) =>
      (%READ%)(src, research, submission, answer, latest, launch, address),
      [STOP.source, P.researchPrompt ?? null, P.submissionPrompt ?? null, P.collectAnswer ?? false, P.latestSubmission ?? false,
        P.launchSubmission ?? false, P.launchSubmission ? expandLaunchAt : null]).then(rememberNotices);
    // The address is compared by project id and conversation id: the page adds or drops the project's name in it.
    const ids = (u) => (u.match(/^https:\/\/chatgpt\.com\/(?:g\/(g-p-[0-9a-f]{32})[^\/]*\/)?c\/([0-9a-f-]{20,})$/) || []).slice(1).join('/');
    const sameAddress = s => !!ids(s.url) && ids(s.url) === ids(P.url);
    const active = s => s.stop > 0 || s.turn_state === 'in_progress' || s.recovering;
    let a = null;
    if (P.submissionPrompt) {
      a = await loadSubmission(P.url, read, sameAddress);
    } else {
      a = await loadConversation(P.url, read, sameAddress,
        s => (s.user > 0 && s.composer === 1) || active(s));
    }
    if (!a) return done({ok: false, why: 'page did not answer'});
    if (!ids(a.url) || ids(a.url) !== ids(P.url)) return done({ok: false, why: 'the address changed (conversation missing, or a login screen)'});
    if (a.login) return done({ok: false, why: 'not signed in'});
    if (a.load_limited) return done(loadLimit);
    if (a.load_error) return done({ok: false, why: 'the recorded conversation could not be loaded after one retry'});
    if (P.submissionPrompt && !a.submitted_user_id)
      return done({ok: false, why: 'the exact submitted user turn could not be confirmed'});
    // Two readings a few seconds apart: text that changes is a reply being written.
    await sleep(6000);
    let b = await read();
    if (b.load_limited) return done(loadLimit);
    const valid = (s) => ids(s.url) === ids(P.url) && !s.login;
    if (!valid(b)) return done({ok: false, why: 'the conversation changed during the check'});
    const answerChanged = (x, y) => x.answer?.id !== y.answer?.id || x.answer?.text !== y.answer?.text;
    // The composer/user can hydrate before a saved assistant turn. Confirm
    // one apparently completed but changed snapshot; never chase a moving reply.
    // In reconciliation, do not discard a disagreement in the submitted user ID.
    if (b.turn_state === 'complete' && !b.stop && !b.recovering && !b.dialogs.length && b.user > 0 &&
        (P.submissionPrompt ? a.submitted_user_id && a.submitted_user_id === b.submitted_user_id : b.composer === 1) &&
        (a.turn_state !== b.turn_state || a.stop !== b.stop || a.recovering !== b.recovering ||
         a.reply_length !== b.reply_length || a.reply_tail !== b.reply_tail ||
         JSON.stringify(a.statuses) !== JSON.stringify(b.statuses) ||
         JSON.stringify(a.research) !== JSON.stringify(b.research) || answerChanged(a, b))) {
      a = b;
      await sleep(6000);
      b = await read();
      if (b.load_limited) return done(loadLimit);
      if (!valid(b)) return done({ok: false, why: 'the conversation changed during the check'});
    }
    const answer_changing = answerChanged(a, b);
    const answer = a.answer && b.answer && !answer_changing ? b.answer : null;
    delete a.answer;
    delete b.answer;
    return done({ok: true, first: a, second: b, answer, answer_changing});
  } catch (e) {
    return done({ok: false, why: 'error', error: String(e).slice(0, 400)});
  }
}"""


STOP_JS = r"""async (page) => {
  const P = __PARAMS__;
  const done = (o) => JSON.stringify(o);
""" + COMMON_JS + LOAD_LIMIT_JS + r"""
  const ids = u => (u.match(/^https:\/\/chatgpt\.com\/(?:g\/(g-p-[0-9a-f]{32})[^\/]*\/)?c\/([0-9a-f-]{20,})$/) || []).slice(1).join('/');
  const target = ids(P.url);
  const ready = s => s && target && ids(s.url) === target && !s.login && !s.load_error &&
    s.latest_user_id && s.user > 0 && s.composer === 1 && !s.dialogs.length;
  const complete = s => ready(s) && s.turn_state === 'complete' && !s.stop && !s.recovering;
  const stable = (a, b) => complete(a) && complete(b) && a.latest_user_id === b.latest_user_id &&
    a.reply_length === b.reply_length && a.reply_tail === b.reply_tail;
  let clicked = false;
  let reloaded = false;
  let user = null;
  let previous = null;
  try {
    await page.goto(P.url, {waitUntil: 'domcontentloaded'});
    for (let i = 0; i < 55; i++) {
      await sleep(1000);
      const s = await page.evaluate(([src]) => (%READ%)(src), [STOP.source]).catch(() => null);
      if (s?.load_limited) return done(loadLimit);
      if (ready(s)) {
        if (user && user !== s.latest_user_id)
          return done({ok: false, why: 'the latest user turn changed during stop'});
        if (stable(previous, s)) {
          if (!clicked || reloaded) return done({ok: true, stopped: true, clicked});
          // The click can change the composer before the provider settles. Verify
          // the same saved turn after reloading the conversation from its address.
          await page.goto(P.url, {waitUntil: 'domcontentloaded'});
          reloaded = true;
          previous = null;
          continue;
        }
        if (!clicked && s.stop === 1) {
          clicked = await page.evaluate(([url, user, src]) => {
            // Recheck identity and the control in the same browser operation as the click.
            const fresh = (%READ%)(src);
            if (fresh.url !== url || fresh.latest_user_id !== user || fresh.login ||
                fresh.load_error || fresh.load_limited || fresh.composer !== 1 ||
                fresh.dialogs.length || fresh.stop !== 1) return false;
            const form = document.querySelector('form[data-chatgpt-composer]');
            const button = [...form.querySelectorAll('button')].find(b =>
              b.getAttribute('data-testid') === 'stop-button' ||
              /^(stop( generating| responding| streaming)?|(?:生成を|応答を)?停止(?:する)?)$/i.test(b.getAttribute('aria-label') || ''));
            if (!button || button.disabled || button.getAttribute('aria-disabled') === 'true' ||
                !button.checkVisibility({visibilityProperty: true, opacityProperty: true})) return false;
            button.click();
            return true;
          }, [s.url, s.latest_user_id, STOP.source]);
          if (clicked) user = s.latest_user_id;
        }
      }
      previous = s;
    }
    return done({ok: false, clicked, why: clicked ? 'provider stop was not confirmed' :
      'the recorded turn did not show a usable Stop control or confirmed completion'});
  } catch (e) {
    return done({ok: false, clicked, why: 'provider stop could not be verified'});
  }
}"""


class PreSendFailure(str):
    """The browser session did not reach the call that can send."""


class PoolBusy(PreSendFailure):
    """All of this model's windows are already in use."""


class LoadBackoff(PreSendFailure):
    """A provider notice is still deferring browser work for this account."""


def load_backoff(*, observed=False):
    directory = artifact_dir(STATE, "chatgpt")
    with locked("load-backoff.lock", directory=directory):
        path = directory / "load-backoff.json"
        current = datetime.datetime.now(datetime.timezone.utc)
        try:
            retry_at = json.loads(read_bytes(path, 512))["retry_at"]
            if datetime.datetime.fromisoformat(retry_at) > current:
                return retry_at
        except FileNotFoundError:
            pass
        if observed:
            retry_at = (current + datetime.timedelta(seconds=LOAD_BACKOFF_SECONDS)).isoformat(timespec="seconds")
            state = {"retry_at": retry_at, "reason": "conversation_load_limit"}
            write_artifact(path, (json.dumps(state) + "\n").encode(), durable=True)
            return retry_at
    return None


def check_load_backoff():
    try:
        if retry_at := load_backoff():
            return LoadBackoff(f"{LOAD_LIMIT_WHY}. Next crew check after {retry_at}")
    except (OSError, ValueError, TypeError, KeyError):
        return PreSendFailure("could not read the ChatGPT load backoff")
    return None


def session(code, wait, browser, before_action=None, *, mode="project", on_checkpoint=None):
    """One browser session: run the code, then close the tab whatever happened. Returns (parsed result or None, error text)."""
    if deferred := check_load_backoff():
        return None, deferred
    try:
        argv = command(browser, pool="xhigh" if mode == "xhigh" else "pro")
        p = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, text=True)
    except (OSError, ValueError) as exc:
        return None, PreSendFailure("cannot reach browser: " + str(exc))
    q = queue.Queue()
    def read_replies():
        for line in p.stdout:
            q.put(line)
        q.put(None)

    err = []

    def read_errors():
        for line in p.stderr:
            err.append(line)

    readers = [threading.Thread(target=read, daemon=True) for read in (read_replies, read_errors)]
    for reader in readers:
        reader.start()
    n = [0]

    def rpc(method, params=None, notify=False, timeout=60):
        m = {"jsonrpc": "2.0", "method": method}
        if params is not None: m["params"] = params
        if not notify:
            n[0] += 1; m["id"] = n[0]
        try:
            p.stdin.write(json.dumps(m) + "\n"); p.stdin.flush()
        except OSError as e:
            return {"error": {"message": "link closed: %s; %s" % (e, "".join(err)[-300:])}}
        if notify: return None
        deadline = time.monotonic() + timeout
        while True:
            try: line = q.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty: return {"error": {"message": "no answer in %ss; %s" % (timeout, "".join(err)[-300:])}}
            if line is None:
                return {"error": {"message": "browser broker closed: " + "".join(err)[-300:]}}
            try: r = json.loads(line)
            except ValueError: continue
            if r.get("id") == n[0]: return r

    result, problem, opened = None, None, False
    try:
        r = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "example-project-chatgpt", "version": "1"}}, timeout=40)
        if "error" in r: return None, PreSendFailure("cannot reach browser: " + r["error"]["message"])
        rpc("notifications/initialized", notify=True)
        ready = rpc("tools/call", {"name": "browser_tabs", "arguments": {"action": "list"}}, timeout=55)
        if "error" in ready or ready.get("result", {}).get("isError"):
            if browser in ("local", "local-extension"):
                detail = " ".join(c.get("text", "") for c in ready.get("result", {}).get("content", []))
                if re.search(r"all (?:2 pro|3 xhigh|\d+) extension windows are in use", detail):
                    return None, PoolBusy("the ChatGPT window pool is busy")
                return None, PreSendFailure("cannot reach browser: " + (detail.strip() or "the Playwright extension tab is unavailable"))
            if browser == "remote" and ready.get("error", {}).get("message") == (
                    "Edge example-project opener requires confirmed owner input inactivity"):
                return None, PreSendFailure("cannot reach browser: Edge example-project opener requires confirmed owner input inactivity")
            return None, PreSendFailure("cannot reach browser: a browser tab is unavailable")
        opened = True
        if deferred := check_load_backoff():
            return None, deferred
        if before_action:
            before_action()
        deadline = time.monotonic() + wait

        def run_code(source):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None, "browser action deadline expired"
            r = rpc("tools/call", {"name": "browser_run_code_unsafe", "arguments": {"code": source}}, timeout=remaining)
            if "error" in r:
                return None, r["error"]["message"]
            text = "\n".join(c.get("text", "") for c in r["result"].get("content", []))
            m = re.search(r"### Result\n([^\n]+)(?:\n|$)", text)
            if r["result"].get("isError") or not m:
                return None, text[:600]
            try:
                return json.loads(json.loads(m.group(1))), None
            except ValueError:
                return None, "unreadable result: " + m.group(1)[:300]

        result, problem = run_code(code)
        if isinstance(result, dict) and "checkpoint" in result:
            checkpoint = result["checkpoint"]
            if not on_checkpoint:
                return None, "unexpected browser locator checkpoint"
            # Synchronously persist before scheduling any more browser work.
            on_checkpoint(checkpoint)
            resume = "async page => (" + code + ")(page, " + json.dumps(checkpoint, ensure_ascii=False) + ")"
            result, problem = run_code(resume)
        if isinstance(result, dict) and result.get("load_limited") is True:
            try:
                result["retry_at"] = load_backoff(observed=True)
            except (OSError, ValueError, TypeError, KeyError):
                print("Could not persist the ChatGPT load backoff", file=sys.stderr)
    finally:
        if opened:
            close = rpc("tools/call", {"name": "browser_close", "arguments": {}}, timeout=25)
            if "error" in close or close.get("result", {}).get("isError"):
                print("Browser session tab close was not confirmed", file=sys.stderr)
        try: p.stdin.close()
        except Exception: pass
        try: p.wait(timeout=REMOTE_CLEANUP_TIMEOUT if browser == "remote" else 12)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
        for reader in readers:
            reader.join()
        p.stdout.close()
        p.stderr.close()
    return result, problem


def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def observed_now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def recorded():
    return read_submissions(LOG)


def say(o):
    print(json.dumps(o, ensure_ascii=False))
    return 0 if o.get("ok") else 1


def conversation_identity(url):
    match = CONV.fullmatch(url) if isinstance(url, str) else None
    return match.groups() if match else None


def pending_send(kind, message, url=None):
    identity = json.dumps([kind, url, message]).encode()
    return Path(OUT) / "pending" / hashlib.sha256(identity).hexdigest()


def mark_pending(path, metadata=None):
    path.parent.mkdir(mode=0o700, exist_ok=True)
    with path.open("x") as pending:
        os.fchmod(pending.fileno(), 0o600)
        if metadata:
            json.dump(metadata, pending, ensure_ascii=False)
            pending.write("\n")
        pending.flush()
        os.fsync(pending.fileno())
    sync_directory(path.parent)


def preserve_draft(label, kind, text):
    stream = stream_run(label)
    run = Path(tempfile.mkdtemp(prefix=kind + "-", dir=stream))
    backup = run / "composer-draft.txt"
    write_artifact(backup, text.encode(), durable=True)
    for directory in (stream, *list(stream.parents)[:3]):
        sync_directory(directory)
    return {"draft_backup": str(backup)}


def draft_session(script, params, *, kind, label, pending, browser, mode, wait, dispatch=None, pending_metadata=None, on_checkpoint=None):
    def attempt():
        code = script.replace("__PARAMS__", json.dumps(params, ensure_ascii=False))
        def before_action():
            mark_pending(pending, pending_metadata)
            if dispatch:
                dispatch()
        return session(code, wait, browser, before_action=before_action, mode=mode,
                       **({"on_checkpoint": on_checkpoint} if on_checkpoint else {}))

    res, problem = attempt()
    if not res or res.get("sent") is not False or res.get("why") != "preserve composer draft":
        return res, problem, {}
    pending.unlink(missing_ok=True)
    draft = res.get("draft")
    if (not isinstance(draft, dict) or not isinstance(draft.get("url"), str)
            or not isinstance(draft.get("text"), str) or not draft["text"]):
        return {"ok": False, "sent": False, "why": "the draft could not be preserved"}, None, {}
    try:
        artifact = preserve_draft(label, kind, draft["text"])
    except (OSError, ValueError):
        return {"ok": False, "sent": False, "why": "the draft could not be saved privately"}, None, {}
    params["savedDraft"] = draft
    earlier_notices = res.get("notice_texts", [])
    res, problem = attempt()
    if res is not None and earlier_notices:
        res["notice_texts"] = earlier_notices + res.get("notice_texts", [])
    return res, problem, artifact


def submission_identity(row):
    # A recovered locator is mutable; the original dispatch identity is not.
    return tuple(row.get(key) for key in ("launch", "label", "mode", "prompt_id", "started"))


def clear_pending_submission(dispatch):
    # The prompt digest is shared by intentional repeat attempts. Only remove
    # metadata owned by this exact dispatch; an old empty fence has no owner.
    prompt_id = dispatch.get("prompt_id") or ""
    if not re.fullmatch(r"[a-f0-9]{64}", prompt_id):
        return
    path = Path(OUT) / "pending" / prompt_id
    if path.is_symlink():
        return
    try:
        pending = json.loads(path.read_text())
    except (OSError, ValueError):
        return
    if (isinstance(pending, dict) and submission_identity(pending) == submission_identity(dispatch)
            and pending.get("message") == dispatch.get("message")):
        path.unlink(missing_ok=True)
        sync_directory(path.parent)


def pending_submissions():
    """Recover a launch interrupted before its ledger callback was appended."""
    directory = Path(OUT) / "pending"
    if not directory.is_dir():
        return []
    result = []
    for path in directory.iterdir():
        if not re.fullmatch(r"[a-f0-9]{64}", path.name) or path.is_symlink():
            continue
        try:
            row = json.loads(path.read_text())
        except (OSError, ValueError):
            continue
        if (isinstance(row, dict) and row.get("submission_dispatch") is True
                and row.get("prompt_id") == path.name and isinstance(row.get("message"), str)
                and hashlib.sha256(row["message"].encode("utf-8")).hexdigest() == row.get("message_sha256")):
            result.append(row)
    return result


def submit(a):
    mode = getattr(a, "mode", "project")
    if "\n" in a.message or not a.message.strip():
        return say({"ok": False, "sent": False, "why": "the message must be one non-empty line"})
    message = closing_request(a.message, separator=" ") if mode == "xhigh" else a.message
    pending = pending_send("submit", a.message)
    if pending.exists():
        return say({"ok": False, "sent": False, "why": "this message has an unresolved send"})
    history = recorded()
    reconciled = {submission_identity(r) for r in history
                  if r.get("prompt_id") == pending.name and r.get("ok") is True and r.get("readback")}
    for r in history:
        same_prompt = r.get("message") in (a.message, message) or r.get("prompt_id") == pending.name
        if same_prompt and r.get("sent") is not False and (not a.again or not r.get("ok")):
            if (r.get("prompt_id") == pending.name and r.get("why") == "uncertain"
                    and submission_identity(r) in reconciled):
                continue
            already_submitted = r.get("ok") is True
            why = "this message was already submitted" if already_submitted else "this message has an unresolved send"
            return say({"ok": False, "sent": False, "why": why, "url": r.get("url"), "started": r.get("started"),
                        "already_submitted": already_submitted})
    started = now()
    metadata = {"label": a.label, "started": started, "project": a.project, "mode": mode,
                "browser": a.browser, "message": message, "prompt_id": pending.name,
                "message_sha256": hashlib.sha256(message.encode("utf-8")).hexdigest()}
    if launch := getattr(a, "launch", None):
        metadata["launch"] = launch
        metadata["prompt_sha256"] = getattr(a, "prompt_sha256", None)
    dispatch_metadata = metadata | {"submission_dispatch": True, "ok": False, "why": "uncertain", "url": None}
    checkpoint_url = None

    def save_locator(checkpoint):
        nonlocal checkpoint_url
        out = checkpoint["out"]
        url = out["url"]
        expected = PROJECT_CONV if a.project else STANDALONE_CONV
        if out.get("sent") != "clicked" or not expected.fullmatch(url):
            raise ValueError("invalid submitted conversation checkpoint")
        if a.project:
            project = re.fullmatch(r"https://chatgpt\.com/g/(g-p-[0-9a-f]{32})[^/]*/project", checkpoint["projectUrl"])
            if not project or conversation_identity(url)[0] != project[1]:
                raise ValueError("submitted conversation checkpoint left its project")
        saved = json.loads(pending.read_text())
        if submission_identity(saved) != submission_identity(dispatch_metadata) or saved["message"] != message:
            raise ValueError("submission checkpoint does not own its pending record")
        if saved.get("url") and conversation_identity(saved["url"]) != conversation_identity(url):
            raise ValueError("submission checkpoint changed its conversation")
        saved["url"] = url
        if a.project:
            saved["project_url"] = checkpoint["projectUrl"]
        saved["clicked_at"] = out["clicked_at"]
        write_artifact(pending, (json.dumps(saved, ensure_ascii=False) + "\n").encode(), durable=True)
        checkpoint_url = url
        metadata.update({key: saved[key] for key in ("project_url", "clicked_at") if key in saved})
        if launch:
            # Core is the authority for status, tracking and addressed mail.
            # An unavailable callback must not erase the local locator; the
            # terminal result or exact reconciliation can still adopt it.
            import crew_callbacks
            try:
                result = crew_callbacks.call("stream-locator", {"launch": launch, "url": url})
                if result.get("outcome") != "stream_locator":
                    raise RuntimeError("locator callback was not acknowledged")
            except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
                print("Could not confirm the Core conversation locator; pending evidence is retained", file=sys.stderr)

    code = SUBMIT_JS.replace("%FIND%", FIND_JS).replace("%READ%", READ_JS)
    res, problem, draft_artifact = draft_session(
        code, {"project": a.project, "message": message, "mode": mode},
        kind="submit", label=a.label or "unlabelled", pending=pending, browser=a.browser, mode=mode, wait=240,
        # Persist the exact launch before browser code can click. A killed
        # process remains recoverable even without a submission-ledger result.
        pending_metadata=dispatch_metadata, on_checkpoint=save_locator,
    )
    metadata.update(draft_artifact)
    if res and res.get("project_url"):
        metadata["project_url"] = res["project_url"]
    if res is None:
        # The page code did not report back: whether the send happened is unknown unless the link never opened.
        if not checkpoint_url and isinstance(problem, PreSendFailure):
            return say({"ok": False, "sent": False, "why": problem} | draft_artifact)
        record(dict(metadata, ok=False, why="uncertain", url=checkpoint_url))
        return say({"ok": False, "why": "uncertain", "url": checkpoint_url, "message_sha256": metadata["message_sha256"]} | draft_artifact)
    notices = notice_metadata(res)
    if checkpoint_url and (res.get("sent") is False
            or conversation_identity(res.get("url")) != conversation_identity(checkpoint_url)):
        res = {"ok": False, "why": "uncertain", "url": checkpoint_url}
    expected_url = PROJECT_CONV if a.project else STANDALONE_CONV
    selection = res.get("selection") or {}
    verified = mode != "xhigh" or (
        selection.get("model") in XHIGH_MODELS and XHIGH.fullmatch(selection.get("effort") or "")
    )
    if res.get("ok") and verified and expected_url.fullmatch(res.get("url") or ""):
        line = {"ok": True, "url": res["url"], "label": a.label, "started": started} | draft_artifact
        if res.get("clicked_at"):
            line["clicked_at"] = res["clicked_at"]
        if re.fullmatch(r"[A-Za-z0-9_-]{1,128}", res.get("user_message_id") or ""):
            line["user_message_id"] = res["user_message_id"]
        if res.get("activity") in ("working", "stopped"):
            line["activity"] = res["activity"]
            line["observed_at"] = res.get("seen_at")
        if mode == "xhigh":
            line.update(mode=mode, model=selection["model"], thinking_level=selection["effort"])
            metadata["meta_requested"] = True
            if res.get("settings_restored") is False:
                line["warning"] = "previous composer model setting could not be confirmed"
        elif mode == "project" and selection.get("model") and selection.get("effort"):
            metadata.update(model=selection["model"], thinking_level=selection["effort"])
        record(metadata | line)
        pending.unlink(missing_ok=True)
        return say(line | notices)
    if res.get("sent") is not False or res.get("ok"):
        record(dict(metadata, ok=False, why="uncertain", url=res.get("url")))
        return say({"ok": False, "why": "uncertain", "url": res.get("url"), "message_sha256": metadata["message_sha256"]} | draft_artifact | notices)
    pending.unlink(missing_ok=True)
    refused = {"ok": False, "sent": False, "why": res.get("why", "unknown")} | draft_artifact
    if res.get("settings_restored") is False:
        refused["warning"] = "previous composer model setting could not be confirmed"
    return say(refused | notices)


def record(line, *, readback=False, dispatch=False):
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a+") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        if readback or dispatch:
            identity = ("launch", "label", "mode", "prompt_id", "started", "message")
            f.seek(0)
            for prior in read_records(f):
                if dispatch and prior.get("submission_dispatch") and submission_identity(prior) == submission_identity(line):
                    return prior == line
                if (readback and prior.get("readback") and all(prior.get(k) == line.get(k) for k in identity)
                        and conversation_identity(prior.get("url")) == conversation_identity(line.get("url"))):
                    return prior["readback"]["user_message_id"] == line["readback"]["user_message_id"]
        f.write(json.dumps(line, ensure_ascii=False) + "\n")
        f.flush()
        os.fsync(f.fileno())
        return True


def working(first, second, *, answer_changing=False):
    keys = ("reply_length", "reply_tail", "statuses")
    changing = (answer_changing or any(first[key] != second[key] for key in keys)
                or first.get("latest_user_id") != second.get("latest_user_id"))
    return bool(second["stop"]) or second["turn_state"] == "in_progress" or bool(second.get("recovering")) or changing, changing


def reconcile(a):
    """Read back one exact adapter-owned submission in a fresh browser lease."""
    mode = getattr(a, "mode", "xhigh")
    launch = getattr(a, "launch", None)
    prompt_id = pending_send("submit", a.message).name if a.message else None
    message = closing_request(a.message, separator=" ") if a.message and mode == "xhigh" else a.message
    history = recorded()
    candidates = [r for r in history if r.get("label") == a.label and r.get("mode") == mode]
    if launch and not any(r.get("launch") == launch for r in candidates):
        candidates += [r for r in pending_submissions()
                       if r.get("label") == a.label and r.get("mode") == mode and r.get("launch") == launch]
    bound = [r for r in candidates if launch and r.get("launch") == launch]
    if not bound and a.url and message and mode == "xhigh":
        # This is exact readback of original research evidence emitted before
        # the attempt id was recorded by the browser adapter.
        bound = [r for r in candidates if r.get("kind") != "reply" and not r.get("launch")
                 and conversation_identity(r.get("url")) == conversation_identity(a.url)
                 and r.get("prompt_id") == prompt_id and r.get("message") == message]
    if any(r.get("kind") == "reply" and r.get("reply_result") and r.get("sent") is False for r in bound):
        return say({"ok": False, "why": "the reply was refused before sending"})
    evidence = [r for r in bound if not r.get("readback")
                and (r.get("kind") != "reply" or r.get("reply_dispatch"))
                and (r.get("ok") is True or r.get("why") == "uncertain")]
    if len(evidence) != 1:
        return say({"ok": False, "why": "no unique recorded submission matches the attempt"})
    dispatch = evidence[0]
    recorded_browser = dispatch.get("browser")
    browser_scope = lambda value: "local-extension" if value in ("local", "local-extension") else value
    if recorded_browser and browser_scope(recorded_browser) != browser_scope(a.browser):
        return say({"ok": False, "why": "readback must use the original browser"})
    fingerprint = getattr(a, "prompt_sha256", None)
    if dispatch.get("launch") and fingerprint and dispatch.get("prompt_sha256") != fingerprint:
        return say({"ok": False, "why": "the recorded prompt no longer matches the attempt"})
    recovered_urls = {}
    for row in bound:
        if row.get("readback"):
            saved_url = row["readback"].get("url")
            identity = conversation_identity(saved_url)
            if identity is None:
                return say({"ok": False, "why": "the attempt has an invalid saved readback"})
            recovered_urls.setdefault(identity, saved_url)
    dispatch_url = dispatch.get("url") if conversation_identity(dispatch.get("url")) else None
    if len(recovered_urls) > 1 or (dispatch_url and recovered_urls
            and conversation_identity(dispatch_url) not in recovered_urls):
        return say({"ok": False, "why": "the attempt has conflicting saved readbacks"})
    url = dispatch_url or next(iter(recovered_urls.values()), None)
    is_reply = dispatch.get("kind") == "reply"
    exact_message = dispatch.get("message")
    if not isinstance(exact_message, str) or not exact_message:
        return say({"ok": False, "why": "the attempt has no exact recorded launch prompt"})
    message_sha256 = hashlib.sha256(exact_message.encode("utf-8")).hexdigest()
    if dispatch.get("message_sha256", message_sha256) != message_sha256:
        return say({"ok": False, "why": "the exact recorded launch prompt hash changed"})
    if is_reply and (a.message != exact_message or not fingerprint
                     or hashlib.sha256(a.message.encode("utf-8")).hexdigest() != fingerprint):
        return say({"ok": False, "why": "the exact reply differs from the admitted batch"})
    if CONV.fullmatch(url or ""):
        if a.url and conversation_identity(a.url) != conversation_identity(url):
            return say({"ok": False, "why": "the attempt has no matching saved conversation"})
        params = {"url": url, "submissionPrompt": exact_message,
                  "latestSubmission": is_reply, "launchSubmission": not is_reply}
        code = STATUS_JS.replace("%READ%", READ_JS)
        wait = 120
    elif not is_reply and not a.url and (dispatch.get("project") or mode == "xhigh"):
        params = {"project": dispatch.get("project"), "projectUrl": dispatch.get("project_url"),
                  "submissionPrompt": exact_message}
        code = DISCOVER_JS.replace("%FIND%", FIND_JS).replace("%READ%", READ_JS)
        wait = 300
    else:
        return say({"ok": False, "why": "the attempt has no matching saved conversation"})
    res, problem = session(code.replace("__PARAMS__", json.dumps(params, ensure_ascii=False)),
                           wait, a.browser, mode=mode)
    if not res or not res.get("ok"):
        return say({"ok": False, "uncertain": True, "message_sha256": message_sha256,
                    "why": (res or {}).get("why") or problem, "skipped": isinstance(problem, (PoolBusy, LoadBackoff)),
                    **{key: res[key] for key in ("matches", "unreadable", "candidate_count") if res and key in res}})
    if not CONV.fullmatch(url or ""):
        url = res.get("url")
        if not CONV.fullmatch(url or ""):
            return say({"ok": False, "why": "discovery did not return a saved conversation"})
    if not is_reply:
        identity = conversation_identity(url)
        # Exact text can be intentionally reused in a later lifetime. A saved
        # conversation already associated with another launch is not new proof.
        other_owner = any(r.get("kind") != "reply" and r.get("sent") is not False
            and (r.get("ok") is True or r.get("why") == "uncertain")
            and conversation_identity(r.get("url")) == identity
            and submission_identity(r) != submission_identity(dispatch)
            for r in recorded() + pending_submissions())
        if other_owner or identity == conversation_identity(getattr(a, "previous_url", None)):
            return say({"ok": False, "uncertain": True, "matches": [url],
                        "message_sha256": message_sha256,
                        "why": "the saved conversation belongs to another launch attempt"})
    first, second = res["first"], res["second"]
    user_id = first.get("submitted_user_id")
    if not user_id or second.get("submitted_user_id") != user_id:
        return say({"ok": False, "why": "the exact submitted user turn could not be confirmed"})
    busy, _ = working(first, second)
    clear = not first["dialogs"] and not second["dialogs"]
    complete = clear and not busy and all(s["turn_state"] == "complete" and not s["stop"] for s in (first, second))
    state = "stopped" if complete else "working" if clear and busy else "unknown"
    readback = {"url": url, "user_message_id": user_id, "state": state, "observed_at": observed_now()}
    prior = [r["readback"] for r in bound if r.get("readback")]
    if (any(r["user_message_id"] != user_id for r in prior)
            or dispatch.get("user_message_id") not in (None, user_id)):
        return say({"ok": False, "why": "the recorded user message ID changed"})
    if not prior:
        if dispatch.get("submission_dispatch"):
            # Retain the original interrupted dispatch before deleting its
            # pending file, so a lost Core callback can repeat this readback.
            if not record(dispatch, dispatch=True):
                return say({"ok": False, "why": "the interrupted dispatch evidence changed"})
        confirmation = {**dispatch, "ok": True, "url": url, "message_sha256": message_sha256,
                        "meta_requested": mode == "xhigh" and not is_reply, "readback": readback}
        if is_reply:
            confirmation.update(sent=True, reply_result=True)
        confirmation.pop("why", None)
        confirmation.pop("submission_dispatch", None)
        if res.get("discovery"):
            confirmation["discovery"] = res["discovery"]
        if not record(confirmation, readback=True):
            return say({"ok": False, "why": "the recorded user message ID changed"})
    clear_pending_submission(dispatch)
    return say({"ok": True, **readback, "activity": state, "prompt_sha256": dispatch.get("prompt_sha256"),
                "message_sha256": message_sha256})


def stream_run(label):
    if not re.fullmatch(r"[a-z][a-z0-9_-]{0,31}", label):
        raise ValueError("invalid stream label")
    return artifact_dir(artifact_dir(artifact_dir(STATE, "chatgpt"), "runs"), label)


# Plausible English/Japanese provider notice wording, not a provider API
# contract. A generic limit in a Pro stream does not establish Pro scope.
_PRO = re.compile(r"(?<![a-z0-9])(?:(?:GPT[- ]?\d+(?:\.\d+)?|\d+(?:\.\d+)?)\s+)?Pro(?![a-z0-9])", re.I)
_LIMIT = re.compile(r"\blimits?\b|\bquota\b|too many|上限|制限|回数を使い切", re.I)
_LIMIT_HIT = re.compile(r"reached|\bhit\b|exceed|exhaust|used (?:all|up)|run out|no .* remaining|limit is preventing|too many|達し|超え|使い切|上限です|残り\s*0", re.I)
_UNAVAILABLE = re.compile(r"unavailable|not (?:currently )?available|isn['’]t available|can(?:not|['’]t) (?:use|access)|利用でき|使用でき|利用不可|使用不可", re.I)
_PLAN = re.compile(r"upgrade|subscription|\bplan\b|verify|verification|sign in|アップグレード|プラン|契約|本人確認|認証|確認が必要|ログイン", re.I)
_OTHER_SCOPE = re.compile(r"extra[ -]+high|x[ -]?high|極高|image|画像|upload|ファイル|deep research|音声|voice|\bAPI\b", re.I)
_DIRECT_PRO = re.compile(r"\bPro(?:\s+(?:model|mode))?\s*(?:の)?\s*(?:(?:usage|message|rate)\s+)?(?:limits?|quota|上限|制限|利用上限|使用上限)|(?:limits?|quota)\s+(?:for|on)\s+(?:GPT[- ]?\d+(?:\.\d+)?\s+)?Pro", re.I)
_RESET = re.compile(r"reset(?:s|ting)?|try again (?:at|after|on|in)|(?:available(?: again)?|again) (?:at|after|on|in)|until|リセット|再開|再び|再度|まで|後に|以降", re.I)
_TIME = re.compile(
    r"\b\d{1,2}:\d{2}(?::\d{2})?(?:\s*[ap]\.?m\.?)?(?!\w)|"
    r"\b\d{1,2}\s*[ap]\.?m\.?(?!\w)|\b\d{4}-\d{2}-\d{2}\b|"
    r"\b(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\.?\s+\d{1,2}\b|\b20\d{2}\b|"
    r"\b\d+\s*(?:minutes?|hours?|days?|seconds?)\b|\b(?:tomorrow|today|midnight|noon)\b|"
    r"\d+\s*(?:年|月|日|時|分|秒)|明日|今日|正午|深夜|午前|午後", re.I)
_ZONE = re.compile(r"\b(?:UTC|GMT)(?:[+-]\d{1,2}(?::\d{2})?)?\b|\b(?:JST|PST|PDT|EST|EDT|CET|CEST)\b", re.I)
_RELATIVE = re.compile(r"\b(?:in|after)\s+(?:(?:about|approximately)\s+)?\d+\s*(?:minutes?|hours?|days?|seconds?)\b|\d+\s*(?:分|時間|日|秒)後|あと\s*\d+\s*(?:分|時間|日|秒)", re.I)
_UPSELL = re.compile(r"upgrade|アップグレード|subscribe|登録してください|プランを変更", re.I)
_FEATURE_CONTEXT = re.compile(r"in (?:this|temporary) chat|with (?:canvas|tools|attachments)|not supported|このチャット|一時チャット|対応してい", re.I)


def classify_notice(text):
    """Classify only a visible provider notice; retain the reset clause as read."""
    clauses = [part.strip() for part in re.split(r"(?<=[.!?])(?<!\b(?:Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\.)\s+|(?<=[。！？])|\n+", text, flags=re.I) if part.strip()]
    reset = next((part for part in clauses if _RESET.search(part) and _TIME.search(part)), None)
    pro = None
    for part in clauses:
        match = _PRO.search(part)
        if not match or _UPSELL.search(part):
            continue
        explicit_limit = _LIMIT.search(part) and (_LIMIT_HIT.search(part) or reset)
        direct = _DIRECT_PRO.search(part)
        if (explicit_limit and (direct or not (_OTHER_SCOPE.search(part) or _PLAN.search(part)))) or (
            not (_OTHER_SCOPE.search(part) or _PLAN.search(part) or _FEATURE_CONTEXT.search(part))
            and (_UNAVAILABLE.search(part) or (_RESET.search(part) and _TIME.search(part)))
        ):
            pro = match.group()
            break
    other = _OTHER_SCOPE.search(text)
    if pro:
        kind, scope = "pro_usage_limit", pro
    elif _PLAN.search(text) and not (_LIMIT_HIT.search(text) or reset):
        kind, scope = "verification_plan", None
    elif _LIMIT.search(text) or reset or (other and _UNAVAILABLE.search(text)):
        kind, scope = "other_provider_limit", other.group() if other else None
    elif _PLAN.search(text):
        kind, scope = "verification_plan", None
    else:
        kind, scope = "unknown", None
    relative = bool(reset and _RELATIVE.search(reset))
    # Key a stable displayed date/time rather than the banner's surrounding
    # wording; preserve the original reset clause separately for the mail.
    window = None
    if reset and not relative:
        tokens = _TIME.findall(reset) + _ZONE.findall(reset)
        window = "|".join(sorted(re.sub(r"[\s.]+", "", t).casefold() for t in tokens))
    return {"kind": kind, "scope": scope, "reset": reset, "text": text,
            "reset_window": window, "relative_reset": relative}


def notice_metadata(result):
    """Never classify exception strings, local capacity decisions or answer text."""
    notices = []
    for item in result.get("notice_texts", []):
        text = item.get("text")
        if isinstance(text, str) and text.strip():
            notices.append(classify_notice(text) | {"observed_at": item.get("observed_at")})
    return {"provider_notices": notices} if notices else {}


def conversation_status(a, *, require_answer=False):
    if not CONV.fullmatch(a.url):
        return {"ok": False, "why": "invalid ChatGPT conversation URL"}
    rows = [r for r in recorded() if conversation_identity(r.get("url")) == conversation_identity(a.url)]
    label = getattr(a, "label", None) or next((r["label"] for r in reversed(rows) if r.get("label")), None)
    if not rows and not label:
        return {"ok": False, "why": "the conversation has no recorded stream label"}
    if label and not re.fullmatch(r"[a-z][a-z0-9_-]{0,31}", label):
        return {"ok": False, "why": "invalid stream label"}
    current_reply = None
    refused = set()
    for row in reversed(rows):
        if row.get("kind") != "reply" or row.get("label") != label:
            continue
        identity = (row.get("launch"), row.get("prompt_id"), row.get("started"))
        if row.get("reply_result") and row.get("sent") is False:
            refused.add(identity)
        elif identity not in refused and row.get("message") and (row.get("ok") is True or row.get("why") == "uncertain"):
            current_reply = row
            break
    research = [r for r in rows if not current_reply and r.get("kind") != "reply" and r.get("mode") == "xhigh" and r.get("ok")
                and (r.get("readback") or (r.get("model") and XHIGH.fullmatch(r.get("thinking_level") or "")))
                and r.get("message")]
    research = list({(*submission_identity(row), row["message"]): row for row in research}.values())
    dispatch = research[0] if getattr(a, "collect_meta", False) and len(research) == 1 else None
    params = {"url": a.url, "researchPrompt": dispatch["message"] if dispatch else None,
              "collectAnswer": bool(label)}
    if current_reply:
        params.update(submissionPrompt=current_reply["message"], latestSubmission=True)
    mode = getattr(a, "mode", None) or conversation_mode(a.url, rows)
    res, problem = session(STATUS_JS.replace("%READ%", READ_JS).replace("__PARAMS__", json.dumps(params)),
                           120, a.browser, mode=mode)
    if res is None:
        result = {"ok": False, "why": problem}
        if isinstance(problem, (PoolBusy, LoadBackoff)):
            result["skipped"] = True
        return result
    notices = notice_metadata(res)
    if not res.get("ok"):
        return {key: res[key] for key in ("ok", "why", "retry_at") if key in res} | notices
    f, s = res["first"], res["second"]
    user_id = s.get("submitted_user_id") if current_reply else s.get("latest_user_id")
    if current_reply:
        expected_id = current_reply.get("readback", {}).get("user_message_id")
        if not user_id or f.get("submitted_user_id") != user_id or (expected_id and user_id != expected_id):
            return {"ok": False, "why": "the latest owned reply could not be confirmed", "checked": observed_now()} | notices
    busy, changing = working(f, s, answer_changing=res.get("answer_changing", False))
    result = {"ok": True, "url": a.url, "state": "working" if busy else "stopped", "stop_button": bool(s["stop"]),
              "turn_state": s["turn_state"], "changing": changing, "doing": s["statuses"],
              "last_activity": (s["times"] or [None])[0], "reply_chars": s["reply_length"], "tail": s["reply_tail"],
              "title": s["title"], "notices": s["dialogs"], "recovering": bool(s.get("recovering")),
              "checked": observed_now(), "user_message_id": user_id} | notices
    complete = not busy and all(
        v["user"] > 0 and v["turn_state"] == "complete" and not v["stop"]
        and not v.get("recovering") and not v["dialogs"] for v in (f, s)
    )
    if not busy and not complete:
        # An empty shell, a missing user bubble or absent activity is not proof
        # that the server-side turn ended, even after the bounded load wait.
        why = ("composer is present but no rendered turn or activity evidence was observed"
               if s["composer"] == 1 and not s["user"] and not s["turns"] else
               "turn completion could not be confirmed from two stable rendered readings")
        return {"ok": False, "why": why, "checked": result["checked"]} | notices
    if result["recovering"]:
        result["why"] = "conversation is recovering; waiting for the complete answer"
    if complete and label and (answer := res.get("answer")):
        data = (answer["text"] + "\n").encode("utf-8")
        try:
            path = stream_run(label) / "answer.md"
            write_artifact(path, data, durable=True)
            result["answer_path"] = str(path)
            if out := getattr(a, "out", None):
                out = out.absolute()
                if out.resolve() != path.resolve():
                    write_artifact(out, data, durable=True)
                result["out_path"] = str(out)
        except (OSError, ValueError) as exc:
            result["answer_error"] = str(exc)
    if require_answer and (not result.get("answer_path") or "answer_error" in result):
        return {"ok": False, "why": result.get("answer_error", "no stable completed assistant reply was observed")} | notices
    # A follow-up has its own exact prompt/ID proof above. Settle that xhigh
    # turn without harvesting META from the original research request.
    if complete and current_reply and mode == "xhigh" and current_reply.get("mode") == "xhigh":
        result["research_complete"] = True
    turn = s.get("research")
    if complete and dispatch and turn and turn == f.get("research"):
        result["research_complete"] = True
        if dispatch.get("meta_requested") and (text := original(plain(turn.get("metaLine")), dispatch["message"])):
            result.update(meta=text, meta_label=dispatch.get("label"))
    return result


def status(a):
    return say(conversation_status(a))


def read(a):
    result = conversation_status(a, require_answer=True)
    if not result["ok"]:
        return say(result)
    if a.raw:
        sys.stdout.buffer.write(Path(result.get("out_path") or result["answer_path"]).read_bytes())
        return 0
    return say({key: result[key] for key in ("ok", "url", "state", "turn_state", "answer_path", "out_path") if key in result})


def conversation_mode(url, rows):
    return next((row["mode"] for row in reversed(rows)
                 if conversation_identity(row.get("url")) == conversation_identity(url) and row.get("mode")),
                "xhigh" if STANDALONE_CONV.fullmatch(url) else "project")


def stop(a):
    """Stop the saved provider turn of a closed stream or a recorded conversation."""
    mode = None
    if not CONV.fullmatch(a.url):
        return say({"ok": False, "why": "invalid conversation URL"})
    if a.close_request:
        from crew_callbacks import streams

        row = streams().get(a.label, {})
        closure = row.get("provider_close") or {}
        if (row.get("state") != "closed" or row.get("url") != a.url
                or closure.get("request_id") != a.close_request or closure.get("pending") is not True):
            return say({"ok": False, "why": "closed conversation binding changed"})
        mode = row.get("mode")
    else:
        rows = recorded()
        if a.url not in [r.get("url") for r in rows]:
            return say({"ok": False, "why": "stop acts only on conversations this script recorded in " + LOG})
        mode = conversation_mode(a.url, rows)
    res, problem = session(STOP_JS.replace("%READ%", READ_JS).replace("__PARAMS__", json.dumps({"url": a.url})),
                           65, a.browser, mode=mode or conversation_mode(a.url, []))
    if res is None:
        result = {"ok": False, "why": problem}
        if isinstance(problem, PreSendFailure) and not isinstance(problem, PoolBusy):
            result["reachable"] = False
        return say(result)
    return say(dict(res, url=a.url, checked=now()))


REPLY_JS = r"""async (page) => {
  const P = __PARAMS__;
  const out = {sent: false, url: P.url};
  const done = (o) => JSON.stringify(Object.assign(out, o));
""" + COMMON_JS + SAVED_SUBMISSION_JS + r"""
  try {
    const read = () => page.evaluate(([src, message]) => (%READ%)(src, null, message, false, true),
      [STOP.source, P.message]).then(rememberNotices);
    const reached = s => s && s.url === P.url && !s.login;
    const complete = s => reached(s) && s.user > 0 && s.composer === 1 &&
      s.turn_state === 'complete' && !s.stop && !s.recovering && !s.dialogs.length;
    const changed = (a, b) => a.reply_length !== b.reply_length || a.reply_tail !== b.reply_tail ||
      a.latest_user_id !== b.latest_user_id || JSON.stringify(a.statuses) !== JSON.stringify(b.statuses);
    const active = s => s.stop > 0 || s.turn_state === 'in_progress' || s.recovering;
    const hasSubmission = s => s.submitted_user_match || s.submitted_user_id;
    let a = await loadConversation(P.url, read, reached,
      s => (s.user > 0 && s.composer === 1) || active(s));
    if (a?.load_limited) return done(loadLimit);
    if (!reached(a) || !a.user) return done({ok: false, why: 'the recorded conversation did not load'});
    await sleep(6000);
    let b = await read();
    if (b.load_limited) return done(loadLimit);
    if (!reached(b)) return done({ok: false, why: 'the conversation changed during the check'});
    // Like status, allow one settling sample when the saved turn hydrates on
    // navigation. Require two consecutive completed, unchanged readings; do
    // not discard evidence of an existing batch or follow a different user.
    if (!hasSubmission(a) && !hasSubmission(b) && complete(b) &&
        a.latest_user_id === b.latest_user_id && (!complete(a) || changed(a, b))) {
      a = b;
      await sleep(6000);
      b = await read();
      if (b.load_limited) return done(loadLimit);
      if (!reached(b)) return done({ok: false, why: 'the conversation changed during the check'});
    }
    // A visible exact batch is send evidence, even while that turn is active.
    // Confirm it from this saved document, or retain uncertainty; never release
    // the batch as a pre-send refusal and enqueue the same work again.
    if (hasSubmission(a) || hasSubmission(b)) {
      out.sent = 'unknown';
      out.already_submitted = true;
      if (!a.submitted_user_id || a.submitted_user_id !== b.submitted_user_id ||
          a.latest_user_id !== b.submitted_user_id || b.latest_user_id !== b.submitted_user_id ||
          a.dialogs.length || b.dialogs.length) return done({ok: false, why: 'uncertain'});
      return done({ok: true, sent: true, user_message_id: b.submitted_user_id,
        observed_at: new Date().toISOString(), activity:
          complete(a) && complete(b) && !changed(a, b) ? 'stopped' :
          active(a) || active(b) || changed(a, b) ? 'working' : 'unknown'});
    }
    if (active(a) || active(b) || changed(a, b))
      return done({ok: false, sent: false, busy: true, why: 'turn is still active'});
    if (!complete(a) || !complete(b))
      return done({ok: false, why: 'turn completion could not be confirmed from two stable rendered readings'});
    const s = await look();
    if (s.url !== P.url || s.editors !== 1 || s.login || s.dialogs.length || s.alerts.length || NOTICE.test(s.near))
      return done({ok: false, why: 'composer unavailable or a dialog or notice is shown'});
    const conflict = inspectDraft(P.savedDraft, s.text, P.url);
    if (conflict) return done(conflict);
    if (s.text !== '' && !(await clearDraft(P.url, P.savedDraft.text)))
      return done({ok: false, why: 'composer changed before clearing the saved draft'});
    out.typed = await page.evaluate(([url, sel, message]) => {
      const editors = document.querySelectorAll(sel);
      if (location.href !== url || editors.length !== 1 || (""" + COMPOSER_TEXT_JS + r""")(editors[0]) !== '') return false;
      editors[0].focus();
      document.execCommand('insertText', false, message);
      return (""" + COMPOSER_TEXT_JS + r""")(editors[0]) === message;
    }, [P.url, ED, P.message]);
    if (!out.typed) return done({ok: false, why: 'composer changed while typing'});
    await sleep(2500);
    const t = await look();
    if (t.url !== P.url || t.editors !== 1 || t.text !== P.message || t.login ||
        t.dialogs.length || t.alerts.length || NOTICE.test(t.near))
      return done({ok: false, why: 'composer or notices changed after typing'});
    out.sent = 'unknown';
    const clicked = await page.evaluate(([url, sel, message, before, stop]) => {
      const ed = document.querySelectorAll(sel);
      if (location.href !== url || ed.length !== 1 || (""" + COMPOSER_TEXT_JS + r""")(ed[0]) !== message) return 'composer changed';
      const fresh = (%READ%)(stop);
      if (fresh.turn_state !== 'complete' || fresh.stop || fresh.recovering || fresh.dialogs.length || fresh.login ||
          fresh.user < 1 || fresh.latest_user_id !== before.latest_user_id ||
          fresh.reply_length !== before.reply_length || fresh.reply_tail !== before.reply_tail ||
          JSON.stringify(fresh.statuses) !== JSON.stringify(before.statuses)) return 'conversation is no longer complete';
      const bs = [...ed[0].closest('form').querySelectorAll('button[type=submit]')].filter(x => !x.disabled);
      if (bs.length !== 1) return 'send control not found';
      bs[0].click();
      return 'clicked';
    }, [P.url, ED, P.message, b, STOP.source]);
    if (clicked !== 'clicked') { out.sent = false; return done({ok: false, why: clicked}); }
    out.sent = 'clicked';
    out.clicked_at = new Date().toISOString();
    for (let i = 0; i < 45; i++) {
      await sleep(1000);
      const w = await read().catch(() => null);
      if (w?.load_limited) return done({...loadLimit, why: 'uncertain'});
      if (reached(w) && w.submitted_user_id && w.submitted_user_id !== b.latest_user_id) break;
    }
    // Re-open the saved conversation to discard optimistic UI evidence. The
    // exact latest prompt and its new stable ID must agree in two readings.
    const first = await loadSubmission(P.url, read, reached);
    if (first?.load_limited) return done({...loadLimit, why: 'uncertain'});
    if (!reached(first) || !first.submitted_user_id || first.submitted_user_id === b.latest_user_id)
      return done({ok: false, why: 'uncertain'});
    await sleep(6000);
    const second = await read();
    if (second.load_limited) return done({...loadLimit, why: 'uncertain'});
    if (!reached(second) || first.submitted_user_id !== second.submitted_user_id || second.dialogs.length)
      return done({ok: false, why: 'uncertain'});
    out.user_message_id = second.submitted_user_id;
    out.observed_at = new Date().toISOString();
    out.activity = complete(first) && complete(second) && !changed(first, second) ? 'stopped' :
      active(first) || active(second) || changed(first, second) ? 'working' : 'unknown';
    return done({ok: true, sent: true});
  } catch (e) {
    return done({ok: false, why: out.sent ? 'uncertain' : 'error', error: String(e).slice(0, 400)});
  }
}"""


def reply(a):
    """Post one exact mail batch into its recorded, positively completed conversation."""
    rows = recorded()
    if not CONV.fullmatch(a.url) or a.url not in [r.get("url") for r in rows]:
        return say({"ok": False, "sent": False, "why": "reply acts only on recorded conversations"})
    if not a.message.strip() or a.message.endswith("\n") or len(a.message.encode("utf-8")) > 24 * 1024:
        return say({"ok": False, "sent": False, "why": "reply must be non-empty, at most 24 KiB, and have no trailing newline"})
    label = a.label or next((r["label"] for r in reversed(rows) if r.get("url") == a.url and r.get("label")), "")
    mode = conversation_mode(a.url, rows)
    if getattr(a, "mode", None) not in (None, mode):
        return say({"ok": False, "sent": False, "why": "reply mode differs from the recorded conversation"})
    launch = getattr(a, "launch", None)
    fingerprint = hashlib.sha256(a.message.encode("utf-8")).hexdigest()
    if launch and getattr(a, "prompt_sha256", None) != fingerprint:
        return say({"ok": False, "sent": False, "why": "reply fingerprint differs from the admitted batch"})
    pending = pending_send("reply", a.message, a.url)
    if pending.exists():
        return say({"ok": False, "why": "this reply has an unresolved send", "url": a.url})
    # Core also fences each action. Keep the adapter's independent exact-message
    # fence when a caller loses the Core acknowledgement or invokes it directly.
    attempts = [r for r in rows if r.get("kind") == "reply" and r.get("url") == a.url
                and r.get("message") == a.message and (not launch or r.get("launch") == launch)]
    if any(r.get("ok") is True or r.get("why") == "uncertain" for r in attempts):
        return say({"ok": False, "why": "this reply already has send evidence", "url": a.url})
    metadata = {"kind": "reply", "url": a.url, "label": label, "started": now(), "mode": mode,
                "browser": a.browser, "message": a.message, "prompt_id": pending.name,
                "prompt_sha256": fingerprint}
    if launch:
        metadata["launch"] = launch
    persisted = False
    def dispatch():
        nonlocal persisted
        if not persisted:
            # This is durable before the browser program can click, including
            # when its process dies without returning any acknowledgement.
            record(metadata | {"ok": False, "why": "uncertain", "reply_dispatch": True})
            persisted = True
    res, problem, draft_artifact = draft_session(
        REPLY_JS.replace("%READ%", READ_JS), {"url": a.url, "message": a.message},
        kind="reply", label=label or "unlabelled", pending=pending, browser=a.browser,
        mode=mode, wait=240, dispatch=dispatch,
        pending_metadata=metadata | {"ok": False, "why": "uncertain", "reply_dispatch": True},
    )
    if res is None:
        if isinstance(problem, PreSendFailure):
            pending.unlink(missing_ok=True)
            if persisted:
                record(metadata | {"ok": False, "sent": False, "reply_result": True, "why": str(problem)})
            return say({"ok": False, "sent": False, "why": problem, "url": a.url} | draft_artifact)
        dispatch()
        return say({"ok": False, "why": "uncertain", "url": a.url} | draft_artifact)
    notices = notice_metadata(res)
    if res.get("sent") is False:
        pending.unlink(missing_ok=True)
        if persisted:
            record(metadata | {"ok": False, "sent": False, "reply_result": True,
                               "why": res.get("why") or "turn is still active"})
        return say({key: res[key] for key in ("busy", "why", "already_submitted") if key in res}
                   | {"ok": False, "sent": False, "url": a.url} | draft_artifact | notices)
    dispatch()
    user_id = res.get("user_message_id")
    if res.get("ok") is True and res.get("sent") is True and res.get("url") == a.url and re.fullmatch(r"[A-Za-z0-9_-]{1,128}", user_id or ""):
        observed = res.get("observed_at") or observed_now()
        activity = res.get("activity") if res.get("activity") in ("working", "stopped") else "unknown"
        readback = {"url": a.url, "user_message_id": user_id, "state": activity, "observed_at": observed}
        if not record(metadata | {"ok": True, "sent": True, "reply_result": True,
                                  "readback": readback, "activity": activity} | draft_artifact, readback=True):
            return say({"ok": False, "why": "uncertain", "url": a.url} | draft_artifact | notices)
        pending.unlink(missing_ok=True)
        return say({"ok": True, "sent": True, "url": a.url, "user_message_id": user_id,
                    "prompt_sha256": fingerprint, "activity": activity, "observed_at": observed} | draft_artifact | notices)
    return say({"ok": False, "why": "uncertain", "url": a.url} | draft_artifact | notices)


def operation_lock_identity(a):
    if a.cmd == "submit":
        return pending_send("submit", a.message).name
    if a.cmd == "reconcile":
        rows = [r for r in recorded() + pending_submissions()
                if r.get("label") == a.label and r.get("mode") == a.mode
                and getattr(a, "launch", None) and r.get("launch") == a.launch]
        prompts = {r.get("prompt_id") for r in rows}
        if len(prompts) == 1 and not any(r.get("kind") == "reply" for r in rows):
            prompt_id = next(iter(prompts))
            if re.fullmatch(r"[a-f0-9]{64}", prompt_id or ""):
                return prompt_id
        if not a.url or (a.message and not rows):
            return pending_send("submit", a.message).name
    # A project-name slug change must not create a second mutation lease.
    return hashlib.sha256(json.dumps(conversation_identity(a.url) or a.url).encode()).hexdigest()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--browser", choices=CHATGPT_BROWSERS)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("submit"); s.add_argument("--project"); s.add_argument("--message", required=True)
    s.add_argument("--label", default=""); s.add_argument("--again", action="store_true")
    s.add_argument("--launch"); s.add_argument("--prompt-sha256")
    s.add_argument("--mode", choices=("project", "xhigh"), default="project",
                   help="Pro in example-project for engineering, or Extra High for research")
    t = sub.add_parser("status")
    read_parser = sub.add_parser("read")
    for parser in (t, read_parser):
        parser.add_argument("--url", required=True)
        parser.add_argument("--label")
        parser.add_argument("--mode", choices=("project", "xhigh"))
    read_parser.add_argument("--out", type=Path)
    read_parser.add_argument("--raw", action="store_true")
    t.add_argument("--collect-meta", action="store_true", help=argparse.SUPPRESS)
    r = sub.add_parser("reconcile"); r.add_argument("--url"); r.add_argument("--launch")
    r.add_argument("--previous-url")
    r.add_argument("--label", required=True); r.add_argument("--message"); r.add_argument("--prompt-sha256")
    r.add_argument("--mode", choices=("project", "xhigh"), default="xhigh")
    k = sub.add_parser("stop"); k.add_argument("--url", required=True)
    k.add_argument("--label", help=argparse.SUPPRESS)
    k.add_argument("--close-request", help=argparse.SUPPRESS)
    y = sub.add_parser("reply"); y.add_argument("--url", required=True); y.add_argument("--message", required=True)
    y.add_argument("--label", default="")
    y.add_argument("--launch"); y.add_argument("--prompt-sha256")
    y.add_argument("--mode", choices=("project", "xhigh"))
    a = ap.parse_args()
    if a.cmd == "submit" and a.mode == "project" and not a.project:
        s.error("--project is required in project mode")
    if a.cmd == "submit" and a.mode == "xhigh" and a.project and a.project.casefold() == "example-project":
        s.error("the example-project project uses Pro for engineering")
    try:
        a.browser = select(a.browser)
        if a.browser not in CHATGPT_BROWSERS:
            raise ValueError("ChatGPT uses the local extension or remote")
        command(a.browser)
    except ValueError as exc:
        ap.error(str(exc))
    identity = operation_lock_identity(a)
    # Let the session close its owned tab before the caller receives an interrupt.
    def interrupt(signum, _):
        signal.signal(signum, signal.SIG_IGN)
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, interrupt)
    handler = {"submit": submit, "stop": stop, "reply": reply, "reconcile": reconcile, "status": status, "read": read}[a.cmd]
    try:
        with locked(identity, directory=Path(OUT) / "locks", blocking=False):
            return handler(a)
    except LockBusy:
        return say({"ok": False, "sent": False, "skipped": True, "why": "the ChatGPT prompt or conversation is in use"})


if __name__ == "__main__":
    sys.exit(main())
