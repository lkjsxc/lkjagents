// Shared pieces: page scope, the ticker, source lines, the gap bar and agent field formatting.

import { h, replace } from "./dom";
import { compactDuration, elapsed, idleFor, jstHMS, localWaitReason, parseTime, relAge } from "./time";
import type { AgentRow, Source } from "./types";

// ---------------------------------------------------------------- scope

type Disposer = () => void;

/** Everything a tab opens (streams, ticker callbacks, listeners) is closed with it. `gap` tells the tab that one of
 * its streams lost its place, which shows the tab's "Missed updates while away." bar. */
export class Scope {
  private items: Disposer[] = [];
  constructor(private readonly onGap: (() => void) | null = null) {}
  /** A scope inside this one (a sub-tab), reporting gaps to the same tab. */
  child(): Scope {
    return new Scope(this.onGap);
  }
  gap(): void {
    this.onGap?.();
  }
  add(fn: Disposer): void {
    this.items.push(fn);
  }
  dispose(): void {
    const items = this.items;
    this.items = [];
    for (const fn of items.reverse()) {
      try {
        fn();
      } catch {
        /* a failing disposer must not keep the others open */
      }
    }
  }
}

// ---------------------------------------------------------------- ticker

const tickers = new Set<() => void>();
const ticking_ = new Set<HTMLElement>();

/** Runs every 500 ms (source lines and other slow refreshes). Returns its remover. */
export function onTick(fn: () => void): Disposer {
  tickers.add(fn);
  return () => tickers.delete(fn);
}

function render(el: HTMLElement, now: number): void {
  const ms = Number(el.dataset.ms);
  if (!Number.isFinite(ms)) return;
  const kind = el.dataset.tick;
  const text = kind === "elapsed" ? elapsed(ms, now)
    : kind === "idle" ? idleFor(ms, now)
    : kind === "duration" ? compactDuration(now - ms)
    : relAge(ms, now);
  const next = (el.dataset.prefix ?? "") + text + (el.dataset.suffix ?? "");
  if (el.textContent !== next) el.textContent = next;
}

// Counters refresh every 100 ms from a registry, not a DOM scan, so a one-second counter is never more than
// about 0.1 s late and a page with thousands of lines pays nothing for it.
let slow = 0;
window.setInterval(() => {
  const now = Date.now();
  for (const el of ticking_) {
    if (!el.isConnected) {
      // Gone from the page, or built and never attached: stop updating it.
      if (el.dataset.attached || now - Number(el.dataset.born) > 5000) ticking_.delete(el);
      continue;
    }
    el.dataset.attached = "1";
    render(el, now);
  }
  if (++slow % 5 === 0) for (const fn of tickers) fn();
}, 100);

/** A span that keeps itself current: kind "age" ("4 s ago"), "elapsed" ("4:12"), "idle" ("9 min") or "duration" ("2h 14m"). */
export function ticking(kind: "age" | "elapsed" | "idle" | "duration", ms: number, prefix = "", suffix = "", cls?: string): HTMLSpanElement {
  const el = h("span", { "data-tick": kind, "data-ms": ms, "data-prefix": prefix, "data-suffix": suffix, class: cls ?? null });
  el.dataset.born = String(Date.now());
  render(el, Date.now());
  ticking_.add(el);
  return el;
}

/** "21:42:13 JST · 4 s ago" */
export function when(t: string | number | null | undefined, cls = "muted"): Node {
  const ms = parseTime(t);
  if (ms === null) return h("span", { class: "muted" }, "—");
  return h("span", { class: cls, title: new Date(ms).toISOString() }, jstHMS(ms), " · ", ticking("age", ms));
}

// ---------------------------------------------------------------- sources

// The observer allows 15 s for a read. Give the stream time to deliver that status before flagging an old local copy.
const UNREFRESHED_MS = 30_000;
const PROBLEM_KINDS = ["unavailable", "malformed", "missing", "slow"] as const;
type ProblemKind = typeof PROBLEM_KINDS[number];
type SourceProblem = { kind: ProblemKind; text: string };

