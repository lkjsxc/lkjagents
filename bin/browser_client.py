"""A JSON-RPC session with one owned browser tab."""

import json
import os
from pathlib import Path
from queue import Empty, Queue
import re
import subprocess
import threading
import time

from browser_runtime import DEFAULT_STATE, browser_directory
from browser_transport import REMOTE_CLEANUP_TIMEOUT, command, select


class BrowserTab:
    def __init__(self, *, front=False, browser=None, visual=False, client="crew", studio=False,
                 keep_active=False, env=None, instance=None, host_upload=False):
        self.browser_name = select(browser)
        self.visual = visual
        self.client = client
        self.studio = studio
        self.keep_active = keep_active
        self.host_upload = host_upload
        self.env = env
        if instance is not None:
            if self.browser_name not in ("local", "local-cdp") or instance != "gemini":
                raise ValueError("the Gemini browser instance uses local CDP")
            self.browser_name = "local-cdp"
            self.env = {**(os.environ if env is None else env), "CREW_BROWSER_INSTANCE": instance}
            state = Path(self.env.get("CREW_STATE", DEFAULT_STATE))
            self.env["CREW_BROWSER_TARGET"] = str(browser_directory(state, instance=instance, env=self.env))
        self.preserving = False
        # The provider wrappers foreground their remote workspace tab only.
        self.front = front and self.browser_name == "remote"

    def __enter__(self):
        argv = command(self.browser_name, front=self.front, visual=self.visual)
        if self.studio and self.browser_name != "remote":
            argv.append("--ai-studio")
        if self.keep_active and self.browser_name == "local-cdp":
            argv.append("--keep-active")
        if self.host_upload and self.browser_name == "local-extension":
            argv.append("--host-upload")
        self.process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.DEVNULL, text=True, env=self.env)
        self.lines = Queue()
        self.serial = 0
        threading.Thread(target=self.read, daemon=True).start()
        try:
            self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": self.client, "version": "1"}})
            self.process.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            self.process.stdin.flush()
            if self.browser_name != "remote":
                ready = self.tool("browser_tabs", {"action": "list"}, timeout=35)
                if ready.get("isError"):
                    message = "\n".join(item.get("text", "") for item in ready.get("content", []))
                    lines = [line.strip() for line in message.splitlines() if line.strip() and not line.startswith("#")]
                    detail = next((line.removeprefix("crew browser tab: ") for line in lines
                                   if line.startswith("crew browser tab: ")), lines[0] if lines else "")
                    raise RuntimeError(detail[:300] or "a local browser tab is unavailable")
        except (OSError, RuntimeError, ValueError, TimeoutError, KeyboardInterrupt):
            self.disconnect()
            raise
        return self

    def read(self):
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def rpc(self, name, params, timeout=65):
        self.serial += 1
        message = {"jsonrpc": "2.0", "id": self.serial, "method": name, "params": params}
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()
        deadline = time.monotonic() + timeout
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                line = self.lines.get(timeout=remaining)
            except Empty:
                break
            if line is None:
                raise RuntimeError("browser broker disconnected")
            try:
                response = json.loads(line)
            except ValueError:
                continue
            if response.get("id") != self.serial:
                continue
            if "error" in response:
                raise RuntimeError(response["error"].get("message", "browser protocol returned an error"))
            return response["result"]
        raise TimeoutError("browser call exceeded its deadline")

    def tool(self, name, arguments, *, timeout):
        return self.rpc("tools/call", {"name": name, "arguments": arguments}, timeout)

    def browser(self, js, timeout=65):
        payload = self.tool("browser_run_code_unsafe", {"code": js}, timeout=timeout)
        rendered = "\n".join(item.get("text", "") for item in payload.get("content", []))
        result = re.search(r"### Result\n([^\n]+)(?:\n|$)", rendered)
        if payload.get("isError") or not result:
            raise RuntimeError("browser call did not produce a structured result")
        return json.loads(json.loads(result[1]))

    def disconnect(self):
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(timeout=REMOTE_CLEANUP_TIMEOUT if self.browser_name == "remote" else 12)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.process.stdout.close()

    def preserve(self, *, web_slot=None):
        if self.browser_name != "remote":
            arguments = {} if web_slot is None else {"web_slot": web_slot}
            self.tool("browser_preserve", arguments, timeout=15)
            self.preserving = True
        return self.preserving

    def release_on_exit(self):
        self.preserving = False

    def __exit__(self, *error):
        try:
            if self.process.poll() is None:
                self.tool("browser_close", {"preserve": True} if self.preserving else {}, timeout=25)
        except (OSError, RuntimeError, TimeoutError):
            pass
        finally:
            self.disconnect()
