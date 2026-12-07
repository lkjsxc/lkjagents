// One agent: header facts from its row, its spawn assignment and done report verbatim, and its tabs.
// A headless agent (Lead on Antigravity, Concierge on Claude) has no terminal, so it has no Screen tab.

import { fetchItem } from "../api";
import { h, replace } from "../dom";
import { href, type PageContext, type PageHandle } from "../nav";
import { localTimestamp, parseTime } from "../time";
import type { AgentRow, Source, Text } from "../types";
import { Scope, SourceLine, agentState, contextLabel, kindMark, modeLabel, modelLabel, nativeId, recordAge, recordNotice, reportsTo, roleLabel, sessionLabel } from "../ui";
import { mountMailbox } from "./mailbox";
import { mountScreen } from "./screen";
import { AgentStream } from "./stream";

const TABS = [
  { id: "stream", label: "Stream" },
  { id: "screen", label: "Screen" },
  { id: "mail", label: "Mail" },
] as const;

export function mountAgent(ctx: PageContext): PageHandle {
  const name = ctx.route.parts[0] ?? "";
  ctx.setTitle(name);
  const scope = ctx.scope;

  const title = h("h1", { class: "agent-name" }, name);
  const state = h("span", { class: "agent-state" });
  const facts = h("dl", { class: "facts", "data-facts": "" });
  const assignment = h("details", { class: "fold verbatim", hidden: true, "data-assignment": "" });
  const done = h("details", { class: "fold verbatim", hidden: true, "data-done-report": "" });
  const sources = new SourceLine(scope);
  const brief = h("div", { class: "agent-brief" });
  // The facts fold away so the stream keeps its tile; the brief line above them stays.
  const more = h("details", { class: "agent-more" }, h("summary", null, "Details"), facts, assignment, done);
  const head = h("div", { class: "agent-head" }, h("div", { class: "agent-title" }, h("span", { class: "kind-slot" }), title, state), brief, more, sources.el);

  const tabButtons = new Map<string, HTMLAnchorElement>();
  const tabbar = h(
    "div",
    { class: "tabs", role: "tablist" },
    TABS.map((t) => {
      const a = h("a", { href: href("agent", name, t.id), role: "tab", "data-tab": t.id }, t.label);
      tabButtons.set(t.id, a);
      return a;
    }),
  );
  const streamPanel = h("div", { class: "panel panel-stream", "data-panel": "stream" });
  const otherPanel = h("div", { class: "panel panel-other", "data-keep-scroll": "" });
  replace(ctx.main, h("section", { class: "agent-page" }, head, tabbar, streamPanel, otherPanel));

  let row: AgentRow | null = null;
  let current = "";
  const renderHead = () => {
    if (!row) return;
    head.querySelector(".kind-slot")!.replaceChildren(kindMark(row.kind));
    replace(state, agentState(row));
    const fact = (k: string, v: Node | string) => [h("dt", null, k), h("dd", null, v)];
    const startedMs = parseTime(row.external ? row.holder?.started : (row.started ?? row.registry?.started));
    const seatStartedMs = !row.external ? parseTime(row.seat_started) : null;
    const stamp = (ms: number, kind: string) => h("span", { class: "mono", "data-started": kind, title: new Date(ms).toISOString() }, localTimestamp(ms));
    replace(
      facts,
      fact("model", modelLabel(row)),
      fact("reports to", ((boss) => boss ? h("a", { href: href("agent", boss, "stream") }, boss) : "—")(reportsTo(row))),
      startedMs !== null && seatStartedMs !== null ? fact("This instance started", stamp(startedMs, "instance")) : startedMs !== null ? fact("Started", stamp(startedMs, "instance")) : null,
      seatStartedMs !== null ? fact("Seat started", stamp(seatStartedMs, "seat")) : null,
      row.cwd ? fact("cwd", h("span", { class: "mono" }, row.cwd)) : null,
      !row.external ? fact("native id", h("span", { class: "mono" }, nativeId(row) ?? "—")) : null,
      row.record?.pinned && row.record.mode ? fact("mode", modeLabel(row)) : null,
      row.record?.pinned && row.record.context_tokens != null ? fact("context", contextLabel(row)) : null,
      fact("session", sessionLabel(row)),
      fact("record", row.record ? h("span", null, h("span", { class: "mono", title: row.record.file }, row.record.file.split("/").pop() ?? row.record.file), " · ", recordAge(row)) : h("span", { class: "muted" }, "none")),
      fact("mail", row.mail ? `${row.mail.unread} unread of ${row.mail.total}` : "—"),
    );
    const dot = () => h("span", { class: "muted" }, " · ");
    const known = row.record?.pinned && row.record.context_tokens !== null && row.record.context_tokens !== undefined;
    const role = roleLabel(row.name);
    replace(brief,
      role ? [h("span", { "data-role": "" }, role), dot()] : null,
      row.external ? [h("span", { "data-headless": "" }, "Headless"), dot()] : null,
      row.model ? [h("span", { "data-brief-model": "" }, modelLabel(row)), dot()] : null,
      row.record?.pinned && row.record.mode ? modeLabel(row) : null,
      known ? [h("span", { class: "muted" }, " · ctx "), contextLabel(row)] : null,
      row.mail ? [dot(), `${row.mail.unread} unread`] : row.external ? null : [dot(), "no mailbox"]);
    const screen = tabButtons.get("screen")!;
    if (screen.hidden !== row.external) {
      screen.hidden = row.external;
      if (row.external && current === "screen") showTab("stream");
    }
    stream.setNotice(recordNotice(row));
  };

  const stream = new AgentStream(name, scope, {
    agent: (r) => {
      // A roster patch carries public labels. Keep detail-only facts from this
      // instance's own snapshot until the next full snapshot or generation.
      const sameInstance = row && row.native?.native_id === r.native?.native_id;
      if (sameInstance && !("cwd" in r)) r = { ...r, cwd: row?.cwd };
      row = r;
      renderHead();
    },
    meta: (task, report) => {
      verbatim(assignment, "Assignment (as given at spawn)", task, name, "assignment");
      verbatim(done, "Done report (as sent with crew done)", report, name, "done_report");
    },
    sources: (s) => {
      sources.set(s);
      renderHead();
    },
    source: (id, s: Source) => sources.update(id, s),
    missing: (err) => {
      if (err.message.includes("404") || err.message.includes("unknown name")) {
        replace(ctx.main, h("section", { class: "page" }, h("p", { class: "notice" }, `No agent named ${name} in the current set.`), h("a", { href: href("agents") }, "Back to Agents")));
      }
    },
  });
  streamPanel.appendChild(stream.el);

  let tabScope: Scope | null = null;
  function showTab(tab: string): void {
    const id = TABS.some((t) => t.id === tab) && !(tab === "screen" && row?.external) ? tab : "stream";
    current = id;
    for (const [k, a] of tabButtons) {
      a.classList.toggle("active", k === id);
      a.setAttribute("aria-selected", String(k === id));
    }
    tabScope?.dispose();
    tabScope = null;
    streamPanel.hidden = id !== "stream";
    otherPanel.hidden = id === "stream";
    replace(otherPanel);
    if (id === "screen") {
      tabScope = scope.child();
      mountScreen(otherPanel, name, tabScope, ctx.visible);
    } else if (id === "mail") {
      tabScope = scope.child();
      mountMailbox(otherPanel, name, tabScope);
    } else {
      stream.scrollToEnd();
    }
  }
  scope.add(() => tabScope?.dispose());
  showTab(ctx.route.parts[1] ?? "stream");

  return {
    update(route) {
      if (route.page !== "agent" || route.parts[0] !== name) return false;
      showTab(route.parts[1] ?? "stream");
      return true;
    },
  };
}

function verbatim(el: HTMLDetailsElement, label: string, value: Text | null, name: string, key: string): void {
  el.hidden = value === null || value === undefined;
  if (!value) return;
  const prefixKB = Math.ceil(new TextEncoder().encode(value.text).length / 1024);
  const summary = value.truncated ? `${label} · first ${prefixKB} KB of ${Math.ceil(value.bytes / 1024)} KB` : label;
  const all = h("button", { type: "button", class: "btn" }, "Show all");
  replace(el, h("summary", null, summary), h("div", { class: "pre" }, value.text), value.truncated ? all : null);
  all.addEventListener("click", async () => {
    all.disabled = true;
    try {
      const full = await fetchItem<Text>("agent", name, key);
      if (all.isConnected) verbatim(el, label, full, name, key);
    } catch (err) {
      all.textContent = `Could not load: ${(err as Error).message}. Retry`;
    } finally {
      all.disabled = false;
    }
  });
}
