"""One live request per route, with read-only inspection of the last run."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile


NATIVES = ("codex", "claude")
STREAMS = ("pro", "xhigh")
GEMINI = ("gemini-web", "gemini-studio")
ROUTES = (*NATIVES, *STREAMS, *GEMINI, "job", "timer", "lead-inbox", "worker-inbox")
HELD = re.compile(
    r"worker_capacity|claude_rest|claude_admission_(?:held|blocked)|owner_recent_input|"
    r"browser_slots_busy|capacity is \d|slots? (?:are |is )?busy|tabs? (?:are |is )?busy|"
    r"capacity (?:wait|full|exhausted)|(?:usage|rate|quota|request) limit|admission hold",
    re.IGNORECASE,
)


def marker(route):
    return "crew-health-" + route + "-ok"


def result(path):
    try:
        value = json.loads(path.read_text().splitlines()[-1])
        return value if isinstance(value, dict) else {}
    except (FileNotFoundError, IndexError, ValueError):
        return {}


class Probe:
    def __init__(self, executable, state, parent, directory):
        self.executable = executable
        self.state = state
        self.parent = parent
        self.directory = directory
        self.prefix = directory.name.rsplit("-", 1)[-1].lower()

    def name(self, route):
        return f"health-{self.prefix}-{route}"

    def call(self, label, *args, prompt=None, timeout=90):
        with (self.directory / f"{label}.out").open("wb") as out, (
            self.directory / f"{label}.err"
        ).open("wb") as err:
            try:
                status = subprocess.run(
                    [self.executable, *args], input=prompt, stdout=out, stderr=err, timeout=timeout
                ).returncode
            except subprocess.TimeoutExpired:
                err.write(f"Command timed out after {timeout}s\n".encode())
                status = 124
        (self.directory / f"{label}.status").write_text(str(status))
        return result(self.directory / f"{label}.out")

    def start(self):
        self.call("core", "status")
        if self.data("core").get("outcome") != "core_ready":
            return
        tasks = {}
        for route in NATIVES:
            tasks[route] = ("spawn", self.name(route), "--kind", route, "--parent", self.parent,
                            "--cwd", str(Path.cwd()), "--task",
                            f"Pull your native inbox on the first wake and run crew done {marker(route)}.")
        for route, mode in zip(STREAMS, ("project", "xhigh")):
            prompt = self.directory / f"{route}.prompt"
            report = (f" and report crew completion with summary {marker(route)} using the project workspace tool"
                      if route == "pro" else "")
            prompt.write_text(f"Reply with exactly {marker(route)}{report}.\n")
            tasks[route] = ("chatgpt", "submit", self.name(route),
                            "--mode", mode, "--parent", self.parent, "--prompt", str(prompt))
        tasks["job"] = ("job", "run", self.name("job"), "--timeout", "30",
                        "--", "/usr/bin/printf", "%s\n", marker("job"))
        tasks["timer"] = ("at", "5s", self.parent, self.name("timer"))
        tasks["lead-inbox"] = ("send", "lead", "--id", self.name("lead-inbox"),
                               f"Crew health inbox probe {self.name('lead-inbox')}.")
        # Browser commands share the real browser service's admission and leases.
        with ThreadPoolExecutor(max_workers=len(tasks) + len(GEMINI)) as pool:
            futures = [pool.submit(self.call, route, *command, timeout=450 if route in STREAMS else 90)
                       for route, command in tasks.items()]
            for route in GEMINI:
                futures.append(pool.submit(
                    self.call, route, "gemini", "ask", "--app", route.removeprefix("gemini-"),
                    "--model", "neon", "--timeout", "240", timeout=310,
                    prompt=f"Reply with exactly: {marker(route)}\n".encode(),
                ))
            for future in futures:
                future.result()

    def data(self, label):
        return result(self.directory / f"{label}.out")

    def error(self, label):
        rc = self.directory / f"{label}.status"
        if not rc.exists() or rc.read_text() == "0":
            return None
        data = self.data(label)
        detail = data.get("message") or data.get("why") or data.get("reason")
        detail = detail or (self.directory / f"{label}.err").read_text().strip()
        detail = " ".join((detail or f"crew exited {rc.read_text()}").split())
        return ("held" if rc.read_text() == "75" or HELD.search(detail) else "failed", detail)

    def mail(self, db, mail_id, recipient):
        row = db.execute("""
            SELECT m.delivery, m.read_at IS NOT NULL, a.state, w.delivered_at IS NOT NULL,
                   json_extract(f.value,'$.state'),
                   a.body_hash=m.body_hash AND a.native_id=m.consuming_native_id
                       AND a.turn_id=m.consuming_turn_id
              FROM mail m
              LEFT JOIN attempts a ON a.mail_id=m.id
              LEFT JOIN wakes w ON w.id='wake:'||m.id AND w.recipient=m.recipient
                   AND w.native_id=m.consuming_native_id
              LEFT JOIN meta f ON f.key='mail-output:'||m.id
             WHERE m.id=? AND m.recipient=?
        """, (mail_id, recipient)).fetchone()
        if not row:
            return "failed", "addressed mail was not recorded"
        delivery, read, attempt, woke, output, bound = row
        if recipient == "lead":
            if read and output == "printed":
                return "ok", "local output confirmed"
            return "failed", f"lead inbox output {output or 'not observed'}"
        if not read or attempt != "consumed" or not bound:
            return "failed", f"addressed mail {delivery}; native turn consumption unconfirmed"
        if not woke:
            return "failed", "native inbox consumed mail without a wake for that row"
        return "ok", ""

    def completion(self, db, route):
        if route == "xhigh":
            return db.execute("""
                SELECT json_extract(metadata,'$.mail_id') FROM events
                 WHERE kind='research_complete' AND json_extract(metadata,'$.stream')=?
            """, (self.name(route),)).fetchone()
        sender = ("chatgpt:" if route in STREAMS else "") + self.name(route)
        return db.execute("""
            SELECT json_extract(metadata,'$.mail_id') FROM events
             WHERE kind='done' AND json_extract(metadata,'$.from')=?
               AND json_extract(metadata,'$.parent')=?
               AND json_extract(metadata,'$.summary')=?
        """, (sender, self.parent, marker(route))).fetchone()

    def route(self, db, route):
        error = self.error(route)
        if error:
            return error
        if route in GEMINI:
            answer = self.directory / f"{route}.out"
            if answer.exists() and answer.read_text().strip() == marker(route):
                return "ok", ""
            return "failed", "answer did not match the probe marker"
        if route == "lead-inbox":
            return self.mail(db, self.name(route), "lead")
        if route in NATIVES:
            request = self.data(route).get("request_id")
            failure = db.execute("SELECT state,failure FROM native_lifecycle WHERE spawn_request=?",
                                 (request,)).fetchone()
            if failure and failure[1]:
                reason = failure[1]
                return ("held" if HELD.search(reason) else "failed", reason)
            # The first wake must use the same addressed inbox as other native work.
            initial = db.execute("""
                SELECT m.id FROM mail m JOIN tasks t ON t.id=m.task_id
                 WHERE m.recipient=? AND json_extract(t.row,'$.spawn_request')=?
            """, (self.name(route), request)).fetchone()
            status, detail = self.mail(db, initial[0] if initial else None, self.name(route))
            if status != "ok":
                return status, "first wake: " + detail
        if route in ("timer", "worker-inbox"):
            timer = self.data("timer").get("id")
            occurrence = db.execute("SELECT mail_id FROM timer_occurrences WHERE timer_id=?",
                                    (timer,)).fetchone()
            if not occurrence:
                return "failed", "timer occurrence was not recorded"
            if route == "timer":
                return "ok", ""
            return self.mail(db, occurrence[0], self.parent)
        if route == "job":
            job = self.data(route).get("id")
            state = result(self.state / "jobs" / str(job) / "exit.json")
            log = self.state / "jobs" / str(job) / "output.log"
            if state.get("exit_code") != 0 or not log.exists() or log.read_text().strip() != marker(route):
                return "failed", f"detached job exit {state.get('exit_code')}; expected exit 0 and marker"
            return self.mail(db, f"job:{job}", self.parent)
        completion = self.completion(db, route)
        if not completion:
            return "failed", "parent completion mail was not recorded"
        status, detail = self.mail(db, completion[0], self.parent)
        if status != "ok" or route not in STREAMS:
            return status, detail
        read_error = self.error(f"{route}-read")
        if read_error:
            return read_error
        answer = self.directory / f"{route}-read.out"
        if not answer.exists() or not re.search(rf"\b{marker(route)}\b", answer.read_text()):
            return "failed", "answer marker was not verified; run crew doctor --finish"
        return "ok", ""

    def finish(self):
        for route in STREAMS:
            if self.data(route).get("ok") and self.error(f"{route}-close") is None:
                if not (self.directory / f"{route}-close.status").exists():
                    self.call(f"{route}-read", "chatgpt", "read", self.name(route), "--raw", timeout=250)
        for route in (*NATIVES, *STREAMS):
            # An uncertain launch can still own a tracked stream, so close it too.
            name = ("chatgpt:" if route in STREAMS else "") + self.name(route)
            self.call(f"{route}-close", "close", name)

    def report(self):
        failed = False
        core_error = self.error("core")
        with closing(sqlite3.connect((self.state / "crew.db").as_uri() + "?mode=ro",
                                     uri=True, timeout=3)) as db:
            db.execute("BEGIN")
            for route in ROUTES:
                status, detail = core_error or self.route(db, route)
                cleanup = self.error(f"{route}-close")
                if cleanup and "not_found" not in cleanup[1] and "missing" not in cleanup[1]:
                    status, detail = "failed", f"{detail}; close: {cleanup[1]}".lstrip("; ")
                failed |= status == "failed"
                suffix = f" ({detail or 'see probe logs'}; run {self.directory})" if status != "ok" else ""
                print(f"{route}: {status}{suffix}")
        return int(failed)


def main(argv, state):
    parser = argparse.ArgumentParser(prog="crew doctor", description="Inspect or run small live crew probes.")
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--run", action="store_true", help="start one probe for each route")
    action.add_argument("--finish", action="store_true", help="read answers and close the probe seats and streams")
    args = parser.parse_args(argv)
    executable = os.environ["CREW_EXECUTABLE"]
    parent = subprocess.check_output([executable, "whoami"], text=True).strip()
    if not re.fullmatch(r"[a-z][a-z0-9_-]{0,31}", parent) or parent in {"lead", "concierge"}:
        parser.error("run from a named native worker that can receive completion wakes")
    os.umask(0o077)
    state = state.resolve()
    root = state / "reports" / "crew-health"
    prefix = f"doctor-{parent}-"
    if args.run:
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        directory = Path(tempfile.mkdtemp(prefix=prefix, dir=root))
        print(f"Probe run {directory}", file=sys.stderr, flush=True)
    else:
        runs = list(root.glob(prefix + "*"))
        if not runs:
            parser.error("no probe run for this worker; start one with --run")
        directory = max(runs, key=lambda run: run.stat().st_mtime_ns)
    probe = Probe(executable, state, parent, directory)
    if args.run:
        probe.start()
    elif args.finish:
        probe.finish()
    return probe.report()