function sourceProblem(src: Source, now: number): SourceProblem | null {
  const readMs = parseTime(src.read_at);
  const kind = src.state;
  if (kind === "malformed" || kind === "missing" || kind === "unavailable") {
    const prefix = `${src.label} is ${kind}`;
    const showing = readMs !== null ? ` Showing data from ${jstHMS(readMs)}.` : " No data has been read yet.";
    if (kind === "missing") return { kind, text: `${prefix}.${readMs !== null ? showing : ""}` };
    const fallback = kind === "malformed" ? "parse error" : "no answer";
    return { kind, text: `${prefix}: ${src.error ?? fallback}.${showing}` };
  }
  if (readMs === null) return { kind: "slow", text: `${src.label}: not read yet` };
  if (src.state === "stale" || now - readMs > UNREFRESHED_MS) {
    return { kind: "slow", text: `${src.label}: last read ${relAge(readMs, now)}` };
  }
  return null;
}

/** Keep the source line compact when many inputs share a problem, with their individual evidence on demand. */
export class SourceLine {
  readonly el = h("div", { class: "sources", "data-sources": "" });
  private sources: Record<string, Source> = {};
  private readonly problems = PROBLEM_KINDS.map((kind) => {
    const summary = h("summary");
    const list = h("ul", { class: "src-problem-list" });
    const details = h("details", {
      class: `src-problem ${kind === "slow" ? "amber" : "red"}`,
      "data-source-group": kind,
      ontoggle: () => this.render(),
    }, summary, list);
    return { kind, host: h("div", { hidden: true }), summary, list, details };
  });
  private readonly healthy = h("div", { class: "src-healthy", hidden: true });
  constructor(scope: Scope) {
    this.el.append(...this.problems.map(({ host }) => host), this.healthy);
    scope.add(onTick(() => this.render()));
  }
  set(sources: Record<string, Source>): void {
    this.sources = { ...sources };
    this.render();
  }
  update(id: string, src: Source): void {
    this.sources[id] = src;
    this.render();
  }
  get(id: string): Source | undefined {
    return this.sources[id];
  }
  all(): Record<string, Source> {
    return this.sources;
  }
  private render(): void {
    const now = Date.now();
    const problems = new Map<ProblemKind, { id: string; text: string }[]>();
    const healthy: Node[] = [];
    const groups = new Map<string, { n: number; newest: number }>();
    for (const [id, src] of Object.entries(this.sources).sort(([a], [b]) => a.localeCompare(b))) {
      const p = sourceProblem(src, now);
      if (p) {
        const rows = problems.get(p.kind) ?? [];
        rows.push({ id, text: p.text });
        problems.set(p.kind, rows);
        continue;
      }
      const group = id.includes(":") ? id.slice(0, id.indexOf(":")) : null;
      const readMs = parseTime(src.read_at) ?? now;
      if (group) {
        const g = groups.get(group) ?? { n: 0, newest: 0 };
        g.n++;
        g.newest = Math.max(g.newest, readMs);
        groups.set(group, g);
      } else {
        healthy.push(h("span", { class: "src-ok", "data-source": id }, src.label, " ", h("span", { class: "muted" }, relAge(readMs, now))));
      }
    }
    for (const [group, g] of groups) {
      const [one, many] = NOUNS[group] ?? [group, group];
      healthy.push(h("span", { class: "src-ok" }, `${g.n} ${g.n === 1 ? one : many}`, " ", h("span", { class: "muted" }, relAge(g.newest, now))));
    }
    for (const { kind, host, summary, list, details } of this.problems) {
      const rows = problems.get(kind) ?? [];
      host.hidden = rows.length === 0;
      if (!rows.length) {
        details.open = false;
        replace(host);
        replace(list);
      } else if (rows.length === 1 && kind !== "slow") {
        // A single failure fits inline and can identify the affected source immediately.
        const [{ id, text }] = rows;
        const line = host.firstElementChild;
        if (!(line instanceof HTMLDivElement) || line.dataset.source !== id || line.textContent !== text) {
          details.open = false;
          replace(list);
          replace(host, h("div", { class: "src-problem red", "data-source": id, "data-state": kind }, text));
        }
      } else {
        const caption = `${rows.length} ${rows.length === 1 ? "source" : "sources"} ${kind}`;
        if (summary.textContent !== caption) summary.textContent = caption;
        // Keep the disclosure and its focus through ticks and status patches.
        if (host.firstElementChild !== details) replace(host, details);
        if (!details.open) {
          replace(list);
        } else if (list.children.length !== rows.length || rows.some(({ id, text }, index) => {
          const row = list.children[index] as HTMLLIElement;
          return row.dataset.source !== id || row.textContent !== text;
        })) {
          replace(list, rows.map(({ id, text }) => h("li", { "data-source": id, "data-state": kind }, text)));
        }
      }
    }
    this.healthy.hidden = healthy.length === 0;
    replace(this.healthy, h("span", { class: "muted" }, "Sources "), joinDots(healthy));
  }
}

