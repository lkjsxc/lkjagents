// The shared tab bar: tabs the crew (lead, concierge) or the owner opened for the owner to look at, held by the
// server so every page shows the same row. The state comes from GET api/ui/tabs, then rides the page's one stream
// as the `ui_tabs` view; each delivery is the whole state. A delivery at or below what the page holds (by sequence,
// in LiveView, and by revision, here) is dropped, so a slow GET never undoes a newer event. A gap refetches.
//
// When the crew focuses a tab, the page goes to it, unless the owner is typing: then its chip only asks for a look.
// The owner may switch to or close any tab; those POST with actor "owner". The bar is the server's shared selection;
// the window manager's own tabs and layout stay this page's.

import { HttpError, LiveView } from "./api";
import { h, replace, svgIcon } from "./dom";
import { type SharedTab, type TabAction, type TabsCut, type TabsState, actTabs, getTabs, isImagePath, parseTabs, parseTarget } from "./files-api";
import type { Route } from "./nav";
import { jstWhen } from "./time";
import { nameColour } from "./ui";
import { isComposingText } from "./wm/composition";

let available = false;
let state: TabsState | null = null;
let live: LiveView<TabsState> | null = null;
let go: (route: Route) => void = () => undefined;
let inflight = 0; // owner actions on their way: their own echoes never move the page
let refetchTimer: number | null = null;
let refetchBackoff = 1000;
const waiting = new Set<string>(); // focused by the crew while the owner was typing
const fresh = new Set<string>(); // just arrived: the chip glows once
const changeListeners = new Set<() => void>();

const bar = h("nav", { class: "sharedtabs", "aria-label": "Shared tabs", hidden: true, "data-shared-tabs": "" });
const label = h("span", { class: "st-label", title: "Tabs the crew opened for you. Anyone in the crew sees the same row." }, svgIcon("share"), h("span", null, "Shared"));
const row = h("div", { class: "st-row", role: "list" });
const note = h("span", { class: "st-note", role: "status", "aria-live": "polite" });
bar.append(label, row, note);

export const sharedTabsBar = (): HTMLElement => bar;
/** Whether this server has Files and the shared tab bar (both come with the owner Post configuration). */
export const sharedTabsAvailable = (): boolean => available;
export const sharedTargetOpen = (target: string): boolean => Boolean(state?.tabs.some((t) => t.target === target));
export const onSharedTabsChange = (fn: () => void): (() => void) => (changeListeners.add(fn), () => changeListeners.delete(fn));
export const sharedTabsState = (): TabsState | null => state;

/** The route a target shows, or null for a target this page does not know. */
export function targetRoute(target: string): Route | null {
  const t = parseTarget(target);
  const params = new URLSearchParams();
  if (!t) return null;
  if (t.kind === "stream") return { page: "agent", parts: [t.agent, "stream"], params };
  if (t.kind === "file") return { page: "files", parts: [t.root, ...t.path.split("/")], params };
  if (t.kind === "post") return { page: "timeline", parts: [], params };
  return { page: t.kind, parts: [], params };
}

const actorName = (actor: string): string => (actor === "owner" ? "you" : actor);

/** The owner is writing something (a Post, a filter): a crew focus then waits for them instead of moving the page. */
function typingInComposer(): boolean {
  if (isComposingText()) return true;
  const el = document.activeElement;
  if (!(el instanceof HTMLElement)) return false;
  if (el instanceof HTMLTextAreaElement) return true;
  if (el instanceof HTMLInputElement) return ["text", "search", "url", "email", ""].includes(el.type) && el.value !== "";
  return el.isContentEditable;
}

/** Asks the server once whether it has the tab bar; joins the stream if it does. */
export async function startSharedTabs(opts: { navigate(route: Route): void }): Promise<boolean> {
  go = opts.navigate;
  let cut: TabsCut;
  try {
    cut = await getTabs();
  } catch {
    return false; // 404 without the owner configuration, or a read-only server: no bar, no Files
  }
  available = true;
  live = new LiveView<TabsState>("ui_tabs", null, {
    snapshot: (s) => apply(s.data, "remote"),
    patches: (batch) => {
      for (const p of batch) if (p.source === "ui_tabs") {
        const next = parseTabs(p.value);
        if (next) apply(next, "remote");
      }
    },
    gap: () => scheduleRefetch(0),
  });
  accept(cut);
  return true;
}

function accept(cut: TabsCut): void {
  live?.acceptSnapshot({ generation: cut.generation, seq: cut.seq, taken_at: "", view: "ui_tabs", name: null, sources: {}, data: cut.state });
}

function scheduleRefetch(ms: number): void {
  if (refetchTimer !== null) return;
  refetchTimer = window.setTimeout(async () => {
    refetchTimer = null;
    try {
      accept(await getTabs());
      refetchBackoff = 1000;
    } catch {
      scheduleRefetch(refetchBackoff);
      refetchBackoff = Math.min(refetchBackoff * 2, 15_000);
    }
  }, ms);
}

/** Takes a whole state if it is newer than the one held; moves the page when the crew moved the selection. */
function apply(next: TabsState, origin: "remote" | "own"): void {
  if (state && next.rev <= state.rev) return;
  const before = state;
  state = next;
  const known = new Set(before?.tabs.map((t) => t.id));
  for (const id of [...waiting]) if (!next.tabs.some((t) => t.id === id)) waiting.delete(id);
  if (before) for (const t of next.tabs) if (!known.has(t.id)) flash(t.id);
  const moved = Boolean(before) && next.activeTabId !== null && next.activeTabId !== before?.activeTabId;
  if (moved && origin === "remote" && inflight === 0) {
    const tab = next.tabs.find((t) => t.id === next.activeTabId)!;
    follow(tab, known.has(tab.id) ? "focused" : "opened");
  }
  render();
  for (const fn of changeListeners) fn();
}

