"""Addressed follow-up mail through the real Rust CLI/Core, without provider sends."""
from datetime import datetime, timedelta, timezone
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from tests.m3.support import Resident

URL = "https://chatgpt.com/c/01234567-abcd-ef01-2345-6789abcdef01"
NEXT = URL[:-1] + "2"


def now():
    return datetime.now(timezone.utc).isoformat()


class StreamMailTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="crew-stream-mail-")))
        self.core = self.enterContext(Resident(root / "state"))
        self.core.seed_streams({"fixture": {
            "state": "done", "url": URL, "tracking_id": "original", "mode": "project",
            "prompt": "owned.md", "browser": "local-extension", "parent": "lead", "started": now(),
        }})
        self.enable()

    def enable(self):
        # The fixture invokes the production worker callbacks itself; it never
        # launches a browser. Scheduler coverage has its own isolated adapter.
        self.core.seed_meta("automation-config", {"enabled": True, "workspace_open": True})

    def row(self):
        return self.core.streams()["fixture"]

    def update(self, **values):
        row = self.row() | values
        self.core.sql("UPDATE streams SET row=? WHERE name='fixture'", (json.dumps(row),), write=True)
        self.core.sql("UPDATE principals SET state=? WHERE name='chatgpt:fixture'", (row["state"],), write=True)

    def call(self, operation, **values):
        response = self.core.callback(operation, values)
        response.pop("request_id", None)
        return response

    def refuse(self, operation, reason, **values):
        result = self.core.run("_callback", operation, input=json.dumps(values), ok=False)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        response = json.loads(result.stderr or result.stdout)
        self.assertEqual(response["reason"], reason)

    def send(self, identity="mail-1", text="Apply the requested follow-up.", **kwargs):
        return self.core.run("send", "chatgpt:fixture", text, "--id", identity, "--from", "lead", **kwargs)

    def observation(self, state="stopped", **values):
        return {"ok": True, "url": URL, "state": state,
                "turn_state": "complete" if state == "stopped" else "in_progress",
                "observed_at": now(), "stop_button": state == "working", "changing": False,
                "notices": [], **values}

    def prepare(self, observation=None):
        values = {"name": "fixture", "tracking_id": self.row()["tracking_id"]}
        if observation is not None:
            values["observation"] = observation
        return self.call("stream-mail-prepare", **values)

    def grant(self):
        action = self.prepare(self.observation())["action_id"]
        grant = self.call("stream-mail-dispatch", name="fixture", action_id=action)
        self.assertTrue(grant["permit"], grant)
        return grant

    def proof(self, grant, **values):
        return {"ok": True, "sent": True, "url": URL, "user_message_id": "user-follow-up-1",
                "prompt_sha256": grant["prompt_sha256"], "observed_at": now(), "activity": "working", **values}

    def finish(self, grant, **values):
        return self.call("stream-mail-result", name="fixture", action_id=grant["action_id"],
                         result=self.proof(grant, **values))

    def restart(self):
        self.core.process.kill()
        self.core.process.wait(timeout=5)
        self.core.process = None
        self.core.start()
        self.enable()

    def test_completion_does_not_require_inbox_of_already_completed_stream(self):
        self.send(text="Continue after the reported turn.")
        refused = self.core.run("inbox", "chatgpt:fixture", ok=False)
        self.assertEqual(json.loads(refused.stderr)["reason"], "recipient_unaddressable")
        done = self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "Previous work finished.")
        self.assertEqual(done["outcome"], "done")
        self.assertFalse(done["forced"])
        self.assertEqual(self.row()["state"], "done")
        self.assertEqual(self.core.sql("SELECT read_at,delivery FROM mail WHERE id='mail-1'"),
                         [(None, "admitted")])
        # Do not acknowledge or lose the new assignment: the watcher can still
        # deliver the unread parent message to the next turn.
        self.assertIn("Continue after the reported turn.", self.grant()["message"])

    def test_done_stream_batches_mail_once_in_the_same_conversation(self):
        first = self.send(text="First request\nwith a second line.")
        second = self.send("mail-2", "Second request.")
        self.assertEqual(first["outcome"], "queued")
        self.assertEqual(second["delivery"], "chatgpt_prompt")
        self.assertEqual(self.prepare()["action"], "check")
        grant = self.grant()
        self.assertEqual(grant["url"], URL)
        self.assertIn("First request\nwith a second line.", grant["message"])
        self.assertIn("Second request.", grant["message"])
        self.assertFalse(grant["message"].endswith("\n"))
        self.assertEqual(hashlib.sha256(grant["message"].encode()).hexdigest(), grant["prompt_sha256"])
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=grant["action_id"])["permit"])
        self.assertEqual(self.finish(grant)["stage"], "confirmed")
        self.assertEqual(self.row()["url"], URL)
        self.assertEqual(self.row()["state"], "working")
        self.assertEqual(self.row()["mail_turns"], 1)
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail WHERE read_at IS NOT NULL"), [(2,)])
        self.assertFalse(self.prepare()["handled"])

    def test_provider_notice_deduplicates_status_and_refused_reply_across_restart(self):
        # Synthetic provider boundary; no browser or live account.
        self.send()
        text = "GPT-6 Pro usage limit reached. Your limit resets at 9:00 PM."
        notice = {"kind": "pro_usage_limit", "scope": "GPT-6 Pro",
                  "reset": "Your limit resets at 9:00 PM.", "reset_window": "9:00pm",
                  "relative_reset": False, "text": text, "observed_at": now()}

        def notices():
            return self.core.sql(
                "SELECT recipient,json_extract(row,'$.kind'),delivery,json_extract(row,'$.text') "
                "FROM mail WHERE json_extract(row,'$.text') LIKE 'ChatGPT provider notice (%'")

        self.prepare(self.observation(ok=False, provider_notices=[notice]))
        first = notices()
        self.assertEqual(len(first), 1)
        self.assertEqual(first[0][:3], ("concierge", "question", "admitted"))
        self.assertIn(notice["reset"], first[0][3])
        grant = self.grant()
        refusal = self.call("stream-mail-result", name="fixture", action_id=grant["action_id"],
                            result={"ok": False, "sent": False, "url": URL,
                                    "why": "a notice near the composer", "provider_notices": [notice]})
        self.assertEqual(refusal["stage"], "refused")
        self.assertEqual(notices(), first)
        self.assertEqual(self.core.sql("SELECT read_at FROM mail WHERE id='mail-1'"), [(None,)])
        self.restart()
        self.prepare(self.observation(ok=False, provider_notices=[notice]))
        self.assertEqual(notices(), first)

    def seed_legacy_job_mail(self, identity="job:fixture", *, sender="core", kind="done"):
        """Pre-fix Core stored job completion as an ordinary prompt-route mail."""
        message = "Detached job fixture finished (exit 0). Log: /fixture/output.log"
        row = {"id": identity, "from": sender, "to": "chatgpt:fixture", "text": message,
               "kind": kind, "delivery_route": "chatgpt_prompt", "stream_lifetime": "original",
               "stream_url": URL}
        self.core.sql("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?, 'admitted')",
                      (identity, "chatgpt:fixture", json.dumps(row), hashlib.sha256(message.encode()).hexdigest()),
                      write=True)

    def assert_done_without_recovery(self):
        self.assertEqual(self.row()["state"], "done")
        self.assertEqual(self.row()["summary"], "Work complete.")
        self.assertEqual(self.core.sql("SELECT state FROM principals WHERE name='chatgpt:fixture'"), [("done",)])
        for _ in range(2):
            result = self.call("stream-observe", name="fixture", tracking_id=self.row()["tracking_id"],
                               observation=self.observation(), watch=True)
            self.assertIsNone(result["action"])
            self.assertEqual(result["state"], "done")

    def test_done_job_and_fyi_mail_stay_in_inbox_across_restart(self):
        self.update(summary="Work complete.")
        self.seed_legacy_job_mail()
        self.core.run("send", "chatgpt:fixture", "Progress note only.", "--id", "fyi-1", "--from", "lead", "--kind", "fyi")
        self.assertFalse(self.prepare()["handled"])
        self.assert_done_without_recovery()
        self.restart()
        self.assertFalse(self.prepare(self.observation())["handled"])
        self.assert_done_without_recovery()
        self.assertEqual(self.core.sql("SELECT count(*) FROM meta WHERE key GLOB 'stream-continuation:*'"), [(0,)])
        self.assertEqual(self.core.sql("SELECT id, json_extract(row,'$.delivery_route'), read_at FROM mail ORDER BY id"),
                         [("fyi-1", "inbox", None), ("job:fixture", "inbox", None)])
        # The local inbox intentionally accepts only working streams. A real
        # new instruction, not a notification, reopens it and makes the
        # retained job result and FYI available to that next turn.
        refused = self.core.run("inbox", "chatgpt:fixture", ok=False)
        self.assertEqual(refused.returncode, 2)
        self.assertEqual(json.loads(refused.stderr)["reason"], "recipient_unaddressable")
        self.send("resume-work", "Perform the new task.")
        grant = self.grant()
        self.assertNotIn("Detached job fixture", grant["message"])
        self.assertNotIn("Progress note only.", grant["message"])
        self.assertEqual(self.finish(grant)["stage"], "confirmed")
        self.assertEqual(self.row()["state"], "working")
        output = self.core.run("inbox", "chatgpt:fixture", json_output=False)
        self.assertIn("Detached job fixture finished", output)
        self.assertIn("Progress note only.", output)

    def test_job_queued_before_done_cannot_obtain_a_stale_dispatch_grant(self):
        self.update(state="working")
        self.seed_legacy_job_mail()
        action = self.prepare(self.observation())["action_id"]
        self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "Work complete.")
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=action)["permit"])
        self.assertFalse(self.prepare()["handled"])
        self.assert_done_without_recovery()

    def test_legacy_ready_mixed_batch_is_rebuilt_before_dispatch(self):
        # A pre-upgrade ready reservation may include notifications and actual
        # instructions. Never grant its stale bytes after demoting a job result.
        self.update(state="working")
        self.seed_legacy_job_mail()
        self.send("new-instruction", "Do a new task.")
        action = self.prepare(self.observation())["action_id"]
        self.update(state="done", summary="Work complete.")
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=action)["permit"])
        self.assertEqual(self.core.meta("stream-continuation:" + action)["stage"], "refused")
        self.assertEqual(self.row()["state"], "done")
        self.assertEqual(self.core.sql("SELECT json_extract(row,'$.delivery_route'),read_at FROM mail WHERE id='job:fixture'"),
                         [("inbox", None)])
        grant = self.grant()
        self.assertNotEqual(grant["action_id"], action)
        self.assertIn("Do a new task.", grant["message"])
        self.assertNotIn("Detached job fixture", grant["message"])
        self.assertEqual(self.finish(grant)["stage"], "confirmed")
        self.assertEqual(self.row()["state"], "working")

    def test_legacy_attempted_job_batch_preserves_done_on_confirmation_and_replay(self):
        # Model an already-granted job-only send from the old Core without
        # permitting the new Core to start a browser effect for a done stream.
        self.update(state="working", summary="Work complete.")
        self.seed_legacy_job_mail()
        grant = self.grant()
        key = "stream-continuation:" + grant["action_id"]
        journal = self.core.meta(key)
        journal["previous_state"] = "done"
        self.core.seed_meta(key, journal)
        self.assertEqual(self.row()["state"], "unconfirmed")
        uncertain = {"ok": False, "sent": "unknown"}
        self.call("stream-mail-result", name="fixture", action_id=grant["action_id"], result=uncertain)
        self.restart()
        readback = {"url": URL, "user_message_id": "user-follow-up-1",
                    "prompt_sha256": grant["prompt_sha256"], "state": "stopped", "observed_at": now()}
        settled = self.call("stream-mail-reconcile", name="fixture", action_id=grant["action_id"], readback=readback)
        self.assertEqual(settled["stage"], "confirmed")
        self.assertEqual(self.call("stream-mail-reconcile", name="fixture", action_id=grant["action_id"], readback=readback), settled)
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail WHERE read_at IS NOT NULL"), [(1,)])
        self.assert_done_without_recovery()

    def test_legacy_job_callback_and_replay_preserve_done(self):
        self.update(state="working", summary="Work complete.")
        self.seed_legacy_job_mail()
        grant = self.grant()
        key = "stream-continuation:" + grant["action_id"]
        journal = self.core.meta(key)
        journal["previous_state"] = "done"
        self.core.seed_meta(key, journal)
        proof = self.proof(grant)
        result = self.call("stream-mail-result", name="fixture", action_id=grant["action_id"], result=proof)
        self.assertEqual(result["stage"], "confirmed")
        self.assert_done_without_recovery()
        current = self.row()
        self.restart()
        self.assertEqual(self.call("stream-mail-result", name="fixture", action_id=grant["action_id"], result=proof), result)
        self.assertEqual(self.row(), current)
        self.assert_done_without_recovery()

    def test_job_refusal_after_completion_does_not_restore_working(self):
        self.update(state="working")
        self.seed_legacy_job_mail()
        grant = self.grant()
        self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "Work complete.")
        self.assertEqual(self.finish(grant, ok=False, sent=False)["stage"], "refused")
        self.assertFalse(self.prepare()["handled"])
        self.assertEqual(self.core.sql("SELECT json_extract(row,'$.delivery_route'),read_at FROM mail WHERE id='job:fixture'"),
                         [("inbox", None)])
        self.assert_done_without_recovery()

    def test_real_instruction_reopens_done_even_with_job_result_waiting(self):
        self.update(summary="Work complete.")
        self.seed_legacy_job_mail()
        self.send("new-instruction", "Do a new task.")
        grant = self.grant()
        self.assertIn("Do a new task.", grant["message"])
        self.assertNotIn("Detached job fixture", grant["message"])
        self.assertEqual(self.finish(grant)["stage"], "confirmed")
        self.assertEqual(self.row()["state"], "working")
        self.assertNotIn("summary", self.row())
        self.assertEqual(self.core.sql("SELECT id, read_at IS NOT NULL FROM mail ORDER BY id"),
                         [("job:fixture", 0), ("new-instruction", 1)])

    def test_mid_turn_and_unknown_or_recovering_readings_never_dispatch(self):
        self.update(state="working")
        self.send()
        observations = [self.observation("working"), self.observation(ok=False),
                        self.observation(turn_state="unknown"), self.observation(recovering=True),
                        self.observation(notices=["provider recovery"]), self.observation(changing=True),
                        self.observation(observed_at="2000-01-01T00:00:00Z")]
        for observation in observations:
            self.assertIsNone(self.prepare(observation)["action"])
        self.assertEqual(self.core.sql("SELECT count(*) FROM meta WHERE key GLOB 'stream-continuation:*'"), [(0,)])
        self.assertEqual(self.prepare(self.observation())["action"], "mail")

    def test_new_mail_during_attempt_belongs_to_the_next_turn(self):
        self.send()
        grant = self.grant()
        self.send("mail-2", "Arrived after this batch was reserved.")
        self.assertIsNone(self.prepare()["action"])
        self.finish(grant)
        self.assertIsNone(self.prepare(self.observation())["action"], "old completion must not prove the new turn")
        self.assertIsNone(self.prepare(self.observation("working", user_message_id="user-follow-up-1"))["action"])
        next_batch = self.prepare(self.observation(user_message_id="user-follow-up-1"))
        self.assertEqual(next_batch["action"], "mail")
        self.assertNotEqual(next_batch["action_id"], grant["action_id"])
        self.assertIn("Arrived after", next_batch["message"])
        self.assertNotIn("Apply the requested follow-up.", next_batch["message"])

    def test_close_refuses_new_mail_and_cancels_an_unsent_batch(self):
        self.send()
        action = self.prepare(self.observation())["action_id"]
        self.core.run("close", "chatgpt:fixture")
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=action)["permit"])
        refused = self.send("mail-2", ok=False)
        self.assertEqual(refused.returncode, 2)
        self.assertEqual(json.loads(refused.stdout)["reason"], "stream_closed")
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail WHERE recipient='chatgpt:fixture'"), [(1,)])

    def test_late_confirmation_after_close_settles_without_reopening(self):
        self.send()
        grant = self.grant()
        close = self.core.run("close", "chatgpt:fixture", ok=False)
        self.assertEqual(close.returncode, 2)
        self.assertEqual(json.loads(close.stdout)["outcome"], "still_running")
        self.assertEqual(self.finish(grant)["stage"], "confirmed")
        self.assertEqual(self.row()["state"], "closed")
        self.assertEqual(self.core.sql("SELECT state FROM principals WHERE name='chatgpt:fixture'"), [("closed",)])
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail WHERE read_at IS NOT NULL"), [(1,)])

    def test_uncertain_effect_survives_restart_and_exact_readback_settles_once(self):
        self.send()
        grant = self.grant()
        uncertain = {"ok": False, "sent": "unknown", "why": "transport lost after click"}
        response = self.call("stream-mail-result", name="fixture", action_id=grant["action_id"], result=uncertain)
        self.assertEqual(response["stage"], "uncertain")
        self.restart()
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=grant["action_id"])["permit"])
        self.assertEqual(self.prepare()["action"], "mail_reconcile")
        manual = self.call("stream-probe", name="fixture")
        self.assertEqual(manual["kind"], "mail")
        self.assertEqual(manual["url"], URL)
        self.assertEqual(manual["message"], grant["message"])
        readback = {"url": URL, "user_message_id": "user-follow-up-1", "prompt_sha256": grant["prompt_sha256"],
                    "state": "stopped", "observed_at": now()}
        self.refuse("stream-mail-reconcile", "stream_readback_binding", name="fixture", action_id=grant["action_id"],
                    readback=readback | {"prompt_sha256": "f" * 64})
        settled = self.call("stream-mail-reconcile", name="fixture", action_id=grant["action_id"], readback=readback)
        self.assertEqual(settled["stage"], "confirmed")
        current = self.row()
        self.assertEqual(self.call("stream-mail-result", name="fixture", action_id=grant["action_id"], result=uncertain), response)
        self.assertEqual(self.call("stream-mail-reconcile", name="fixture", action_id=grant["action_id"], readback=readback), settled)
        self.refuse("stream-mail-reconcile", "stream_readback_conflict", name="fixture", action_id=grant["action_id"],
                    readback=readback | {"user_message_id": "different-message"})
        self.assertEqual(self.row(), current)

    def test_lost_grant_reply_and_done_projection_loss_do_not_allow_resend(self):
        self.send()
        grant = self.grant()
        # A working, inbox-addressable stream must read later unclaimed parent
        # mail; the attempted batch itself already owns its mail. Model the
        # provider starting the turn without returning the grant result.
        self.update(state="working")
        self.send("mail-2", "Arrived after the dispatch grant.")
        refused = self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "The previous turn finished.", ok=False)
        self.assertEqual(refused.returncode, 2)
        refusal = json.loads(refused.stdout)
        self.assertEqual((refusal["reason"], refusal["unread_parent_mail"]), ("unread_parent_mail", 1))
        self.assertEqual(self.row()["continuation_request"]["id"], grant["action_id"])
        done = self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "--force", "The previous turn finished.")
        self.assertTrue(done["forced"])
        self.assertNotIn("continuation_request", self.row())
        self.restart()
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=grant["action_id"])["permit"])
        self.assertEqual(self.prepare()["reason"], "dispatch_in_flight")
        pending = self.core.meta("stream-continuation:" + grant["action_id"])
        pending["attempted_at"] = (datetime.now(timezone.utc) - timedelta(minutes=9)).isoformat()
        self.core.seed_meta("stream-continuation:" + grant["action_id"], pending)
        self.assertEqual(self.prepare()["action"], "mail_reconcile")
        self.finish(grant)
        self.assertEqual(self.row()["mail_turns"], 1)
        self.assertEqual(self.row()["state"], "done")
        self.assertEqual(self.row()["summary"], "The previous turn finished.")
        self.assertEqual(self.core.sql("SELECT id, read_at IS NOT NULL FROM mail WHERE recipient='chatgpt:fixture' ORDER BY id"),
                         [("mail-1", 1), ("mail-2", 0)])

    def test_definite_pre_send_refusal_releases_only_its_claims(self):
        self.send()
        grant = self.grant()
        self.assertEqual(self.finish(grant, ok=False, sent=False, why="owner active")["stage"], "refused")
        self.assertIsNone(self.core.meta("mail-output:mail-1"))
        next_batch = self.prepare(self.observation())
        self.assertNotEqual(next_batch["action_id"], grant["action_id"])
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=grant["action_id"])["permit"])

    def test_exact_prompt_receipt_is_required_not_just_a_new_user_count(self):
        self.send()
        grant = self.grant()
        self.assertEqual(self.finish(grant, user_message_id=None)["stage"], "uncertain")
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail WHERE read_at IS NOT NULL"), [(0,)])
        self.assertEqual(self.row()["state"], "unconfirmed")

    def test_manual_inbox_can_answer_mid_turn_without_a_second_prompt(self):
        self.update(state="working")
        self.send(text="This answers the current turn's question.")
        output = self.core.run("inbox", "chatgpt:fixture", json_output=False)
        self.assertIn("This answers the current turn's question.", output)
        self.assertEqual(self.core.meta("mail-output:mail-1")["state"], "printed")
        self.assertFalse(self.prepare()["handled"])
        self.assertEqual(self.core.sql("SELECT count(*) FROM meta WHERE key GLOB 'stream-continuation:*'"), [(0,)])

    def test_inbox_wins_before_dispatch_and_remaining_mail_is_rebatched(self):
        self.update(state="working")
        self.send(text="An answer read during the current turn.")
        action = self.prepare(self.observation())["action_id"]
        self.core.run("inbox", "chatgpt:fixture", json_output=False)
        self.send("mail-2", "The remaining follow-up.")
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=action)["permit"])
        next_batch = self.prepare(self.observation())
        self.assertEqual(next_batch["action"], "mail")
        self.assertNotIn("An answer read", next_batch["message"])
        self.assertIn("The remaining follow-up.", next_batch["message"])

    def test_pending_mail_fences_retarget_and_new_conversation(self):
        self.send()
        self.refuse("stream-track", "stream_mail_pending", name="fixture", row={"url": NEXT})
        self.refuse("stream-begin", "stream_mail_pending", name="fixture", prompt="other.md", prompt_sha256="a"*64,
                    browser="local-extension", mode="project", parent="lead")

    def test_close_then_explicit_new_lifetime_does_not_replay_old_mail(self):
        self.send()
        self.core.run("close", "chatgpt:fixture")
        self.call("stream-track", name="fixture", row={"url": URL, "mode": "project", "browser": "local-extension"})
        self.assertFalse(self.prepare()["handled"])
        self.send("new-mail", "New lifetime request.")
        self.assertNotIn("Apply the requested follow-up.", self.prepare(self.observation())["message"])

    def test_nonmail_pending_effect_refuses_before_inserting(self):
        self.call("stream-begin", name="fixture", prompt="other.md", prompt_sha256="a"*64,
                  browser="local-extension", mode="project", parent="lead")
        result = self.send(ok=False)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_dispatch_fenced")
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail"), [(0,)])

    def test_missing_disabled_bad_mode_and_oversized_routes_refuse(self):
        self.core.seed_meta("automation-config", {"enabled": False, "workspace_open": True})
        result = self.send("disabled", ok=False)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_mail_automation_unavailable")
        self.enable()
        self.update(mode="unsupported")
        result = self.send("mode", ok=False)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_mail_route_unavailable")
        self.update(mode="project")
        result = self.send("large", "x" * (16 * 1024 + 1), ok=False)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_mail_size")
        result = self.core.run("send", "chatgpt:missing", "Missing stream.", ok=False)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_missing")
        self.assertEqual(self.core.sql("SELECT count(*) FROM mail"), [(0,)])

    def test_hold_after_prepare_can_rearm_without_retiring_attempts(self):
        self.send()
        old = self.prepare(self.observation())["action_id"]
        self.call("stream-control", name="fixture", action="hold")
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=old)["permit"])
        self.call("stream-control", name="fixture", action="rearm")
        grant = self.grant()
        self.assertNotEqual(old, grant["action_id"])
        self.call("stream-control", name="fixture", action="hold")
        self.refuse("stream-control", "stream_fenced", name="fixture", action="rearm")

    def test_xhigh_default_recovery_hold_does_not_block_requested_mail(self):
        self.update(mode="xhigh", hold=True, research_watch={"url": URL, "completion": {"old": True}})
        self.send()
        grant = self.grant()
        self.assertEqual(grant["mode"], "xhigh")
        self.finish(grant)
        self.assertNotIn("research_watch", self.row())
        self.assertNotIn("last_check", self.row())
        self.assertEqual(self.row()["mail_user_message_id"], "user-follow-up-1")

    def test_dispatch_respects_separate_mode_capacity(self):
        self.update(mode="xhigh", hold=True)
        self.send()
        action = self.prepare(self.observation())["action_id"]
        current = datetime.now(timezone.utc).timestamp() * 1000
        for mode, count in (("project", 2), ("xhigh", 3)):
            for i in range(count):
                name = f"{mode}-{i}"
                url = f"https://chatgpt.com/c/{mode[0].encode().hex()}{i:030x}"
                row = {"state": "working", "mode": mode, "url": url,
                       "liveness": {"url": url, "until_ms": int(current + 900000)}}
                self.core.sql("INSERT INTO streams(name,row) VALUES(?,?)", (name,json.dumps(row)), write=True)
            if mode == "project":
                response = self.call("stream-mail-dispatch", name="fixture", action_id=action)
                self.assertTrue(response["permit"], response)
                self.finish(response, ok=False, sent=False)
                action = self.prepare(self.observation())["action_id"]
            else:
                result = self.core.run("_callback", "stream-mail-dispatch", input=json.dumps({"name":"fixture","action_id":action}), ok=False)
                self.assertEqual(result.returncode, 2)
                response = json.loads(result.stdout)
                self.assertEqual(response["reason"], "chatgpt_capacity")
                self.assertEqual(response["mode"], "xhigh")
                self.assertEqual(response["limit"], 3)

    def test_stale_status_cannot_settle_a_followup_turn(self):
        self.send()
        grant = self.grant()
        self.finish(grant)
        self.send("mail-2", "Another task.")
        self.refuse("stream-mail-prepare", "stream_binding", name="fixture", tracking_id="original",
                    observation=self.observation())
        self.assertIsNone(self.prepare(self.observation(user_message_id="old-message"))["action"])

    def test_task_paused_after_admission_blocks_recovery_without_losing_mail(self):
        task = {"id": "task:mail", "owner": "chatgpt:fixture", "status": "ready"}
        self.core.sql("INSERT INTO tasks(row) VALUES(?)", (json.dumps(task),), write=True)
        self.core.run("send", "chatgpt:fixture", "Task-bound request.", "--id", "task-mail", "--task", "task:mail", "--from", "lead")
        self.core.sql("UPDATE tasks SET row=json_set(row,'$.status','paused') WHERE id='task:mail'", write=True)
        self.assertEqual(self.prepare()["reason"], "mail_not_eligible")
        self.update(state="stopped", last_check="stopped", last_check_complete=True)
        result = self.call("stream-observe", name="fixture", tracking_id=self.row()["tracking_id"],
                           observation=self.observation(), watch=True)
        self.assertIsNone(result["action"])
        self.core.sql("UPDATE tasks SET row=json_set(row,'$.status','ready') WHERE id='task:mail'", write=True)
        self.assertEqual(self.prepare(self.observation())["action"], "mail")

    def test_legacy_duplicate_never_claims_it_has_a_prompt_route(self):
        body = "An older inbox-route message."
        row = {"id": "legacy", "to": "chatgpt:fixture", "from": "lead", "text": body, "kind": "question"}
        self.core.sql("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?, 'admitted')",
                      ("legacy", "chatgpt:fixture", json.dumps(row), hashlib.sha256(body.encode()).hexdigest()), write=True)
        result = self.send("legacy", body, ok=False)
        self.assertEqual(json.loads(result.stdout)["reason"], "stream_mail_existing_inbox_route")

    def test_newer_activity_cannot_be_overwritten_by_an_older_completed_callback(self):
        self.send()
        previous = self.observation()
        self.prepare(previous)
        self.prepare(self.observation("working"))
        self.assertEqual(self.prepare(previous)["reason"], "stale_observation")
        action = self.core.meta("stream-continuation:" + self.row()["continuation_request"]["id"])
        self.assertFalse(self.call("stream-mail-dispatch", name="fixture", action_id=action["id"])["permit"])

    def test_fresh_launch_clears_mail_turn_evidence_before_new_completion(self):
        self.update(mode="xhigh", hold=True)
        self.send()
        grant = self.grant()
        self.finish(grant)
        self.core.run("done", "--from", "chatgpt:fixture", "--conversation", "original", "Mail follow-up finished.")
        launch = self.call("stream-begin", name="fixture", prompt="fresh.md", prompt_sha256="a"*64,
                           browser="local-extension", mode="xhigh", parent="lead")["launch"]
        self.assertTrue(self.call("stream-dispatch", launch=launch)["permit"])
        self.call("stream-result", launch=launch, result={"ok": True, "url": NEXT})
        for field in ("mail_lifetime", "mail_user_message_id", "mail_turns", "mail_check"):
            self.assertNotIn(field, self.row())
        result = self.call("stream-observe", name="fixture", tracking_id=self.row()["tracking_id"],
                           observation=self.observation(url=NEXT, research_complete=True, user_message_id="fresh-user"))
        self.assertTrue(result["settled"])
        self.assertEqual(self.row()["state"], "stopped")
