#!/usr/bin/env python3
"""Supervise the one native Chrome app window opened by the Playwright extension."""
import ctypes as c
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import time
from urllib.parse import parse_qs, urlsplit

from browser_runtime import (
    BASE, EXTENSION_SOCKET, IDLE_RECENT, IDLE_UNAVAILABLE, LOGIN, OWNER_IDLE_NS, PROFILE,
    DesktopIdleError, atomic_write, binary, extension_connection, locked, owner_input_boot,
    plain_browser_record,
)
from browser_tabs import MAX_STUDIO_TABS, MAX_TABS, process_start
from crew_private import write_artifact

EXTENSION = "mmlmfjhmonkocbjadbfplnigmagldckm"
CONNECT = f"chrome-extension://{EXTENSION}/connect.html"
APP = f"{EXTENSION}__connect.html".encode()
LEASE_PROPERTY = b"CREW_EXTENSION_LEASE"
WINDOW_LIMITS = {"studio": MAX_STUDIO_TABS, "pro": 2, "xhigh": 3}
GUARDED_POOLS = ("pro", "xhigh")
LEASE_ID = re.compile(r"extension-lease-[A-Za-z0-9]{6}")
REQUEST_BYTES = 8192


class PoolFull(RuntimeError):
    pass


def settings():
    if LOGIN.exists():
        raise RuntimeError("owner sign-in mode has browser automation disabled")
    if not (ready := plain_browser_record()):
        raise RuntimeError("start plain Chrome with crew browser up")
    if ready.get("channel") != "chrome-beta":
        raise RuntimeError("the local extension route requires Chrome Beta")
    if not (PROFILE / "Default" / "Extensions" / EXTENSION).is_dir():
        raise RuntimeError("install the official Playwright Extension in the crew Chrome profile")
    return {"display": ready["display"], "profile": str(PROFILE), "executable": binary("chrome-beta")}


Window = c.c_ulong
Display = c.c_void_p


class ClientMessage(c.Structure):
    _fields_ = [
        ("type", c.c_int), ("serial", c.c_ulong), ("send_event", c.c_int),
        ("display", Display), ("window", Window), ("message_type", c.c_ulong),
        ("format", c.c_int), ("data", c.c_long * 5),
    ]


class Desktop:
    def __init__(self, display):
        self.x = c.CDLL("libX11.so.6")
        api = {
            "XOpenDisplay": (Display, [c.c_char_p]),
            "XDefaultRootWindow": (Window, [Display]),
            "XInternAtom": (c.c_ulong, [Display, c.c_char_p, c.c_int]),
            "XGetWindowProperty": (c.c_int, [
                Display, Window, c.c_ulong, c.c_long, c.c_long, c.c_int, c.c_ulong,
                c.POINTER(c.c_ulong), c.POINTER(c.c_int), c.POINTER(c.c_ulong),
                c.POINTER(c.c_ulong), c.POINTER(Display),
            ]),
            "XChangeProperty": (c.c_int, [Display, Window, c.c_ulong, c.c_ulong,
                                        c.c_int, c.c_int, c.c_char_p, c.c_int]),
            "XFree": (c.c_int, [Display]),
            "XFlush": (c.c_int, [Display]),
            "XSendEvent": (c.c_int, [Display, Window, c.c_int, c.c_long, Display]),
            "XCloseDisplay": (c.c_int, [Display]),
            "XSetErrorHandler": (Display, [Display]),
        }
        for name, (restype, argtypes) in api.items():
            call = getattr(self.x, name)
            call.restype, call.argtypes = restype, argtypes
        # A window can close between listing it and reading its properties.
        self.ignore_error = c.CFUNCTYPE(c.c_int, Display, Display)(lambda *_: 0)
        self.x.XSetErrorHandler(self.ignore_error)
        self.display = self.x.XOpenDisplay(display.encode())
        if not self.display:
            raise RuntimeError("could not reach the crew browser desktop")
        self.root = self.x.XDefaultRootWindow(self.display)

    def atom(self, name):
        return self.x.XInternAtom(self.display, name, 0)

    def property(self, window, name):
        actual, count, remaining = c.c_ulong(), c.c_ulong(), c.c_ulong()
        format_ = c.c_int()
        data = Display()
        self.x.XGetWindowProperty(
            self.display, window, self.atom(name), 0, 4096, 0, 0,
            c.byref(actual), c.byref(format_), c.byref(count), c.byref(remaining), c.byref(data),
        )
        if not data:
            return None
        try:
            if format_.value == 32:
                return list((c.c_ulong * count.value).from_address(data.value))
            return c.string_at(data, count.value)
        finally:
            self.x.XFree(data)

    def apps(self, pid, app=APP):
        return {
            window for window in self.property(self.root, b"_NET_CLIENT_LIST") or []
            if (self.property(window, b"WM_CLASS") or b"").split(b"\0", 1)[0] == app
            and self.property(window, b"_NET_WM_PID") == [pid]
        }

    def mark(self, window, identity):
        self.x.XChangeProperty(self.display, window, self.atom(LEASE_PROPERTY), self.atom(b"STRING"),
                               8, 0, identity, len(identity))
        if self.property(window, LEASE_PROPERTY) != identity:
            raise RuntimeError("could not bind the extension lease to its desktop window")

    def origin(self, window):
        translate = self.x.XTranslateCoordinates
        translate.argtypes = [Display, Window, Window, c.c_int, c.c_int,
                              c.POINTER(c.c_int), c.POINTER(c.c_int), c.POINTER(Window)]
        left, top, child = c.c_int(), c.c_int(), Window()
        if not translate(self.display, window, self.root, 0, 0, c.byref(left), c.byref(top), c.byref(child)):
            raise RuntimeError("could not locate the crew browser window")
        return left.value, top.value

    def close(self, window):
        self.window_message(window, b"_NET_CLOSE_WINDOW", (0, 2))

    def activate(self, window):
        self.window_message(window, b"_NET_ACTIVE_WINDOW", (2, 0))

    def active_window(self):
        return (self.property(self.root, b"_NET_ACTIVE_WINDOW") or [None])[0]

    def window_message(self, window, kind, data):
        event = ClientMessage(type=33, display=self.display, window=window, message_type=self.atom(kind), format=32)
        event.data[:len(data)] = data
        # XSendEvent reads a full XEvent union.
        buffer = (c.c_long * 24)()
        c.memmove(buffer, c.byref(event), c.sizeof(event))
        self.x.XSendEvent(self.display, self.root, 0, (1 << 20) | (1 << 19), buffer)
        self.x.XFlush(self.display)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.x.XCloseDisplay(self.display)


