"""Stream attempt journals through the real CLI/Core, with no browser sends."""
import hashlib
import json
from pathlib import Path
import tempfile
import subprocess
import unittest

from tests.m3.support import Resident

OLD = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
NEW = OLD[:-1] + "2"
THIRD = OLD[:-1] + "3"


class StreamFenceTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="crew-stream-fences-")))
        self.core = self.enterContext(Resident(root / "state"))

    def call(self, operation, **body):
        value = self.core.callback(operation, body)
        value.pop("request_id", None)
        return value

    def refuses(self, operation, reason, **body):
        reply = self.core.run("_callback", operation, input=json.dumps(body), ok=False)
        self.assertEqual(reply.returncode, 2, reply.stdout + reply.stderr)
        value = json.loads(reply.stderr or reply.stdout)
        self.assertEqual(value["reason"], reason)

    def row(self, name="fixture"):
        return self.core.streams()[name]

    def seed(self, state="stopped", *, name="fixture", stale=False):
        self.core.seed_streams({name: {"state": state, "url": OLD, "browser": "local-extension",
                                     "prompt": "owned-prompt.md", "mode": "project", "parent": "lead",
                                     "tracking_id": f"fixture-tracking-{name}",
                                     "last_check": state, "last_check_complete": state == "stopped",
                                     "started": "2020-01-01T00:00:00Z" if stale else "2026-11-23T00:00:00Z"}})

    def begin(self, name="fixture"):
        return self.call("stream-begin", name=name, prompt="owned-prompt.md",
                         prompt_sha256=hashlib.sha256(b"owned prompt").hexdigest(),
                         browser="local-extension", mode="project", parent="lead")["launch"]

    def observe(self, *, name="fixture", state="stopped", watch=True):
        return self.call("stream-observe", name=name, watch=watch, tracking_id=self.row(name).get("tracking_id"),
                         observation={"ok": True, "state": state, "url": self.row(name)["url"],
                                      "changing": False, "turn_state": "complete" if state == "stopped" else "in_progress"})

    def crash_restart(self):
        self.core.process.kill()
        self.core.process.wait(timeout=5)
        self.core.process = None
        self.core.start()

    def test_launch_result_replay_survives_restart_and_later_lifetime(self):
        launch = self.begin()
        self.assertTrue(self.call("stream-dispatch", launch=launch)["permit"])
        result = {"ok": True, "url": OLD}
        response = self.call("stream-result", launch=launch, result=result)
        self.crash_restart()
        self.assertEqual(self.call("stream-result", launch=launch, result=result), response)
        self.observe(watch=False)
        second = self.begin()
        self.assertTrue(self.call("stream-dispatch", launch=second)["permit"])
        self.call("stream-result", launch=second, result={"ok": True, "url": NEW})
        current = self.row()
        self.assertEqual(self.call("stream-result", launch=launch, result=result), response)
        self.assertEqual(self.row(), current)
        self.assertFalse(self.call("stream-dispatch", launch=launch)["permit"])
        self.refuses("stream-result", "stream_result_conflict", launch=launch,
                     result={"ok": False, "sent": False})
        self.assertEqual(self.row(), current)

    def test_launch_fence_survives_retracking_done_and_projection_loss(self):
        launch = self.begin()
        for url in (OLD, NEW):
            self.refuses("stream-track", "stream_dispatch_fenced", name="fixture", row={"url": url})
        self.assertTrue(self.call("stream-dispatch", launch=launch)["permit"])
        self.call("stream-result", launch=launch,
                  result={"ok": False, "sent": True, "why": "response disappeared"})
        self.refuses("stream-track", "stream_dispatch_fenced", name="fixture", row={"url": NEW})
        self.refuses("stream-control", "stream_fenced", name="fixture", action="rearm")
        report = self.core.run("done", "--from", "chatgpt:fixture", "--conversation",
                               "fixture-tracking-fixture", "Previous conversation finished.")
        self.assertEqual(report["outcome"], "late_report")
        # This mutant removes the replaceable projection. The historical attempt
        # must still forbid a second browser admission.
        self.seed()
        self.crash_restart()
        self.refuses("stream-track", "stream_dispatch_fenced", name="fixture", row={"url": NEW})
        reply = self.core.run("_callback", "stream-begin", input=json.dumps({
            "name": "fixture", "prompt": "owned-prompt.md", "prompt_sha256": "a" * 64,
            "browser": "local", "mode": "project", "parent": "lead"}), ok=False)
        self.assertEqual(reply.returncode, 2)
        self.assertIn("stream_dispatch_fenced", reply.stdout + reply.stderr)
        self.assertEqual(self.core.sql("SELECT count(*) FROM events WHERE kind='stream_dispatch'"), [(1,)])

    def test_launch_known_no_send_with_url_restores_a_retryable_row(self):
        launch = self.begin()
        self.call("stream-dispatch", launch=launch)
        result = {"ok": False, "sent": False, "url": OLD, "why": "guard refused before input"}
        response = self.call("stream-result", launch=launch, result=result)
        self.assertEqual(response["stage"], "refused")
        self.assertNotIn("fixture", self.core.streams())
        self.assertEqual(self.call("stream-result", launch=launch, result=result), response)
        self.assertNotEqual(self.begin(), launch)

    def test_cancel_restores_previous_row_and_replays_without_rewriting(self):
        self.seed()
        before = self.row()
        launch = self.begin()
        response = self.call("stream-cancel", launch=launch)
        self.assertTrue(response["cancelled"])
        self.assertEqual(self.row(), before)
        self.assertFalse(self.call("stream-dispatch", launch=launch)["permit"])
        successor = self.begin()
        self.assertTrue(self.call("stream-dispatch", launch=successor)["permit"])
        self.assertFalse(self.call("stream-cancel", launch=successor)["cancelled"])
        self.crash_restart()
        current = self.row()
        self.assertEqual(self.call("stream-cancel", launch=launch), response)
        self.assertEqual(self.row(), current)

    def test_unfenced_projection_states_can_retarget_without_erasing_attempt_fences(self):
        # Durable attempt journals, covered above, own resend fencing. A bare
        # projection status without a native live observation cannot invent one.
        for state in ("unknown", "working"):
            self.seed(state)
            self.call("stream-track", name="fixture", row={"url": NEW})
            self.assertEqual(self.row()["url"], NEW)
        self.refuses("stream-track", "stream_url", name="new", row={"url": "https://chatgpt.com/c/bad?send=again"})

    def test_fresh_launch_reconciliation_archives_and_clears_previous_checkout(self):
        self.seed("working")
        checkout = self.core.state.parent / "old-checkout"
        subprocess.run(["git", "init", "-q", str(checkout)], check=True)
        self.core.run("checkout", checkout, "--from", "chatgpt:fixture")
        self.observe(watch=False)
        launch = self.begin()
        self.assertTrue(self.call("stream-dispatch", launch=launch)["permit"])
        self.call("stream-result", launch=launch, result={"ok": False, "sent": True, "why": "lost response"})
        self.call("stream-reconcile", name="fixture", launch=launch,
                  prompt_sha256=hashlib.sha256(b"owned prompt").hexdigest(),
                  readback={"url": NEW, "user_message_id": "new-owned-message", "state": "stopped"})
        row = self.row()
        self.assertEqual(row["tracking_id"], launch)
        self.assertNotIn("checkout", row)
        self.assertNotIn("checkout_lifetime", row)
        self.assertEqual(row["history"][0]["checkout"], str(checkout))
        self.assertEqual(row["history"][0]["checkout_lifetime"]["id"], "fixture-tracking-fixture")

    def test_continuation_result_replay_never_reauthorizes_or_rewrites(self):
        self.seed("working")
        checkout = self.core.state.parent / "checkout"
        subprocess.run(["git", "init", "-q", str(checkout)], check=True)
        self.core.run("checkout", checkout, "--from", "chatgpt:fixture")
        self.observe(watch=False)
        first = self.observe()
        action = first["action_id"]
        pending = self.core.meta("stream-continuation:" + action)
        self.assertEqual(self.observe()["action_id"], action)
        self.assertEqual(self.core.meta("stream-continuation:" + action), pending)
        self.assertTrue(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        self.assertFalse(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        self.crash_restart()
        result = {"ok": True, "url": NEW}
        response = self.call("stream-continue-result", name="fixture", action_id=action, result=result)
        self.assertEqual(self.call("stream-continue-result", name="fixture", action_id=action, result=result), response)
        self.observe(watch=False)
        next_action = self.observe()["action_id"]
        self.assertNotEqual(next_action, action)
        self.assertTrue(self.call("stream-continue", name="fixture", action_id=next_action)["permit"])
        self.call("stream-continue-result", name="fixture", action_id=next_action, result={"ok": True, "url": THIRD})
        current = self.row()
        self.assertEqual(self.call("stream-continue-result", name="fixture", action_id=action, result=result), response)
        self.assertFalse(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        self.assertEqual(self.row(), current)
        self.assertEqual((current["continuations"], [row["url"] for row in current["history"]]), (2, [OLD, NEW]))
        self.assertEqual(current["checkout"], str(checkout))
        self.assertEqual(current["checkout_lifetime"]["id"], next_action)
        self.assertEqual(current["checkout_inherited_from"], action)
        self.assertEqual([row["checkout_lifetime"]["id"] for row in current["history"]],
                         ["fixture-tracking-fixture", action])
        self.assertTrue(all(row["checkout"] == str(checkout) for row in current["history"]))

    def test_uncertain_continuation_stays_fenced_after_restart(self):
        self.seed()
        action = self.observe()["action_id"]
        self.assertEqual(self.observe()["action_id"], action)
        self.assertTrue(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        result = {"ok": False, "sent": True, "why": "transport broke after click"}
        response = self.call("stream-continue-result", name="fixture", action_id=action, result=result)
        self.crash_restart()
        current = self.row()
        self.assertEqual(current["state"], "unconfirmed")
        self.assertFalse(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        self.assertEqual(self.call("stream-continue-result", name="fixture", action_id=action, result=result), response)
        self.refuses("stream-continue-result", "stream_result_conflict", name="fixture", action_id=action,
                     result={"ok": True, "url": NEW})
        self.refuses("stream-track", "stream_dispatch_fenced", name="fixture", row={"url": NEW})
        self.assertEqual(self.row(), current)

    def test_positive_no_send_can_retry_with_a_new_action_only(self):
        self.seed()
        action = self.observe()["action_id"]
        self.assertTrue(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        result = {"ok": False, "sent": False, "url": OLD, "why": "pre-send guard refused"}
        response = self.call("stream-continue-result", name="fixture", action_id=action, result=result)
        self.assertEqual(response["state"], "stopped")
        self.assertEqual(self.call("stream-continue-result", name="fixture", action_id=action, result=result), response)
        next_action = self.observe()["action_id"]
        self.assertNotEqual(next_action, action)
        self.assertFalse(self.call("stream-continue", name="fixture", action_id=action)["permit"])
        self.assertTrue(self.call("stream-continue", name="fixture", action_id=next_action)["permit"])
        self.call("stream-continue-result", name="fixture", action_id=next_action, result={"ok": True, "url": NEW})
        self.assertEqual(self.row()["continuations"], 1)

    def test_other_failures_and_malformed_confirmation_remain_unknown(self):
        for index, result in enumerate(({"ok": False, "why": "provider error"},
                       {"ok": False, "sent": True, "why": "timeout"},
                       {"ok": True, "url": "https://chatgpt.com/c/invalid?redirect=elsewhere"})):
            with self.subTest(result=result):
                name = "case" + str(index)
                self.seed(name=name)
                action = self.observe(name=name)["action_id"]
                self.call("stream-continue", name=name, action_id=action)
                self.call("stream-continue-result", name=name, action_id=action, result=result)
                self.assertEqual(self.row(name)["state"], "unconfirmed")
                self.assertIsNone(self.observe(name=name)["action"])
                self.assertFalse(self.call("stream-continue", name=name, action_id=action)["permit"])


if __name__ == "__main__":
    unittest.main()
