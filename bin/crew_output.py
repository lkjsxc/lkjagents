#!/usr/bin/env python3
"""Bounded, producer-owned display journal. Native records alone prove receipts."""
import base64
import codecs
import contextlib
import datetime
import fcntl
import json
import os
import selectors
import shlex
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

RAW_LIMIT = 16 * 1024 * 1024
VIEW_LIMIT = 128 * 1024 * 1024
LINE_LIMIT = 4 * 1024 * 1024

def stamp():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()

def encoded(value):
    return (json.dumps(value, ensure_ascii=False, separators=(",", ":")) + "\n").encode()

def append(path, value, limit):
    path = Path(path)
    lock = os.open(str(path) + ".lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if path.exists() and path.stat().st_size >= limit:
            os.replace(path, str(path) + ".previous")
            value = [dict(type="crew_view_gap", timestamp=stamp(), reason="display_retention"), value]
        else:
            value = [value]
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "ab") as out:
            for row in value:
                out.write(encoded(row))
    finally:
        os.close(lock)

def output(path, text, stream="combined", raw=None, **metadata):
    value = dict(type="crew_output", timestamp=stamp(), text=text, stream=stream, **metadata)
    if raw is not None:
        value["bytes_b64"] = base64.b64encode(raw).decode()
    append(path, value, RAW_LIMIT)

class Journal:
    def __init__(self, root, control, vendor, native_id, alarm):
        self.root, self.control = Path(root), Path(control)
        self.vendor, self.native_id = vendor, native_id
        self.path = self.control / "view.jsonl"
        self.raw_path = self.control / "raw.jsonl"
        self.offsets = {}
        self.parent = None
        self.stop = threading.Event()
        self.alarm = alarm
        self.failed = False
        self.last_scan = 0
        self.scan_lock = threading.Lock()
        self.headers = {}
        self.forked = False
        # Replay only source rows not already represented after a holder restart.
        if self.path.exists():
            if self.path.stat().st_size > VIEW_LIMIT + 2 * LINE_LIMIT:
                raise RuntimeError("view_journal_limit")
            with self.path.open("rb") as stream:
                for raw in stream:
                    if len(raw) > LINE_LIMIT + 1024 or not raw.endswith(b"\n"):
                        os.replace(self.path, str(self.path) + ".partial")
                        self.offsets.clear()
                        append(self.path, dict(type="crew_view_gap",timestamp=stamp(),
                            reason="display_partial_rebuild"), VIEW_LIMIT)
                        break
                    row = json.loads(raw)
                    source = row.get("source")
                    if source:
                        self.offsets[source["path"]] = (source["device"], source["inode"], source["end"])
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def discover(self, force=False):
        # Inventory ownership is separate from the output cursor. Keep scanning
        # after finding our parent: an outside resume can create another parent.
        with self.scan_lock:
            if not force and time.monotonic() - self.last_scan < 1:
                return
            self.last_scan = time.monotonic()
            found = []
            paths = sorted(self.root.rglob("*.jsonl"))
            if len(paths) > 4096:
                raise RuntimeError("native_inventory_limit")
            current = {}
            for path in paths:
                if path.is_symlink() or not path.is_file():
                    raise RuntimeError("native_inventory_path")
                stat = path.stat()
                version = (stat.st_dev,stat.st_ino,stat.st_size,stat.st_mtime_ns)
                cached = self.headers.get(path)
                identity = None
                if cached and cached[0] == version:
                    identity = cached[1]
                else:
                    with path.open("rb") as stream:
                        for _ in range(128):
                            raw = stream.readline(LINE_LIMIT + 1)
                            if not raw or not raw.endswith(b"\n"):
                                break
                            row = json.loads(raw)
                            if self.vendor == "codex" and row.get("type") == "session_meta":
                                payload = row.get("payload",{})
                                source = payload.get("source")
                                child = isinstance(source,dict) and "subagent" in source
                                identity = None if child else payload.get("id")
                                break
                            if self.vendor == "claude" and isinstance(row.get("isSidechain"),bool):
                                identity = row.get("sessionId") if row["isSidechain"] is False else None
                                break
                current[path] = (version,identity)
                if identity == self.native_id:
                    found.append(path)
                elif identity and not self.forked:
                    self.forked = True
                    self.alarm("session_forked",reason="foreign_native_parent",foreign_native_id=identity)
            self.headers = current
            if len(found) > 1:
                if not self.forked:
                    self.forked = True
                    self.alarm("session_forked",reason="native_parent_ambiguous")
                return
            if found:
                self.parent = found[0]

    def tail(self, path, native):
        if not path.exists():
            return
        if path.is_symlink():
            raise RuntimeError("view_source_path")
        stat = path.stat()
        key = str(path)
        previous = self.offsets.get(key)
        offset = previous[2] if previous and previous[:2] == (stat.st_dev, stat.st_ino) else 0
        if offset > stat.st_size or (previous and previous[:2] != (stat.st_dev, stat.st_ino)):
            append(self.path, dict(type="crew_view_gap", timestamp=stamp(),
                reason="display_source_replaced"), VIEW_LIMIT)
            offset = 0
        with path.open("rb") as stream:
            stream.seek(offset)
            # Bounded work keeps the other lane and control pipe responsive.
            for _ in range(256):
                start = stream.tell()
                raw = stream.readline(LINE_LIMIT + 1)
                if not raw or not raw.endswith(b"\n"):
                    if len(raw) > LINE_LIMIT:
                        raise RuntimeError("view_line_limit")
                    break
                row = json.loads(raw)
                source = dict(path=key, device=stat.st_dev, inode=stat.st_ino, offset=start,end=stream.tell())
                if native:
                    value = dict(type="crew_native", vendor=self.vendor, record=row,
                        source=source, timestamp=row.get("timestamp",stamp()))
                else:
                    value = dict(row, source=source)
                append(self.path, value, VIEW_LIMIT)
                self.offsets[key] = (stat.st_dev, stat.st_ino, stream.tell())

    def run(self):
        while not self.stop.wait(.1):
            try:
                self.discover()
                if self.parent:
                    self.tail(self.parent, True)
                self.tail(self.raw_path, False)
            except Exception:
                if not self.failed:
                    self.failed = True
                    self.alarm("view_error", reason="display_source_unknown")

    def close(self):
        self.stop.set()
        self.thread.join(timeout=2)

