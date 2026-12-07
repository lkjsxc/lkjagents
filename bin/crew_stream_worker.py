"""Owned browser effects for actions decided and fenced by Rust Core."""
import sys

import crew_callbacks


MAIL_STATES = ("working", "unknown", "stopped", "done", "unconfirmed")
MAIL_RESULT_KEYS = ("ok", "url", "sent", "why", "already_submitted", "user_message_id",
                    "prompt_sha256", "activity", "observed_at", "provider_notices")


def report_instruction(conversation):
    return (f"Use --conversation with the value {conversation} on crew send, done, meta and queue "
            "commands from this conversation.")


def mail_step(name, row, namespace):
    """Deliver only the batch owned by Core; an uncertain batch gets readback."""
    binding = {"name": name, "tracking_id": row.get("tracking_id")}
    decision = crew_callbacks.call("stream-mail-prepare", binding)
    if decision.get("handled") is False:
        return False
    if decision.get("handled") is not True:
        raise RuntimeError("mail preparation returned no delivery decision")
    browser = namespace["chatgpt_browser"](row.get("browser"))
    if decision.get("action") == "check":
        result = namespace["chatgpt_check"](namespace["chatgpt_status_args"](name, row),
                                             timeout=180, browser=browser)
        if result.get("skipped"):
            return True
        if result.get("ok") and result.get("url") != row["url"]:
            result = {"ok": False, "why": "browser returned a different conversation"}
        keys = ("url", "ok", "state", "turn_state", "research_complete", "stop_button",
                "changing", "notices", "recovering", "observed_at", "user_message_id", "provider_notices")
        observation = {key: result[key] for key in keys if key in result}
        observation.setdefault("url", row["url"])
        if isinstance(result.get("checked"), str):
            observation["observed_at"] = result["checked"]
        observation["why"] = str(result.get("why") or "")[:300]
        decision = crew_callbacks.call("stream-mail-prepare", {**binding, "observation": observation})
    if decision.get("action") == "mail_reconcile":
        args = ["reconcile", "--url", decision["url"], "--launch", decision["action_id"],
                "--message", decision["message"], "--label", decision["label"],
                "--mode", decision["mode"], "--prompt-sha256", decision["prompt_sha256"]]
        result = namespace["chatgpt_check"](args, timeout=230, browser=browser)
        # A successful status read is not enough: bind readback to this exact
        # batch prompt and the stable user message in the saved conversation.
        if (result.get("ok") is True and result.get("url") == decision["url"]
                and result.get("prompt_sha256") == decision["prompt_sha256"]
                and isinstance(result.get("user_message_id"), str) and result["user_message_id"]
                and result.get("state") in ("working", "stopped", "unknown")):
            crew_callbacks.call("stream-mail-reconcile", {
                "name": name, "action_id": decision["action_id"],
                "readback": {key: result[key] for key in
                             ("url", "user_message_id", "prompt_sha256", "state", "observed_at")
                             if key in result},
            })
    elif decision.get("action") == "mail":
        try:
            with namespace["chatgpt_route"](browser, writer=True) as env:
                mail_execute(name, decision, browser, namespace, env)
        except namespace["CHATGPT_BUSY"]:
            pass
    # The mail owner may be waiting on completion, capacity, or readback. Do not
    # fall through to a new-conversation recovery while that work is pending.
    return True


def mail_execute(name, decision, browser, namespace, env):
    attempt = crew_callbacks.call("stream-mail-dispatch", {"name": name, "action_id": decision["action_id"]})
    if attempt.get("permit") is not True:
        return
    result = namespace["chatgpt_run"](
        ["reply", "--url", attempt["url"], "--message", attempt["message"],
         "--label", attempt["label"], "--mode", attempt["mode"],
         "--launch", attempt["action_id"], "--prompt-sha256", attempt["prompt_sha256"]],
        browser=browser, env=env,
    )
    crew_callbacks.call("stream-mail-result", {
        "name": name, "action_id": attempt["action_id"],
        "result": {key: result[key] for key in MAIL_RESULT_KEYS if key in result},
    })


def step(name, row, namespace):
    browser = namespace["chatgpt_browser"](row.get("browser"))
    result = namespace["chatgpt_check"](namespace["chatgpt_status_args"](name, row), timeout=180, browser=browser)
    if result.get("skipped"):
        return
    if result.get("ok") and result.get("url") != row["url"]:
        result = {"ok": False, "why": "browser returned a different conversation"}
    if result.get("answer_error"):
        print(f"crew stream watch {name}: could not save ChatGPT answer: {result['answer_error']}", file=sys.stderr)
    namespace["file_research_meta"](name, row, result)
    decision = crew_callbacks.observe(name, row, result, watch=True)
    if decision.get("action") != "continue":
        return
    try:
        with namespace["chatgpt_route"](browser, writer=True) as env:
            execute(name, row, decision, browser, namespace, env)
    except namespace["CHATGPT_BUSY"]:
        return


def execute(name, row, decision, browser, namespace, env):
    run = namespace["chatgpt_run"]
    if decision.get("action") != "continue":
        return
    attempt = crew_callbacks.call("stream-continue", {"name": name, "action_id": decision["action_id"]})
    if attempt.get("permit") is not True:
        return
    number, prompt = attempt["number"], attempt["prompt"]
    message = (
        f"You are chatgpt:{name} in continuation {number}. Continue the task in {prompt}. "
        f"{report_instruction(attempt['action_id'])} "
        f"Follow {namespace['ROOT']}/charters/chatgpt.md. "
        "Read the progress file named there (default .crew-progress.md in the task worktree), "
        "check the worktree, and update the file as you work."
    )
    result = run(["submit", "--project", "example-project", "--message", message, "--label", f"{name}-c{number}", "--launch", attempt["action_id"]],
                 browser=browser, env=env)
    crew_callbacks.call("stream-continue-result", {
        "name": name, "action_id": attempt["action_id"],
        "result": {key: result[key] for key in ("ok", "url", "why", "sent", "already_submitted", "activity", "observed_at", "provider_notices") if key in result},
    })


def watch(names, namespace):
    tracked = crew_callbacks.streams()
    names = names or list(tracked)
    for name in names:
        row = tracked.get(name, {})
        try:
            if row.get("state") == "done" and row.get("launch_pending"):
                namespace["chatgpt_reconcile"](name)
                continue
            if row.get("state") in MAIL_STATES and mail_step(name, row, namespace):
                continue
            if row.get("state") == "unconfirmed":
                namespace["chatgpt_reconcile"](name)
            elif row.get("state") in ("working", "unknown", "stopped") and row.get("url"):
                step(name, row, namespace)
        except namespace["CHATGPT_ERRORS"] as exc:
            print(f"crew stream watch {name}: {str(exc)[:300]}", file=sys.stderr)
