// The owner UI shell: a top bar, the tiling workspace (lkjstr's window manager, web/src/wm) and, on a phone, a bottom
// bar. Every live view on the page shares one stream (api.ts). The hash names a tab and what it shows: a link to
// `#/agent/lead/screen` brings lead's tab to the front (or opens it beside the tab in front), and the hash follows
// the tab in front, so the browser's Back goes to the previous one. Below 760 px only the focused tile is drawn.

import { loadCapabilities, ownerPostAvailable } from "./capabilities";
import { onConnChange, overallState } from "./api";
import { notSentCount, onOutboxChange, resumeOutboxes } from "./post-outbox";
import { afterComposition } from "./wm/composition";
import { h, svgIcon } from "./dom";
import { href, parseHash, routeHash } from "./nav";
import { kindOf } from "./registry";
import { sharedTabsAvailable, sharedTabsBar, startSharedTabs } from "./shared-tabs";
import { createWmController, type Front, type Wm } from "./wm/controller";
import { openMenu } from "./wm/menus";
import { otherTabs } from "./wm/other-tabs";
import { pressed, pressedAt, typing } from "./wm/keys";
import { parseActive } from "./wm/spaces";
import { createSpacesBar } from "./wm/spaces-bar";
import { createWmStore, SPACES_KEY } from "./wm/store";

const PAGES: { id: string; label: string }[] = [
  { id: "agents", label: "Agents" },
  { id: "feed", label: "Feed" },
  { id: "mail", label: "Mail" },
  { id: "ledger", label: "Ledger" },
  { id: "board", label: "Board" },
  { id: "timers", label: "Timers" },
  { id: "queues", label: "Queues" },
];
const PHONE_PAGES = ["agents", "feed", "mail", "ledger"];
const MORE_PAGES = ["board", "timers", "queues", "more", "files"];

const link = (id: string, label: string) => h("a", { href: href(id), "data-nav": id, title: label }, svgIcon(id), h("span", null, label));

const conn = h("span", { class: "conn", "data-conn": "loading", role: "status" }, h("span", { class: "dot" }), h("span", { class: "conn-text" }, "Connecting…"));
const title = h("span", { class: "page-title" });
const brand = h("button", { type: "button", class: "brand", "aria-haspopup": "menu", title: "lkjagents menu" }, "lkjagents");
const searchBtn = h("button", { type: "button", class: "tbtn find", title: "Find a tab (O)", "aria-label": "Find a tab" }, svgIcon("search"));
const timelineBtn = h("a", { href: href("timeline"), "data-nav": "timeline", class: "tbtn post-nav", title: "Concierge (N)", "aria-label": "Concierge", hidden: true }, svgIcon("timeline"));
const pages = h("nav", { class: "pagelinks", "aria-label": "Views" }, PAGES.map((p) => link(p.id, p.label)));
const bar = h("header", { class: "topbar" }, brand);
const root = h("div", { class: "wm" });
const layer = h("div", { class: "layer" });
const bottombar = h("nav", { class: "bottombar", "aria-label": "Views" }, PHONE_PAGES.map((id) => link(id, PAGES.find((p) => p.id === id)!.label)), link("more", "More"));
const app = h("div", { class: "app" }, bar, sharedTabsBar(), h("div", { class: "stage" }, root, layer), bottombar);

const store = createWmStore();
let ctl: Wm | undefined;
let shown = 0;
let picked: number | undefined; // this page's workspace, once it chose one
const active = (): number => picked ?? parseActive(store.get(SPACES_KEY));
const narrow = window.matchMedia("(max-width: 759.98px)");

function renderConn(): void {
  const s = overallState();
  const [state, text] =
    s === "live" ? ["live", "Live"] :
    s === "reconnecting" ? ["reconnecting", "Reconnecting…"] :
    s === "paused" ? ["paused", "Paused while hidden"] :
    s === "stopped" ? ["stopped", "Not live"] :
    ["loading", "Connecting…"];
  conn.dataset.conn = state;
  conn.querySelector(".conn-text")!.textContent = text;
}

function onFront(f: Front | null): void {
  const kind = f ? kindOf(f.tab) : "";
  const page = kind === "agent" ? "agents" : kind;
  for (const a of document.querySelectorAll<HTMLElement>("[data-nav]")) {
    const on = a.dataset.nav === page || (a.dataset.nav === "more" && (MORE_PAGES.includes(page) || (ownerPostAvailable() && page === "ledger")) && a.closest(".bottombar") !== null);
    a.classList.toggle("active", on);
    if (on) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }
  title.textContent = f?.title ?? "";
  document.title = f ? `${f.title} · lkjagents` : "lkjagents";
  const next = f?.route ? routeHash(f.route) : "#/";
  if (location.hash !== next) history.replaceState(null, "", next);
}