def shell():
    path = os.environ["CREW_RAW_OUTPUT"]
    args = sys.argv[1:]
    if not args:
        raise RuntimeError("shell_command_missing")
    words = shlex.split(args[0]) if len(args) == 1 else args
    if any(word.endswith("/crew_native.py") for word in words) and "mcp" in words:
        # Claude applies its shell prefix to MCP too. Preserve that byte protocol.
        os.execvp(words[0], words)
    if len(args) == 1:
        args = ["/bin/bash", "-c", args[0]]
    child = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    def forward(number, frame):
        with contextlib.suppress(ProcessLookupError):
            child.send_signal(number)
    for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(number, forward)
    selector = selectors.DefaultSelector()
    decoders = {}
    for pipe, target, label in ((child.stdout,sys.stdout.buffer,"stdout"),(child.stderr,sys.stderr.buffer,"stderr")):
        selector.register(pipe, selectors.EVENT_READ, (target,label))
        decoders[label] = codecs.getincrementaldecoder("utf-8")("replace")
    while selector.get_map():
        for key, _ in selector.select(.2):
            data = os.read(key.fd,8192)
            target,label = key.data
            if data:
                text = decoders[label].decode(data)
                output(path,text,label,data)
                target.write(data)
                target.flush()
            else:
                tail = decoders[label].decode(b"",final=True)
                if tail:
                    output(path,tail,label)
                selector.unregister(key.fileobj)
                key.fileobj.close()
    code = child.wait()
    if code < 0:
        signal.signal(-code,signal.SIG_DFL)
        os.kill(os.getpid(),-code)
    return code

def tee(path,stream):
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    while True:
        data = os.read(sys.stdin.fileno(),8192)
        if not data:
            tail = decoder.decode(b"",final=True)
            if tail:output(path,tail,stream)
            return 0
        output(path,decoder.decode(data),stream,data)
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()

if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(tee(sys.argv[2],sys.argv[3]) if len(sys.argv)==4 and sys.argv[1]=="tee" else shell())
