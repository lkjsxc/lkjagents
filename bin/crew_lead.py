"""Lead holder's passive mail, conversation seed, and count-only turn observations."""
from contextlib import closing
from datetime import datetime
import base64
import binascii
import json
from pathlib import Path
import re
import shutil
import sqlite3
import struct
import time
from zoneinfo import ZoneInfo


UNREAD_FYI = """
WITH latest AS (
    SELECT max(e.seq) AS seq
    FROM events e JOIN mail m ON m.id=json_extract(e.metadata,'$.mail_id')
    WHERE e.kind='lead_fyi' AND m.recipient='lead' AND m.delivery='passive' AND m.read_at IS NULL
      AND NOT EXISTS (SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
    GROUP BY json_extract(m.row,'$.from')
)
SELECT e.seq, json_extract(m.row,'$.from'), json_extract(m.row,'$.text')
FROM latest JOIN events e USING(seq)
JOIN mail m ON m.id=json_extract(e.metadata,'$.mail_id')
ORDER BY e.seq
"""

# Rotate at a quiet point before prolonged history consumes the model's window.
ROTATE_WINDOW_DIVISOR = 4
# Published defaults for these exact Claude model IDs. Provider readback takes precedence.
CLAUDE_WINDOWS = dict.fromkeys(("claude-opus-5-5", "claude-sonnet-5-5", "claude-mythos-5-2"), 1_000_000)
AGY_NEON_WINDOW = 512_000
MAIL_COMMAND = re.compile(r"(?:^|[\s;/])crew\s+inbox(?:\s|$)")
OWNER_DIRECTION_FILE = "owner-direction.md"
OWNER_DIRECTION_MAX_BYTES = 16 * 1024
OWNER_DIRECTION_HEADER = "[crew] Canonical standing owner direction"
CHATGPT_CONVERSATION = re.compile(
    r"https://chatgpt\.com/(?:g/g-p-[0-9a-f]{32}[^/]*/)?c/([0-9a-f-]{20,})"
)


def read_owner_direction(path, max_bytes=OWNER_DIRECTION_MAX_BYTES):
    path = Path(path)
    if not path.is_file():
        return None
    with path.open("rb") as source:
        raw = source.read(max_bytes + 1)
    truncated = len(raw) > max_bytes
    if truncated:
        raw = raw[:max_bytes]
        for trim in range(1, min(5, len(raw) + 1)):
            byte = raw[-trim]
            if byte < 0x80:
                break
            if byte >= 0xC0:
                expected = 2 if byte < 0xE0 else 3 if byte < 0xF0 else 4
                if trim < expected:
                    raw = raw[:-trim]
                break
    text = raw.decode("utf-8", errors="replace").strip()
    if not text and not truncated:
        return None
    if truncated:
        text += (f"\n\n[Truncated at {max_bytes} bytes; read the full canonical file at "
                 f"{path} before acting.]")
    return text


def format_owner_direction(path, max_bytes=OWNER_DIRECTION_MAX_BYTES):
    path = Path(path)
    body = read_owner_direction(path, max_bytes=max_bytes)
    if body is None:
        return None
    return (
        f"{OWNER_DIRECTION_HEADER} ({path})\n"
        "PRECEDENCE: This file is the canonical standing owner direction. "
        "It overrides any conflicting, stale, or shortened line in lead-notes.md, "
        "concierge-notes.md, or other handoff notes.\n"
        f"{body}"
    )


def snapshot(path):
    return closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=5))


def one_line(value, limit):
    first = next((line for line in (value or "").splitlines() if line.strip()), "")
    clean = " ".join("".join(c for c in first if c.isprintable() or c.isspace()).split())
    return clean if len(clean) <= limit else clean[:limit - 1] + "…"


def snapshot_object(db, name):
    try:
        row = db.execute("SELECT value FROM meta WHERE key=?", (f"snapshot:{name}.json",)).fetchone()
        value = json.loads(row[0]) if row else None
        return value if isinstance(value, dict) else None
    except (sqlite3.Error, ValueError, TypeError):
        return None


def capacity_limit(settings, key, default):
    value = count(settings.get(key))
    return value if value is not None and value < 2**64 else default


def dispatch_holds_seat(raw, name, now_ms):
    if raw is None:
        return False
    pending = json.loads(raw)
    if not isinstance(pending, dict) or pending.get("name") != name:
        return False
    stage = pending.get("stage")
    if stage not in ("reserved", "attempted"):
        return False
    field, duration_ms = ("reserved_at", 60_000) if stage == "reserved" else ("attempted_at", 480_000)
    try:
        at = datetime.fromisoformat(pending.get(field))
        return at.tzinfo is not None and int(at.timestamp() * 1000) + duration_ms > now_ms
    except (ValueError, TypeError, OverflowError, OSError):
        return False


