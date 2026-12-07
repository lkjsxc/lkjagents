"""Synthetic provider notice fixtures, never live account observations."""
import json
import os
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from tests import test_chatgpt_extension as extension
from tests import test_chatgpt_status as status

chatgpt = extension.chatgpt


class NoticeClassificationTests(unittest.TestCase):
    def test_plausible_english_and_japanese_notices(self):
        # These examples are plausible fixture language, not captured provider copy.
        cases = [
            ("You've reached your GPT-6.2 Pro usage limit. Your limit resets on December 7 at 9:00 AM.",
             "pro_usage_limit", "GPT-6.2 Pro", "Your limit resets on December 7 at 9:00 AM."),
            ("GPT-6 Pro の利用上限に達しました。12月7日 9:00 にリセットされます。",
             "pro_usage_limit", "GPT-6 Pro", "12月7日 9:00 にリセットされます。"),
            ("GPT-6 Pro is unavailable for your account.", "pro_usage_limit", "GPT-6 Pro", None),
            ("Pro will be available again at 7:00 PM.", "pro_usage_limit", "Pro", "Pro will be available again at 7:00 PM."),
            ("You've reached your Pro limit. Try again in 45 minutes.", "pro_usage_limit", "Pro", "Try again in 45 minutes."),
            ("You've reached your Extra High usage limit. Try again at 10:00 PM.", "other_provider_limit", "Extra High", "Try again at 10:00 PM."),
            ("画像生成の上限に達しました。", "other_provider_limit", "画像", None),
            ("You've reached the image limit for your Pro plan.", "other_provider_limit", "image", None),
            ("You've reached your usage limit.", "other_provider_limit", None, None),
            ("Verify your account to continue.", "verification_plan", None, None),
            ("本人確認が必要です。", "verification_plan", None, None),
            ("Upgrade to Pro for higher limits.", "verification_plan", None, None),
            ("Pro isn't available on your current plan.", "verification_plan", None, None),
            ("Pro isn't available in this chat.", "unknown", None, None),
            ("Something went wrong.", "unknown", None, None),
            ("GPT-6 Pro usage limit reached. Wait until your limit resets.", "pro_usage_limit", "GPT-6 Pro", None),
        ]
        for text, kind, scope, reset in cases:
            with self.subTest(text=text):
                result = chatgpt.classify_notice(text)
                self.assertEqual((result["kind"], result["scope"], result["reset"]), (kind, scope, reset))
                self.assertEqual(result["text"], text)
        self.assertTrue(chatgpt.classify_notice(cases[4][0])["relative_reset"])

    def test_same_reset_window_with_different_banner_wording(self):
        a = chatgpt.classify_notice("Pro usage limit reached. Your limit resets on December 7 at 9:00 AM.")
        b = chatgpt.classify_notice("Pro will be available again at 9:00 AM on December 7.")
        self.assertEqual(a["reset_window"], b["reset_window"])
        self.assertNotEqual(a["reset"], b["reset"])
        c = chatgpt.classify_notice("Pro will be available again at 10:00 AM on December 7.")
        self.assertNotEqual(a["reset_window"], c["reset_window"])

    def test_non_dom_errors_and_local_cap_are_not_classified(self):
        for why in ("ChatGPT project capacity is 2", "Coder upstream returned HTTP 429",
                    "the ChatGPT window pool is busy", "the provider is temporarily limiting conversation loading"):
            self.assertEqual(chatgpt.notice_metadata({"ok": False, "why": why}), {})

    def test_status_preserves_notice_when_completion_is_not_confirmed(self):
        text = "GPT-6 Pro の利用上限に達しました。12月7日 9:00 にリセットされます。"
        sample = status.reading("unknown_turn", notice_texts=[text])
        result = status.StatusReadingTests().status([sample])
        self.assertFalse(result["ok"])
        self.assertEqual(result["provider_notices"][0]["kind"], "pro_usage_limit")
        self.assertEqual(result["provider_notices"][0]["reset"], "12月7日 9:00 にリセットされます。")
        self.assertIsNotNone(result["provider_notices"][0]["observed_at"])

    def test_submit_refusal_keeps_notice_metadata(self):
        # Terminal browser metadata is orthogonal to send outcome.
        args = SimpleNamespace(mode="project", project="example-project", message="Fixture", label="fixture",
                               browser="local-extension", again=False)
        with patch.object(chatgpt, "recorded", return_value=[]), \
             patch.object(chatgpt, "pending_send") as pending, \
             patch.object(chatgpt, "draft_session", return_value=({
                 "ok": False, "sent": False, "why": "a notice near the composer",
                 "notice_texts": [{"text": "GPT-6 Pro is unavailable for your account.",
                                   "observed_at": "2026-12-06T06:00:00Z"}]}, None, {})), \
             patch.object(chatgpt, "say", side_effect=lambda result: result):
            pending.return_value.exists.return_value = False
            pending.return_value.name = "fixture"
            result = chatgpt.submit(args)
        self.assertFalse(result["sent"])
        self.assertEqual(result["why"], "a notice near the composer")
        self.assertEqual(result["provider_notices"][0]["kind"], "pro_usage_limit")


@unittest.skipUnless(os.environ.get("CREW_TEST_CHROME") and os.environ.get("CREW_TEST_MCP_MODULES"),
                     "set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES")
class NoticeDomTests(unittest.TestCase):
    def test_scope_is_from_notice_not_picker_or_authored_text(self):
        html = """<main>
          <div data-talvt-turn-state="complete">
            <div role="alert">GPT-6 Pro is unavailable for your account.</div>
          </div>
          <div data-talvt-turn-state="complete">
            <div data-message-author-role="user">GPT-6 Pro usage limit reached.</div>
            <div data-response-body="fixture">GPT-6 Pro usage limit reached.
              <span role="alert">GPT-6 Pro usage limit reached.</span></div>
          </div>
          <div><form data-chatgpt-composer>
            <div class="ProseMirror" contenteditable="true">GPT-6 Pro usage limit reached.</div>
            <button>6 Pro</button>
          </form><div>You've reached your usage limit.</div></div>
          <div role="alert" style="display:none">GPT-6 Pro usage limit reached.</div>
          <div role="alert">Image limit reached. Resets at 10:00 PM.</div>
        </main>"""
        result = extension.XhighBrowserTests.evaluate(self,
            "await page.setContent(" + json.dumps(html) + ");"
            "return await page.evaluate(" + chatgpt.READ_JS + ", 'stop|停止');")
        notices = [chatgpt.classify_notice(t) for t in result["notice_texts"]]
        self.assertEqual(len(notices), 2, notices)
        self.assertTrue(all(n["kind"] == "other_provider_limit" for n in notices), notices)
        self.assertEqual([n["scope"] for n in notices], [None, "Image"])


if __name__ == "__main__":
    unittest.main()
