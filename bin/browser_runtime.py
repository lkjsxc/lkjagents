"""Lifecycle of the local, headful crew browser."""
import argparse
from contextlib import ExitStack, contextmanager
import ctypes
import fcntl
import getpass
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import stat
import string
import struct
import subprocess
import sys
import tempfile
from threading import Event, Thread
import time
import urllib.request

DEFAULT_STATE = Path.home() / ".local/state/crew"
STATE = Path(os.environ.get("CREW_STATE", DEFAULT_STATE)).resolve()
DEFAULT_BASE = (DEFAULT_STATE / "browser").resolve()


def browser_directory(state, *, instance=None, env=None):
    env = os.environ if env is None else env
    base = Path(env.get("CREW_BROWSER_DIR") or state / "browser").resolve()
    if instance is None:
        return base
    if instance != "gemini":
        raise ValueError(f"unknown crew browser instance: {instance}")
    named = base.with_name(f"{base.name}-{instance}")
    if named.is_symlink() or (named.exists() and base.exists() and named.samefile(base)):
        raise RuntimeError(f"crew browser instance must have its own directory: {named}")
    return named


INSTANCE = os.environ.get("CREW_BROWSER_INSTANCE") or None
ASSETS = browser_directory(STATE)
BASE = browser_directory(STATE, instance=INSTANCE)
PROFILE = BASE / "profile"
PAIRING_TOKEN = BASE / "extension-token"
EXTENSION_SOCKET = BASE / "extension-launch.sock"
TOKEN_PATTERN = r"[A-Za-z0-9_-]{43}"
ENABLED = BASE / "enabled"
READY = BASE / "ready.json"
LOGIN = BASE / "login-mode"
CDP_MODE = BASE / "cdp-mode"
EXTENSION_LOCK_SECONDS = 30
OWNER_IDLE_NS = 15_000_000_000
IDLE_UNAVAILABLE = "could not verify owner input idle on the crew desktop"
IDLE_RECENT = "the crew desktop has recent keyboard or mouse input"
UNIT = "crew-browser"
if ASSETS != DEFAULT_BASE:
    UNIT += "-" + hashlib.sha256(os.fsencode(ASSETS)).hexdigest()[:12]
if INSTANCE:
    UNIT += f"-{INSTANCE}"
UNIT += ".service"
VNCPORT, WEBPORT = (25901, 26081) if INSTANCE else (25900, 26080)
DISPLAYS = range(120, 126) if INSTANCE else range(97, 120)
PROXY = os.environ.get("CREW_BROWSER_PROXY", "http://127.0.0.1")
VNC_URL = f"{PROXY}/proxy/{WEBPORT}/vnc.html?path=proxy/{WEBPORT}/websockify&autoconnect=true&resize=scale"
CHANNELS = {
    "edge-beta": "opt/microsoft/msedge-beta/msedge",
    "edge-dev": "opt/microsoft/msedge-dev/msedge",
    "chrome-beta": "opt/google/chrome-beta/chrome",
    "chrome-dev": "opt/google/chrome-unstable/chrome",
}


class LockTimeout(TimeoutError):
    pass


class LockBusy(BlockingIOError):
    pass


class DesktopIdleError(RuntimeError):
    pass


