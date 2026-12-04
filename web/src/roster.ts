// One row anatomy for every provider on the Agents page: native agents, ChatGPT streams, detached Codex/Gemini jobs
// and Gemini runs. Each row is name + provider mark, model, one of five visual states, parent, last activity, the
// task line and a details link only where the data has one.

import { h } from "./dom";
import { href } from "./nav";
import { parseTime } from "./time";
import type { AgentRow, GeminiRun, ProviderJob, StreamRow } from "./types";
import { agentState, contextLabel, modeLabel, modelLabel, reportsTo, roleLabel, ticking } from "./ui";

/** The honest visual states. A nonterminal record alone is never "active": that needs a literal active word. */
export type Visual = "active" | "waiting" | "done" | "failed" | "closed";

export const TERMINAL: ReadonlySet<Visual> = new Set<Visual>(["done", "failed", "closed"]);

/** Literal Core / job / Gemini state words → visual state. Unlisted words (admitted, unconfirmed, stopped, unknown, queued…) wait. */
const WORDS: Record<string, Visual> = {
  working: "active", running: "active", active: "active",
  done: "done", exited: "done",
  failed: "failed", deadline: "failed", interrupted: "failed",
  closed: "closed", canceled: "closed",
};

export function visualOf(state: string | null | undefined): Visual {
  return WORDS[state ?? ""] ?? "waiting";
}

export type Kind = "native" | "chatgpt" | "job" | "gemini" | "closed";

export interface RosterRow {
  kind: Kind;
  /** Stable unique identity (`agent_name`; a native name is its own). */
  id: string;
  name: string;
  provider: string | null;
  model: string | null;
  /** Native agents show a record-derived state element; everyone else shows the literal state word. */
  state: string | null;
  visual: Visual;
  parent: string | null;
  last: string | null;
  started: string | null;
  task: string | null;
  link: { href: string; label: string; external: boolean } | null;
  native?: AgentRow;
  gemini?: GeminiRun;
}

const httpsLink = (url: string | null | undefined): url is string => typeof url === "string" && /^https:\/\//.test(url);

export function nativeRow(a: AgentRow): RosterRow {
  const r = a.record;
  const active = !!r && r.pinned && (r.open_tool !== null || r.turn.state === "in_turn");
  return {
    kind: "native", id: a.name, name: a.name, provider: a.provider ?? a.kind, model: modelLabel(a), state: null,
    visual: active ? "active" : "waiting", parent: reportsTo(a), last: r?.last_line_at ?? a.last_activity ?? null,
    started: a.registry?.started ?? null, task: a.task ?? null,
    link: { href: href("agent", a.name, "stream"), label: "stream", external: false }, native: a,
  };
}

export function streamRow(s: StreamRow): RosterRow {
  return {
    kind: "chatgpt", id: s.name, name: s.name, provider: s.provider ?? "chatgpt", model: s.model, state: s.state, visual: visualOf(s.state),
    parent: s.parent, last: s.last_activity ?? (s.beat as string | null), started: s.started, task: s.task,
    link: httpsLink(s.url) ? { href: s.url, label: "conversation", external: true } : null,
  };
}

export function jobRow(j: ProviderJob): RosterRow {
  return {
    kind: "job", id: j.name, name: j.job_name || j.name, provider: j.provider, model: j.model, state: j.state, visual: visualOf(j.state),
    parent: j.parent, last: j.last_activity ?? j.started, started: j.started, task: j.task, link: null,
  };
}

export function geminiRow(g: GeminiRun): RosterRow {
  const owned = g.app === "gemini.google.com" && g.url && /^https:\/\/gemini\.google\.com\/app\/[A-Za-z0-9_-]{1,128}$/.test(g.url);
  return {
    kind: "gemini", id: g.name, name: g.run_name || g.name, provider: "gemini", model: gemModel(g), state: g.status, visual: visualOf(g.status),
    parent: g.parent, last: g.last_activity ?? g.at, started: g.started ?? g.at, task: g.task,
    link: owned ? { href: g.url as string, label: "turn", external: true } : null, gemini: g,
  };
}

export function closedRow(c: { name: string; closed: string }): RosterRow {
  return { kind: "closed", id: c.name, name: c.name, provider: null, model: null, state: "closed", visual: "closed", parent: null, last: c.closed, started: null, task: null, link: null };
}

// ---------------------------------------------------------------- tree

/** Tree order: lead, concierge, lead's other workers, each followed by what reports to it; other providers follow by recency. */
export function treeRows(rows: RosterRow[]): [RosterRow, number][] {
  const recent = (r: RosterRow) => parseTime(r.last) ?? parseTime(r.started) ?? 0;
  const ordered = [...rows].sort((a, b) => (a.name === "concierge" ? -1 : b.name === "concierge" ? 1 : 0) ||
    (a.kind === "native" ? 0 : 1) - (b.kind === "native" ? 0 : 1) ||
    (a.kind === "native" ? (a.started ?? "").localeCompare(b.started ?? "") : recent(b) - recent(a)) || a.name.localeCompare(b.name));
  const natives = new Set(rows.filter((r) => r.kind === "native").map((r) => r.name));
  const out: [RosterRow, number][] = [];
  const seen = new Set<string>();
  const visit = (a: RosterRow, depth: number) => {
    if (seen.has(a.id)) return;
    seen.add(a.id);
    out.push([a, depth]);
    if (a.kind === "native") for (const child of ordered) if (child.parent === a.name) visit(child, depth + 1);
  };
  for (const a of ordered) if (a.kind === "native" && a.name === "lead") visit(a, 0);
  // A native agent whose manager is not on the page is never hidden behind it.
  for (const a of ordered) if (a.kind === "native" && a.parent && !natives.has(a.parent)) visit(a, natives.has("lead") ? 1 : 0);
  for (const a of ordered) visit(a, 0); // other providers, then any cycle in registry metadata
  return out;
}

