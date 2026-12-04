// An agent's native record, line by line (design §3 "Stream"). Each record line becomes exactly one [data-line]
// element. The pane follows the tail until the owner scrolls up, then counts new lines in a chip.

import { LiveView, fetchItem, fetchPage } from "../api";
import { renderAnsi } from "../ansi";
import { h, replace } from "../dom";
import { jstClock, parseTime } from "../time";
import type { AgentData, AgentRow, Block, Patch, RecordLine, Snapshot, Source, Text } from "../types";
import { Scope, ticking } from "../ui";

export interface StreamCallbacks {
  agent?(row: AgentRow): void;
  meta?(assignment: Text | null, done: Text | null): void;
  sources?(sources: Record<string, Source>): void;
  source?(id: string, src: Source): void;
  missing?(err: Error): void;
}

const FOLLOW_SLACK_PX = 48;
const DOM_CAP = 5000;
const DOM_KEEP = 4000;

export class AgentStream {
  readonly el: HTMLElement;
  private readonly list: HTMLElement;
  private readonly olderBtn: HTMLButtonElement;
  private readonly chip: HTMLButtonElement;
  private readonly notice: HTMLElement;
  private readonly lines = new Map<string, HTMLElement>();
  private readonly toolTimers = new Map<string, HTMLElement>();
  private readonly finishedTools = new Set<string>();
  private segment = 0;
  private firstLine = 1;
  private lastLine = 0;
  private newCount = 0;
  private following = true;
  private loadingOlder = false;
  private live: LiveView<AgentData>;

