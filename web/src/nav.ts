// Routes and links shared by the shell, the window manager and the views. A route is what the hash names
// (`#/agent/lead/screen`, `#/mail/lead`, `#/ledger?status=paused`); it picks a tab and what that tab shows.

import type { Scope } from "./ui";
import type { Signal } from "./wm/signal";

export interface Route {
  page: string;
  parts: string[];
  params: URLSearchParams;
}

export interface PageContext {
  main: HTMLElement;
  scope: Scope;
  route: Route;
  setTitle(title: string): void;
  /** The view changed what it shows by itself (a filter): keep it with the tab and in the address. */
  setRoute(route: Route): void;
  /** Whether the tab is on screen: in front of its tile, its tile drawn. */
  visible: Signal<boolean>;
}

export interface PageHandle {
  /** Return true when the view showed the new route itself, so its tab is not mounted again. */
  update?(route: Route): boolean;
}

export type Mount = (ctx: PageContext) => PageHandle | void;

export function href(...parts: string[]): string {
  return "#/" + parts.map(encodeURIComponent).join("/");
}

export function routeHash(r: Route): string {
  const q = r.params.toString();
  return href(r.page, ...r.parts) + (q ? `?${q}` : "");
}

export function parseHash(hash: string): Route | null {
  const raw = hash.replace(/^#\/?/, "");
  if (!raw) return null;
  const [path = "", qs = ""] = raw.split("?", 2);
  const parts = path.split("/").filter(Boolean).map((p) => {
    try {
      return decodeURIComponent(p);
    } catch {
      return p;
    }
  });
  const page = parts[0] ?? "agents";
  if (page === "post") return { page: "timeline", parts: [], params: new URLSearchParams(qs) };
  return { page, parts: parts.slice(1), params: new URLSearchParams(qs) };
}

/** Turn a deep link back into a route when it addresses this copy of the app. */
export function appRouteHref(raw: string): string | null {
  try {
    const url = new URL(raw, window.location.href);
    const here = window.location;
    if (url.origin === here.origin && url.pathname === here.pathname &&
        (!url.search || url.search === here.search) &&
        url.hash.startsWith("#/") && parseHash(url.hash)) return url.hash;
  } catch {
    // Invalid URLs are left to the caller's ordinary link handling.
  }
  return null;
}

/** Is the layout the phone one (below 760 px)? One focused tile then fills the screen. */
export function isPhone(): boolean {
  return !window.matchMedia("(min-width: 760px)").matches;
}
