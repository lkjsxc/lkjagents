import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
from tests.m3.support import BINARY, Resident


class CouncilTests(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = self.work / "state"
        self.env = {**os.environ, "CREW_STATE": str(self.state)}
        self.fitness = self.state / "evals" / "fitness.json"
        self.crew = BINARY
        self.env["CREW_ADAPTER_ROOT"] = str(ROOT)

    def run_crew(self, *args, cwd=None, ok=True):
        result = subprocess.run(
            [self.crew, *args],
            cwd=cwd or self.work, env=self.env, capture_output=True, text=True, timeout=10,
        )
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(result.stdout, "")
        return result.stderr

    def file(self, name, text):
        path = self.work / name
        path.write_text(text, encoding="utf-8")
        return path

    def test_candidate_finds_local_codex_outside_job_path(self):
        with patch.object(sys, "path", [str(ROOT / "bin"), *sys.path]):
            from crew_council_run import candidate

        home = self.work / "job-home"
        path_bin = self.work / "restricted-path"
        path_bin.mkdir()
        installed = home / ".local/bin/codex"
        installed.parent.mkdir(parents=True)
        installed.write_text('#!/bin/sh\n[ "$*" = "login status" ] || exit 1\nprintf "Logged in using ChatGPT\\n" >&2\n')
        installed.chmod(0o700)
        with patch.dict(os.environ, {"HOME": str(home), "PATH": str(path_bin)}):
            self.assertIsNone(shutil.which("codex"))
            self.assertEqual(candidate("codex-sol", self.work, {"codex-sol"}, None, None),
                             ([str(installed)], None))

    def test_council_and_merge_preserve_independent_answers_offline(self):
        provider_log = self.work / "provider-called"
        trap = self.work / "trap"
        trap.mkdir()
        for name in ("codex", "claude", "crew", "curl"):
            shim = trap / name
            shim.write_text('#!/bin/sh\nprintf called > "$COUNCIL_PROVIDER_LOG"\nexit 1\n')
            shim.chmod(0o700)
        self.env.update(PATH=f"{trap}:{os.environ['PATH']}", COUNCIL_PROVIDER_LOG=str(provider_log))

        source = self.file("picked.md", "Constraints\n古い clients first.\n")
        self.file("unselected.md", "unselected text")
        result = self.run_crew("council", "Which rollout?", "--files", source.name)
        plan_path = Path(result["packet"])
        plan = json.loads(plan_path.read_text())
        self.assertEqual(plan["mode"], "offline")
        self.assertEqual(plan["packet"]["files"], [{"file": str(source), "text": source.read_text()}])
        self.assertEqual({entry["family"] for entry in plan["independent_requests"]}, {"openai", "anthropic", "google"})
        self.assertEqual(plan["merge_passes"], 1)

        reply_a = self.file("gemini.md", "Choose A.\n")
        reply_b = self.file("sol.md", "Choose B. Keep this dissent.\n\n$(touch sentinel)\n")
        result = self.run_crew("council", "--merge", plan_path,
                               "--answer", f"codex-sol={reply_b}", "--answer", f"gemini-web={reply_a}")
        merge_path = Path(result["packet"])
        merge = json.loads(merge_path.read_text())
        self.assertEqual(merge["packet"]["question"], "Which rollout?")
        self.assertEqual(merge["packet"]["files"], plan["packet"]["files"])
        self.assertEqual(merge["merger"]["id"], "claude-opus")
        self.assertEqual(merge["merge_passes"], 1)
        self.assertIn("unresolved disagreements", merge["instruction"])
        self.assertIn("one observation that would resolve each", merge["instruction"])
        self.assertEqual(merge["missing_answers"], ["claude-opus"])
        self.assertEqual(merge["independent_answers"], [
            {"route": "gemini-web", "text": reply_a.read_text()},
            {"route": "codex-sol", "text": reply_b.read_text()},
        ])
        for path in (plan_path, merge_path):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)
        self.assertEqual(sorted(entry.name for entry in self.state.iterdir()), ["council"])
        self.assertFalse(provider_log.exists())
        self.assertFalse((self.work / "sentinel").exists())

    def test_invalid_inputs_leave_no_partial_packet(self):
        large = self.file("large.md", "x" * (64 * 1024 + 1))
        fifo = self.work / "pipe"
        os.mkfifo(fifo)
        self.assertIn("byte limit", self.run_crew("council", "Question", "--files", large, ok=False))
        self.assertIn("regular file", self.run_crew("council", "Question", "--files", fifo, ok=False))
        self.assertFalse(self.state.exists())
        plan = self.run_crew("council", "Question")["packet"]
        reply = self.file("reply.md", "A\n")
        symlink = self.work / "source-link.md"
        symlink.symlink_to(reply)
        self.run_crew("council", "Question", "--files", symlink, ok=False)
        alias = self.work / "same.md"
        alias.hardlink_to(reply)
        self.assertIn("separate answer file", self.run_crew(
            "council", "--merge", plan, "--answer", f"codex-sol={reply}", "--answer", f"gemini-web={alias}", ok=False,
        ))
        self.assertIn("two or three", self.run_crew("council", "--merge", plan, "--answer", f"codex-sol={reply}", ok=False))
        tampered = json.loads(Path(plan).read_text())
        tampered["packet"]["files"] = [{"file": "chosen.md", "text": "text", "extra": "undeclared"}]
        path = self.file("tampered.json", json.dumps(tampered))
        self.assertIn("invalid selected file", self.run_crew(
            "council", "--merge", path, "--answer", f"codex-sol={reply}",
            "--answer", f"gemini-web={self.file('other.md', 'B')}", ok=False,
        ))
        self.assertEqual(len(list((self.state / "council").iterdir())), 1)

    def test_review_pins_commit_and_uses_cross_family_charter_fallback(self):
        for author, expected in (("openai", "claude-opus"), ("anthropic", "codex-sol")):
            with self.subTest(author=author):
                result = self.run_crew("review", "HEAD", "--author-family", author, cwd=ROOT)
                self.assertEqual(result["commit"], subprocess.check_output(
                    ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip())
                self.assertEqual(result["recommendation"]["id"], expected)
                self.assertEqual(result["basis"], "charter")
                self.assertEqual(result["fitness"]["status"], "missing")
        unknown = self.run_crew("review", "HEAD", cwd=ROOT)
        self.assertIsNone(unknown["recommendation"])
        self.assertIn("author's model family", unknown["reason"])
        self.assertIn("local Git commit", self.run_crew(
            "review", "refs/heads/nonexistent-review-fixture", "--author-family", "openai", cwd=ROOT, ok=False,
        ))
        self.assertFalse(self.state.exists())

    def test_only_graded_eligible_routes_override_the_charter(self):
        self.fitness.parent.mkdir(parents=True)
        report = {"status": "ungraded", "source": "fixture grading", "rankings": {
            "review": ["gemini-web", "claude-opus", "codex-sol"],
        }}
        self.fitness.write_text(json.dumps(report))
        result = self.run_crew("route", "review", "--author-family", "google")
        self.assertEqual((result["fitness"]["status"], result["recommendation"]["id"]), ("ungraded", "codex-sol"))
        report["status"] = "graded"
        self.fitness.write_text(json.dumps(report))
        result = self.run_crew("route", "review", "--author-family", "google")
        self.assertEqual((result["basis"], result["recommendation"]["id"]), ("fitness", "claude-opus"))
        result = self.run_crew("route", "review", "--author-family", "anthropic")
        self.assertEqual((result["basis"], result["recommendation"]["id"]), ("charter", "codex-sol"))
        result = self.run_crew("route", "long-reading")
        self.assertEqual((result["fitness"]["status"], result["basis"]), ("no-eligible-grade", "charter"))
        report["rankings"]["long-reading"] = ["gemini-web", "gemini-web", "codex-sol"]
        self.fitness.write_text(json.dumps(report))
        result = self.run_crew("route", "long-reading")
        self.assertEqual((result["fitness"]["status"], result["basis"], result["recommendation"]["id"]),
                         ("sparse", "charter", "gemini-web"))
        self.assertIn("task", result["recommendation"]["command_prefix"])
        self.fitness.write_text("{ broken json")
        result = self.run_crew("route", "long-reading")
        self.assertEqual((result["fitness"]["status"], result["basis"]), ("invalid", "charter"))

    def mock_providers(self):
        checkout = self.work / "checkout"
        bin_dir = checkout / "bin"
        shutil.copytree(ROOT / "bin", bin_dir, ignore=shutil.ignore_patterns("__pycache__"))
        self.env["CREW_ADAPTER_ROOT"] = str(checkout)
        self.provider_dir = self.work / "providers"
        self.provider_dir.mkdir()
        self.state.mkdir()
        self.core = self.enterContext(Resident(self.state, adapter_root=checkout))
        self.env.update(PATH=f"{self.provider_dir}:{os.environ['PATH']}",
                        ANTHROPIC_API_KEY="test override", OPENAI_API_KEY="test override")
        usage = bin_dir / "crew_claude_usage.py"
        source = usage.read_text()
        fixture = '''
def capture(cwd, runtime=None):
    # Match the pinned-runtime capture seam; capture_local supplies both
    # the dedicated workspace and the optional executable.
    check_workspace(cwd)
    checked = int(time.time())
    return {"source": "Claude Code /usage", "observed_at": checked, "buckets": {
        "session": {"used": 10, "resets_at": checked + 3600, "period_seconds": 18000},
        "weekly": {"used": 20, "resets_at": checked + 400000, "period_seconds": 604800},
        "fable": {"used": 19, "resets_at": checked + 400000, "period_seconds": 604800},
    }}
'''
        entry = 'if __name__=="__main__":'
        self.assertEqual(source.count(entry), 1)
        # Both imported maintenance and direct CLI refresh use this fake. Never
        # append after the entry point: that would run the real capture first.
        usage.write_text(source.replace(entry, fixture + "\n" + entry))
        runtime = bin_dir / "browser_runtime.py"
        runtime.write_text(runtime.read_text() + '''
@contextmanager
def automation_extension(*, writer=False):
    assert writer
    yield {"FIXTURE_EXTENSION_OWNER": "ready"}
''')
        common = '''
import json
import time
from pathlib import Path

providers = Path(__file__).resolve().parents[1] / "providers"
if not providers.is_dir():
    providers = Path(__file__).resolve().parents[2] / "providers"

def submit(route, request):
    path = providers / (route + ".input")
    with path.open("xb") as out:
        out.write(request)
    if (providers / "require-parallel").exists() and route != "merge":
        deadline = time.monotonic() + 4
        while len(list(providers.glob("*.input"))) < 3:
            if time.monotonic() > deadline:
                raise RuntimeError("the provider requests did not overlap")
            time.sleep(0.02)
    if (providers / (route + ".fail")).exists():
        raise RuntimeError("fixture lost the response")
    if (providers / (route + ".hold")).exists():
        time.sleep(20)
    return (providers / (route + ".answer")).read_bytes()
'''
        (self.provider_dir / "fixture.py").write_text(common)
        cli = '''
import os
import sys
from fixture import submit

assert not ({"OPENAI_API_KEY", "ANTHROPIC_API_KEY"} & os.environ.keys())
assert list(Path.cwd().iterdir()) == []
args = sys.argv[1:]
if Path(sys.argv[0]).name == "claude":
    if args == ["auth", "status", "--json"]:
        auth = "api_key" if (providers / "claude.api-key").exists() else "claude.ai"
        print(json.dumps({"loggedIn": True, "authMethod": auth, "apiProvider": "firstParty"}))
        sys.exit()
    assert args[args.index("--tools") + 1] == ""
    assert args[args.index("--model") + 1] == "claude-mythos-5-2"
    assert args[args.index("--max-turns") + 1] == "1"
    assert {"--safe-mode", "--strict-mcp-config", "--restricted"} <= set(args)
    assert os.environ["CLAUDE_CODE_MAX_RETRIES"] == "0"
    packet = sys.stdin.buffer.read()
    route = "merge" if "independent_answers" in json.loads(packet) else "claude-opus"
    answer = submit(route, packet).decode()
    print(json.dumps(dict(type="result", subtype="success", is_error=False, num_turns=1, result=answer)))
else:
    if args == ["login", "status"]:
        print("Logged in using ChatGPT", file=sys.stderr)
        sys.exit()
    assert "--ignore-user-config" in args and args[-1] == "-"
    assert "read-only" in args and "shell_tool" in args and "unified_exec" in args
    answer = submit("codex-sol", sys.stdin.buffer.read())
    Path(args[args.index("--output-last-message") + 1]).write_bytes(answer)
'''
        for name in ("claude", "codex"):
            stub = self.provider_dir / name
            stub.write_text(f"#!{sys.executable}\nfrom fixture import Path, json, providers\n" + cli)
            stub.chmod(0o700)
        mock_tab = '''
from provider_meta import REQUEST

class BrowserTab:
    def __init__(self, *, front, browser, client, studio, keep_active, instance, env):
        assert not front and not studio and browser == "local-extension" and client == "crew-gemini"
        assert keep_active and instance is None
        assert env == {"FIXTURE_EXTENSION_OWNER": "ready"}
        self.url = "https://gemini.google.com/app/fixture"
        self.process = self
        self.preserved = False

    def poll(self):
        return None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if not self.preserved:
            (providers / "gemini.closed").touch()

    def preserve(self, *, web_slot):
        assert web_slot in (0, 1)
        self.preserved = True
        return True

    def release_on_exit(self):
        self.preserved = False

    def browser(self, js, timeout):
        marker = "const task = "
        if marker in js and "remy-goal-status-footer/status-done" not in js:
            task, _ = json.JSONDecoder().raw_decode(js.split(marker, 1)[1])
            assert task["exact"] and task["model"] == "neon" and task["task_mode"]
            envelope = task["prompt"]
            packet = envelope.removesuffix(" " + REQUEST)
            assert envelope == packet + " " + REQUEST and "\\n" not in envelope
            json.loads(packet)
            # Both phases use the same exact Quill-aware readback, not
            # textContent alone (which loses logical line boundaries).
            assert "const composerMatches = expected => editor.evaluate" in js
            assert 'if (!element.classList.contains("ql-editor")) return element.textContent === expected;' in js
            assert 'lines.every(line => line.nodeType === Node.ELEMENT_NODE && line.tagName === "P")' in js
            assert 'line.querySelector("p,div,li,pre,blockquote")' in js
            assert 'line.querySelector("br")' in js
            assert 'line.childNodes.length === 1 && line.firstChild.tagName === "BR"' in js
            assert r'return lines.map(line => line.textContent).join("\\n") === expected;' in js
            if "url" not in task:
                assert 'if ((large || task.exact) && !await composerMatches(task.prompt))' in js
                assert 'await editor.fill(task.prompt,' in js
                assert 'document.execCommand("insertText", false, prompt)' in js
                self.envelope = envelope
                return {"state": "prepared", "url": self.url, "route": {
                    "mode": "task", "active_model": "neon", "thinking_level": "Deeper analysis"}}
            assert task["url"] == self.url and envelope == self.envelope
            assert 'page.url() === task.url && (await activeModel())?.model === task.model' in js
            assert '(!task.exact || await composerMatches(task.prompt))' in js
            assert self.preserved
            self.answer = submit("gemini-web", envelope.encode())
            return {"state": "clicked"}
        assert "remy-goal-status-footer/status-done" in js
        meta = providers / "gemini-web.observed"
        observed = json.loads(meta.read_text()) if meta.exists() else {}
        return {"state": "readable", "answer": self.answer.decode(), **observed}
'''
        (bin_dir / "browser_client.py").write_text(common + mock_tab)
        replies = {
            "gemini-web": "  Use A.\n\n",
            "claude-opus": "Use B.\r\n  ",
            "codex-sol": "A, under the stated constraints. $(touch sentinel)\n",
            "merge": "Choose A. B remains preferable without that constraint.\n",
        }
        for route, reply in replies.items():
            (self.provider_dir / f"{route}.answer").write_bytes(reply.encode())
        return {route: reply.encode() for route, reply in replies.items()}

    def test_run_dispatches_exact_packet_in_parallel_then_only_one_merge(self):
        replies = self.mock_providers()
        (self.provider_dir / "require-parallel").touch()
        picked = self.file("picked.md", "  Elected text with 日本語.\n")
        self.file("private-unselected.md", "DO NOT SEND")
        plan = Path(self.run_crew("council", "Which rollout?", "--files", picked)["packet"])
        sha256 = hashlib.sha256(plan.read_bytes()).hexdigest()
        self.assertIn("--authorize-sha256", self.run_crew(
            "council", "--run", plan, "--authorize-sha256", "0" * 64, ok=False))
        self.assertFalse(list(self.provider_dir.glob("*.input")))
        picked.write_text("changed after the plan was elected")

        args = [self.crew, "council", "--run", plan, "--authorize-sha256", sha256]
        with subprocess.Popen(args, cwd=self.work, env=self.env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as first:
            repeated = self.run_crew(*args[1:])
            stdout, stderr = first.communicate(timeout=10)
            self.assertEqual(first.returncode, 0, stderr)
        result = json.loads(stdout)
        self.assertEqual(repeated, result)
        self.assertEqual((result["status"], result["plan_sha256"]), ("complete", sha256))
        packet = Path(result["packet"]).read_bytes()
        self.assertEqual(hashlib.sha256(packet).hexdigest(), result["packet_sha256"])
        self.assertEqual(json.loads(packet)["files"], [{"file": str(picked), "text": "  Elected text with 日本語.\n"}])
        self.assertNotIn(b"DO NOT SEND", packet)
        self.assertNotIn(b"changed after", packet)
        for route, answer in result["routes"].items():
            sent = (self.provider_dir / f"{route}.input").read_bytes()
            if route == "gemini-web":
                self.assertTrue(sent.startswith(packet + b" If you see a concrete issue"))
            else:
                self.assertEqual(sent, packet)
            self.assertEqual(Path(answer["answer"]).read_bytes(), replies[route])
        merge_bytes = (self.provider_dir / "merge.input").read_bytes()
        self.assertEqual(merge_bytes, Path(result["merge"]["packet"]).read_bytes())
        self.assertEqual(hashlib.sha256(merge_bytes).hexdigest(), result["merge"]["packet_sha256"])
        self.assertEqual(json.loads(merge_bytes)["independent_answers"], [
            {"route": route, "text": replies[route].decode()} for route in result["routes"]
        ])
        self.assertEqual(Path(result["merge"]["answer"]).read_bytes(), replies["merge"])
        self.assertTrue((self.provider_dir / "gemini.closed").is_file())
        run = Path(result["run"])
        for path in [run, *run.rglob("*")]:
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700 if path.is_dir() else 0o600, path)

        plan.unlink()
        self.assertEqual(self.run_crew("council", "--resume", run), result)
        self.assertFalse((self.work / "sentinel").exists())
        self.assertFalse(list(self.state.glob("mail/*")))
        self.assertFalse((self.state / "meta.md").exists())
        (run / "packet.json").write_bytes(packet + b" ")
        self.assertIn("saved council hashes", self.run_crew("council", "--resume", run, ok=False))

    def test_council_files_only_owned_terminal_gemini_meta_once(self):
        self.mock_providers()
        observation = "Group fixtures that share setup."
        line = f"META: {observation}"
        log = self.state / "meta.md"
        mail = lambda: self.core.mail()
        # An owned blockquote can flatten to the same text as a plain paragraph.
        for name, reply, owned, terminal, should_file in (
            ("middle", f"Answer.\n\n{line}\n\nMore evidence.", True, None, False),
            ("quoted", f"Answer.\n\n{line}", True, None, False),
            ("unowned", f"Answer.\n\n{line}", False, line, False),
            ("terminal", f"Answer.\n\n{line}\n", True, line, True),
        ):
            with self.subTest(name=name):
                (self.provider_dir / "gemini-web.answer").write_bytes(reply.encode())
                (self.provider_dir / "gemini-web.observed").write_text(
                    json.dumps({"owned": owned, "metaLine": terminal}))
                plan = Path(self.run_crew("council", f"Question for {name}")["packet"])
                result = self.run_crew("council", "--run", plan, "--authorize-sha256",
                                       hashlib.sha256(plan.read_bytes()).hexdigest(), "--available", "gemini-web")
                answer = result["routes"]["gemini-web"]
                self.assertEqual(Path(answer["answer"]).read_bytes(), reply.encode())
                self.assertEqual(self.run_crew("council", "--resume", result["run"],
                                               "--available", "gemini-web"), result)
                self.assertEqual(log.exists(), should_file)
                self.assertEqual(bool(mail()), should_file)
                (self.provider_dir / "gemini-web.input").unlink()
        self.assertEqual(log.read_text().count(observation), 1)
        message, = mail()
        self.assertIn(observation, message["text"])
        self.assertTrue(message["id"].startswith("meta:"))
        metadata, = self.core.sql("SELECT metadata FROM events WHERE kind='meta'")
        self.assertTrue(json.loads(metadata[0])["key"].startswith("provider-meta:gemini:task:"))

    def test_resume_only_dispatches_eligible_unattempted_routes(self):
        replies = self.mock_providers()
        (self.provider_dir / "codex-sol.fail").touch()
        (self.provider_dir / "claude.api-key").touch()
        self.core.callback("limits-observe", {"kind":"weekly","until":9_999_999_999,"by":"fixture"})
        plan = Path(self.run_crew("council", "Question")["packet"])
        sha256 = hashlib.sha256(plan.read_bytes()).hexdigest()
        initial = self.run_crew("council", "--run", plan, "--authorize-sha256", sha256,
                                "--available", "claude-opus", "--available", "codex-sol")
        self.assertEqual(initial["status"], "pending")
        self.assertEqual(initial["routes"]["gemini-web"]["reason"], "route deferred")
        self.assertIn("account limit", initial["routes"]["claude-opus"]["reason"])
        self.assertEqual(initial["routes"]["codex-sol"]["state"], "pending")
        self.assertEqual(initial["merge"]["state"], "waiting")
        self.assertEqual({p.name for p in self.provider_dir.glob("*.input")}, {"codex-sol.input"})
        plan.unlink()
        run = initial["run"]

        self.core.callback("limits-observe", {"kind":"weekly","until":0,"by":"fixture"})
        second = self.run_crew("council", "--resume", run)
        self.assertEqual(second["routes"]["claude-opus"]["reason"], "claude subscription login unavailable")
        self.assertEqual(second["routes"]["gemini-web"]["state"], "answered")
        self.assertEqual(second["routes"]["codex-sol"], initial["routes"]["codex-sol"])
        (self.provider_dir / "claude.api-key").unlink()
        (self.provider_dir / "merge.fail").touch()

        recovered = self.provider_dir / "codex-sol.answer"
        self.assertEqual(recovered.read_bytes(), replies["codex-sol"])
        merge_attempt = self.run_crew("council", "--resume", run, "--answer", f"codex-sol={recovered}")
        self.assertEqual({item["state"] for item in merge_attempt["routes"].values()}, {"answered"})
        self.assertEqual(merge_attempt["merge"]["state"], "pending")
        self.assertEqual(self.run_crew("council", "--resume", run), merge_attempt)
        self.assertIn("cannot replace", self.run_crew(
            "council", "--resume", run, "--answer", f"codex-sol={self.file('replacement', 'other')}", ok=False))
        completed = self.run_crew("council", "--resume", run,
                                  "--answer", f"merge={self.provider_dir / 'merge.answer'}")
        self.assertEqual(completed["status"], "complete")
        self.assertEqual(Path(completed["merge"]["answer"]).read_bytes(), replies["merge"])

    def test_oversize_answer_is_preserved_and_merge_stays_pending(self):
        self.mock_providers()
        large_answer = b"x" * (16 * 1024 + 1)
        (self.provider_dir / "claude-opus.answer").write_bytes(large_answer)
        plan = Path(self.run_crew("council", "Question")["packet"])
        result = self.run_crew("council", "--run", plan, "--authorize-sha256",
                               hashlib.sha256(plan.read_bytes()).hexdigest())
        self.assertEqual(result["status"], "pending")
        self.assertEqual(Path(result["routes"]["claude-opus"]["answer"]).read_bytes(), large_answer)
        self.assertIn("merge limit", result["merge"]["reason"])
        self.assertFalse((self.provider_dir / "merge.input").exists())

    def test_process_kill_leaves_attempt_fenced_before_resume(self):
        self.mock_providers()
        (self.provider_dir / "codex-sol.hold").touch()
        dispatched = self.provider_dir / "codex-sol.input"
        plan = Path(self.run_crew("council", "Question")["packet"])
        args = [self.crew, "council", "--run", plan, "--authorize-sha256",
                hashlib.sha256(plan.read_bytes()).hexdigest(), "--available", "codex-sol"]
        with subprocess.Popen(args, cwd=self.work, env=self.env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, start_new_session=True) as process:
            try:
                deadline = time.monotonic() + 5
                while not dispatched.exists() and time.monotonic() < deadline and process.poll() is None:
                    time.sleep(0.02)
                self.assertTrue(dispatched.is_file())
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
        run, = (path for path in (self.state / "council").iterdir() if len(path.name) == 64)
        result = self.run_crew("council", "--resume", run, "--available", "codex-sol")
        self.assertEqual(result["status"], "pending")
        self.assertEqual(result["routes"]["codex-sol"]["state"], "pending")
        self.assertIn("attempt recorded", result["routes"]["codex-sol"]["reason"])
        self.assertEqual(result["routes"]["codex-sol"]["request_sha256"], result["packet_sha256"])
