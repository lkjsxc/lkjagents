"""ChatGPT addressed-mail worker routing, with no provider or live Store I/O."""
import contextlib
import hashlib
import io
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bin"))
import crew_stream_worker as worker


URL = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
MESSAGE = "Follow up on the current assignment.\n\n[mail one]\nRebase the branch.\n\n[mail two]\nRecheck the gate."
FINGERPRINT = hashlib.sha256(MESSAGE.encode()).hexdigest()
ACTION = "fixture-mail-action"
MAIL = {"handled": True, "action": "mail", "action_id": ACTION}
CHECK = {"handled": True, "action": "check"}
WAIT = {"handled": True, "action": None}
GRANT = {"permit": True, "action_id": ACTION, "url": URL, "mode": "xhigh",
         "browser": "local-extension", "message": MESSAGE, "prompt_sha256": FINGERPRINT, "label": "fixture"}
RECEIPT = {"ok": True, "sent": True, "url": URL, "user_message_id": "fixture-user-id",
           "prompt_sha256": FINGERPRINT, "activity": "working", "observed_at": "2026-11-29T03:00:00Z"}


class Busy(RuntimeError):
    pass


class MailWorkerTests(unittest.TestCase):
    def setUp(self):
        self.row = {"state": "done", "url": URL, "mode": "xhigh", "browser": "local-extension",
                    "tracking_id": "fixture-tracking"}
        self.streams = self.enterContext(patch.object(worker.crew_callbacks, "streams",
                                                       return_value={"fixture": self.row}))
        self.callback = self.enterContext(patch.object(worker.crew_callbacks, "call"))
        self.fallback = self.enterContext(patch.object(worker, "step"))
        self.namespace = {
            "chatgpt_browser": lambda browser: browser or "local",
            "chatgpt_status_args": lambda name, row: ["status", "--url", row["url"], "--label", name],
            "chatgpt_check": Mock(),
            "chatgpt_route": Mock(side_effect=lambda *args, **kwargs: contextlib.nullcontext({"route": "owned"})),
            "chatgpt_run": Mock(return_value=RECEIPT),
            "chatgpt_reconcile": Mock(),
            "CHATGPT_BUSY": (Busy,),
            "CHATGPT_ERRORS": (RuntimeError, OSError),
        }
        self.stderr = self.enterContext(contextlib.redirect_stderr(io.StringIO()))

    def watch(self):
        worker.watch(["fixture"], self.namespace)

    def operation_names(self):
        return [call.args[0] for call in self.callback.call_args_list]

    def test_done_batch_posts_exact_multiline_mail_once_in_the_same_conversation(self):
        self.callback.side_effect = [MAIL, GRANT, {"stage": "confirmed"}]
        self.watch()
        self.assertEqual(self.operation_names(),
                         ["stream-mail-prepare", "stream-mail-dispatch", "stream-mail-result"])
        self.namespace["chatgpt_run"].assert_called_once()
        args = self.namespace["chatgpt_run"].call_args.args[0]
        self.assertEqual(args[0], "reply")
        for flag, expected in (("--url", URL), ("--message", MESSAGE), ("--label", "fixture"),
                               ("--launch", ACTION), ("--mode", "xhigh"), ("--prompt-sha256", FINGERPRINT)):
            self.assertEqual(args[args.index(flag) + 1], expected)
        self.assertEqual(self.callback.call_args.args[1],
                         {"name": "fixture", "action_id": ACTION, "result": RECEIPT})
        self.namespace["chatgpt_route"].assert_called_once_with("local-extension", writer=True)
        self.namespace["chatgpt_check"].assert_not_called()
        self.fallback.assert_not_called()

    def test_repeated_decision_does_not_send_without_a_fresh_core_grant(self):
        self.callback.side_effect = [MAIL, GRANT, {}, MAIL, {"permit": False}]
        self.watch()
        self.watch()
        self.namespace["chatgpt_run"].assert_called_once()
        self.assertEqual(self.operation_names().count("stream-mail-result"), 1)

    def test_mail_arriving_mid_turn_waits_then_uses_the_completion_observation(self):
        self.row["state"] = "working"
        working = {"ok": True, "url": URL, "state": "working", "turn_state": "in_progress",
                   "stop_button": True, "checked": "2026-11-29T03:00:00Z", "tail": "private answer"}
        complete = {**working, "state": "stopped", "turn_state": "complete", "stop_button": False,
                    "checked": "2026-11-29T03:05:00Z", "user_message_id": "previous-user-id"}
        self.namespace["chatgpt_check"].side_effect = [working, complete]
        self.callback.side_effect = [CHECK, WAIT, CHECK, MAIL, GRANT, {}]
        self.watch()
        self.namespace["chatgpt_run"].assert_not_called()
        self.namespace["chatgpt_route"].assert_not_called()
        self.watch()
        self.namespace["chatgpt_run"].assert_called_once()
        observed = [call.args[1]["observation"] for call in self.callback.call_args_list
                    if "observation" in call.args[1]]
        self.assertEqual([item["turn_state"] for item in observed], ["in_progress", "complete"])
        self.assertEqual(observed[1]["observed_at"], complete["checked"])
        self.assertEqual(observed[1]["user_message_id"], "previous-user-id")
        self.assertNotIn("tail", observed[0])
        self.assertNotIn("checked", observed[0])
        self.fallback.assert_not_called()

    def test_handled_wait_never_uses_generic_recovery_or_browser(self):
        for state in worker.MAIL_STATES:
            with self.subTest(state=state):
                self.row["state"] = state
                self.callback.return_value = WAIT
                self.watch()
        self.namespace["chatgpt_check"].assert_not_called()
        self.namespace["chatgpt_run"].assert_not_called()
        self.namespace["chatgpt_route"].assert_not_called()
        self.namespace["chatgpt_reconcile"].assert_not_called()
        self.fallback.assert_not_called()

    def test_closed_and_retired_streams_do_not_prepare_or_open_the_browser(self):
        for state in ("closed", "retired"):
            self.row["state"] = state
            self.watch()
        self.callback.assert_not_called()
        self.namespace["chatgpt_check"].assert_not_called()
        self.namespace["chatgpt_run"].assert_not_called()
        self.fallback.assert_not_called()

    def test_absent_mail_preserves_project_watch_and_launch_reconciliation(self):
        self.callback.return_value = {"handled": False}
        self.row["state"] = "working"
        self.watch()
        self.fallback.assert_called_once_with("fixture", self.row, self.namespace)
        self.row["state"] = "unconfirmed"
        self.watch()
        self.namespace["chatgpt_reconcile"].assert_called_once_with("fixture")
        self.namespace["chatgpt_run"].assert_not_called()

    def test_busy_writer_does_not_request_a_send_permit(self):
        self.callback.return_value = MAIL
        self.namespace["chatgpt_route"].side_effect = Busy("owned browser busy")
        self.watch()
        self.assertEqual(self.operation_names(), ["stream-mail-prepare"])
        self.namespace["chatgpt_run"].assert_not_called()
        self.fallback.assert_not_called()

    def test_skipped_status_leaves_the_batch_waiting(self):
        self.callback.return_value = CHECK
        self.namespace["chatgpt_check"].return_value = {"ok": False, "skipped": True}
        self.watch()
        self.assertEqual(self.operation_names(), ["stream-mail-prepare"])
        self.namespace["chatgpt_route"].assert_not_called()
        self.fallback.assert_not_called()

    def test_wrong_conversation_readback_is_not_completion(self):
        self.callback.side_effect = [CHECK, WAIT]
        self.namespace["chatgpt_check"].return_value = {
            "ok": True, "url": URL[:-1] + "2", "state": "stopped", "turn_state": "complete",
        }
        self.watch()
        observation = self.callback.call_args.args[1]["observation"]
        self.assertFalse(observation["ok"])
        self.assertNotIn("turn_state", observation)
        self.namespace["chatgpt_run"].assert_not_called()
        self.fallback.assert_not_called()

    def test_uncertain_reply_keeps_the_adapter_evidence_without_claiming_success(self):
        self.callback.side_effect = [MAIL, GRANT, {}]
        self.namespace["chatgpt_run"].return_value = {
            "ok": False, "url": URL, "sent": "clicked", "why": "response lost", "seen": {"private": "page"},
        }
        self.watch()
        self.assertEqual(self.callback.call_args.args[1]["result"],
                         {"ok": False, "url": URL, "sent": "clicked", "why": "response lost"})
        self.fallback.assert_not_called()

    def test_transport_exception_after_grant_does_not_invent_a_no_send_result(self):
        self.callback.side_effect = [MAIL, GRANT]
        self.namespace["chatgpt_run"].side_effect = RuntimeError("transport interrupted")
        self.watch()
        self.assertEqual(self.operation_names(), ["stream-mail-prepare", "stream-mail-dispatch"])
        self.assertIn("transport interrupted", self.stderr.getvalue())
        self.fallback.assert_not_called()

    def test_uncertain_batch_reconciles_read_only_with_exact_prompt_and_message_identity(self):
        self.callback.side_effect = [
            {**GRANT, "handled": True, "action": "mail_reconcile"}, {"stage": "confirmed"},
        ]
        self.namespace["chatgpt_check"].return_value = {**RECEIPT, "state": "stopped", "answer": "private"}
        self.watch()
        args = self.namespace["chatgpt_check"].call_args.args[0]
        self.assertEqual(args[0], "reconcile")
        self.assertEqual(args[args.index("--message") + 1], MESSAGE)
        self.assertEqual(args[args.index("--launch") + 1], ACTION)
        self.assertEqual(args[args.index("--prompt-sha256") + 1], FINGERPRINT)
        self.assertEqual(self.operation_names(), ["stream-mail-prepare", "stream-mail-reconcile"])
        self.assertEqual(self.callback.call_args.args[1]["readback"], {
            "url": URL, "user_message_id": "fixture-user-id", "prompt_sha256": FINGERPRINT,
            "state": "stopped", "observed_at": RECEIPT["observed_at"],
        })
        self.namespace["chatgpt_run"].assert_not_called()
        self.namespace["chatgpt_route"].assert_not_called()
        self.fallback.assert_not_called()

    def test_unbound_or_incomplete_readback_does_not_settle_or_resend(self):
        for changes in ({"ok": False}, {"url": URL[:-1] + "2"}, {"prompt_sha256": "0" * 64},
                        {"user_message_id": ""}, {"user_message_id": None}, {"state": "invalid"}):
            with self.subTest(changes=changes):
                self.callback.reset_mock()
                self.callback.return_value = {**GRANT, "handled": True, "action": "mail_reconcile"}
                self.namespace["chatgpt_check"].return_value = {**RECEIPT, "state": "working", **changes}
                self.watch()
                self.assertEqual(self.operation_names(), ["stream-mail-prepare"])
        self.namespace["chatgpt_run"].assert_not_called()
        self.namespace["chatgpt_route"].assert_not_called()
        self.fallback.assert_not_called()

    def test_missing_prepare_decision_does_not_fall_back_to_a_new_conversation(self):
        self.row["state"] = "working"
        self.callback.return_value = {}
        self.watch()
        self.assertIn("no delivery decision", self.stderr.getvalue())
        self.namespace["chatgpt_run"].assert_not_called()
        self.fallback.assert_not_called()

    def test_failed_prepare_does_not_fall_back_to_a_new_conversation(self):
        self.row["state"] = "working"
        self.callback.side_effect = RuntimeError("stream binding changed")
        self.watch()
        self.assertIn("stream binding changed", self.stderr.getvalue())
        self.namespace["chatgpt_run"].assert_not_called()
        self.fallback.assert_not_called()


if __name__ == "__main__":
    unittest.main()