def wait_for_window(desktop, chrome_pid, before, timeout=7, *, app=APP):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        new = desktop.apps(chrome_pid, app) - before
        if len(new) == 1:
            return new.pop()
        if len(new) > 1:
            raise RuntimeError("could not uniquely identify the extension window")
        time.sleep(0.1)
    raise RuntimeError("the extension window did not open")


def owns_window(desktop, lease):
    # Read the owned window directly. A restarted window manager can lose its client list.
    return desktop.property(lease["window"], LEASE_PROPERTY) == lease["identity"].encode()


def local_pid_namespace():
    return os.stat("/proc/self/ns/pid").st_ino


def window_alive(base, lease):
    if (local_pid_namespace() == lease["pid_namespace"]
            and process_start(lease["chrome_pid"]) != lease["chrome_start"]):
        return False
    previous = os.environ.get("XAUTHORITY")
    os.environ["XAUTHORITY"] = str(base / "Xauthority")
    try:
        with Desktop(lease["display"]) as desktop:
            return owns_window(desktop, lease)
    finally:
        if previous is None:
            os.environ.pop("XAUTHORITY", None)
        else:
            os.environ["XAUTHORITY"] = previous


def boot_time_ns():
    try:
        with open("/proc/stat") as proc:
            for line in proc:
                if line.startswith("btime "):
                    return int(line.split()[1]) * 1_000_000_000
    except (OSError, ValueError):
        pass
    return None


def stale_record(path, lease, info, boot_id, boot_time):
    # Legacy records have no boot ID. Both kernel file timestamps must predate boot.
    if (boot_time is not None and (boot_id is None or lease.get("boot_id") != boot_id)
            and max(info.st_mtime_ns, info.st_ctime_ns) < boot_time):
        return "preboot"
    # The broker writes close to request shutdown. Only the supervisor acknowledges it.
    if (path.parent / "closed").is_file() and not (path.parent / "failed").exists():
        return "closed"
    return None


def broker_gone(lease):
    return (local_pid_namespace() == lease["pid_namespace"]
            and process_start(lease["broker_pid"]) != lease["broker_start"])