  constructor(private readonly name: string, scope: Scope, private readonly cb: StreamCallbacks = {}, compact = false) {
    this.olderBtn = h("button", { type: "button", class: "btn older", "data-older": "", hidden: true }, "Load earlier lines");
    this.olderBtn.addEventListener("click", () => void this.loadOlder());
    this.list = h("div", { class: "lines", "data-stream": name });
    this.notice = h("div", { class: "stream-notice", hidden: true });
    this.chip = h("button", { type: "button", class: "new-chip", hidden: true, "data-new-chip": "" });
    this.chip.addEventListener("click", () => this.scrollToEnd());
    this.el = h("div", { class: `stream${compact ? " compact" : ""}`, tabindex: 0, "data-keep-scroll": "" }, this.notice, this.olderBtn, this.list, this.chip);
    this.el.addEventListener("scroll", () => this.onScroll(), { passive: true });

    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting) && !this.olderBtn.hidden && !this.following) void this.loadOlder();
      },
      { root: this.el },
    );
    io.observe(this.olderBtn);
    scope.add(() => io.disconnect());

    this.live = new LiveView<AgentData>("agent", name, {
      snapshot: (s) => this.onSnapshot(s),
      patches: (batch) => this.onPatches(batch),
      gap: () => scope.gap(),
      error: (err) => this.cb.missing?.(err),
    }).start();
    scope.add(() => this.live.stop());
  }

  setNotice(text: string | null): void {
    this.notice.hidden = text === null;
    this.notice.textContent = text ?? "";
  }

  private onSnapshot(s: Snapshot<AgentData>): void {
    const d = s.data;
    this.cb.agent?.(d.agent);
    this.cb.meta?.(d.assignment, d.done_report);
    this.cb.sources?.(s.sources);
    replace(this.list);
    this.lines.clear();
    this.toolTimers.clear();
    this.finishedTools.clear();
    this.segment = 0;
    this.firstLine = d.lines.length ? d.lines[0]!.line : d.first_line || d.total_lines + 1;
    this.lastLine = 0;
    this.appendLines(d.lines);
    if (d.lines.length === 0) this.lastLine = d.total_lines;
    this.olderBtn.hidden = this.firstLine <= 1;
    this.updateOlderLabel();
    this.scrollToEnd();
  }

  private onPatches(batch: Patch[]): void {
    const appended: RecordLine[] = [];
    for (const p of batch) {
      if (p.op === "status") {
        this.cb.source?.(p.key, p.value as Source);
      } else if (p.source === "agents" && p.op === "upsert") {
        this.cb.agent?.(p.value as AgentRow);
      } else if (p.source.startsWith("record:") && p.op === "append") {
        appended.push(p.value as RecordLine);
      }
    }
    if (appended.length) this.appendLines(appended);
  }

  private appendLines(lines: RecordLine[]): void {
    const wasFollowing = this.following;
    const frag = document.createDocumentFragment();
    let added = 0;
    for (const line of lines) {
      if (line.kind === "session_change") {
        this.segment++;
        this.lastLine = 0;
        frag.appendChild(sessionDivider(line));
        continue;
      }
      const key = `${this.segment}:${line.line}`;
      if (this.lines.has(key)) continue; // a replayed patch never doubles a line
      if (this.lastLine && line.line > this.lastLine + 1) frag.appendChild(this.holeMarker(this.lastLine + 1, line.line - 1));
      const el = this.renderLine(line);
      this.lines.set(key, el);
      frag.appendChild(el);
      if (line.line > this.lastLine) this.lastLine = line.line;
      added++;
    }
    this.list.appendChild(frag);
    if (wasFollowing) {
      this.trimIfNeeded();
      this.scrollToEnd();
    } else if (added) {
      this.newCount += added;
      this.chip.hidden = false;
      this.chip.textContent = `${this.newCount} new ↓`;
    }
  }

  /** Lines that never arrived are shown as a marker the owner can fill, never skipped silently. */
  private holeMarker(from: number, to: number): HTMLElement {
    const btn = h("button", { type: "button", class: "btn" }, "Load them");
    const el = h("div", { class: "hole", "data-hole": `${from}-${to}` }, `Lines ${from}–${to} were not received. `, btn);
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      try {
        const got: RecordLine[] = [];
        let before = to + 1;
        while (before > from) {
          const page = await fetchPage<RecordLine>("agent", this.name, before, Math.min(200, before - from));
          const items = page.items.filter((l) => l.line >= from && l.line <= to);
          if (items.length === 0) break;
          got.unshift(...items);
          before = items[0]!.line;
        }
        const frag = document.createDocumentFragment();
        for (const line of got) {
          const key = `${this.segment}:${line.line}`;
          if (this.lines.has(key)) continue;
          const lineEl = this.renderLine(line);
          this.lines.set(key, lineEl);
          frag.appendChild(lineEl);
        }
        el.replaceWith(frag);
      } catch (err) {
        btn.disabled = false;
        el.lastChild?.after(h("span", { class: "red" }, ` ${(err as Error).message}`));
      }
    });
    return el;
  }

  private trimIfNeeded(): void {
    if (this.lines.size <= DOM_CAP) return;
    // Trim in document order: lines loaded with "Load earlier" sit above the rest but were added to the map later.
    const els = this.list.querySelectorAll<HTMLElement>("[data-line]");
    const drop = els.length - DOM_KEEP;
    for (let i = 0; i < drop; i++) {
      const el = els[i]!;
      this.lines.delete(`${el.dataset.session}:${el.dataset.line}`);
      el.remove();
    }
    while (this.list.firstElementChild && !(this.list.firstElementChild as HTMLElement).dataset.line) this.list.firstElementChild.remove();
    const first = this.list.querySelector<HTMLElement>("[data-line]");
    if (first) this.firstLine = Number(first.dataset.line);
    this.olderBtn.hidden = this.firstLine <= 1;
    this.updateOlderLabel();
  }

  private updateOlderLabel(): void {
    this.olderBtn.textContent = this.firstLine > 1 ? `Load earlier lines (${this.firstLine - 1} more)` : "Load earlier lines";
  }

  async loadOlder(): Promise<void> {
    if (this.loadingOlder || this.firstLine <= 1) return;
    this.loadingOlder = true;
    this.olderBtn.disabled = true;
    try {
      const page = await fetchPage<RecordLine>("agent", this.name, this.firstLine, 200);
      const items = page.items.filter((l) => l.line < this.firstLine && l.kind !== "session_change");
      const frag = document.createDocumentFragment();
      const firstSeg = this.firstSegmentKey();
      for (const line of items) {
        const key = `${firstSeg}:${line.line}`;
        if (this.lines.has(key)) continue;
        const el = this.renderLine(line);
        this.lines.set(key, el);
        frag.appendChild(el);
      }
      const before = this.el.scrollHeight;
      this.list.insertBefore(frag, this.list.firstChild);
      this.el.scrollTop += this.el.scrollHeight - before;
      this.firstLine = items.length ? items[0]!.line : 1;
      if (!page.has_more && items.length === 0) this.firstLine = 1;
      this.olderBtn.hidden = this.firstLine <= 1;
      this.updateOlderLabel();
    } catch (err) {
      this.olderBtn.textContent = `Could not load earlier lines: ${(err as Error).message}. Tap to retry.`;
    } finally {
      this.loadingOlder = false;
      this.olderBtn.disabled = false;
    }
  }

  private firstSegmentKey(): number {
    // Older pages belong to the segment the snapshot started in.
    const first = this.list.querySelector<HTMLElement>("[data-line]");
    return first ? Number(first.dataset.session) : this.segment;
  }

  private onScroll(): void {
    const atEnd = this.el.scrollTop + this.el.clientHeight >= this.el.scrollHeight - FOLLOW_SLACK_PX;
    this.following = atEnd;
    if (atEnd && this.newCount) {
      this.newCount = 0;
      this.chip.hidden = true;
    }
  }

  scrollToEnd(): void {
    this.el.scrollTop = this.el.scrollHeight;
    this.following = true;
    this.newCount = 0;
    this.chip.hidden = true;
  }

  // ------------------------------------------------------------ rendering

  private renderLine(line: RecordLine): HTMLElement {
    const ms = parseTime(line.ts);
    const el = h(
      "div",
      { class: `ln k-${line.kind}`, "data-line": line.line, "data-session": this.segment, "data-kind": line.kind, "data-subtype": line.subtype },
      h("div", { class: "ln-meta" }, h("span", { class: "ln-no" }, String(line.line)), h("span", { class: "ln-ts" }, ms !== null ? jstClock(ms) : ""), h("span", { class: "ln-kind" }, kindLabel(line))),
    );
    el.appendChild(this.renderBody(line));
    return el;
  }

  private renderBody(line: RecordLine): HTMLElement {
    const body = h("div", { class: "ln-body" });
    if (line.mail_id !== null && line.mail_id !== undefined) {
      body.appendChild(h("span", { class: "chip mail-chip", "data-mail-id": line.mail_id }, `crew mail #${line.mail_id}${line.mail_from ? " from " + line.mail_from : ""}`));
    }
    if (line.kind === "unknown") {
      body.appendChild(foldRaw(line.blocks, "Unrecognised record kind"));
    } else {
      for (const b of line.blocks) body.appendChild(this.renderBlock(b, line));
      if (line.blocks.length === 0) body.appendChild(h("span", { class: "muted" }, "(no content)"));
    }
    if (line.truncated) {
      const btn = h("button", { type: "button", class: "btn" }, "Load full line");
      const note = h("div", { class: "trunc" }, `Cut at 64 KB of ${fmtBytes(line.bytes)}. `, btn);
      btn.addEventListener("click", () => void this.loadFull(line, body, btn));
      body.appendChild(note);
    }
    return body;
  }

  private async loadFull(line: RecordLine, body: HTMLElement, btn: HTMLButtonElement): Promise<void> {
    btn.disabled = true;
    btn.textContent = "Loading…";
    try {
      const full = await fetchItem<RecordLine>("agent", this.name, line.line);
      const fresh = this.renderBody({ ...full, truncated: false });
      for (const d of fresh.querySelectorAll("details")) d.open = true;
      body.replaceWith(fresh);
    } catch (err) {
      btn.disabled = false;
      btn.textContent = `Could not load: ${(err as Error).message}. Retry`;
    }
  }

  private renderBlock(b: Block, line: RecordLine): HTMLElement {
    switch (b.type) {
      case "text":
        // Live output is the session's raw terminal bytes: its SGR colours render as on the Screen.
        if (line.subtype === "live_output") return h("div", { class: "pre txt output" }, renderAnsi(normaliseCr(b.text)));
        return h("div", { class: "pre txt" }, normaliseCr(b.text));
      case "thinking": {
        const n = countLines(b.text);
        return h("details", { class: "fold thinking" }, h("summary", null, `Thinking · ${n} ${n === 1 ? "line" : "lines"}`), h("div", { class: "pre" }, b.text));
      }
      case "tool_use":
        return this.renderToolUse(b, line);
      case "tool_result": {
        this.finishTool(b.id, line);
        const n = countLines(b.text);
        const det = h(
          "details",
          { class: `fold result${b.is_error ? " is-error" : ""}`, "data-tool-result": b.id },
          h("summary", null, b.is_error ? "error · " : "", `+ ${n} ${n === 1 ? "line" : "lines"}`),
          h("div", { class: "pre" }, normaliseCr(b.text)),
        );
        if (line.truncated) {
          det.addEventListener("toggle", () => {
            if (det.open) det.closest(".ln-body")?.querySelector<HTMLButtonElement>(".trunc button")?.click();
          }, { once: true });
        }
        return det;
      }
      case "raw":
        return foldRaw([b], "Raw JSON");
      default:
        return foldRaw([b as Block], "Raw JSON");
    }
  }

  private renderToolUse(b: Extract<Block, { type: "tool_use" }>, line: RecordLine): HTMLElement {
    const input = toolInput(b.input);
    const lines = input.split("\n");
    const inputEl =
      lines.length > 12
        ? h("details", { class: "fold" }, h("summary", null, lines[0]!.slice(0, 120), ` · ${lines.length} lines`), h("div", { class: "pre" }, input))
        : h("div", { class: "pre tool-input" }, input);
    const timer = h("span", { class: "tool-elapsed", "data-tool-elapsed": b.id });
    const start = parseTime(line.ts);
    if (this.finishedTools.has(b.id) || start === null) {
      timer.textContent = "";
    } else {
      timer.appendChild(ticking("elapsed", start));
      this.toolTimers.set(b.id, timer);
    }
    return h("div", { class: "tool", "data-tool-id": b.id }, h("div", { class: "tool-head" }, h("span", { class: "tool-name" }, b.name), timer), inputEl);
  }

  private finishTool(id: string, line: RecordLine): void {
    this.finishedTools.add(id);
    const timer = this.toolTimers.get(id);
    if (!timer) return;
    this.toolTimers.delete(id);
    const tick = timer.querySelector<HTMLElement>("[data-tick]");
    const start = tick ? Number(tick.dataset.ms) : NaN;
    const end = parseTime(line.ts);
    timer.textContent = Number.isFinite(start) && end !== null ? `took ${fmtDuration(end - start)}` : "done";
    timer.classList.add("done");
  }
}

