#!/usr/bin/env python3
"""Run one production native bridge from a durable, immutable launch request."""
import hashlib
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid


def sha(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


LAUNCH_CONFIG_EXIT = 78


class LaunchConfigChanged(RuntimeError):
    pass


def immutable(path, contents):
    if path.is_symlink():
        raise LaunchConfigChanged(f"immutable native template changed: {path.name}")
    if path.exists():
        if path.read_bytes() != contents.encode():
            raise LaunchConfigChanged(f"immutable native template changed: {path.name}")
        return
    with path.open("x") as stream:
        stream.write(contents)
        stream.flush()
        os.fsync(stream.fileno())
    path.chmod(0o600)


def codex_settings(config, hook):
    settings = (
        f"model = {json.dumps(config['model'])}\n"
        f"model_reasoning_effort = {json.dumps(config.get('effort') or 'high')}\n"
        'approval_policy = "never"\nsandbox_mode = "danger-full-access"\ntool_output_token_limit = 100000\n'
        f"\n[projects.{json.dumps(config['cwd'])}]\ntrust_level = \"trusted\"\n"
        '\n[[hooks.PreToolUse]]\nmatcher="Bash"\n[[hooks.PreToolUse.hooks]]\ntype="command"\n'
        f"command={json.dumps(hook)}\ntimeout=5\n"
    )
    if config["name"] == "lead":
        settings += "\n[agents]\nenabled=false\n[features]\nmulti_agent=false\nmulti_agent_v2=false\n"
    return settings


def ensure_codex_settings(path, settings):
    if path.is_symlink():
        raise LaunchConfigChanged("immutable native template changed: config.toml")
    if not path.exists():
        immutable(path, settings)
        return
    try:
        current = tomllib.loads(path.read_text())
    except (tomllib.TOMLDecodeError, UnicodeError) as error:
        raise LaunchConfigChanged("invalid native Codex configuration") from error
    # config/batchWrite adds state for the one hash-verified PreToolUse hook.
    hooks = current.get("hooks")
    trust = hooks.pop("state", {}) if isinstance(hooks, dict) else {}
    if (current != tomllib.loads(settings) or not isinstance(trust, dict) or len(trust) > 1
            or any(not isinstance(row, dict) or row.keys() != {"enabled", "trusted_hash"}
                   or row["enabled"] is not True or not isinstance(row["trusted_hash"], str)
                   for row in trust.values())):
        raise LaunchConfigChanged("immutable native template changed: config.toml")


def native_cwd(root, workspace, claude_api):
    if claude_api:
        from crew_seat import claude_api_cwd
        return str(claude_api_cwd(root, workspace))
    return workspace


def wait_child_and_orphans(process):
    # This launcher is PID 1 in the unit namespace. Commands may outlive their
    # immediate shell parent, so waiting only for the bridge leaks their zombies.
    while process.returncode is None:
        try:
            pid, status = os.waitpid(-1, 0)
        except InterruptedError:
            continue
        except ChildProcessError:
            if process.returncode is None:
                raise
            break
        if pid == process.pid:
            process.returncode = os.waitstatus_to_exitcode(status)
    return process.returncode


def record_launch_exit(control, identity, status):
    # A failed holder can exit before Core has an endpoint to query.
    with tempfile.NamedTemporaryFile(mode="w", dir=control, delete=False) as stream:
        path = Path(stream.name)
        try:
            json.dump({**identity, "status": status, "at_ms": time.time_ns() // 1_000_000}, stream)
            stream.flush()
            os.fsync(stream.fileno())
            path.replace(control / "startup-exit.json")
            directory = os.open(control, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        finally:
            path.unlink(missing_ok=True)


def main():
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    os.umask(0o077)
    root = Path(sys.argv[1])
    config = json.loads((root / "launch.json").read_text())
    control = root / "control"
    identity = {"spawn_request": config["spawn_request"], "generation": config["generation"],
                "unit": config["unit"], "runtime_instance": uuid.uuid4().hex}
    try:
        status, stopping = launch(root, config, control, identity["runtime_instance"])
    except LaunchConfigChanged as error:
        print(error, file=sys.stderr)
        status, stopping = LAUNCH_CONFIG_EXIT, False
    if status and not stopping:
        record_launch_exit(control, identity, status)
    return status


def launch(root, config, control, instance):
    repo = Path(config["adapter_root"])
    vendor = config["kind"]
    claude_api = vendor == "claude" and config.get("claude_api") is True
    cwd = native_cwd(root, config["cwd"], claude_api)
    runtime = root / "package/bin/codex" if vendor == "codex" else Path(config["claude_runtime"])
    expected = config["codex_sha256"] if vendor == "codex" else config["claude_sha256"]
    if sha(runtime) != expected:
        raise RuntimeError("pinned native runtime changed")
    for name in ("crew_native.py", "crew_output.py"):
        if sha(repo / "bin" / name) != config["adapter_sha256"][name]:
            raise RuntimeError("pinned native adapter changed")
    record = root / ("codex-home/sessions" if vendor == "codex" else "claude-home/projects")
    hook = shlex.join(["/usr/bin/python3", str(repo / "bin/crew_native.py"), "codex-hook", str(control)])
    settings = codex_settings(config, hook)
    ensure_codex_settings(root / "codex-home/config.toml", settings)
    binary = Path(config["binary"])
    environment = {
        "PATH": f"{binary.parent}:/home/agent/.local/bin:/usr/local/bin:/usr/bin:/bin",
        "HOME": "/home/agent", "USER": "agent", "LOGNAME": "agent", "LANG": "C.UTF-8",
        "TERM": "xterm-256color", "DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_AUTOUPDATER": "1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1", "ENABLE_TOOL_SEARCH": "false",
        "CLAUDE_CONFIG_DIR": "/home/agent/.claude", "XDG_RUNTIME_DIR": "/tmp/crew-runtime",
        "CREW_STATE": config["state"], "CREW_NAME": config["name"], "CREW_PARENT": config["parent"],
        "CREW_EXECUTABLE": str(binary), "CREW_ADAPTER_ROOT": str(repo),
    }
    if directory := config.get("browser_dir"):
        environment["CREW_BROWSER_DIR"] = directory
    Path(environment["XDG_RUNTIME_DIR"]).mkdir(mode=0o700, exist_ok=True)
    tool = "mcp__crew_fixture__inbox (discover it with tool_search if deferred)"
    instructions = (
        f"You are crew member {config['name']}; your parent is {config['parent']}. "
        f"On the exact crew wake, call {tool} with no arguments to pull your addressed mail. "
        "Follow that mail and the brief it names. Do not use shell inbox output as a native receipt. "
        "The native inbox tool binds your actual parent turn and exposes the complete addressed body. "
        "Use the Rust crew commands for task reports and messages. Never read credentials."
    )
    mode = {"codex": "never/danger-full-access", "claude": "bypassPermissions"}[vendor]
    if claude_api:
        mode = "default"
        instructions += f" Your assigned workspace is {config['cwd']}. Use its absolute path for project work."
    native = {
        "provider": vendor, "model": config["model"], "mode": mode, "generation": config["generation"],
        "spawn_request": config["spawn_request"],
        "native_id": None, "cwd": cwd, "record_root": str(record), "control_dir": str(control),
        "unit": config["unit"], "runtime": str(runtime), "runtime_sha256": expected, "included": not claude_api, "claude_api": claude_api,
        "output_sha256": config["adapter_sha256"]["crew_output.py"], "codex_exec": "pre-tool-hook",
        "shell_prefix": str(repo / "bin/crew_output.py"), "instructions": instructions,
    }
    if claude_api:
        native["workspace"] = config["cwd"]
    environment["CREW_NATIVE_CONFIG"] = json.dumps(native, separators=(",", ":"))
    environment["CREW_NATIVE_ADAPTER_SHA256"] = config["adapter_sha256"]["crew_native.py"]
    spec = {
        "recipient": config["name"], "native_id": "pending", "generation": config["generation"], "provider": vendor,
        "unit": config["unit"].removesuffix(".service"), "model": config["model"], "mode": mode,
        "cwd": cwd, "endpoint": str(control / "input.sock"), "record_root": str(record),
        "executable": "/usr/bin/python3", "argv": [str(repo / "bin/crew_native.py")],
        "environment": environment,
    }
    template = root / "template.json"
    immutable(template, json.dumps(spec, separators=(",", ":")))
    process = subprocess.Popen([binary, "session", "--spec", template],
                               env={**os.environ, "CREW_NATIVE_LAUNCH_INSTANCE": instance})
    stopping = False
    def stop(number, _frame):
        nonlocal stopping
        stopping = True
        process.send_signal(number)
    for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(number, stop)
    status = wait_child_and_orphans(process)
    return status, stopping


if __name__ == "__main__":
    # Python -I keeps the launcher isolated from the caller's import path.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    sys.exit(main())
