"""One included-allowance Vibe Code request using the pinned official CLI."""
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import tempfile
import time

from browser_requests import Attempt, save_result
from crew_private import artifact_dir, read_bytes, write_artifact


VERSION = "3.2.0"
PROMPT_LIMIT = 64 * 1024
SYSTEM_PROMPT = b"Answer the low-stakes draft or summary request directly in text. Take no external actions.\n"


def included(account):
    if not isinstance(account, dict):
        return False
    percent = account.get("used_percent")
    budget = account.get("budget")
    return (
        account.get("version") == VERSION
        and account.get("scope") == "chat"
        and account.get("plan") in ("EDU", "Education")
        and account.get("billing_plan") in ("EDU", "Education")
        and (account.get("subscription_payg") is False or account.get("budget_payg") is False)
        and account.get("subscription_payg") is not True
        and account.get("budget_payg") is not True
        and type(budget) in (int, float) and budget > 0
        and type(percent) in (int, float) and 0 <= percent < 100
    )


def execute(argv, cwd, env, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise subprocess.TimeoutExpired(argv[0], 0)
    with subprocess.Popen(argv, cwd=cwd, env=env, start_new_session=True,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as child:
        try:
            output, _ = child.communicate(timeout=remaining)
        except (subprocess.TimeoutExpired, KeyboardInterrupt):
            # The CLI starts a separate app-server child. Stop the whole run.
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise
    return child.returncode, output


def credential_file(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_uid != os.getuid() or info.st_size == 0):
        raise ValueError("invalid Vibe credential file")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def run(prompt_path, base, timeout):
    deadline = time.monotonic() + timeout
    artifact_dir(base.parent, base.name)
    attempt = Attempt(base, "vibe", "included", "cli")
    run_dir = Path(tempfile.mkdtemp(prefix="vibe-", dir=base))

    def finish(code, reason, status):
        attempt.mark(status)
        save_result(run_dir, "included", {"state": status, "reason": reason, "exit_code": code})
        print(f"crew: Mistral Vibe {reason}. Run directory {run_dir}", file=sys.stderr)
        return code

    try:
        prompt = read_bytes(prompt_path, PROMPT_LIMIT)
        if not prompt.decode("utf-8").strip() or b"\0" in prompt:
            raise ValueError("empty or invalid prompt")
    except (OSError, ValueError):
        return finish(1, "requires a nonempty UTF-8 prompt file of at most 64 KiB", "refused")

    home = Path.home()
    install = home / f".local/share/crew-vibe/{VERSION}/bin"
    profile = home / ".local/state/crew/vibe-cli"
    key = home / ".local/state/crew/secrets/mistral-vibe.key"
    env = {
        "HOME": str(home), "PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8",
        "VIBE_HOME": str(profile), "PYTHON_KEYRING_BACKEND": "keyring.backends.fail.Keyring",
        "VIBE_ENABLE_TELEMETRY": "false", "VIBE_ENABLE_MCP": "false",
        "VIBE_ENABLE_CONNECTORS": "false", "VIBE_SYSTEM_PROMPT_BEHAVIOR": "replace",
        "VIBE_API_RETRY_MAX_ELAPSED_TIME": "0",
        "VIBE_CONSOLE_BASE_URL": "https://console.mistral.ai",
        "VIBE_PROVIDERS": json.dumps([{"name": "mistral", "backend": "mistral",
                                      "api_base": "https://api.mistral.ai/v1",
                                      "api_key_env_var": "MISTRAL_API_KEY", "preserve_api_base": True}]),
    }
    try:
        if (profile / ".env").readlink() != key:
            raise ValueError("unexpected Vibe credential path")
        credential = credential_file(key)
        with tempfile.TemporaryDirectory(prefix="crew-vibe-") as directory:
            cwd = Path(directory)
            code, data = execute([install / "python", "-I", Path(__file__).with_name("mistral_vibe_account.py")],
                                 cwd, env, deadline)
            if (code or not included(json.loads(data)) or credential_file(key) != credential
                    or (profile / ".env").readlink() != key):
                return finish(1, "could not confirm Education Vibe allowance with pay-as-you-go off", "refused")

            write_artifact(cwd / "prompt.md", prompt)
            write_artifact(cwd / "system.md", SYSTEM_PROMPT)
            attempt.mark("dispatch_unconfirmed")
            code, data = execute([
                install / "vibe", "--prompt-file", cwd / "prompt.md", "--system-prompt-file", cwd / "system.md",
                "--enabled-tools", "re:^$", "--thinking", "low", "--max-turns", "1", "--output", "text",
            ], cwd, env, deadline)
    except subprocess.TimeoutExpired:
        return finish(124, "deadline expired", attempt.status or "refused")
    except KeyboardInterrupt:
        return finish(130, "interrupted", attempt.status or "refused")
    except (OSError, ValueError):
        return finish(1, "requires the pinned CLI and a private browser-provisioned Vibe credential", attempt.status or "refused")

    if code != 0 or not data.strip():
        return finish(code if code in (1, 2, 3) else 2,
                      "CLI ended without a complete answer", "provider_error" if code in (0, 2, 3) else attempt.status)
    try:
        answer = data.decode("utf-8")
    except UnicodeDecodeError:
        return finish(2, "CLI returned invalid UTF-8", "provider_error")
    save_result(run_dir, "included", {"state": "readable", "answer": answer, "exit_code": 0}, exact=True)
    attempt.mark("readable")
    sys.stdout.buffer.write(data)
    return 0