// ---------------------------------------------------------------- DOM

const MARKS: Record<string, string> = { claude: "C", "claude-api": "C", codex: "X", pi: "P", agy: "A", chatgpt: "GPT", gemini: "Gem" };

function mark(row: RosterRow): HTMLElement {
  const p = row.provider ?? "none";
  const text = MARKS[p] ?? "?";
  return h("span", { class: `kind kind-${p}`, title: p === "agy" ? "Antigravity" : row.provider ?? "unknown provider", "data-provider": p }, text);
}

function stateCell(row: RosterRow): HTMLElement {
  const word = row.native ? agentState(row.native) : h("span", { class: "state", "data-agent-state": "" }, row.state ?? "unknown");
  return h("span", { class: `col c-state v-${row.visual}`, role: "cell", "data-visual": row.visual }, h("span", { class: "vdot", "aria-hidden": "true" }), word);
}

const GEMINI_STAGES: Record<string, string> = {
  opening: "opening browser", prepare: "preparing prompt", dispatch: "sending prompt", response: "response",
  sign_in: "sign-in", consent: "consent", readback: "recovered answer",
};

export function rosterRow([row, depth]: [RosterRow, number]): HTMLElement {
  const a = row.native;
  const role = a ? roleLabel(a.name) : null;
  const last = parseTime(row.last);
  const extras: Node[] = [];
  if (a) {
    extras.push(h("span", { class: "x-chip" }, h("span", { class: "label-phone" }, "ctx "), contextLabel(a)));
    extras.push(h("span", { class: "x-chip" }, h("span", { class: "label-phone" }, "mode "), modeLabel(a)));
    if (a.mail && a.mail.unread > 0) extras.push(h("span", { class: "unread-count", title: `${a.mail.unread} unread of ${a.mail.total}` }, `${a.mail.unread} unread`));
  }
  const g = row.gemini;
  if (g?.stage && g.status === "working") extras.push(h("span", { class: "x-chip" }, GEMINI_STAGES[g.stage] ?? g.stage));
  const cells = [
    h("span", { class: "col c-name", role: "cell", title: role ?? undefined }, mark(row), h("span", { class: "aname" }, row.name),
      role ? h("span", { class: "arole", "data-role": "" }, role.split(" · ").at(-1)) : null),
    h("span", { class: "col c-model", role: "cell", title: row.model ?? undefined }, row.model ?? h("span", { class: "muted" }, "—")),
    stateCell(row),
    h("span", { class: "col c-parent", role: "cell" }, row.parent ? [h("span", { class: "label-phone" }, "reports to "), row.parent] : h("span", { class: "muted" }, "—")),
    h("span", { class: "col c-age", role: "cell" }, h("span", { class: "label-phone" }, "active "),
      last !== null ? ticking("age", last, "", "", "muted") : h("span", { class: "muted" }, "—")),
    h("span", { class: "col c-task", role: "cell", title: row.task ?? undefined }, row.task ? h("span", { class: "task-line", "data-task": "" }, row.task) : null, ...extras),
    h("span", { class: "col c-link", role: "cell" }, row.link && !a
      ? h("a", { href: row.link.href, ...(row.link.external ? { target: "_blank", rel: "noopener noreferrer" } : {}) }, row.link.label)
      : a ? h("span", { class: "muted" }, "›") : null),
  ];
  const attrs = { "data-roster": row.kind, "data-visual": row.visual, "data-depth": Math.min(depth, 4), role: "row", ...(a ? { "data-agent": a.name } : { "data-id": row.id }) };
  const extraAttrs = row.kind === "chatgpt" ? { "data-stream": row.name } : row.gemini ? { "data-gemini-run": row.gemini.id } : {};
  if (a) return h("a", { class: `arow rrow v-${row.visual}`, href: row.link!.href, ...attrs }, ...cells);
  const body = h("div", { class: `arow rrow v-${row.visual}`, ...attrs, ...extraAttrs }, ...cells);
  if (g && (g.prompt || g.excerpt)) {
    // The saved prompt and answer excerpt stay one disclosure away, same as before they joined the list.
    const snip = (label: string, text: string, field: string) => h("div", { class: "gemini-snippet" }, h("strong", null, label), h("p", { "data-gemini-field": field }, text));
    body.append(h("details", { class: "r-more" }, h("summary", null, "prompt and answer"),
      g.prompt ? snip(g.submitted ? "Prompt sent" : "Prompt preview", g.prompt, "prompt") : null,
      g.excerpt ? snip(g.status === "done" ? "Answer" : "Run detail", g.excerpt, "excerpt") : null));
  }
  return body;
}

const gemModel = (g: GeminiRun): string => [g.model, g.app === "aistudio.google.com" ? "AI Studio" : g.app === "gemini.google.com" ? "Web" : null].filter(Boolean).join(" · ") || "—";

export function rosterHead(): HTMLElement {
  return h("div", { class: "arow rrow ahead", role: "row" },
    ["Name", "Model", "State", "Reports to", "Active", "Task", "Details"].map((t, i) => h("span", { class: `col col${i}`, role: "columnheader" }, t)));
}
