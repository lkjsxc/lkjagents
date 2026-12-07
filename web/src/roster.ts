// One row anatomy for every provider on the Agents page: native agents, ChatGPT streams, detached Codex/Gemini jobs
// and Gemini runs. Each row is name + provider mark, model, one of five visual states, parent, last activity, the
// task line and a details link only where the data has one.

import { h } from "./dom";
import { href } from "./nav";
import { compactDuration, localTimestamp, localWaitReason, parseTime } from "./time";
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
  closed: "closed", canceled: "closed", retired: "closed", stopped: "closed",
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
  route: string | null;
  reason: string | null;
  ended: string | null;
  model: string | null;
  /** Native agents show a record-derived state element; everyone else shows the literal state word. */
  state: string | null;
  visual: Visual;
  parent: string | null;
  last: string | null;
  started: string | null;
  waitStarted: string | null;
  task: string | null;
  link: { href: string; label: string; external: boolean } | null;
  native?: AgentRow;
  gemini?: GeminiRun;
}

/** Failed rows with no trustworthy timestamp stay visible; blocked rows are never history. */
export function isHistory(row: RosterRow, now = Date.now()): boolean {
  if (row.visual === "failed") {
    const ended = parseTime(row.ended) ?? parseTime(row.last);
    return ended !== null && now - ended >= 86_400_000;
  }
  return TERMINAL.has(row.visual);
}

const ROUTES: Record<string, string> = { agy: "Antigravity", claude: "Claude", "claude-api": "Claude API", codex: "Codex", chatgpt: "ChatGPT", pi: "Pi" };
const routeOf = (provider: string | null | undefined): string | null => provider ? ROUTES[provider] ?? provider : null;
const reasonOf = (state: string | null | undefined): string | null =>
  state === "unconfirmed" ? "delivery unconfirmed" : state === "admitted" || state === "queued" || state === "starting" ? "waiting for delivery" : state === "blocked" ? "blocked, cause not reported" : state === "waiting" ? "waiting, cause not reported" : state === "unknown" ? "activity unobserved" : null;

const delegationReason = (count: number | undefined): string | null =>
  count && count > 0 ? String(count) + " active detached job" + (count === 1 ? "" : "s") : null;

const httpsLink = (url: string | null | undefined): url is string => typeof url === "string" && /^https:\/\//.test(url);

export function nativeRow(a: AgentRow): RosterRow {
  const r = a.record;
  const active = !a.wait_reason && (a.holder ? a.holder.state === "running" : !!r && r.pinned && (r.open_tool !== null || r.turn.state === "in_turn"));
  const admitted = !a.external && a.registry?.status === "admitted";
  const observedStart = a.external ? (a.holder?.started ?? null) : (a.started ?? a.registry?.started ?? null);
  return {
    kind: "native", id: a.name, name: a.name, provider: a.provider ?? a.kind, route: routeOf(a.provider ?? a.kind), reason: localWaitReason(a.wait_reason) ?? delegationReason(a.active_detached_jobs), ended: a.registry?.closed ?? null, model: modelLabel(a), state: null,
    visual: active ? "active" : "waiting", parent: reportsTo(a), last: a.holder?.heartbeat ?? r?.last_line_at ?? a.last_activity ?? null,
    started: admitted ? null : observedStart, waitStarted: admitted ? observedStart : null, task: a.task ?? null,
    link: { href: href("agent", a.name, "stream"), label: "stream", external: false }, native: a,
  };
}

export function streamRow(s: StreamRow): RosterRow {
  const queued = s.state === "admitted" || s.state === "queued" || s.state === "unconfirmed";
  return {
    kind: "chatgpt", id: s.name, name: s.name, provider: s.provider ?? "chatgpt", route: routeOf(s.provider ?? "chatgpt"), reason: localWaitReason(s.wait_reason) ?? reasonOf(s.state) ?? delegationReason(s.active_detached_jobs), ended: s.closed ?? null, model: s.model, state: s.wait_reason && visualOf(s.state) === "active" ? "waiting" : s.state, visual: s.wait_reason && visualOf(s.state) === "active" ? "waiting" : visualOf(s.state),
    parent: s.parent, last: s.last_activity ?? (s.beat as string | null), started: queued ? null : s.started, waitStarted: queued ? (s.wait_started ?? null) : null, task: s.task,
    link: httpsLink(s.url) ? { href: s.url, label: "conversation", external: true } : null,
  };
}