const NOUNS: Record<string, [string, string]> = {
  record: ["record", "records"],
  mail: ["mailbox", "mailboxes"],
  screen: ["screen", "screens"],
};

function joinDots(nodes: Node[]): Node[] {
  const out: Node[] = [];
  nodes.forEach((n, i) => {
    if (i) out.push(h("span", { class: "dot-sep" }, " · "));
    out.push(n);
  });
  return out;
}

// ---------------------------------------------------------------- agents

export function kindMark(kind: string | null): HTMLElement {
  const letter = kind === "claude" ? "C" : kind === "codex" ? "X" : kind === "pi" ? "P" : kind === "agy" ? "A" : "?";
  return h("span", { class: `kind kind-${kind ?? "none"}`, title: kind === "agy" ? "Antigravity" : kind ?? "unknown kind" }, letter);
}

/**
 * Who an agent answers to on the owner's page. Lead is the top of the crew; concierge (its owner-facing and
 * host-operator seat) and the workers branch from it, even when registry metadata names concierge as lead's
 * parent. The owner is not a node in this tree. Display only: mail routing is unchanged.
 */
export function reportsTo(a: Pick<AgentRow, "name" | "parent">): string | null {
  if (a.name === "lead") return null;
  if (a.name === "concierge") return "lead";
  return a.parent && a.parent !== a.name ? a.parent : "lead";
}

/** The two standing seats, in the owner's words for them. */
export function roleLabel(name: string): string | null {
  return name === "lead" ? "Top of the crew · routes and decides" : name === "concierge" ? "Under lead · owner chat and host" : null;
}

/** State from the native record: "in turn 4:12", "tool Bash 1:03", "idle 9 min" or "unknown". */
export function agentState(a: AgentRow): HTMLElement {
  const r = a.record;
  const wrap = h("span", { class: "state", "data-agent-state": "" });
  if (a.holder?.state === "parked") {
    const since = parseTime(a.holder.since);
    wrap.append(h("span", {class:"st-idle","data-turn":"parked"}, since === null ? "parked" : ["parked ", ticking("idle",since)]));
  } else if (a.wait_reason && !a.waiting_on_job) {
    wrap.append(h("span", { class: "st-idle", "data-turn": "waiting", title: localWaitReason(a.wait_reason) ?? undefined }, "waiting"));
  } else if (a.holder) {
    const holder = a.holder;
    const since = parseTime(holder.since);
    const word = holder.state === "running" ? "running turn" : holder.state;
    wrap.append(h("span", { class: holder.state === "running" ? "st-turn" : "muted", "data-turn": holder.state === "running" ? "in_turn" : holder.state },
      since !== null && (holder.state === "running" || holder.state === "idle") ? [word + " ", ticking(holder.state === "running" ? "elapsed" : "idle", since)] : word));
  } else if (!r || !r.pinned || r.turn.state === "unknown") {
    wrap.append(h("span", { class: "muted", "data-turn": "unknown" }, "unobserved"));
  } else if (r.open_tool) {
    const since = parseTime(r.open_tool.since) ?? parseTime(r.turn.since);
    wrap.append(h("span", { class: "st-tool", "data-turn": "tool" }, `tool ${r.open_tool.name} `, since !== null ? ticking("elapsed", since) : "—"));
  } else if (r.turn.state === "in_turn") {
    const since = parseTime(r.turn.since);
    wrap.append(h("span", { class: "st-turn", "data-turn": "in_turn" }, since !== null ? ["in turn ", ticking("elapsed", since)] : "in turn"));
  } else {
    const since = parseTime(r.turn.since) ?? (a.external ? null : parseTime(r.last_line_at));
    const label = since !== null ? ["idle ", ticking("idle", since)] : a.external ? "idle" : "idle —";
    wrap.append(h("span", { class: "st-idle", "data-turn": "idle" }, label));
  }
  if (a.native && a.native.state !== "running") wrap.append(" ", h("span", { class: "amber", "data-native-state": a.native.state }, `session ${a.native.state}`));
  return wrap;
}

export function nativeId(a: AgentRow): string | null {
  return a.native?.native_id ?? null;
}

