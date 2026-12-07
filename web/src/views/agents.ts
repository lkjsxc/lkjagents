// Agents: one list for every provider (native agents, ChatGPT streams, detached jobs, Gemini runs), one row anatomy
// (roster.ts). Live rows first; finished ones fold into History below, paged with the server's cursors. A native row
// opens the agent's tab; watching several agents side by side is the window manager's tiles.

import { LiveView, getJson } from "../api";
import { ownerPostAvailable } from "../capabilities";
import { h, replace } from "../dom";
import { href, type PageContext } from "../nav";
import { isHistory, closedRow, geminiRow, jobRow, nativeRow, rosterHead, rosterRow, streamRow, treeRows, type RosterRow } from "../roster";
import { parseTime } from "../time";
import type { AgentRow, AgentsData, ProviderJob, RosterList, Snapshot, Source, StreamRow } from "../types";
import { type Scope, SourceLine } from "../ui";
import { watchGemini } from "./gemini";

export function mountAgents(ctx: PageContext): void {
  ctx.setTitle("Agents");
  const body = h("div", { class: "agents-body" });
  replace(ctx.main, h("section", { class: "page agents-page" }, body));
  mountList(body, ctx.scope);
}

type Closed = { name: string; started?: string | null; closed: string; state?: string };
const LISTS: RosterList[] = ["agents", "streams", "jobs", "closed_recent"];

function mountList(body: HTMLElement, scope: Scope): void {
  const sources = new SourceLine(scope);
  const table = h("div", { class: "atable", role: "table", "aria-label": "Agents" });
  const history = h("div", { class: "closed", "data-history": "" });
  // The owner floats around the crew rather than sitting above lead as a node.
  const owner = h("div", { class: "owner-float", "data-owner": "" }, h("span", { class: "owner-pill" }, "owner"),
    h("span", { class: "muted" }, "talks with the crew in ", ownerPostAvailable() ? h("a", { href: href("timeline") }, "Chat") : "Chat"));

  const agents = new Map<string, AgentRow>();
  const streamRows = new Map<string, StreamRow>();
  const jobs = new Map<string, ProviderJob>();
  const closedRows = new Map<string, Closed>();
  let before: Partial<Record<RosterList, string | null>> = {};
  let paging = false;
  let pageError: string | null = null;
  let queued = false;
  let query = "";
  const search = h("input", { type: "search", class: "roster-search", placeholder: "Search agents and history", "aria-label": "Search agents and history" });
  search.addEventListener("input", () => { query = search.value.trim().toLowerCase(); render(); if (query && olderAvailable() && !paging) void older(); });

  const gemini = watchGemini(scope, sources, () => queue());
  replace(body, sources.el, owner, search, table, history);

  const maps: Record<RosterList, Map<string, unknown>> = { agents, streams: streamRows, jobs, closed_recent: closedRows };
  const olderAvailable = () => LISTS.some((l) => (before[l] ?? null) !== null) || gemini.more();

  async function older(): Promise<void> {
    if (paging) return;
    paging = true;
    pageError = null;
    render();
    try {
      for (const list of LISTS) {
        const cursor = before[list] ?? null;
        if (cursor === null) continue;
        // Merge by name and stop on a null cursor; a short page never means the list is exhausted.
        const page = await getJson<Snapshot<AgentsData>>("api/page", { view: "agents", before: cursor, limit: 200 });
        for (const row of (page.data[list] as { name: string }[] | undefined) ?? []) maps[list].set(row.name, row);
        before[list] = page.data.before?.[list] ?? null;
      }
      if (gemini.more()) await gemini.older();
    } catch {
      pageError = "Could not load older agents.";
    } finally {
      paging = false;
      render();
      if (query && !pageError && olderAvailable()) window.setTimeout(() => { if (query && !paging) void older(); }, 0);
    }
  }

  const render = () => {
    queued = false;
    const all: RosterRow[] = [
      ...[...agents.values()].map(nativeRow),
      ...[...streamRows.values()].map(streamRow),
      ...[...jobs.values()].map(jobRow),
      ...gemini.runs().map(geminiRow),
    ];
    // A closed name that is still a live row stays a live row.
    const known = new Set(all.map((r) => r.id));
    for (const c of closedRows.values()) if (!known.has(c.name)) all.push(closedRow(c));
    const matches = (r: RosterRow) => !query || [r.name, r.route, r.model, r.state, r.reason, r.task, r.parent].some((x) => x?.toLowerCase().includes(query));
    const live = all.filter((r) => !isHistory(r) && matches(r));
    const finished = all.filter((r) => isHistory(r) && matches(r))
      .sort((a, b) => (parseTime(b.last) ?? 0) - (parseTime(a.last) ?? 0) || a.name.localeCompare(b.name));

    const rows = treeRows(live);
    replace(table, rosterHead(), rows.map(rosterRow));
    if (rows.length === 0) {
      const reg = sources.get("registry");
      const healthy = !reg || reg.state === "ok" || reg.state === "stale";
      table.appendChild(
        h("p", { class: "empty", "data-empty": "agents" }, query ? "No matching live agents." : healthy ? "No live agents. The store has no running sessions." : "Agents cannot be listed until the sources above recover."),
      );
    }

    const wasOpen = !!query || (history.querySelector("details")?.open ?? false);
    const error = pageError ?? gemini.error();
    replace(
      history,
      finished.length || olderAvailable()
        ? h("details", { class: "fold", open: wasOpen },
            h("summary", null, `History (${finished.length}${olderAvailable() ? "+" : ""})`),
            h("div", { class: "atable", role: "table", "aria-label": "Finished agents" }, finished.map((r) => rosterRow([r, 0]))),
            olderAvailable() ? h("div", { class: "gemini-controls" }, h("button", { type: "button", class: "btn", disabled: paging || gemini.loading(), onclick: () => void older() }, "Older")) : null,
            error ? h("p", { class: "muted", role: "status" }, error) : null)
        : error ? h("p", { class: "muted", role: "status" }, error) : null,
    );
  };
  const queue = () => {
    if (queued) return;
    queued = true;
    window.setTimeout(render, 0);
  };

  const live = new LiveView<AgentsData>("agents", null, {
    snapshot: (s: Snapshot<AgentsData>) => {
      // The Gemini source arrives on its own subscription; a fresh agents snapshot must not drop it.
      const geminiSource = sources.get("gemini");
      sources.set(geminiSource ? { ...s.sources, gemini: geminiSource } : s.sources);
      for (const m of Object.values(maps)) m.clear();
      for (const a of s.data.agents) agents.set(a.name, a);
      for (const r of s.data.streams) streamRows.set(r.name, r);
      for (const j of s.data.jobs ?? []) jobs.set(j.name, j);
      for (const c of s.data.closed_recent) closedRows.set(c.name, c);
      before = { ...(s.data.before ?? {}) };
      pageError = null;
      render();
      if (query && olderAvailable() && !paging) void older();
    },
    patches: (batch) => {
      for (const p of batch) {
        const map = (maps as Record<string, Map<string, unknown> | undefined>)[p.source] ?? null;
        if (p.op === "status") sources.update(p.key, p.value as Source);
        else if (map && p.op === "remove") map.delete(p.key);
        else if (map && (p.op === "upsert" || p.op === "append")) map.set(p.key, p.value);
      }
      queue();
    },
    gap: () => scope.gap(),
  }).start();
  scope.add(() => live.stop());
}