export function jobRow(j: ProviderJob): RosterRow {
  const queued = j.state === "queued" || j.state === "starting";
  const progress = j.exit_code != null ? `exit ${j.exit_code}` : j.output_bytes != null ? `${j.output_bytes.toLocaleString()} bytes of output` : null;
  return {
    kind: "job", id: j.name, name: j.job_name || j.name, provider: j.provider, route: j.route ?? routeOf(j.provider),
    reason: localWaitReason(j.wait_reason) ?? reasonOf(j.state), ended: j.finished_at ?? null, model: j.model,
    state: j.state === "unknown" ? "outcome unknown" : j.state, visual: j.state === "unknown" ? "closed" : visualOf(j.state),
    parent: j.parent, last: j.last_activity ?? null, started: queued ? null : j.started, waitStarted: j.wait_started ?? null,
    task: [j.task, progress].filter(Boolean).join(" · "), link: null,
  };
}

export function geminiRow(g: GeminiRun): RosterRow {
  const owned = g.app === "gemini.google.com" && g.url && /^https:\/\/gemini\.google\.com\/app\/[A-Za-z0-9_-]{1,128}$/.test(g.url);
  const waiting = g.status === "working" && !g.submitted;
  const start = g.started ?? g.at;
  // gemini.rs falls back last_activity to run.at when no completion timestamp exists; do not invent "ran 0s".
  const ended = g.last_activity && g.last_activity !== start ? g.last_activity : null;
  return {
    kind: "gemini", id: g.name, name: g.run_name || g.name, provider: "gemini", route: g.app === "aistudio.google.com" ? "AI Studio" : g.app === "gemini.google.com" ? "Gemini Web" : "Gemini", reason: waiting ? (GEMINI_STAGES[g.stage ?? ""] ?? "waiting for delivery") : localWaitReason(g.wait_reason), ended, model: g.model, state: waiting ? "waiting" : g.status, visual: waiting ? "waiting" : visualOf(g.status),
    parent: g.parent, last: g.last_activity ?? g.at, started: g.submitted ? start : null, waitStarted: waiting ? start : null, task: g.task,
    link: owned ? { href: g.url as string, label: "turn", external: true } : null, gemini: g,
  };
}

export function closedRow(c: { name: string; started?: string | null; closed: string; state?: string }): RosterRow {
  return { kind: "closed", id: c.name, name: c.name, provider: null, route: null, reason: null, ended: c.closed, model: null, state: c.state ?? "closed", visual: visualOf(c.state ?? "closed"), parent: null, last: c.closed, started: c.started ?? null, waitStarted: null, task: null, link: null };
}

// ---------------------------------------------------------------- tree

