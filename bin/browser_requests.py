"""Track and complete one prompt dispatched through an owned browser tab."""
from datetime import datetime, timezone
import json
import time
import uuid

from browser_runtime import atomic_write, private_dir
from crew_private import write_artifact


POST_DISPATCH = ("dispatch_unconfirmed", "provider_refused", "provider_error")


def write(path, value):
    atomic_write(path, json.dumps(value, indent=2, ensure_ascii=False) + "\n")


class Attempt:
    """Keep the UTC date of the dispatch boundary for all subsequent updates."""

    def __init__(self, base, app, model, browser):
        self.base = base
        self.record = {"app": app, "model": model, "browser": browser}
        self.path = None
        self.status = None

    def mark(self, status):
        if self.path is None:
            instant = datetime.now(timezone.utc)
            directory = self.base / "attempts" / instant.date().isoformat()
            private_dir(directory.parent)
            private_dir(directory)
            self.path = directory / f"{uuid.uuid4().hex}.json"
            self.record["utc"] = instant.isoformat()
        write(self.path, {**self.record, "status": status})
        self.status = status


def request_counts(base, date, apps, *, observed=None):
    counts = {app: dict.fromkeys(("attempts", "refused", *POST_DISPATCH), 0) for app in apps}
    for path in (base / "attempts" / date).glob("*.json"):
        record = json.loads(path.read_text(encoding="utf-8"))
        app = record["app"]
        count = counts[app]
        if observed is not None and isinstance(record.get("utc"), str):
            observed[app] = max(observed.get(app, ""), record["utc"])
        status = record["status"]
        if status == "refused":
            count[status] += 1
            continue
        count["attempts"] += 1
        if status in POST_DISPATCH:
            count[status] += 1
    return counts


def chatgpt_prompt_counts(path, day, *, observed=None):
    counts = {"Pro": [0, 0], "xhigh": [0, 0]}
    unsettled, confirmed = set(), set()
    try:
        log = open(path, encoding="utf-8")
    except FileNotFoundError:
        return counts
    with log:
        for line in log:
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if not isinstance(row, dict):
                continue
            started = row.get("started")
            if not isinstance(started, str) or started[:10] != day or row.get("kind") == "reply":
                continue
            mode = "xhigh" if row.get("mode") == "xhigh" else "Pro"
            identity = (mode, *(row.get(key) for key in ("label", "prompt_id", "started")))
            if all(isinstance(part, str) and part for part in identity):
                identity += (row.get("launch"),)
                if row.get("ok") is True:
                    if row.get("readback") and identity in confirmed:
                        continue
                    confirmed.add(identity)
                # A recovered conversation URL can replace null. Settlement
                # belongs to the original prompt attempt in either model mode.
                if row.get("ok") is False and row.get("why") == "uncertain":
                    unsettled.add(identity)
                if row.get("ok") is True and row.get("readback") and identity in unsettled:
                    unsettled.remove(identity)
                    counts[mode][1] -= 1
            if observed is not None:
                observed[mode] = max(observed.get(mode, ""), started)
            counts[mode][0 if row.get("ok") else 1] += 1
    return counts


DISPATCH_CLICK = r'''
 const click = async (button, allowed, reason = "the prepared model or send control changed before dispatch",
                      allowContainerHit = false, gate = {}) => {
   const refused = () => JSON.stringify({state:"refused",stage:"dispatch",reason});
   try {
     const account = await accountGate();
     if (account) return JSON.stringify(account);
     if (!await allowed() || await button.count() !== 1 || await button.isDisabled()) return refused();
   } catch { return refused(); }
   try {
     const clicked = await button.evaluate((control, {allowContainerHit,visibility,url,taskMode}) => {
       if (url && location.href !== url) return false;
       if (visibility && document.visibilityState !== visibility) return false;
       if (taskMode !== undefined) {
         const toggles = [...document.querySelectorAll('button[aria-pressed]')].filter(button =>
           button.getClientRects().length && getComputedStyle(button).visibility === "visible");
         const byLabel = label => toggles.filter(button => (button.getAttribute("aria-label") || button.innerText).trim() === label);
         if (taskMode || byLabel("Task").length) {
           const choice = byLabel(taskMode ? "Task" : "Chat");
           if (choice.length !== 1 || choice[0].getAttribute("aria-pressed") !== "true") return false;
         }
       }
       if (control.matches(':disabled,[aria-disabled="true"]') || control.closest('[inert]')) return false;
       // Hidden tabs do not reliably complete Playwright's pointer actionability checks.
       // Check the hit target before clicking so a dialog cannot be bypassed.
       control.scrollIntoView({block:"nearest",inline:"nearest",behavior:"instant"});
       const rect = control.getBoundingClientRect();
       const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
       const containerHit = allowContainerHit && hit?.contains(control) &&
         hit !== document.body && hit !== document.documentElement &&
         getComputedStyle(control).pointerEvents !== "none";
       if (!control.contains(hit) && !containerHit) return false;
       const atClick = {utc:new Date().toISOString(), visibility:document.visibilityState, focused:document.hasFocus()};
       control.click();
       return atClick;
     },{allowContainerHit,...gate},{timeout:5000});
     return clicked ? JSON.stringify({state:"clicked", ...clicked}) : refused();
   } catch {
     return JSON.stringify({state:"dispatch_unconfirmed"});
   }
 };
'''


def dispatch_turn(tab, turn):
    try:
        return tab.browser(turn, timeout=15)
    except (RuntimeError, TimeoutError):
        # A lost browser reply can follow a successful click. Observe without retrying it.
        if tab.process.poll() is not None:
            raise
        return {"state": "dispatch_unconfirmed"}


def observe_result(tab, observe, deadline, attempt, *, provider="Gemini", observation_interval=2, on_view=None):
    submitted = False
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            view = tab.browser(observe, timeout=min(12, remaining))
        except (RuntimeError, TimeoutError):
            if tab.process.poll() is not None:
                raise
        else:
            if on_view is not None:
                on_view(view)
            if view["state"] != "waiting":
                return view
            if not submitted and view.get("submitted"):
                attempt.mark("dispatched")
                submitted = True
        time.sleep(min(observation_interval, max(0, deadline - time.monotonic())))
    if submitted:
        return {"state": "deadline", "stage": "response", "reason": f"{provider} response deadline expired"}
    return {"state": "dispatch_unconfirmed", "stage": "dispatch",
            "reason": f"{provider} did not show a submitted turn before the deadline"}


def save_result(run_dir, model, result, *, exact=False):
    if result["state"] == "readable":
        answer = result["answer"]
        text = answer if exact else answer.rstrip() + "\n"
        write_artifact(run_dir / "01.raw.md", text.encode(), durable=True)
    saved = {key: value for key, value in result.items() if key != "answer"}
    data = json.dumps({"model": model, **saved}, indent=2, ensure_ascii=False) + "\n"
    write_artifact(run_dir / "01.result.json", data.encode(), durable=True)
    return saved


def readable_answer(run_dir):
    try:
        result = json.loads((run_dir / "01.result.json").read_text(encoding="utf-8"))
    except FileNotFoundError:
        return False
    return result["state"] == "readable" and (run_dir / "01.raw.md").is_file()


def stopped(signum, frame):
    raise KeyboardInterrupt("owned runner interrupted")
