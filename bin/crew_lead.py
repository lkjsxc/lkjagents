"""Lead holder's passive mail, conversation seed, and count-only turn observations."""
from contextlib import closing
import base64
import binascii
import json
import re
import sqlite3
import struct
import time


FYI = """
WITH latest AS (
    SELECT max(e.seq) AS seq
    FROM events e JOIN mail m ON m.id=json_extract(e.metadata,'$.mail_id')
    WHERE e.kind='lead_fyi' AND e.seq>? AND m.recipient='lead' AND m.delivery='passive'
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


def snapshot(path):
    return closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=5))


def one_line(value, limit):
    first = next((line for line in (value or "").splitlines() if line.strip()), "")
    clean = " ".join("".join(c for c in first if c.isprintable() or c.isspace()).split())
    return clean if len(clean) <= limit else clean[:limit - 1] + "…"


def digest_rows(rows):
    return [f"- {one_line(sender, 64)}: {one_line(body, 160)}" for _, sender, body in rows]


def pending_digest(path, cursor):
    with snapshot(path) as db:
        rows = db.execute(FYI, (cursor,)).fetchall()
    if not rows:
        return "", cursor
    return "[crew] FYI digest\n" + "\n".join(digest_rows(rows)) + "\n\n", rows[-1][0]


def seed(path, notes_path, bootstrap):
    notes = notes_path.read_text(encoding="utf-8", errors="replace") if notes_path.is_file() else "(No notes saved.)"
    with snapshot(path) as db:
        db.execute("BEGIN")
        workers = db.execute("""
            SELECT agent.key, json_extract(agent.value,'$.status')
            FROM meta, json_each(meta.value) AS agent
            WHERE meta.key='snapshot:agents.json' AND agent.key NOT IN ('lead','concierge')
              AND json_extract(agent.value,'$.status') IN ('admitted','running','active','working')
            UNION ALL SELECT 'chatgpt:'||name, json_extract(row,'$.state') FROM streams
              WHERE json_extract(row,'$.state') IN ('active','running','working')
            ORDER BY 1
        """).fetchall()
        fyi = digest_rows(db.execute(FYI, (0,)).fetchall())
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
    blocks = [bootstrap, f"Lead notes ({notes_path})\n{notes}",
              "[crew] Current status (Store snapshot)",
              "Running workers | status",
              *[f"- {one_line(name, 96)} | {status}" for name, status in workers],
              "Latest FYI by sender", *fyi,
              "Queues | status | items",
              *[f"- {one_line(name, 96)} | {one_line(status, 32)} | {count}" for name, status, count in queues],
              "Timers | recipient | due (UTC)",
              *[f"- {one_line(name, 96)} | {one_line(owner, 64)} | {one_line(due, 40)}"
                for name, owner, due in timers]]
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
    def __init__(self, model, phase, prompt, mail_prefix, previous, turn):
        self.model, self.phase, self.previous, self.turn = model, phase, previous, turn
        self.bytes = {"mail": 0, "tool_output": 0, "replies": 0, "other_prompt": 0}
        self.images = self.image_tokens = 0
        self.unknown_images = 0
        self.unparsed_events = 0
        self.output_tokens = None
        self.context_seen = False
        self.tools = {}
        self.seen = set()
        self.add("mail", mail_prefix)
        self.add("other_prompt", prompt[len(mail_prefix):])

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