/** The store's session: "running · crew-native-lead.service · generation 3". */
export function sessionLabel(a: AgentRow): HTMLElement {
  if (a.external) return h("span", { "data-session": "external" }, "Headless · no terminal");
  const n = a.native;
  if (!n) return h("span", { class: "muted", "data-session": "none" }, "none");
  const cls = n.state === "running" ? "" : n.state === "ended" ? "muted" : "amber";
  return h(
    "span",
    { "data-session": n.state },
    h("span", { class: cls }, n.state),
    n.unit ? [h("span", { class: "muted" }, " · "), h("span", { class: "mono" }, n.unit)] : null,
    n.generation !== null && n.generation !== undefined ? [h("span", { class: "muted" }, " · generation "), h("span", { class: "mono" }, String(n.generation))] : null,
  );
}

/** `bypass` or `never` muted; anything else red with the expected value, so a wrong launch mode is loud. */
export function modeLabel(a: AgentRow): HTMLElement {
  const m = a.record?.pinned ? a.record.mode : null;
  if (!m) return h("span", { class: "muted", "data-mode": "unknown" }, "unknown");
  // `value` is the server's display string (Claude: the permission mode; Codex: "approval / sandbox"); `ok` decides.
  const short = m.value === "bypassPermissions" ? "bypass" : m.value;
  if (m.ok) return h("span", { class: "muted", "data-mode": "ok", title: m.value }, a.kind === "codex" ? "never" : a.kind === "claude" ? "bypass" : short);
  const expected = a.kind === "claude" ? "bypass" : a.kind === "codex" ? "never / danger-full-access" : a.kind === "agy" ? "always-proceed" : "bypass or never";
  return h("span", { class: "red", "data-mode": "wrong" }, `${short} (expected ${expected})`);
}

export function tokens(n: number | null | undefined): string {
  if (n === null || n === undefined) return "—";
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)}k`;
  return `${(n / 1_000_000).toFixed(2)}M`;
}

export function contextLabel(a: AgentRow): HTMLElement {
  const n = a.record?.pinned ? a.record.context_tokens : null;
  return h("span", { class: n === null || n === undefined ? "muted" : "", title: n === null || n === undefined ? "unknown" : `${n.toLocaleString("en-US")} input tokens` }, n === null || n === undefined ? "unknown" : tokens(n));
}

export function recordAge(a: AgentRow): Node {
  const ms = parseTime(a.record?.last_line_at);
  return ms === null ? h("span", { class: "muted" }, "—") : ticking("age", ms, "", "", "muted");
}

export function modelLabel(a: AgentRow): string {
  const m = a.model_state;
  const state = !m ? null
    : m.policy_error ? "policy refused"
    : m.switch_pending && m.policy_model ? `→ ${m.policy_model} ${m.applies === "next_generation" ? "next session" : "next turn"}`
    : m.switch_pending ? "→ default next turn"
    : m.failover ? "failover"
    : m.mode === "pin" ? "pinned"
    : null;
  return [a.model, a.kind === "codex" ? a.effort : null, state].filter(Boolean).join(" · ") || "—";
}

/** Notices the agent page shows above its stream when the record cannot be trusted or found. */
export function recordNotice(a: AgentRow): string | null {
  if (a.external && a.record?.lines === 0) return "Nothing yet. Output appears here as soon as the agent starts a turn.";
  if (!a.record) {
    const id = nativeId(a);
    if (id) return `No native record found for session ${id}.`;
    return "No native record found: no session is bound to this agent.";
  }
  if (!a.record.pinned) {
    return `Record version ${a.record.version ?? "(none)"} is not pinned. Showing raw lines; state, mode and context are unknown.`;
  }
  return null;
}

export function chip(text: string, cls = ""): HTMLElement {
  return h("span", { class: `chip ${cls}` }, text);
}

/** Text shown exactly as written, folded past `maxLines` with its line count. */
export function foldedText(text: string, maxLines: number, cls = "pre"): HTMLElement {
  const lines = (text.endsWith("\n") ? text.slice(0, -1) : text).split("\n");
  if (lines.length <= maxLines) return h("div", { class: cls }, text);
  const head = lines.slice(0, Math.min(8, maxLines)).join("\n");
  const box = h("div", { class: cls }, head);
  const btn = h("button", { class: "fold-btn", type: "button" }, `Show all ${lines.length} lines`);
  btn.addEventListener("click", () => {
    box.textContent = text;
    btn.remove();
  });
  return h("div", { class: "folded" }, box, btn);
}

export function nameColour(name: string): string {
  let hash = 0;
  for (const ch of name) hash = (hash * 31 + ch.codePointAt(0)!) >>> 0;
  return `c${hash % 8}`;
}