function kindLabel(line: RecordLine): string {
  if (line.kind === "meta" || line.kind === "system" || line.kind === "unknown") return line.subtype ? `${line.kind} ${line.subtype}` : line.kind;
  if (line.kind !== "tool_result") return line.kind;
  // Streamed output does not close a tool call; a gap marks display output the journal dropped.
  return line.subtype === "live_output" ? "output" : line.subtype === "display_gap" ? "gap" : "result";
}

function sessionDivider(line: RecordLine): HTMLElement {
  const raw = line.blocks.find((b) => b.type === "raw") as { json?: { from?: string; to?: string } } | undefined;
  const text = line.blocks.find((b) => b.type === "text") as { text?: string } | undefined;
  const label = raw?.json?.from !== undefined || raw?.json?.to !== undefined ? `${raw?.json?.from ?? "?"} → ${raw?.json?.to ?? "?"}` : text?.text ?? "";
  return h("div", { class: "session-change", "data-session-change": "" }, `session changed: ${label}`);
}

function foldRaw(blocks: Block[], label: string): HTMLElement {
  const json = blocks.map((b) => (b.type === "raw" ? b.json : b));
  const text = JSON.stringify(json.length === 1 ? json[0] : json, null, 2);
  return h("details", { class: "fold raw" }, h("summary", null, `${label} · ${fmtBytes(new TextEncoder().encode(text).length)}`), h("div", { class: "pre" }, text));
}

function toolInput(input: unknown): string {
  if (typeof input === "string") return input;
  if (input && typeof input === "object") {
    const o = input as Record<string, unknown>;
    if (typeof o.command === "string" && Object.keys(o).every((k) => ["command", "description", "timeout", "run_in_background"].includes(k))) return o.command;
    if (typeof o.cmd === "string") return o.cmd;
  }
  return JSON.stringify(input, null, 2);
}

function countLines(text: string): number {
  if (!text) return 0;
  const t = normaliseCr(text);
  return t.endsWith("\n") ? t.split("\n").length - 1 : t.split("\n").length;
}

/** A bare carriage return (progress output) becomes a line break, so no overwritten text is hidden. */
function normaliseCr(text: string): string {
  return text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
}

export function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function fmtDuration(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  return `${m}:${String(s % 60).padStart(2, "0")}`;
}