/** Tree order: lead, concierge, lead's other workers, each followed by what reports to it; other providers follow by recency. */
export function treeRows(rows: RosterRow[]): [RosterRow, number][] {
  const recent = (r: RosterRow) => parseTime(r.last) ?? parseTime(r.started) ?? parseTime(r.waitStarted) ?? 0;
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

const MARKS: Record<string, string> = { shell: "sh", claude: "C", "claude-api": "C", codex: "X", pi: "P", agy: "A", chatgpt: "GPT", gemini: "Gem" };

function mark(row: RosterRow): HTMLElement {
  const p = row.provider ?? "none";
  const text = MARKS[p] ?? "?";
  return h("span", { class: `kind kind-${p}`, title: row.route ?? "provider not reported", "data-provider": p }, text);
}

function stateCell(row: RosterRow): HTMLElement {
  const word = row.native ? agentState(row.native) : h("span", { class: "state", "data-agent-state": "" }, row.state === "unknown" || !row.state ? "unobserved" : row.state);
  return h("span", { class: `col c-state v-${row.visual}`, role: "cell", "data-visual": row.visual }, h("span", { class: "vdot", "aria-hidden": "true" }), word);
}

const GEMINI_STAGES: Record<string, string> = {
  opening: "opening browser", prepare: "preparing prompt", dispatch: "sending prompt", response: "response",
  sign_in: "sign-in", consent: "consent", readback: "recovered answer",
};

type RunSpec =
  | { mode: "running"; from: number; title: string }
  | { mode: "waiting"; from: number; title: string }
  | { mode: "ran"; ms: number; title: string };

function runSpec(row: RosterRow): RunSpec | null {
  const start = parseTime(row.started);
  const wait = parseTime(row.waitStarted);
  const end = parseTime(row.ended);
  if (TERMINAL.has(row.visual)) {
    if (start !== null && end !== null && end >= start) {
      return {
        mode: "ran",
        ms: end - start,
        title: `Started ${localTimestamp(start)} · Ended ${localTimestamp(end)}`,
      };
    }
    return null;
  }
  if (wait !== null) {
    return { mode: "waiting", from: wait, title: `Waiting since ${localTimestamp(wait)}` };
  }
  if (start !== null) {
    return { mode: "running", from: start, title: `Started ${localTimestamp(start)}` };
  }
  return null;
}

function runContent(spec: RunSpec | null): Node | null {
  if (!spec) return null;
  if (spec.mode === "ran") {
    return h("span", { class: "run-val run-fixed", "data-run-state": "ran" }, `ran ${compactDuration(spec.ms)}`);
  }
  if (spec.mode === "waiting") {
    return ticking("duration", spec.from, "waiting ", "", "run-val run-waiting");
  }
  return ticking("duration", spec.from, "", "", "run-val");
}

export function rosterRow([row, depth]: [RosterRow, number]): HTMLElement {
  const a = row.native;
  const role = a ? roleLabel(a.name) : null;
  const last = parseTime(row.last);
  const run = runSpec(row);
  const extras: Node[] = [];
  if (a) {
    if (a.record?.pinned && a.record.context_tokens != null) extras.push(h("span", { class: "x-chip" }, h("span", { class: "label-phone" }, "ctx "), contextLabel(a)));
    if (a.record?.pinned && a.record.mode) extras.push(h("span", { class: "x-chip" }, h("span", { class: "label-phone" }, "mode "), modeLabel(a)));
    if (a.mail && a.mail.unread > 0) extras.push(h("span", { class: "unread-count", title: `${a.mail.unread} unread of ${a.mail.total}` }, `${a.mail.unread} unread`));
  }
  const g = row.gemini;
  if (g?.stage && g.status === "working" && g.submitted) extras.push(h("span", { class: "x-chip" }, GEMINI_STAGES[g.stage] ?? g.stage));
  const cells = [
    h("span", { class: "col c-name", role: "cell", title: role ? row.name + " · " + role : row.name, "aria-label": role ? row.name + " · " + role : row.name },
      h("span", { class: "name-id" }, mark(row), h("span", { class: "aname" }, row.name)),
      run ? h("span", { class: "run-inline", "data-running": run.mode, title: run.title }, runContent(run)) : null,
      role ? h("span", { class: "arole", "data-role": "" }, role.split(" · ").at(-1)) : null),
    h("span", { class: "col c-run", role: "cell", "data-running": run?.mode ?? "", title: run?.title ?? null }, runContent(run)),
    h("span", { class: "col c-model", role: "cell", title: [row.route, row.model].filter(Boolean).join(" · ") }, row.route ? h("span", { class: "provider-route" }, row.route) : null, row.model ? (row.route ? " · " + row.model : row.model) : !row.route ? h("span", { class: "muted" }, "—") : null),
    stateCell(row),
    h("span", { class: "col c-parent", role: "cell" }, row.parent ? [h("span", { class: "label-phone" }, "reports to "), row.parent] : h("span", { class: "muted" }, "—")),
    h("span", { class: "col c-age", role: "cell" }, h("span", { class: "label-phone" }, "last active "),
      last !== null ? ticking("age", last, "", "", "muted") : h("span", { class: "muted" }, "—")),
    h("span", { class: "col c-task", role: "cell", title: [row.reason, row.task].filter(Boolean).join(" · ") }, row.reason ? h("span", { class: "wait-reason", "data-wait-reason": "" }, row.reason) : null, row.task ? h("span", { class: "task-line", "data-task": "" }, row.task) : null, ...extras),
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


export function rosterHead(): HTMLElement {
  return h("div", { class: "arow rrow ahead", role: "row" },
    ["Name", "Running", "Model", "State", "Reports to", "Last active", "Task", "Details"].map((t, i) => h("span", { class: `col col${i}`, role: "columnheader" }, t)));
}