def read_lease(path):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags), "rb") as record:
        info = os.fstat(record.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("expected a regular extension lease record")
        data = record.read(4097)
    if len(data) > 4096:
        raise ValueError("extension lease record exceeds 4096 bytes")
    lease = json.loads(data)
    if not isinstance(lease, dict):
        raise ValueError("invalid extension lease record")
    return lease, info


def lease_records(base, *, reap=False):
    boot_time = boot_time_ns()
    try:
        boot_id = owner_input_boot()
    except OSError:
        boot_id = None
    for path in base.glob("extension-lease-*/window.json"):
        try:
            lease, info = read_lease(path)
        except FileNotFoundError:
            continue
        stale = stale_record(path, lease, info, boot_id, boot_time)
        if stale:
            # A live broker still needs to read the close acknowledgement.
            if reap and (stale == "preboot" or broker_gone(lease)):
                shutil.rmtree(path.parent, ignore_errors=True)
            continue
        yield path, lease


def window_leases(base, *, web_slot=None):
    live = []
    for path, lease in lease_records(base, reap=True):
        if web_slot is not None and lease.get("web_slot") != web_slot:
            continue
        if window_alive(base, lease):
            live.append(lease)
        elif broker_gone(lease):
            shutil.rmtree(path.parent, ignore_errors=True)
    return live


def guard_chatgpt_windows(base, *, reap=False):
    for _, lease in lease_records(base, reap=reap):
        if lease["pool"] not in GUARDED_POOLS:
            continue
        if local_pid_namespace() != lease["pid_namespace"]:
            raise RuntimeError("Cannot verify a ChatGPT lease from this PID namespace.")
        if not broker_gone(lease) or window_alive(base, lease):
            raise RuntimeError("A local ChatGPT browser lease is open. Retry after it closes.")


def web_window_preserved(base, slot):
    try:
        return bool(window_leases(base, web_slot=slot))
    except (OSError, RuntimeError, ValueError, KeyError):
        return True  # The slot stays fenced until the desktop can confirm the window is gone.


def reap_windows():
    try:
        with locked("extension-launch.lock", blocking=False):
            window_leases(BASE)
    except (OSError, RuntimeError, ValueError, KeyError):
        pass


def preserve(directory, slot, broker_pid):
    path = directory / "window.json"
    with locked("extension-launch.lock"):
        lease, info = read_lease(path)
        if (stale_record(path, lease, info, owner_input_boot(), boot_time_ns())
                or (directory / "close").exists() or lease["pid_namespace"] != local_pid_namespace()
                or lease["broker_pid"] != broker_pid or process_start(broker_pid) != lease["broker_start"]
                or not window_alive(BASE, lease)):
            raise RuntimeError("the owned extension window is unavailable")
        lease["preserved"] = True
        if slot is not None:
            lease["web_slot"] = slot
        write_artifact(path, json.dumps(lease).encode(), durable=True)


def validate_connect_url(url):
    target = urlsplit(url)
    if url.split("?", 1)[0] != CONNECT or not target.query or target.fragment:
        raise ValueError("expected the Playwright extension connection page")
    relay_urls = parse_qs(target.query).get("mcpRelayUrl", [])
    if len(relay_urls) != 1:
        raise ValueError("expected one loopback Playwright relay")
    relay = urlsplit(relay_urls[0])
    if (relay.scheme != "ws" or relay.hostname not in ("127.0.0.1", "::1")
            or not relay.port or relay.username is not None or relay.query or relay.fragment
            or not re.fullmatch(r"/extension/[a-f0-9-]{36}", relay.path)):
        raise ValueError("expected one loopback Playwright relay")


def launch(url, directory, broker_pid, broker_dead, pool, front, guard):
    validate_connect_url(url)
    close = directory / "close"
    with locked("extension-launch.lock"):
        config = settings()
        chrome_pid = int(os.readlink(PROFILE / "SingletonLock").rsplit("-", 1)[1])
        chrome_start = process_start(chrome_pid)
        if chrome_start is None or not (PROFILE / "SingletonSocket").is_socket():
            raise RuntimeError("the browser service cannot reach its Chrome singleton")
        if close.exists() or broker_dead():
            raise RuntimeError("the extension lease has already ended")
        boot_id = owner_input_boot()
        env = {**os.environ, "DISPLAY": config["display"], "XAUTHORITY": str(BASE / "Xauthority")}
        os.environ["XAUTHORITY"] = env["XAUTHORITY"]
        if pool != "general":
            if sum(lease["pool"] == pool for lease in window_leases(BASE)) >= WINDOW_LIMITS[pool]:
                raise PoolFull(f"all {WINDOW_LIMITS[pool]} {pool} extension windows are in use")
        with Desktop(config["display"]) as desktop:
            before = desktop.apps(chrome_pid)
            if len(before) >= MAX_TABS:
                raise PoolFull(f"all {MAX_TABS} extension windows are in use")
            focused = desktop.active_window()
            if guard is not None:
                guard()
            subprocess.run(
                [config["executable"], f"--user-data-dir={config['profile']}",
                 "--profile-directory=Default", f"--app={url}"],
                env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                timeout=7, check=True,
            )
            window = wait_for_window(desktop, chrome_pid, before)
            if not front and focused and desktop.active_window() == window:
                desktop.activate(focused)
            try:
                desktop.mark(window, directory.name.encode())
                atomic_write(directory / "window.json", json.dumps({
                    "display": config["display"], "chrome_pid": chrome_pid, "chrome_start": chrome_start,
                    "window": window, "identity": directory.name, "pool": pool,
                    "boot_id": boot_id, "pid_namespace": local_pid_namespace(), "broker_pid": broker_pid,
                    "broker_start": process_start(broker_pid),
                }))
            except (OSError, RuntimeError):
                desktop.close(window)
                raise


def supervise(directory, broker_dead):
    path = directory / "window.json"
    owned = json.loads(path.read_text())
    close = directory / "close"
    window = owned["window"]
    with Desktop(owned["display"]) as desktop:
        (directory / "opened").touch()
        while owns_window(desktop, owned) and not close.exists():
            if broker_dead():
                if json.loads(path.read_text()).get("preserved"):
                    return False
                break
            time.sleep(0.2)
        if owns_window(desktop, owned):
            desktop.close(window)
            end = time.monotonic() + 5
            while owns_window(desktop, owned) and time.monotonic() < end:
                time.sleep(0.1)
            if owns_window(desktop, owned):
                raise RuntimeError("extension window close was not confirmed")
        return True


def pidfd_process(fd, peer_pid):
    with open(f"/proc/self/fdinfo/{fd}") as info:
        match = re.search(r"^Pid:\s+([1-9][0-9]*)$", info.read(), re.MULTILINE)
    with open(f"/proc/{peer_pid}/stat") as peer:
        parent = int(peer.read().rsplit(")", 1)[1].split()[1])
    if not match or int(match[1]) != parent:
        raise ValueError("expected the calling broker's pidfd")
    return parent


class LaunchRequest(socketserver.BaseRequestHandler):
    def handle(self):
        peer_pid, uid, _ = struct.unpack("3i", self.request.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != os.getuid():
            return
        self.request.settimeout(2)
        data, fds, flags, _ = socket.recv_fds(self.request, REQUEST_BYTES, 1)
        try:
            if not data or flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC):
                return
            request = json.loads(data)
            if request["action"] == "idle" and not fds:
                self.reply(self.server.idle_status(request.get("generation")))
                return
            if len(fds) != 1:
                return
            os.set_inheritable(fds[0], False)
            self.dispatch(request, fds[0], peer_pid)
        except (OSError, RuntimeError, TypeError, ValueError, KeyError):
            self.reply("invalid or expired browser launch request")
        finally:
            for fd in fds:
                os.close(fd)

    def reply(self, message):
        try:
            self.request.sendall(message.encode())
        except OSError:
            pass  # The broker's pidfd still controls cleanup after the client disappears.

    def dispatch(self, request, fd, peer_pid):
        broker_pid = pidfd_process(fd, peer_pid)
        identity = request["lease"]
        if not LEASE_ID.fullmatch(identity):
            raise ValueError("invalid extension lease")
        directory = BASE / identity
        if not stat.S_ISDIR(directory.lstat().st_mode):
            raise ValueError("expected a private extension lease directory")
        if request["action"] == "preserve":
            slot = request.get("slot")
            if slot is not None and slot not in range(2):
                raise ValueError("invalid Gemini Web slot")
            preserve(directory, slot, broker_pid)
            self.reply("ok")
            return

        action, pool, front = request["action"], request["pool"], request["front"]
        if (action not in ("launch", "guarded-launch") or pool not in (*WINDOW_LIMITS, "general")
                or type(front) is not bool):
            raise ValueError("invalid extension launch")
        guard = None
        if action == "guarded-launch":
            override = request["allow_recent_input"]
            if type(override) is not bool:
                raise ValueError("invalid owner input override")

            def guard():
                status = self.server.idle_status(request.get("generation"))
                if status == "unavailable":
                    raise DesktopIdleError(IDLE_UNAVAILABLE)
                if status == "recent" and not override:
                    raise DesktopIdleError(IDLE_RECENT)

        elif pool in GUARDED_POOLS:
            self.refuse(directory, IDLE_UNAVAILABLE)
            return
        poller = select.poll()
        poller.register(fd, select.POLLIN)

        def broker_dead():
            return bool(poller.poll(0))

        try:
            launch(request["url"], directory, broker_pid, broker_dead, pool, front, guard)
        except (DesktopIdleError, PoolFull) as exc:
            self.refuse(directory, str(exc))
            return
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
            # Chrome's argv contains the pairing token, including in subprocess exceptions.
            self.refuse(directory, "the browser service could not open an owned extension window")
            return
        self.reply("ok")
        try:
            if not supervise(directory, broker_dead):
                return
        except (OSError, RuntimeError):
            (directory / "failed").touch()
        if broker_dead() and not (directory / "failed").exists():
            shutil.rmtree(directory, ignore_errors=True)
        else:
            (directory / "closed").touch()

    def refuse(self, directory, reason):
        (directory / "refusal").write_text(reason)
        (directory / "closed").touch()
        self.reply(reason)


class Launcher(socketserver.ForkingUnixStreamServer):
    socket_type = socket.SOCK_SEQPACKET
    max_children = MAX_TABS * 3

    def idle_status(self, generation):
        if generation != self.generation or LOGIN.exists():
            return "unavailable"
        ready = plain_browser_record()
        if not ready or ready.get("owner_input_generation") != generation:
            return "unavailable"
        try:
            recorded_generation, boot, stamp = (BASE / "owner-input").read_text().split()
            last = int(stamp)
            now = time.monotonic_ns()
            # The x11vnc reader owns the pipe's only writer. EOF invalidates its last sample.
            monitor = select.poll()
            monitor.register(self.monitor_read, select.POLLIN)
            if (recorded_generation != generation or boot != owner_input_boot()
                    or not 0 < last <= now or monitor.poll(0)):
                return "unavailable"
        except (OSError, ValueError):
            return "unavailable"
        return "idle" if now - last >= OWNER_IDLE_NS else "recent"


def serve(generation, monitor_read):
    os.umask(0o077)
    with Launcher(str(EXTENSION_SOCKET), LaunchRequest) as server:
        server.generation = generation
        server.monitor_read = monitor_read
        EXTENSION_SOCKET.chmod(0o600)
        server.serve_forever()


def request_service(request):
    with extension_connection(timeout=25) as connection:
        fd = os.pidfd_open(os.getppid())
        try:
            socket.send_fds(connection, [json.dumps(request).encode()], [fd])
        finally:
            os.close(fd)
        if connection.recv(1024) != b"ok":
            raise RuntimeError("the browser service refused the extension request")


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "serve":
        serve(sys.argv[2], int(sys.argv[3]))
        return
    if len(sys.argv) in (3, 4) and sys.argv[1] == "preserve":
        request_service({"action": "preserve", "lease": sys.argv[2],
                         "slot": int(sys.argv[3]) if len(sys.argv) == 4 else None})
        return
    directory = Path(os.environ["CREW_EXTENSION_LEASE"])
    if directory.parent != BASE or not LEASE_ID.fullmatch(directory.name):
        raise ValueError("invalid extension lease")
    if os.getppid() != int(os.environ["CREW_EXTENSION_BROKER_PID"]):
        raise RuntimeError("the extension broker has already ended")
    pool = os.environ["CREW_EXTENSION_POOL"]
    request = {"action": "launch", "lease": directory.name, "url": sys.argv[-1],
               "pool": pool, "front": os.environ["CREW_EXTENSION_FRONT"] == "1"}
    generation = os.environ.get("CREW_DESKTOP_IDLE_GENERATION")
    if generation is not None:
        request.update(action="guarded-launch", generation=generation,
                       allow_recent_input=os.environ.get("CREW_DESKTOP_IDLE_OVERRIDE") == "1")
    elif pool in GUARDED_POOLS:
        request.update(action="guarded-launch", allow_recent_input=False,
                       generation=(plain_browser_record() or {}).get("owner_input_generation"))
    request_service(request)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, TypeError, ValueError, KeyError) as exc:
        print(f"crew browser extension: {exc}", file=sys.stderr)
        raise SystemExit(1)
