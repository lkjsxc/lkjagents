"""Explicit, resumable runs of an elected council packet."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from crew_council import (
    COUNCIL, INDEPENDENT_INSTRUCTION, MAX_ANSWER, MAX_PLAN, MERGE_INSTRUCTION, MERGER,
    answer_set, plan_packet, read_text,
)
from crew_private import artifact_dir, read_bytes, sync_directory, write_artifact


MERGE = "merge"
MAX_RESULT = 512 * 1024
TIMEOUT = 900
RESPONSE_FORMAT = f"Return only the Markdown answer, within {MAX_ANSWER} UTF-8 bytes. Use no tools."
CLI_ENV = ("HOME", "PATH", "LANG", "LC_ALL", "LC_CTYPE", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
           "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "CODEX_HOME", "CLAUDE_CONFIG_DIR")
CLAUDE_ARGS = (
    "--print", "--output-format", "json", "--max-turns", "1",
    "--safe-mode", "--restricted", "--setting-sources", "", "--strict-mcp-config",
    "--tools", "", "--disable-slash-commands", "--no-chrome", "--no-session-persistence",
)
CODEX_ARGS = (
    "--ask-for-approval", "never", "exec", "--model", "gpt-6.2-sol",
    "--ephemeral", "--ignore-user-config", "--ignore-rules", "--strict-config", "--sandbox", "read-only",
    "--skip-git-repo-check", "--color", "never", "-c", 'model_reasoning_effort="high"',
    "-c", 'web_search="disabled"', "-c", "project_doc_max_bytes=0", "-c", "mcp_servers={}",
    "--enable", "skip_host_skill_discovery", "--disable", "shell_tool", "--disable", "unified_exec",
    "--disable", "view_image", "--disable", "apps", "--disable", "plugins", "--disable", "hooks",
    "--disable", "browser_use", "--disable", "computer_use", "--disable", "image_generation",
    "--disable", "multi_agent", "--disable", "multi_agent_v2", "--disable", "goals",
    "--disable", "skill_search", "--disable", "skill_mcp_dependency_install",
    "--disable", "workspace_dependencies", "--disable", "unbounded_connection_retries",
)


def json_bytes(value):
    # A compact single line can be checked exactly in the browser's contenteditable composer.
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def snapshot(path, data):
    if path.exists() or not write_artifact(path, data, reuse=True, durable=True):
        if read_bytes(path, len(data)) != data:
            raise ValueError(f"saved council artifact differs: {path}")


def read_plan(raw):
    packet = plan_packet(json.loads(raw.decode("utf-8")))
    if set(packet) != {"instruction", "question", "files"} or packet["instruction"] != INDEPENDENT_INSTRUCTION:
        raise ValueError("expected the council's independent packet instruction and fields")
    if any("\0" in source["text"] for source in packet["files"]):
        raise ValueError("council sources must be UTF-8 text")
    return packet


def cli_env():
    env = {key: os.environ[key] for key in CLI_ENV if key in os.environ}
    # The existing logins are the intended routes. Do not inherit API keys or provider overrides.
    env.update(CLAUDE_CODE_MAX_RETRIES="0", DISABLE_NONESSENTIAL_TRAFFIC="1")
    return env


def subscription_login(executable, route, directory):
    argv = ["auth", "status", "--json"] if route == MERGER else ["login", "status"]
    try:
        info = subprocess.run([executable, *argv], stdin=subprocess.DEVNULL, capture_output=True, timeout=10,
                              env=cli_env(), cwd=directory)
        if info.returncode:
            return False
        if route == MERGER:
            status = json.loads(info.stdout)
            return (isinstance(status, dict) and status.get("loggedIn") is True
                    and status.get("authMethod") == "claude.ai" and not status.get("apiKeySource")
                    and status.get("apiProvider") == "firstParty")
        return b"Logged in using ChatGPT" in info.stdout.splitlines() + info.stderr.splitlines()
    except (OSError, ValueError, subprocess.SubprocessError):
        return False


def cli_answer(command, phase, packet, directory):
    work = artifact_dir(directory, "work")
    if phase == "codex-sol":
        raw = directory / "response.md"
        argv = [*command, *CODEX_ARGS, "--output-last-message", str(raw), "-"]
        result = subprocess.run(argv, input=packet, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                cwd=work, env=cli_env(), timeout=TIMEOUT, umask=0o077)
    else:
        raw = directory / "response.json"
        argv = [*command, *CLAUDE_ARGS]
        fd = os.open(raw, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as out:
            result = subprocess.run(argv, input=packet, stdout=out, stderr=subprocess.DEVNULL,
                                    cwd=work, env=cli_env(), timeout=TIMEOUT, umask=0o077)
    if result.returncode:
        raise RuntimeError(f"provider process exited with status {result.returncode}")
    if phase == "codex-sol":
        return read_bytes(raw, MAX_RESULT)
    reply = json.loads(read_bytes(raw, MAX_RESULT))
    if (not isinstance(reply, dict) or reply.get("type") != "result" or reply.get("subtype") != "success"
            or reply.get("is_error") is not False or reply.get("num_turns") != 1
            or not isinstance(reply.get("result"), str)):
        raise ValueError("Claude did not return one completed answer")
    return reply["result"].encode("utf-8")


def gemini_answer(state, packet, directory):
    from gemini_session import request
    from provider_meta import closing_request

    # Keep the common packet byte-for-byte at the start of the single-line composer input.
    envelope = closing_request(packet.decode("utf-8"), separator=" ")
    result = request("task", "neon", envelope, directory, base=state / "gemini",
                     max_seconds=TIMEOUT, browser="local", exact=True, meta_format="plain")
    if result["state"] != "readable":
        raise RuntimeError(result.get("reason") or f"Gemini ended with {result['state']}")
    return read_bytes(directory / "01.raw.md", MAX_RESULT)


def attempt(state, phase, packet, directory, command):
    sync_directory(directory.parent)
    ledger = directory / "attempt.json"
    start = {"request_sha256": digest(packet), "state": "attempted"}
    if phase in (MERGER, MERGE):
        start["model"] = command[-1]
    snapshot(ledger, json_bytes(start))
    try:
        if phase == "gemini-web":
            answer = gemini_answer(state, packet, directory)
        else:
            answer = cli_answer(command, phase, packet, directory)
        if b"\0" in answer or not answer.decode("utf-8").strip():
            raise ValueError("provider returned no usable UTF-8 answer")
        snapshot(directory / "answer.md", answer)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
        # The provider outcome may be unknown. Keep the first attempt fenced on resume.
        reason = str(exc) if isinstance(exc, RuntimeError) else type(exc).__name__
        write_artifact(ledger, json_bytes({**start, "reason": reason}), durable=True)


def candidate(phase, directory, available, claude_limited, claude_admit):
    if (directory / "answer.md").exists() or (directory / "attempt.json").exists():
        return None, None
    route = MERGER if phase == MERGE else phase
    if route not in available:
        return None, "route deferred"
    if route == "gemini-web":
        return [route], None
    if route == MERGER and claude_limited():
        return None, "Claude account limit is active"
    program = "claude" if route == MERGER else "codex"
    found = shutil.which(program)
    if found is None and program == "codex":
        found = shutil.which(program, path=str(Path.home() / ".local/bin"))
    if found is None:
        return None, f"{program} executable unavailable"
    executable = str(Path(found).absolute())
    if not subscription_login(executable, route, artifact_dir(directory, "work")):
        return None, f"{program} subscription login unavailable"
    if route == MERGER:
        model, reason = claude_admit()
        if model is None:
            return None, reason
        return [executable, "--model", model], None
    return [executable], None


def import_answers(run, specs):
    imported = {}
    identities = set()
    for spec in specs:
        phase, separator, filename = spec.partition("=")
        if phase not in (*COUNCIL, MERGE) or not separator or not filename or phase in imported:
            raise ValueError("supply each imported answer once as ROUTE=FILE or merge=FILE")
        if phase == MERGE and not (run / "merge.json").is_file():
            raise ValueError("prepare the saved merge prompt before importing its answer")
        answer, _, identity = read_text(Path(filename), MAX_RESULT)
        if identity in identities or not answer.strip():
            raise ValueError("select a separate, nonempty answer file for each route")
        identities.add(identity)
        imported[phase] = answer.encode("utf-8")
    for phase, answer in imported.items():
        path = run / phase / "answer.md"
        if path.exists() and read_bytes(path, MAX_RESULT) != answer:
            raise ValueError(f"cannot replace the saved answer for {phase}")
    for phase, answer in imported.items():
        snapshot(run / phase / "answer.md", answer)


def route_status(directory, reason):
    answer = directory / "answer.md"
    if answer.exists():
        raw = read_bytes(answer, MAX_RESULT)
        return {"state": "answered", "answer": str(answer), "answer_sha256": digest(raw), "answer_bytes": len(raw)}
    ledger = directory / "attempt.json"
    if ledger.exists():
        record = json.loads(read_bytes(ledger, 4096))
        return {"state": "pending", "request_sha256": record["request_sha256"],
                "reason": record.get("reason", "attempt recorded; no completed answer"), "attempt": str(ledger)}
    return {"state": "waiting", "reason": reason}


def advance(state, run, packet, source, args, claude_limited, claude_admit, file_gemini_meta):
    available = set(args.available if args.available is not None else COUNCIL)
    dirs = {phase: artifact_dir(run, phase) for phase in (*COUNCIL, MERGE)}
    import_answers(run, args.answer)
    waiting = {}
    with ThreadPoolExecutor(max_workers=len(COUNCIL)) as pool:
        workers = []
        for phase in COUNCIL:
            command, waiting[phase] = candidate(phase, dirs[phase], available, claude_limited, claude_admit)
            if command:
                workers.append(pool.submit(attempt, state, phase, packet, dirs[phase], command))
        for worker in workers:
            worker.result()
    gemini_result = dirs["gemini-web"] / "01.result.json"
    if file_gemini_meta is not None and gemini_result.is_file():
        # A resume can finish local delivery from the owned result using its existing turn key.
        result = json.loads(read_bytes(gemini_result, MAX_RESULT))
        file_gemini_meta(result.get("app"), result)
    routes = {phase: route_status(dirs[phase], waiting[phase]) for phase in COUNCIL}
    merge_path = run / "merge.json"
    merge_reason = "awaiting all three independent answers"
    merge_sha = None
    if all(route["state"] == "answered" for route in routes.values()):
        if any(route["answer_bytes"] > MAX_ANSWER for route in routes.values()):
            merge_reason = f"an original answer exceeds the {MAX_ANSWER}-byte merge limit"
        else:
            answers = {phase: read_text(Path(info["answer"]), MAX_ANSWER)[0] for phase, info in routes.items()}
            merge_packet = json_bytes({
                "instruction": MERGE_INSTRUCTION,
                "response_format": RESPONSE_FORMAT,
                "packet": {"question": source["question"], "files": source["files"]},
                **answer_set(answers),
            })
            snapshot(merge_path, merge_packet)
            merge_sha = digest(merge_packet)
            command, merge_reason = candidate(MERGE, dirs[MERGE], available, claude_limited, claude_admit)
            if command:
                attempt(state, MERGE, merge_packet, dirs[MERGE], command)
    merge = route_status(dirs[MERGE], merge_reason)
    if merge_sha:
        merge.update(packet=str(merge_path), packet_sha256=merge_sha)
    if merge.get("answer_bytes", 0) > MAX_ANSWER:
        merge.update(state="pending", reason=f"merge answer exceeds the {MAX_ANSWER}-byte limit")
    return {
        "mode": "run", "kind": "council-run", "run": str(run), "packet": str(run / "packet.json"),
        "status": "complete" if merge["state"] == "answered" else "pending",
        "routes": routes, "merge": merge,
    }


def run_council(state, args, claude_limited, claude_admit, file_gemini_meta):
    base = state / "council"
    if args.run is not None:
        raw = read_bytes(args.run, MAX_PLAN)
        if digest(raw) != args.authorize_sha256:
            raise ValueError("plan does not match --authorize-sha256")
        source = read_plan(raw)
        packet = json_bytes({**source, "response_format": RESPONSE_FORMAT})
        run = artifact_dir(artifact_dir(state, "council"), digest(packet))
        sync_directory(state)
        sync_directory(base)
    else:
        run = args.resume.absolute()
        if run.parent != base or not re.fullmatch(r"[0-9a-f]{64}", run.name) or not run.is_dir():
            raise ValueError("--resume requires a saved council run in the crew state directory")
        artifact_dir(state, "council")
        artifact_dir(base, run.name)
    fd = os.open(run, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        if args.run is None:
            manifest = json.loads(read_bytes(run / "run.json", 4096))
            raw = read_bytes(run / "plan.json", MAX_PLAN)
            source = read_plan(raw)
            packet = read_bytes(run / "packet.json", MAX_PLAN)
            if (manifest != {"plan_sha256": digest(raw), "packet_sha256": digest(packet)}
                    or digest(packet) != run.name or json.loads(packet) != {**source, "response_format": RESPONSE_FORMAT}):
                raise ValueError("saved council hashes no longer match")
        else:
            manifest = {"plan_sha256": digest(raw), "packet_sha256": digest(packet)}
            snapshot(run / "plan.json", raw)
            snapshot(run / "packet.json", packet)
            snapshot(run / "run.json", json_bytes(manifest))
        return {**advance(state, run, packet, source, args, claude_limited, claude_admit, file_gemini_meta), **manifest}
    finally:
        os.close(fd)
