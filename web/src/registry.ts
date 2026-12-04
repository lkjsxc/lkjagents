// The kinds a tab can be. A tab id is its kind, or `kind~arg`: `agent~lead` for an agent, `feed~2` for a second
// feed. Each kind mounts one of the views in views/ into a tab, with its own scope, so closing the tab closes its
// stream subscriptions and timers.

import type { PageContext, PageHandle, Route } from "./nav";
import { Scope } from "./ui";
import { mountAgent } from "./views/agent";
import { mountAgents } from "./views/agents";
import { mountBoard } from "./views/board";
import { mountFeed } from "./views/feed";
import { mountFiles } from "./views/files";
import { mountLedger } from "./views/ledger";
import { mountMail } from "./views/mail";
import { mountMore } from "./views/more";
import { mountPost } from "./views/post";
import { mountQueues } from "./views/queues";
import { mountTimeline } from "./views/timeline";
import { mountTimers } from "./views/timers";
import type { MenuItem } from "./wm/menus";
import type { Signal } from "./wm/signal";

export type OpenOpts = { split?: boolean; background?: boolean; from?: HTMLElement };
export type ViewEnv = {
  readonly instance: string;
  readonly tab: string;
  readonly route: Route;
  setTitle(title: string): void;
  setRoute(route: Route): void;
  readonly visible: Signal<boolean>;
  /** A stream of this tab lost its place: its bar shows "Missed updates while away.". */
  gap(): void;
  open(kind: string, state?: object, opts?: OpenOpts): void;
  close(): void;
  menu(items: () => readonly MenuItem[]): void;
};
export type MountedView = { dispose(): void; update(route: Route): boolean; reload?(): void };
export type ViewDef = {
  readonly title: string;
  readonly hint: string;
  mount(el: HTMLElement, env: ViewEnv): MountedView;
};

const page =
  (mount: (ctx: PageContext) => PageHandle | void) =>
  (el: HTMLElement, env: ViewEnv): MountedView => {
    const scope = new Scope(env.gap);
    const handle = mount({ main: el, scope, route: env.route, setTitle: env.setTitle, setRoute: env.setRoute, visible: env.visible });
    return { dispose: () => scope.dispose(), update: (route) => handle?.update?.(route) ?? false };
  };

export const VIEWS: Record<string, ViewDef> = {
  agents: { title: "Agents", hint: "Live agents, ChatGPT streams, Gemini runs", mount: page(mountAgents) },
  agent: { title: "Agent", hint: "One agent: stream, screen and mail", mount: page(mountAgent) },
  feed: { title: "Feed", hint: "Every message, spawn, timer and close", mount: page((ctx) => mountFeed(ctx)) },
  board: { title: "Board", hint: "Capacity, Codex pace, storage, timers, HOLD", mount: page(mountBoard) },
  mail: { title: "Mail", hint: "Mailboxes and their messages", mount: page(mountMail) },
  files: { title: "Files", hint: "Reports and tmp, read-only", mount: page(mountFiles) },
  ledger: { title: "Ledger", hint: "Every task in the migration ledger", mount: page(mountLedger) },
  timers: { title: "Timers", hint: "Due timers", mount: page(mountTimers) },
  queues: { title: "Queues", hint: "ChatGPT stream queues", mount: page(mountQueues) },
  post: { title: "Post", hint: "Write to concierge, anytime", mount: mountPost },
  timeline: { title: "Concierge", hint: "Messages from concierge", mount: mountTimeline },
  more: { title: "More", hint: "Board, Timers and Queues", mount: page(mountMore) },
};

export const kindOf = (tab: string): string => tab.split("~", 1)[0] ?? tab;
export const viewOf = (tab: string): ViewDef | undefined => VIEWS[kindOf(tab)];
/** The agent an `agent~name` tab shows. */
export const argOf = (tab: string): string => (tab.includes("~") ? tab.slice(tab.indexOf("~") + 1) : "");
export const agentTab = (name: string): string => `agent~${name}`;

/** A tab id for another instance of `kind`: `agent~name` for an agent, otherwise the kind, then `kind~2` and on. */
export function freshTab(kind: string, used: ReadonlySet<string>, state?: object): string {
  const name = (state as { name?: unknown } | undefined)?.name;
  if (kind === "agent" && typeof name === "string") return agentTab(name);
  if (!used.has(kind)) return kind;
  for (let n = 2; ; n++) if (!used.has(`${kind}~${n}`)) return `${kind}~${n}`;
}

/** The route a tab shows when nothing is stored for it. */
export function defaultRoute(tab: string): Route {
  const kind = kindOf(tab);
  if (kind === "agent") return { page: "agent", parts: [argOf(tab), "stream"], params: new URLSearchParams() };
  return { page: kind, parts: [], params: new URLSearchParams() };
}

/** The tab a route goes to: an exact id for an agent, otherwise any tab of the kind. Unknown pages go to Agents. */
export function routeKind(route: Route): { kind: string; tab?: string } {
  if (route.page === "agent" && route.parts[0]) return { kind: "agent", tab: agentTab(route.parts[0]) };
  return { kind: VIEWS[route.page] && route.page !== "agent" ? route.page : "agents" };
}

export function titleOf(tab: string): string {
  return kindOf(tab) === "agent" ? argOf(tab) : (viewOf(tab)?.title ?? tab);
}