def chatgpt_occupancy(db, now_ms):
    working = {"xhigh": {}, "pro": {}}
    pending = {"xhigh": set(), "pro": set()}
    try:
        for name, raw, launch, continuation in db.execute("""
            SELECT s.name, s.row, launch.value, continuation.value FROM streams s
            LEFT JOIN meta launch ON launch.key='stream-launch:' || json_extract(s.row,'$.launch_pending')
            LEFT JOIN meta continuation ON continuation.key='stream-continuation:' || json_extract(s.row,'$.continuation_request.id')
            WHERE COALESCE(json_extract(s.row,'$.state'),'unknown') NOT IN ('done','retired','closed')
            ORDER BY s.name
        """):
            stream = json.loads(raw)
            mode = "xhigh" if stream.get("mode") == "xhigh" else "pro"
            url = stream.get("url")
            conversation = CHATGPT_CONVERSATION.fullmatch(url) if isinstance(url, str) else None
            identity = ("conversation", conversation[1]) if conversation else ("stream", name)
            state = stream.get("state")
            liveness = stream.get("liveness")
            # Core's current verification expires even if the last recorded state is working.
            verified = (conversation is not None and isinstance(liveness, dict) and liveness.get("url") == url
                        and type(liveness.get("until_ms")) is int and liveness["until_ms"] > now_ms
                        and state not in ("admitted", "unconfirmed"))
            if verified or state in ("active", "running", "working"):
                working[mode][identity] = verified or working[mode].get(identity, False)
            if not verified and any(dispatch_holds_seat(dispatch, name, now_ms)
                                    for dispatch in (launch, continuation)):
                pending[mode].add(identity)
    except (sqlite3.Error, ValueError, TypeError, AttributeError):
        return None
    return {mode: (len(rows), sum(rows.values()), len(pending[mode].difference(rows)))
            for mode, rows in working.items()}


def chatgpt_capacity_line(occupancy, cap):
    working, verified, pending = occupancy
    dispatch = f", {pending} dispatch pending" if pending else ""
    return f"{working} working ({verified} verified, {working - verified} suspect) / cap {cap}{dispatch}"


def claude_bucket(usage, key):
    bucket = usage.get(key)
    if not isinstance(bucket, dict):
        return f"{key} unknown"
    used = bucket.get("used")
    percent = f"{used:g}%" if type(used) in (int, float) and 0 <= used <= 100 else "unknown"
    reset = "unknown"
    stamp = bucket.get("resets_at")
    if type(stamp) in (int, float) and stamp > 0:
        try:
            reset = datetime.fromtimestamp(stamp, ZoneInfo("Asia/Tokyo")).strftime("%m-%d %H:%M JST")
        except (KeyError, ValueError, OverflowError, OSError):
            pass
    return f"{key} {percent} (reset {reset})"


