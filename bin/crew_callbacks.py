"""The only adapter seam into crew state: invoke the Rust CLI."""
import json
import os
from pathlib import Path
import shutil
import subprocess


def executable():
    path = os.environ.get("CREW_EXECUTABLE") or shutil.which("crew")
    if not path:
        raise RuntimeError("Rust crew executable is unavailable")
    return path


def invoke(*args, payload=None, structured=True, environment=None):
    process = subprocess.run(
        [executable(), *map(str, args)],
        input=json.dumps(payload, ensure_ascii=False) if payload is not None else None,
        capture_output=True, text=True, timeout=40,
        env={**os.environ, **environment} if environment is not None else None,
    )
    if process.returncode:
        raise RuntimeError(process.stderr.strip() or process.stdout.strip() or "crew callback failed")
    if not structured:
        return process.stdout.strip()
    try:
        return json.loads(process.stdout)
    except ValueError as exc:
        raise RuntimeError("crew callback did not return structured metadata") from exc


def call(operation, payload=None):
    return invoke("_callback", operation, payload=payload)


def deliver(to, source, text, push=True, *, key=None):
    args = ["send", to, "--from", source]
    if key:
        args += ["--id", key]
    result = invoke(*args, "--", text)
    return result["mail_id"]


def record_meta(source, text, *, key=None, conversation=None):
    args = ["meta", "--from", source]
    if key:
        args += ["--key", key]
    if conversation:
        args += ["--conversation", conversation]
    result = invoke(*args, "--", text)
    return result.get("mail_id") or result["request_id"]


def whoami():
    return invoke("whoami", structured=False)


def claude_admit():
    result=invoke("_callback","claude-admit")
    policy=result["policy"]
    return policy.get("model"),policy["reason"]


def mythos_out_all():
    return invoke("limits", "--json")["claude_limited"]


def streams():
    return call("streams")


def observe(name, stream, result, *, watch=False):
    keys = ("url", "ok", "state", "turn_state", "research_complete", "stop_button", "changing", "notices", "recovering", "user_message_id", "provider_notices")
    observation = {key: result[key] for key in keys if key in result}
    observation.setdefault("url", stream["url"])
    if isinstance(result.get("checked"), str):
        observation["observed_at"] = result["checked"]
    if stream.get("mode") != "xhigh":
        observation["why"] = str(result.get("why") or "")[:300]
    return call("stream-observe", {"name": name, "tracking_id": stream.get("tracking_id"), "observation": observation, "watch": watch})