function update(): void {
  const n = active();
  if (ctl && shown !== n) ctl.dispose(), (ctl = undefined);
  if (!ctl) {
    shown = n;
    ctl = createWmController({ root, layer }, store.space(n), {
      narrow: () => narrow.matches,
      onFront,
      other: {
        tabs: () => otherTabs(store, shown),
        show: (tab, workspace) => {
          if (!workspace) return;
          pick(workspace);
          ctl?.show(tab);
        },
      },
    });
  }
  spaces.show(n);
}
const pick = (n: number): void => {
  if (n === active() || afterComposition(store, () => pick(n))) return;
  picked = n;
  store.save(SPACES_KEY, { active: n });
  update();
};
const spaces = createSpacesBar(pick);
bar.append(spaces.el, pages, title, h("span", { class: "grow" }), timelineBtn, searchBtn, conn);

brand.addEventListener("click", () =>
  openMenu(layer, brand, [
    { label: "Find a tab", key: "O", run: () => ctl?.search() },
    { label: "Reset this workspace's layout", run: () => ctl?.reset(), sep: true },
  ]),
);
searchBtn.addEventListener("click", () => ctl?.search());

// The page links go to the tab of their kind as it is; a modified click keeps the browser's own meaning.
document.addEventListener("click", (e) => {
  const a = (e.target as Element).closest?.<HTMLAnchorElement>("a[href^='#/']");
  if (!a || e.button !== 0 || e.ctrlKey || e.metaKey || e.altKey) return;
  const go = a.dataset.nav;
  if (go && !e.shiftKey) {
    e.preventDefault();
    const again = kindOf(ctl?.front()?.tab ?? "") === "timeline";
    ctl?.go(go);
    if (go === "timeline" && (!narrow.matches || again)) focusComposer();
    return;
  }
  // Shift-click splits the link's tab off to the right of the tile it was clicked in.
  const route = parseHash(a.getAttribute("href") ?? "");
  const separate = a.hasAttribute("data-open-tab");
  if ((e.shiftKey || separate) && route && ctl) {
    e.preventDefault();
    if (separate && location.hash !== routeHash(route)) history.pushState(null, "", routeHash(route));
    ctl.navigate(route, { split: e.shiftKey, separate });
  }
});
window.addEventListener("hashchange", () => {
  const route = parseHash(location.hash);
  if (route) ctl?.navigate(route);
});
window.addEventListener(
  "keydown",
  (e) => {
    if (typing(e)) return;
    if (ownerPostAvailable() && pressed(e, "post")) {
      e.preventDefault();
      ctl?.go("timeline");
      focusComposer();
      return;
    }
    const n = pressedAt(e, "workspace");
    if (n >= 0) e.preventDefault(), pick(n + 1);
  },
  true,
);
narrow.addEventListener("change", () => ctl?.redraw());
onConnChange(renderConn);

// The address the page was opened at, read before the first render makes the hash follow the tab in front.
const initial = parseHash(location.hash);
function focusComposer(): void {
  const tab = ctl?.front()?.tab ?? "";
  const field = root.querySelector<HTMLTextAreaElement>('.view[data-tab="' + CSS.escape(tab) + '"] [data-post-compose]');
  field?.focus({ preventScroll: true });
}
const vv = window.visualViewport;
const syncViewport = (): void => {
  if (!vv) return;
  const kb = narrow.matches && window.innerHeight - vv.height > 120;
  document.documentElement.classList.toggle("kbd-open", kb);
  if (kb) {
    app.style.setProperty("--vvh", `${Math.round(vv.height)}px`);
    app.style.setProperty("--vvtop", `${Math.round(vv.offsetTop)}px`);
  } else {
    app.style.removeProperty("--vvh");
    app.style.removeProperty("--vvtop");
  }
};
vv?.addEventListener("resize", syncViewport);
vv?.addEventListener("scroll", syncViewport);
narrow.addEventListener("change", syncViewport);
document.body.appendChild(app);
renderConn();
void Promise.all([loadCapabilities(), startSharedTabs({ navigate: (route) => ctl?.navigate(route) })]).then(() => {
  if (sharedTabsAvailable()) pages.insertBefore(link("files", "Files"), pages.querySelector('[data-nav="board"]'));
  if (ownerPostAvailable()) {
    timelineBtn.hidden = false;
    // Concierge takes a primary slot on the phone bar; Ledger moves to More.
    bottombar.replaceChildren(...["agents", "timeline", "feed", "mail", "more"].map((id) =>
      link(id, id === "timeline" ? "Concierge" : id === "more" ? "More" : PAGES.find((p) => p.id === id)!.label)));
  }
  onOutboxChange(() => {
    for (const link of document.querySelectorAll('[data-nav="timeline"]')) link.classList.toggle("has-pending", notSentCount() > 0);
  });
  resumeOutboxes();
  update();
  if (initial) ctl?.navigate(initial);
});
