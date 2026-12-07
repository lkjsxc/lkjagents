"""Admission and private identity for Gemini Web dispatches."""
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import time

from browser_runtime import browser_directory, private_dir, private_open
from browser_tabs import web_slot_preserved
from crew_private import write_artifact
from gemini_evidence import ORIGINS


TURN_FILE = "web-turn.json"
WEB_ORIGIN = ORIGINS["web"]
CONVERSATION_URL = re.compile(re.escape(WEB_ORIGIN) + r"/app/[A-Za-z0-9_-]+")
# Match the renderer's whitespace normalization without folding punctuation or case.
WEB_SPACE = re.compile(r"[ \t\n\r\f\v\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]+")


def prompt_digest(prompt):
    return hashlib.sha256(WEB_SPACE.sub(" ", prompt).strip(" ").encode()).hexdigest()


class WebSlotTimeout(TimeoutError):
    pass


@contextmanager
def web_slot(base, deadline):
    private_dir(base)
    state = Path(os.environ.get("CREW_STATE", base.parent))
    browser_dirs = (browser_directory(state), browser_directory(state, instance="gemini"))
    with ExitStack() as files:
        slots = [files.enter_context(open(base / f"web-slot-{i}.lock", "a", opener=private_open))
                 for i in range(2)]
        flags = fcntl.LOCK_EX | fcntl.LOCK_NB
        while deadline > time.monotonic():
            for index, slot in enumerate(slots):
                try:
                    fcntl.flock(slot, flags)
                except BlockingIOError:
                    continue
                if any(web_slot_preserved(directory, index) for directory in browser_dirs):
                    fcntl.flock(slot, fcntl.LOCK_UN)
                    continue
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                yield remaining, index
                return
            time.sleep(min(0.1, max(0, deadline - time.monotonic())))
    raise WebSlotTimeout("Gemini Web slot deadline expired before opening a tab")


@contextmanager
def turn_lock(directory):
    with open(directory / "web-turn.lock", "a", opener=private_open) as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise RuntimeError("this Gemini Web run is already in use") from exc
        yield


def save_turn(directory, identity):
    filename = "task-turn.json" if identity.get("route") == "task" else TURN_FILE
    write_artifact(directory / filename, (json.dumps(identity, indent=2) + "\n").encode(), durable=True)


WEB_PROMPT_MATCH = r"""
 const conversationURL = () => location.origin === task.origin &&
   /^\/app\/[a-z0-9_-]+\/?$/i.test(location.pathname) ?
   location.origin + location.pathname.replace(/\/$/, "") : null;
 const visible = el => !!(el?.getClientRects().length && getComputedStyle(el).visibility === "visible");
 const queries = () => [...document.querySelectorAll("user-query")];
 const candidates = query => {
   const lines = [...query.querySelectorAll(".query-text-line")];
   const values = [query.innerText, query.textContent, lines.map(el => el.innerText).join("\n")];
   for (const part of query.querySelectorAll('.query-text,[data-test-id="query-text"],.query-content'))
     values.push(part.innerText, part.textContent);
   return [...new Set(values.map(value => value?.replace(/\s+/g, " ").trim()).filter(Boolean))];
 };
 const exactQuery = async url => {
   const [query, extra] = queries();
   if (!query || extra || !visible(query)) return null;
   for (const text of candidates(query)) {
     const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
     const hex = [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, "0")).join("");
     if (hex !== task.prompt_sha256) continue;
     const current = queries();
     if (conversationURL() === url && current.length === 1 && current[0] === query &&
         visible(query) && candidates(query).includes(text)) return {query,text};
   }
   return null;
 };
"""