def private_dir(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        raise RuntimeError(f"invalid crew browser directory: {path}")
    path.chmod(0o700)


@contextmanager
def locked(name, *, blocking=True, shared=False, deadline=None, directory=None):
    directory = BASE if directory is None else directory
    private_dir(directory)
    with open(directory / name, "a", opener=private_open) as lock:
        flags = fcntl.LOCK_SH if shared else fcntl.LOCK_EX
        if not blocking or deadline is not None:
            flags |= fcntl.LOCK_NB
        while True:
            if deadline is not None and (remaining := deadline - time.monotonic()) <= 0:
                raise LockTimeout(f"timed out waiting for crew browser {name}")
            try:
                fcntl.flock(lock, flags)
                break
            except BlockingIOError as exc:
                if deadline is None:
                    raise LockBusy(f"crew browser {name} is busy") from exc
                time.sleep(min(0.1, remaining))
        yield


@contextmanager
def operation_lock(*, writer=False, admission="submit.lock", lifecycle="lifecycle.lock",
                   directory=None):
    options = {"directory": directory}
    if writer:
        deadline = time.monotonic() + EXTENSION_LOCK_SECONDS
        with locked(admission, deadline=deadline, **options), \
                locked(lifecycle, deadline=deadline, **options):
            yield
    else:
        with ExitStack() as operation:
            with locked(admission, blocking=False, shared=True, **options):
                operation.enter_context(locked(lifecycle, blocking=False, **options))
            yield


def atomic_write(path, text):
    temporary = path.with_suffix(".tmp")
    with open(temporary, "w", opener=private_open) as stream:
        stream.write(text)
    temporary.replace(path)


def private_open(path, flags):
    return os.open(path, flags | os.O_NOFOLLOW, 0o600)


def save_pairing_token(value):
    if not re.fullmatch(TOKEN_PATTERN, value):
        raise RuntimeError("the Playwright Extension token is invalid")
    with tempfile.NamedTemporaryFile(mode="w", dir=BASE, prefix=".extension-token-", delete=False) as file:
        temporary = Path(file.name)
        try:
            file.write(value + "\n")
            file.close()
            temporary.replace(PAIRING_TOKEN)
        finally:
            temporary.unlink(missing_ok=True)


def enabled_channel():
    try:
        return ENABLED.read_text().strip()
    except FileNotFoundError:
        return None


def selected_channel():
    try:
        return (BASE / "preferred-channel").read_text().strip()
    except FileNotFoundError:
        return "chrome-beta"


def binary(channel):
    bundled = [ASSETS / "channels" / name / executable for name, executable in CHANNELS.items()]
    if channel in CHANNELS:
        bundled = [ASSETS / "channels" / channel / CHANNELS[channel]]
    if channel != "chromium":
        for path in bundled:
            if os.access(path, os.X_OK):
                return str(path)
        if channel != "auto":
            raise RuntimeError(f"crew browser channel is unavailable: {channel}")
        for name in ("microsoft-edge-stable", "google-chrome-stable", "google-chrome"):
            if (path := shutil.which(name)):
                return path
    for name in ("chromium", "chromium-browser"):
        if (path := shutil.which(name)):
            return path
    cache = Path(os.environ.get("PLAYWRIGHT_BROWSERS_PATH", Path.home() / ".cache/ms-playwright"))
    releases = sorted(cache.glob("chromium-*"), key=lambda path: int(path.name.split("-")[-1]), reverse=True)
    for release in releases:
        for path in release.glob("chrome-linux*/chrome"):
            if os.access(path, os.X_OK):
                return str(path)
    raise RuntimeError("no supported Edge, Chrome or Chromium binary is available")


def get(url, method="GET"):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(urllib.request.Request(url, method=method), timeout=2) as response:
        return response.read()


def verified_cdp(details):
    try:
        port, path = details["cdp_port"], details["cdp_path"]
        if isinstance(port, int) and 1024 <= port <= 65535 and path.startswith("/devtools/browser/"):
            version = json.loads(get(f"http://127.0.0.1:{port}/json/version"))
            if version.get("webSocketDebuggerUrl") == f"ws://127.0.0.1:{port}{path}":
                return details
    except (AttributeError, OSError, TypeError, ValueError, KeyError):
        pass
    return None


def devtools_ready():
    try:
        port, path = (PROFILE / "DevToolsActivePort").read_text().splitlines()
        return verified_cdp({"cdp_port": int(port), "cdp_path": path})
    except (OSError, ValueError):
        return None


def browser_ready(ready_path=None):
    try:
        return verified_cdp(json.loads((READY if ready_path is None else ready_path).read_text()))
    except (OSError, ValueError):
        return None


def gemini_browser_ready():
    state = Path(os.environ.get("CREW_STATE", DEFAULT_STATE))
    base = browser_directory(state, instance="gemini")
    try:
        channel = (base / "enabled").read_text().strip()
    except FileNotFoundError:
        return None
    if not (base / "login-mode").exists() and (ready := browser_ready(base / "ready.json")):
        if ready.get("channel") == channel:
            return ready
    return None


def local_gemini_ready():
    return plain_extension_ready() or gemini_browser_ready()


def plain_extension_ready():
    if ((ready := plain_browser_record()) and ready["channel"] == "chrome-beta"
            and PAIRING_TOKEN.is_file() and EXTENSION_SOCKET.is_socket()):
        return ready


def plain_browser_record():
    try:
        ready = json.loads(READY.read_text())
        if (ready["cdp_port"] is None and ready["cdp_path"] is None
                and not (PROFILE / "DevToolsActivePort").exists()
                and re.fullmatch(r":[0-9]+", ready["display"])):
            return ready
    except (OSError, TypeError, ValueError, KeyError):
        pass
    return None


def systemd(command, *args, user=True, check=True):
    env = os.environ.copy()
    if user:
        env.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
        argv = [command, "--user", *args]
    elif command == "systemctl" and args[:1] == ("is-active",):
        argv = [command, *args]
    else:
        argv = ["sudo", "-n", command, *args]
    result = subprocess.run(argv, env=env, timeout=25, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if check and result.returncode:
        raise RuntimeError(result.stderr.strip() or f"{command} exited ({result.returncode})")
    return result


def active_manager():
    if INSTANCE:
        result = systemd("systemctl", "show", "--property=ActiveState", "--value", UNIT, check=False)
        if result.returncode == 0 and result.stdout.strip() not in ("", "inactive", "failed"):
            return True
        return None
    # The active unit may have been started before the workspace had a login session.
    for user in (True, False):
        if systemd("systemctl", "is-active", "--quiet", UNIT, user=user, check=False).returncode == 0:
            return user
    return None


def user_manager_available():
    return systemd("systemctl", "show-environment", user=True, check=False).returncode == 0


def wait_until(predicate, seconds, processes=()):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        for child in processes:
            if child.poll() is not None:
                name = Path(child.args[0]).name
                raise RuntimeError(f"{name} exited ({child.returncode})")
        if result := predicate():
            return result
        time.sleep(0.2)
    raise RuntimeError("timed out waiting for the crew browser")


def password_files():
    password = BASE / "vnc-password.txt"
    if not password.exists():
        alphabet = string.ascii_letters + string.digits
        atomic_write(password, "".join(secrets.choice(alphabet) for _ in range(8)) + "\n")
    password.chmod(0o600)
    secret = password.read_text().strip().encode("ascii")
    if len(secret) != 8 or not secret.isalnum():
        raise RuntimeError("vnc-password.txt must contain exactly eight ASCII letters or digits")
    authfile = BASE / "vnc.passwd"
    temporary = BASE / "vnc.passwd.tmp"
    temporary.unlink(missing_ok=True)
    library = ctypes.CDLL("libvncserver.so.1")
    encode = library.rfbEncryptAndStorePasswd
    encode.argtypes = (ctypes.c_char_p, ctypes.c_char_p)
    encode.restype = ctypes.c_int
    if encode(secret, os.fsencode(temporary)) != 0:
        raise RuntimeError("could not prepare VNC authentication")
    temporary.chmod(0o600)
    temporary.replace(authfile)
    return authfile


def browser_args(channel, profile, debug=True):
    mode = (["--remote-debugging-port=0", "--remote-debugging-address=127.0.0.1"]
            if debug else ["--disable-backgrounding-occluded-windows"])
    return [binary(channel), f"--user-data-dir={profile}", *mode, "--ozone-platform=x11",
            "--no-first-run", "--no-default-browser-check", "--disable-sync",
            "--window-size=1440,900", "https://accounts.google.com/" if LOGIN.exists() else "about:blank"]


def cdp_mode():
    return not LOGIN.exists() and (INSTANCE is not None or CDP_MODE.exists())


def owner_input_boot():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def record_owner_input(source, started, generation, monitor_write):
    # x11vnc tees input from its authenticated clients. X11 automation never enters this stream.
    path = BASE / "owner-input"
    try:
        with source:
            boot = owner_input_boot()
            for line in source:
                if line.startswith(b"# Format of the -pipeinput stream:") and not started.is_set():
                    # Observe a full idle interval after each restart, when earlier input is unknown.
                    atomic_write(path, f"{generation} {boot} {time.monotonic_ns()}\n")
                    started.set()
                elif started.is_set() and (event := re.match(rb"(?:Keysym|Pointer) ([0-9]+) ", line)):
                    if int(event[1]) > 0:
                        atomic_write(path, f"{generation} {boot} {time.monotonic_ns()}\n")
    finally:
        os.close(monitor_write)


def serve(channel):
    from browser_tabs import reap
    from browser_extension import reap_windows

    os.umask(0o077)
    private_dir(PROFILE)
    READY.unlink(missing_ok=True)
    portfile = PROFILE / "DevToolsActivePort"
    portfile.unlink(missing_ok=True)
    authfile = password_files()
    signalled = False
    children = []

    def stop(signum, frame):
        nonlocal signalled
        signalled = True

    def launch(args, *, stdout=subprocess.DEVNULL, pass_fds=()):
        child = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=stdout,
                                 stderr=subprocess.DEVNULL, pass_fds=pass_fds)
        children.append(child)
        return child

    def debug_port():
        if ready := devtools_ready():
            return ready["cdp_port"], ready["cdp_path"]

    def rfb_ready():
        try:
            with socket.create_connection(("127.0.0.1", VNCPORT), timeout=1) as connection:
                return connection.recv(12).startswith(b"RFB ")
        except OSError:
            return False

    def web_ready():
        try:
            return b"noVNC" in get(f"http://127.0.0.1:{WEBPORT}/vnc.html")
        except OSError:
            return False

    auth = BASE / "Xauthority"
    with open(auth, "wb", opener=private_open):
        pass
    display = next((number for number in DISPLAYS
                    if not Path(f"/tmp/.X{number}-lock").exists()
                    and not Path(f"/tmp/.X11-unix/X{number}").exists()), None)
    if display is None:
        raise RuntimeError("no crew Xvfb display is available")
    os.environ.update(DISPLAY=f":{display}", XAUTHORITY=str(auth))
    subprocess.run(["xauth", "-q", "-f", str(auth)],
                   input=f"add :{display} . {secrets.token_hex(16)}\n", text=True, check=True)
    display_socket = f"/tmp/.X11-unix/X{display}"
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    generation = secrets.token_hex(16)
    monitor_read = None
    input_reader = None
    extension_launcher = False
    try:
        launch(["Xvfb", f":{display}", "-screen", "0", "1440x900x24", "-nolisten", "tcp",
                "-auth", str(auth)])
        wait_until(lambda: Path(display_socket).exists(), 5, children)
        launch(["openbox"])
        debug = cdp_mode()
        launch(browser_args(channel, PROFILE, debug=debug))
        cdp_port, cdp_path = wait_until(debug_port, 18, children) if debug else (None, None)
        vnc = launch(["x11vnc", "-localhost", "-listen", "127.0.0.1", "-no6", "-rfbport", str(VNCPORT),
                      "-rfbauth", str(authfile), "-forever", "-noshared", "-noremote",
                      "-noclipboard", "-nosetclipboard", "-noprimary", "-nosetprimary",
                      "-pipeinput", "tee:/bin/cat", "-sigpipe", "exit"], stdout=subprocess.PIPE)
        input_started = Event()
        monitor_read, monitor_write = os.pipe()
        reader = Thread(target=record_owner_input,
                        args=(vnc.stdout, input_started, generation, monitor_write))
        try:
            reader.start()
        except BaseException:
            os.close(monitor_write)
            raise
        input_reader = reader
        wait_until(input_started.is_set, 6, children)
        wait_until(rfb_ready, 6, children)
        launch(["websockify", "--web", "/usr/share/novnc", f"127.0.0.1:{WEBPORT}", f"127.0.0.1:{VNCPORT}"])
        wait_until(web_ready, 6, children)
        if channel == "chrome-beta" and not debug and not LOGIN.exists():
            # Only this service can see both Chrome's PID and its singleton socket.
            launcher = Path(__file__).with_name("browser_extension.py")
            try:
                old_endpoint = EXTENSION_SOCKET.lstat()
            except FileNotFoundError:
                pass
            else:
                if not stat.S_ISSOCK(old_endpoint.st_mode):
                    raise RuntimeError("invalid extension launcher socket path")
                EXTENSION_SOCKET.unlink()
            extension_launcher = True
            launch([sys.executable, str(launcher), "serve", generation, str(monitor_read)],
                   pass_fds=(monitor_read,))
            wait_until(EXTENSION_SOCKET.is_socket, 5, children)
        atomic_write(READY, json.dumps({"channel": channel, "cdp_port": cdp_port, "cdp_path": cdp_path,
                                       "display": os.environ["DISPLAY"],
                                       "owner_input_generation": generation if extension_launcher else None}) + "\n")
        while not signalled:
            if debug:
                reap()
            elif not INSTANCE:
                reap_windows()
            for _ in range(20):
                if signalled:
                    break
                if not input_reader.is_alive():
                    raise RuntimeError("the crew desktop input monitor stopped")
                for child in children:
                    if child.poll() is not None:
                        raise RuntimeError(f"{Path(child.args[0]).name} exited ({child.returncode})")
                time.sleep(1)
    finally:
        READY.unlink(missing_ok=True)
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        if extension_launcher:
            EXTENSION_SOCKET.unlink(missing_ok=True)
        if input_reader is not None:
            input_reader.join()
        if monitor_read is not None:
            os.close(monitor_read)


def start(channel):
    def ready_record():
        return browser_ready() or (plain_browser_record() if novnc_ready() else None)

    if active_manager() is not None:
        ready = wait_until(ready_record, 35)
        if ready["channel"] != channel:
            raise RuntimeError("stop the running crew browser before choosing another channel")
        return ready
    launch_unit(channel)
    return wait_until(ready_record, 35)


def launch_unit(channel):
    binary(channel)
    for port in (VNCPORT, WEBPORT):
        with socket.socket() as listener:
            try:
                listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                listener.bind(("127.0.0.1", port))
            except OSError as exc:
                raise RuntimeError(f"crew browser port {port} is in use") from exc
    user = user_manager_available()
    if INSTANCE and not user:
        raise RuntimeError("the Gemini browser needs a systemd user manager")
    identity = [] if user else [f"--uid={os.getuid()}", f"--gid={os.getgid()}"]
    instance = (f"--setenv=CREW_BROWSER_INSTANCE={INSTANCE}", "--property=Restart=on-failure",
                "--property=RestartSec=3s") if INSTANCE else ()
    args = ("--quiet", "--collect", f"--unit={UNIT}", *identity, "--property=KillMode=mixed",
            "--property=TimeoutStopSec=18s", "--setenv=XDG_SESSION_TYPE=x11", f"--setenv=CREW_STATE={STATE}",
            f"--setenv=CREW_BROWSER_DIR={ASSETS if INSTANCE else BASE}", *instance,
            sys.executable, str(Path(__file__).resolve()), "serve", channel)
    deadline = time.monotonic() + 8
    while True:
        try:
            systemd("systemd-run", *args, user=user)
            return
        except RuntimeError as exc:
            # A stopped transient unit may still be loaded until systemd collects it.
            if "was already loaded or has a fragment file" not in str(exc) or time.monotonic() >= deadline:
                raise
            time.sleep(0.25)


def novnc_ready():
    try:
        return b"noVNC" in get(f"http://127.0.0.1:{WEBPORT}/vnc.html")
    except OSError:
        return False


def stop_unit():
    if (user := active_manager()) is not None:
        systemd("systemctl", "stop", UNIT, user=user)
        wait_until(lambda: active_manager() is None, 25)
    READY.unlink(missing_ok=True)


def change_mode(channel, *, cdp=False, sign_in=False, restart=False):
    debug = (cdp or INSTANCE is not None) and not sign_in
    current = browser_ready() or plain_browser_record()
    if current and current["channel"] != channel:
        raise RuntimeError("stop the running crew browser before choosing another channel")
    if (restart or (current and (current["cdp_port"] is not None) != debug)
            or (current is None and active_manager() is not None)):
        stop_unit()
    if not INSTANCE:
        if cdp:
            atomic_write(CDP_MODE, "enabled\n")
        else:
            CDP_MODE.unlink(missing_ok=True)
    if sign_in:
        atomic_write(LOGIN, channel + "\n")
    else:
        LOGIN.unlink(missing_ok=True)
    return start(channel)


def login(done, *, restart=False):
    return change_mode(enabled_channel() or selected_channel(), sign_in=not done, restart=restart)


@contextmanager
def extension_connection(*, timeout):
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as connection:
        connection.settimeout(timeout)
        connection.connect(str(EXTENSION_SOCKET))
        _, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != os.getuid():
            raise OSError("unexpected extension launcher uid")
        yield connection


def check_desktop_idle(ready, *, wait=0, allow_recent_input=False):
    generation = ready.get("owner_input_generation")
    if not isinstance(generation, str) or not re.fullmatch(r"[0-9a-f]{32}", generation):
        raise DesktopIdleError(IDLE_UNAVAILABLE)
    request = json.dumps({"action": "idle", "generation": generation}).encode()
    end = time.monotonic() + wait
    while True:
        try:
            with extension_connection(timeout=2) as connection:
                connection.sendall(request)
                status = connection.recv(32)
        except OSError as exc:
            raise DesktopIdleError(IDLE_UNAVAILABLE) from exc
        if status == b"idle" or (status == b"recent" and allow_recent_input):
            return generation
        if status != b"recent":
            raise DesktopIdleError(IDLE_UNAVAILABLE)
        remaining = end - time.monotonic()
        if remaining <= 0:
            raise DesktopIdleError(IDLE_RECENT)
        time.sleep(min(1, remaining))


def desktop_guard_environment(generation, *, allow_recent_input=False, env=None):
    return {**(os.environ if env is None else env), "CREW_DESKTOP_IDLE_GENERATION": generation,
            "CREW_DESKTOP_IDLE_OVERRIDE": "1" if allow_recent_input else "0"}


@contextmanager
def automation_extension(*, allow_recent_input=False, writer=False):
    """Check the local route before a ChatGPT admission."""
    with operation_lock(writer=writer):
        if not (ready := plain_extension_ready()):
            raise RuntimeError("paired plain Chrome Beta is unavailable")
        generation = check_desktop_idle(ready, allow_recent_input=allow_recent_input)
    yield desktop_guard_environment(generation, allow_recent_input=allow_recent_input)


def keep():
    try:
        with locked("lifecycle.lock", blocking=False):
            if (channel := enabled_channel()) is not None:
                start(channel)
    except LockBusy:
        return


def gemini_process(*argv):
    return subprocess.Popen([sys.executable, str(Path(__file__).resolve()), *argv],
                            env={**os.environ, "CREW_BROWSER_INSTANCE": "gemini"})


def keep_all():
    if not (browser_directory(STATE, instance="gemini") / "enabled").is_file():
        keep()
        return
    with gemini_process("keep") as process:
        keep()
        if process.wait():
            raise RuntimeError("the Gemini browser recovery worker failed")


@contextmanager
def mode_change():
    from browser_extension import window_leases
    from browser_tabs import CDP, records

    with ExitStack() as locks:
        locks.enter_context(locked("tabs.lock"))
        if not INSTANCE:
            locks.enter_context(locked("extension-launch.lock"))
            if window_leases(BASE):
                raise RuntimeError("the crew browser has active or retained extension windows")
        if ready := browser_ready():
            with CDP(ready) as cdp:
                if records(cdp):
                    raise RuntimeError("the crew browser has active or retained tabs")
        elif any((BASE / "tabs").glob("*.json")):
            raise RuntimeError("crew browser tab state is unavailable")
        yield


def command(argv):
    parser = argparse.ArgumentParser(prog="crew browser")
    parser.add_argument("--instance", choices=("gemini",), help="select the dedicated Gemini browser")
    commands = parser.add_subparsers(dest="action", required=True)
    up = commands.add_parser("up")
    up.add_argument("--channel", choices=(*CHANNELS, "chromium", "auto"))
    up.add_argument("--cdp", action="store_true", help="explicitly enable the local debugging port")
    commands.add_parser("status")
    commands.add_parser("stop")
    pair = commands.add_parser("pair", help="pair the Playwright Extension in crew Chrome")
    pair.add_argument("--auto", action="store_true", help="install and pair on the private crew desktop")
    signin = commands.add_parser("login", help="plain browser (no CDP) so the owner can sign in through noVNC")
    signin.add_argument("--done", action="store_true", help="resume automation after signing in")
    upload = commands.add_parser("upload", help="select or drop a host file in a local browser tab")
    upload.add_argument("file", type=Path)
    upload.add_argument("--url", help="target page URL (required in plain mode)")
    upload.add_argument("--click", action="extend", nargs="+", default=[], metavar="SELECTOR_OR_TEXT",
                        help="click chooser controls in order")
    upload.add_argument("--drop-target", metavar="SELECTOR", help="fallback drop zone in CDP mode (default: viewport center)")
    args = parser.parse_args(argv)
    if args.instance and not INSTANCE:
        with gemini_process(*argv) as process:
            return process.wait()
    if args.action == "upload":
        from browser_upload import command as upload_file

        return upload_file(args)
    if args.action == "pair":
        if INSTANCE:
            parser.error("Playwright Extension pairing uses the default browser")
        if args.auto:
            from browser_pair import provision

            with locked("lifecycle.lock"), mode_change():
                provision()
            print("Playwright Extension installed and paired")
            return 0
        if not sys.stdin.isatty() or not sys.stderr.isatty():
            raise RuntimeError("use an interactive private terminal to pair the extension")
        value = getpass.getpass("Playwright Extension pairing token (hidden): ").strip()
        value = value.removeprefix("PLAYWRIGHT_MCP_EXTENSION_TOKEN=")
        with locked("lifecycle.lock"):
            save_pairing_token(value)
        print("Playwright Extension token saved")
        return 0
    if args.action == "login":
        with locked("lifecycle.lock"), mode_change():
            ready = login(args.done)
        if args.done:
            print(f"up ({ready['channel']}, display {ready['display']}); sign-in mode off")
        else:
            login_command = "crew browser --instance gemini login" if INSTANCE else "crew browser login"
            print("sign-in mode: plain browser without a debugging port. "
                  f"Run `{login_command} --done` to restore the regular local transport.")
        print(VNC_URL)
        return 0
    if args.action == "status":
        ready = browser_ready()
        if ready is None and (plain := plain_browser_record()) and novnc_ready():
            print(f"up ({plain['channel']}, display {plain['display']}); plain mode, debugging port off")
            print(VNC_URL)
            return 0
    else:
        with locked("lifecycle.lock"), mode_change():
            if args.action == "up":
                if LOGIN.exists():
                    raise RuntimeError("finish sign-in with the browser's `login --done` command")
                channel = args.channel or enabled_channel() or selected_channel()
                ready = change_mode(channel, cdp=args.cdp)
                atomic_write(ENABLED, channel + "\n")
            else:
                stop_unit()
                ENABLED.unlink(missing_ok=True)
                ready = None
    if ready:
        mode = "CDP mode" if ready["cdp_port"] is not None else "plain mode, debugging port off"
        print(f"up ({ready['channel']}, display {ready['display']}); {mode}")
        print(VNC_URL)
    else:
        print(f"down (keep {'enabled' if enabled_channel() else 'disabled'})")
        if INSTANCE:
            print(VNC_URL)
    return int(args.action == "status" and ready is None)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["serve"]:
            with locked("serve.lock", blocking=False):
                serve(sys.argv[2])
        elif sys.argv[1:] == ["keep"]:
            keep()
        else:
            raise SystemExit(command(sys.argv[1:]))
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(f"crew browser: {exc}", file=sys.stderr)
        raise SystemExit(1)