def capacity_lines(db, workspace):
    settings = snapshot_object(db, "capacity")
    agents = snapshot_object(db, "agents")
    codex = "unknown"
    if settings is not None and agents is not None:
        # The spawn gate counts admitted seats and excludes terminal rows.
        occupied = [agent for agent in agents.values() if isinstance(agent, dict)
                    and agent.get("kind") == "codex" and agent.get("status") not in ("closed", "done", "failed")]
        astra = sum(agent.get("model") == "gpt-6.2-astra" for agent in occupied)
        codex = f"{len(occupied)}/{capacity_limit(settings, 'codex_max', 5)} occupied ({astra} Astra)"

    extra_high = pro = "unknown"
    if settings is not None:
        streams = chatgpt_occupancy(db, time.time_ns() // 1_000_000)
        if streams is not None:
            extra_high = chatgpt_capacity_line(streams["xhigh"], min(capacity_limit(settings, "xhigh", 3), 3))
            pro = chatgpt_capacity_line(streams["pro"], capacity_limit(settings, "pro", 2))

    usage = snapshot_object(db, "claude-usage")
    buckets = usage.get("buckets") if usage else None
    claude = "unknown"
    if isinstance(buckets, dict) and any(isinstance(buckets.get(key), dict) for key in ("session", "weekly")):
        claude = ", ".join(claude_bucket(buckets, key) for key in ("session", "weekly"))

    disk = "unknown"
    try:
        disk = f"{shutil.disk_usage(workspace).free / 2**30:.1f} GiB"
    except OSError:
        pass
    return ["Capacity", f"- Codex: {codex}", f"- ChatGPT Extra High: {extra_high}",
            f"- ChatGPT Pro: {pro}", f"- Claude (last observed): {claude}", f"- Workspace disk free: {disk}"]


def seed(path, notes_path, bootstrap, owner_direction_path=None, *, workspace):
    notes_path = Path(notes_path)
    owner_path = (Path(owner_direction_path) if owner_direction_path is not None
                  else notes_path.parent / OWNER_DIRECTION_FILE)
    owner_direction = format_owner_direction(owner_path)
    notes = notes_path.read_text(encoding="utf-8", errors="replace") if notes_path.is_file() else "(No notes saved.)"
    with snapshot(path) as db:
        db.execute("BEGIN")
        capacity = capacity_lines(db, workspace)
        workers = db.execute("""
            SELECT agent.key, json_extract(agent.value,'$.status')
            FROM meta, json_each(CASE WHEN json_valid(meta.value) THEN meta.value END) AS agent
            WHERE meta.key='snapshot:agents.json' AND agent.key NOT IN ('lead','concierge')
              AND json_extract(agent.value,'$.status') IN ('admitted','running','active','working')
            UNION ALL SELECT 'chatgpt:'||name, json_extract(row,'$.state') FROM streams
              WHERE json_extract(CASE WHEN json_valid(row) THEN row END,'$.state')
                    IN ('active','running','working')
            ORDER BY 1
        """).fetchall()
        fyi = [f"- {one_line(sender, 64)}: {one_line(body, 160)}"
               for _, sender, body in db.execute(UNREAD_FYI)]
        queues = db.execute("""
            SELECT coalesce(json_extract(row,'$.legacy_stream'),owner), status, count(*)
            FROM task_policy WHERE id GLOB 'queue:*' AND NOT historical AND NOT archived
              AND status NOT IN ('done','completed','closed')
            GROUP BY 1,2 ORDER BY 1,2
        """).fetchall()
        timers = db.execute("""
            SELECT task_id, json_extract(row,'$.owner'), json_extract(row,'$.due_at')
            FROM timers WHERE enabled ORDER BY 3,1
        """).fetchall()
    blocks = [bootstrap]
    if owner_direction is not None:
        blocks.extend([
            owner_direction,
            f"Before acting, read and prioritize the canonical standing owner direction at {owner_path} first.",
        ])
    blocks.extend([
        f"Lead notes ({notes_path})\n{notes}",
        "[crew] Current status (Store snapshot)",
        *capacity,
        "Running workers | status",
        *[f"- {one_line(name, 96)} | {status}" for name, status in workers],
        *(["Latest unread FYI by sender", *fyi] if fyi else []),
        "Queues | status | items",
        *[f"- {one_line(name, 96)} | {one_line(status, 32)} | {count}" for name, status, count in queues],
        "Timers | recipient | due (UTC)",
        *[f"- {one_line(name, 96)} | {one_line(owner, 64)} | {one_line(due, 40)}"
          for name, owner, due in timers],
    ])
    return "\n".join(blocks)


def count(value):
    return value if type(value) is int and value >= 0 else None


def model_window(model):
    if model.backend in {"claude", "claude-api"}:
        return CLAUDE_WINDOWS.get(model.name, 0)
    if model.backend == "agy" and (model.name == "gemini-pro-orchestrator-neon"
                                   or re.fullmatch(r"gemini-4-neon(?:-(?:low|medium|high|xhigh))?", model.name)):
        return AGY_NEON_WINDOW
    return 0


def window_observation(model, event):
    if model.backend in {"claude", "claude-api"}:
        if event.get("type") == "result":
            usage = event.get("modelUsage") or {}
            return count((usage.get(model.name) or {}).get("contextWindow"))
    if model.backend == "agy":
        usage = (event.get("step_update") or {}).get("usage") or {}
        return count(usage.get("context_window"))
    if event.get("method") == "thread/tokenUsage/updated":
        return count((event.get("params") or {}).get("tokenUsage", {}).get("modelContextWindow"))
    if event.get("type") == "turn.completed":
        return count((event.get("usage") or {}).get("model_context_window"))
    return None


def image_tokens(model, payload):
    reported = count(payload.get("token_count"))
    if reported is not None:
        return reported
    if model.backend not in {"claude", "claude-api"}:
        return None
    source = payload.get("source")
    if not isinstance(source, dict) or source.get("media_type") != "image/png":
        return None
    data = source.get("data")
    if not isinstance(data, str):
        return None
    try:
        header = base64.b64decode(data[:32], validate=True)
    except (ValueError, binascii.Error):
        return None
    if len(header) != 24 or not header.startswith(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"):
        return None
    width, height = struct.unpack(">II", header[16:24])
    if not width or not height:
        return None
    # Anthropic's high-resolution tier may resize images.
    if model.name not in CLAUDE_WINDOWS:
        return None
    return min(((min(width, 2576) + 27) // 28) * ((min(height, 2576) + 27) // 28), 4784)


class TurnUsage:
    """Measure surfaced content alongside the provider's context delta."""
    def __init__(self, model, phase, prompt, previous, turn):
        self.model, self.phase, self.previous, self.turn = model, phase, previous, turn
        self.bytes = {"mail": 0, "tool_output": 0, "replies": 0, "other_prompt": 0}
        self.images = self.image_tokens = 0
        self.unknown_images = 0
        self.unparsed_events = 0
        self.output_tokens = None
        self.context_seen = False
        self.tools = {}
        self.seen = set()
        self.add("other_prompt", prompt)

    def add(self, source, payload):
        if isinstance(payload, str):
            self.bytes[source] += len(payload.encode("utf-8"))
        elif isinstance(payload, list):
            for item in payload:
                self.add(source, item)
        elif isinstance(payload, dict):
            kind = payload.get("type")
            if kind in {"image", "image_url", "input_image"} or str(payload.get("mime_type", "")).startswith("image/"):
                self.images += 1
                tokens = image_tokens(self.model, payload)
                if tokens is None:
                    self.unknown_images += 1
                else:
                    self.image_tokens += tokens
            elif kind in {"text", "output_text", "input_text", "thinking"}:
                self.add(source, payload.get("text") or payload.get("thinking"))
            elif "content" in payload:
                self.add(source, payload["content"])
            else:
                self.bytes[source] += len(json.dumps(payload, ensure_ascii=False).encode("utf-8"))

    def tool(self, identity, name, argument):
        if identity is not None and identity not in self.tools:
            mail = name == "mcp__crew_fixture__inbox" or (
                isinstance(argument, str) and MAIL_COMMAND.search(argument)
            )
            self.tools[identity] = "mail" if mail else "tool_output"

    def tool_result(self, identity, payload):
        if identity is None or identity not in self.seen:
            self.seen.add(identity)
            self.add(self.tools.get(identity, "tool_output"), payload)

    def observe(self, event):
        backend = self.model.backend
        kind = event.get("type")
        if backend in {"claude", "claude-api"}:
            message = event.get("message") or {}
            blocks = message.get("content") or []
            if kind == "assistant" and not event.get("parent_tool_use_id"):
                for block in blocks:
                    if not isinstance(block, dict):
                        continue
                    if block.get("type") == "tool_use":
                        self.tool(block.get("id"), block.get("name"), (block.get("input") or {}).get("command"))
                    elif block.get("type") in {"text", "thinking"}:
                        self.add("replies", block)
            if kind == "user" and not event.get("parent_tool_use_id"):
                for block in blocks:
                    if isinstance(block, dict) and block.get("type") == "tool_result":
                        self.tool_result(block.get("tool_use_id"), block.get("content"))
            usage = (event.get("usage") or {}) if kind == "result" else {}
        elif backend == "agy":
            step = event.get("step_update") or {}
            if step.get("step_type") == "agent_response":
                self.add("replies", step.get("text_delta"))
            if step.get("step_type") == "tool":
                tool = step.get("tool_info") or {}
                identity = step.get("step_index")
                params = tool.get("parameters") or {}
                self.tool(identity, step.get("tool_name") or tool.get("name"),
                          params.get("command") if isinstance(params, dict) else params)
                if step.get("state") == "DONE" and "output" in tool:
                    self.tool_result(identity, tool["output"])
            usage = (event.get("result") or {}).get("usage") or {}
        else:
            item = event.get("item") or {}
            if kind == "item.completed" and item.get("type") == "agent_message":
                self.add("replies", item.get("text"))
            elif kind == "item.completed" and item.get("type") == "command_execution":
                identity = item.get("id")
                self.tool(identity, "command", item.get("command"))
                self.tool_result(identity, item.get("aggregated_output"))
            elif kind == "item.completed" and item.get("type") == "mcp_tool_call":
                identity = item.get("id")
                self.tool(identity, f"mcp__{item.get('server')}__{item.get('tool')}", None)
                self.tool_result(identity, item.get("result"))
            usage = (event.get("usage") or {}) if kind == "turn.completed" else {}
        observed = count(usage.get("output_tokens"))
        if observed is not None:
            self.output_tokens = observed

    def record(self, session, context, window, status):
        after = context if self.context_seen else None
        return {
            "at_ms": time.time_ns() // 1_000_000, "backend": self.model.backend,
            "model": self.model.name, "session": session, "turn": self.turn, "phase": self.phase,
            "status": status, "input_context_tokens": after,
            "input_context_delta": after - self.previous if after is not None and self.previous is not None else None,
            "context_window": window or None, "provider_output_tokens": self.output_tokens,
            "surfaced_utf8_bytes": self.bytes,
            "estimated_tokens": {**{key: (size + 3) // 4 for key, size in self.bytes.items()},
                                 "images": None if self.unknown_images else self.image_tokens},
            "observed_images": self.images, "images_without_token_count": self.unknown_images,
            "unparsed_events": self.unparsed_events,
        }