function flash(id: string): void {
  fresh.add(id);
  window.setTimeout(() => { fresh.delete(id); bar.querySelector(`[data-shared-tab="${CSS.escape(id)}"]`)?.classList.remove("fresh"); }, 1600);
}

function follow(tab: SharedTab, verb: "opened" | "focused"): void {
  const route = targetRoute(tab.target);
  const who = actorName(tab.openedBy);
  if (!route) return;
  if (typingInComposer()) {
    waiting.add(tab.id);
    say(verb === "opened" ? `${who} opened ${tab.title}. Select it when you're ready.` : `${tab.title} is ready when you are.`);
    return;
  }
  waiting.delete(tab.id);
  go(route);
  if (verb === "opened" && tab.openedBy !== "owner") say(`${who} opened ${tab.title}`);
}

let noteTimer = 0;
function say(text: string, tone: "" | "amber" = ""): void {
  note.textContent = text;
  note.classList.toggle("amber", tone === "amber");
  note.classList.add("on");
  window.clearTimeout(noteTimer);
  noteTimer = window.setTimeout(() => note.classList.remove("on"), 4000);
}

async function act(action: TabAction): Promise<void> {
  inflight++;
  try {
    const cut = await actTabs(action);
    apply(cut.state, "own");
  } catch (err) {
    const status = err instanceof HttpError ? err.status : 0;
    say(status === 409 ? "The tab bar is full. Close a tab first."
      : status === 404 ? "That tab was closed a moment ago."
      : status === 403 ? "This page can't change the tab bar. Reload it and try again."
      : `Could not update the tab bar: ${(err as Error).message}`, "amber");
    scheduleRefetch(0);
    throw err;
  } finally {
    inflight--;
  }
}

/** The owner opens (or brings back) a shared tab for this target. */
export function openShared(target: string, title?: string): Promise<void> {
  return act({ action: "open", target, title, focus: true, actor: "owner" });
}

function select(tab: SharedTab): void {
  waiting.delete(tab.id);
  row.querySelector(`[data-shared-tab="${CSS.escape(tab.id)}"]`)?.classList.remove("waiting");
  const route = targetRoute(tab.target);
  if (route) go(route);
  if (state && state.activeTabId !== tab.id) {
    // Shown at once; the server's answer confirms or corrects it.
    for (const el of row.querySelectorAll<HTMLElement>(".st-tab")) el.classList.toggle("active", el.dataset.sharedTab === tab.id);
  }
  void act({ action: "focus", id: tab.id, actor: "owner" }).catch(() => undefined);
}

function closeTab(tab: SharedTab, el: HTMLElement): void {
  el.classList.add("closing");
  void act({ action: "close", id: tab.id, actor: "owner" }).catch(() => el.classList.remove("closing"));
}

function render(): void {
  const tabs = state?.tabs ?? [];
  bar.hidden = !available || tabs.length === 0;
  document.documentElement.classList.toggle("has-sharedtabs", !bar.hidden);
  replace(row, tabs.map((t) => chip(t)));
  const active = row.querySelector<HTMLElement>(".st-tab.active");
  active?.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "smooth" });
}

function iconFor(target: string): string {
  const t = parseTarget(target);
  if (!t) return "file";
  return t.kind === "stream" ? "stream" : t.kind === "file" ? (isImagePath(t.path) ? "image" : /\.(md|markdown)$/i.test(t.path) ? "doc" : "file") : t.kind === "post" ? "timeline" : t.kind;
}

function chip(t: SharedTab): HTMLElement {
  const on = state?.activeTabId === t.id;
  const route = targetRoute(t.target);
  const who = actorName(t.openedBy);
  const when = t.openedAtMs ? ` at ${jstWhen(t.openedAtMs)}` : "";
  const main = h("button", {
    type: "button", class: "st-main", "aria-current": on ? "true" : null, disabled: !route,
    title: `${t.title}\n${route ? "" : "This page can't show this tab. "}Opened by ${who}${when}`,
  }, svgIcon(iconFor(t.target)), h("span", { class: "st-title" }, t.title),
    h("span", { class: "st-by", "data-actor": t.openedBy }, h("span", { class: `st-dot ${t.openedBy === "owner" ? "" : nameColour(t.openedBy)}`, "aria-hidden": "true" }), who));
  const close = h("button", { type: "button", class: "st-close", "aria-label": `Close ${t.title}`, title: "Close for everyone" }, svgIcon("close"));
  const el = h("div", {
    class: `st-tab${on ? " active" : ""}${waiting.has(t.id) ? " waiting" : ""}${fresh.has(t.id) ? " fresh" : ""}`,
    role: "listitem", "data-shared-tab": t.id, "data-target": t.target,
  }, main, close);
  main.addEventListener("click", () => select(t));
  close.addEventListener("click", () => closeTab(t, el));
  el.addEventListener("auxclick", (e) => { if (e.button === 1) { e.preventDefault(); closeTab(t, el); } });
  main.addEventListener("keydown", (e) => {
    if (e.key === "Delete" || e.key === "Backspace") { e.preventDefault(); closeTab(t, el); }
    else if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
      const sib = (e.key === "ArrowRight" ? el.nextElementSibling : el.previousElementSibling)?.querySelector<HTMLElement>(".st-main");
      if (sib) { e.preventDefault(); sib.focus(); }
    }
  });
  return el;
}

// Test hook: the DOM gate reads what the bar holds without scraping it.
declare global { interface Window { __crewSharedTabs?: () => TabsState | null } }
window.__crewSharedTabs = () => state;
