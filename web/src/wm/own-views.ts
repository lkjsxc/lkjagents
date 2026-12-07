// From lkjstr 457bf8c web/src/wm/own-views.ts. Crew's copy adds what a tab of live data needs: the route it shows,
// kept with the tab; a bar for when its stream lost its place, with Reload view; and scroll positions that survive a
// re-render, a scroller that was at its end staying at its end so a following stream keeps following.
// The tabs of one controller: mounted on first use, renamed by their view, dropped when closed.
import { afterComposition, forgetCompositionWork } from './composition';
import { h } from '../dom';
import type { Route } from '../nav';
import { defaultRoute, freshTab, kindOf, type MountedView, type OpenOpts, titleOf, type ViewEnv, viewOf } from '../registry';
import { loadAgents } from './choices';
import { type Launcher, type LauncherApi, mountLauncher, NEW_TAB } from './launcher';
import type { MenuItem } from './menus';
import { createSignal, type Signal } from './signal';
import { dropViewState, loadViewState, saveViewState } from './view-state';

type Kept = { el: HTMLElement; top: number; left: number; end: boolean };
type Mounted = {
  el: HTMLElement;
  body: HTMLElement;
  bar: HTMLElement;
  view?: MountedView;
  launcher?: Launcher;
  visible: Signal<boolean>;
  gapped: boolean;
  kept: Kept[];
  menu?: () => readonly MenuItem[];
};
type Stored = { route?: { page: string; parts: string[]; params: string }; title?: string };
export type OwnViews = {
  /** Element of a tab (mounted on first use). */
  el(tab: string): HTMLElement | undefined;
  title(tab: string): string;
  /** What the tab adds to its tile's menu. */
  menu(tab: string): readonly MenuItem[];
  /** A tab id for another instance of `kind`, starting with `state`. */
  fresh(kind: string, used: ReadonlySet<string>, state?: object): string;
  /** Unmounts a tab that is being closed and returns the state it leaves, so it can be opened again as it was. */
  retire(tab: string): object;
  /** What the tab shows (stored at once; a mounted view shows it, or is mounted again). */
  navigate(tab: string, route: Route): void;
  route(tab: string): Route;
  gapped(tab: string): boolean;
  /** Mounts again every tab whose stream lost its place. */
  reloadGapped(): void;
  /** Before a render: remembers where every mounted view is scrolled. */
  stash(): void;
  /** After a render: unmounts closed tabs, restores scroll positions, tells views whether they are on screen. */
  sync(open: ReadonlySet<string>): void;
  focus(tab: string): void;
  dispose(): void;
};

export function createOwnViews(
  space: string,
  launcher: (tab: string) => LauncherApi,
  on: {
    title(tab: string, title: string): void;
    gap(tab: string, on: boolean): void;
    route(tab: string, route: Route): void;
  },
  open: (from: string) => (kind: string, state?: object, opts?: OpenOpts) => void,
  close: (tab: string) => void,
): OwnViews {
  const mounts = new Map<string, Mounted>(); // bound: one per open tab
  const titles = new Map<string, string>(); // bound: one per open tab
  const instance = (tab: string): string => `${space}:${tab}`;
  const stored = (tab: string): Stored => loadViewState<Stored>(instance(tab));
  const route = (tab: string): Route => {
    const r = stored(tab).route;
    if (!r || !Array.isArray(r.parts)) return defaultRoute(tab);
    if (r.page === 'post') return { page: 'timeline', parts: [], params: new URLSearchParams(r.params) };
    return { page: r.page, parts: r.parts.map(String), params: new URLSearchParams(r.params) };
  };
  const keep = (tab: string, r: Route): void =>
    saveViewState(instance(tab), { ...stored(tab), route: { page: r.page, parts: r.parts, params: r.params.toString() } });
  const gapCount = (): number => [...mounts.values()].filter((m) => m.gapped).length;
  const labelBars = (): void => {
    const n = gapCount();
    for (const m of mounts.values()) {
      const btn = m.bar.querySelector('button');
      if (btn) btn.textContent = n > 1 ? `Reload ${n} views` : 'Reload view';
    }
  };
  const setGap = (tab: string, m: Mounted, gapped: boolean): void => {
    if (m.gapped === gapped) return;
    m.gapped = gapped;
    m.bar.hidden = !gapped;
    m.el.classList.toggle('has-gap', gapped);
    on.gap(tab, gapped);
    labelBars();
  };
  const mountView = (tab: string, m: Mounted): void => {
    const def = viewOf(tab);
    if (!def) return;
    m.body.replaceChildren();
    const env: ViewEnv = {
      instance: instance(tab),
      tab,
      route: route(tab),
      setTitle(title) {
        if (titles.get(tab) === title) return;
        titles.set(tab, title);
        saveViewState(instance(tab), { ...stored(tab), title });
        on.title(tab, title);
      },
      setRoute(r) {
        keep(tab, r);
        on.route(tab, r);
      },
      visible: m.visible,
      gap: () => setGap(tab, m, true),
      open: open(tab),
      close: () => close(tab),
      menu: (items) => void (m.menu = items),
    };
    m.view = def.mount(m.body, env);
  };
  const remount = (tab: string, m: Mounted): void => {
    if (afterComposition(m, () => remount(tab, m))) return;
    m.view?.dispose();
    m.view = undefined;
    setGap(tab, m, false);
    mountView(tab, m);
  };
  const unmount = (tab: string): void => {
    const m = mounts.get(tab);
    if (!m) return;
    forgetCompositionWork(m);
    m.view?.dispose();
    m.launcher?.dispose();
    mounts.delete(tab);
    if (m.gapped) labelBars();
  };
  const reloadGapped = (): void => {
    for (const [tab, m] of [...mounts]) if (m.gapped) {
      if (m.view?.reload) { setGap(tab, m, false); m.view.reload(); }
      else remount(tab, m);
    }
  };
  return {
    el(tab) {
      const isNew = kindOf(tab) === NEW_TAB;
      if (!viewOf(tab) && !isNew) return undefined;
      let m = mounts.get(tab);
      if (!m) {
        const reload = h('button', { type: 'button', class: 'btn', 'data-reload': '', onclick: reloadGapped }, 'Reload view');
        const bar = h('div', { class: 'gapbar', role: 'alert', hidden: true, 'data-gap': '' }, h('span', null, 'Missed updates while away.'), reload);
        const body = h('div', { class: 'vbody' });
        const el = h('div', { class: 'view', tabindex: -1, 'data-kind': kindOf(tab), 'data-tab': tab }, bar, body);
        m = { el, body, bar, visible: createSignal(false), gapped: false, kept: [] };
        mounts.set(tab, m);
        if (isNew) {
          const l = mountLauncher(body, launcher(tab), instance(tab));
          const off = loadAgents(() => l.update());
          m.launcher = { ...l, dispose: () => (off(), l.dispose()) };
        }
        else mountView(tab, m);
      }
      return m.el;
    },
    title(tab) {
      if (kindOf(tab) === NEW_TAB) return 'New tab';
      if (!titles.has(tab)) {
        const saved = stored(tab).title;
        titles.set(tab, typeof saved === 'string' && saved ? saved : titleOf(tab));
      }
      return titles.get(tab) ?? tab;
    },
    menu: (tab) => mounts.get(tab)?.menu?.() ?? [],
    fresh(kind, used, state) {
      const tab = freshTab(kind, used, state);
      dropViewState(instance(tab));
      titles.delete(tab);
      const r = (state as { route?: Route } | undefined)?.route;
      if (r) keep(tab, r);
      return tab;
    },
    retire(tab) {
      const state = { route: route(tab) };
      unmount(tab);
      dropViewState(instance(tab));
      titles.delete(tab);
      return state;
    },
    navigate(tab, r) {
      keep(tab, r);
      const m = mounts.get(tab);
      if (!m?.view) return;
      if (!m.view.update(r)) remount(tab, m);
    },
    route,
    gapped: (tab) => mounts.get(tab)?.gapped === true,
    reloadGapped,
    stash() {
      for (const m of mounts.values()) {
        if (!m.el.isConnected) continue;
        const scrollers = [m.body, ...m.body.querySelectorAll<HTMLElement>('[data-keep-scroll]')];
        m.kept = scrollers
          .filter((el) => el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth)
          .map((el) => ({ el, top: el.scrollTop, left: el.scrollLeft, end: el.scrollTop + el.clientHeight >= el.scrollHeight - 2 }));
      }
    },
    sync(openTabs) {
      for (const tab of [...mounts.keys()]) if (!openTabs.has(tab)) unmount(tab);
      for (const m of mounts.values()) {
        m.launcher?.update();
        if (m.el.isConnected) {
          for (const k of m.kept) {
            k.el.scrollTop = k.end ? k.el.scrollHeight : k.top;
            k.el.scrollLeft = k.left;
          }
          m.kept = [];
        }
        m.visible.set(m.el.isConnected);
      }
      for (const tab of titles.keys()) if (!openTabs.has(tab)) titles.delete(tab);
    },
    focus(tab) {
      const m = mounts.get(tab);
      if (m?.launcher) m.launcher.focus();
      else if (m && !m.el.contains(document.activeElement)) m.el.focus({ preventScroll: true });
    },
    dispose() {
      for (const tab of [...mounts.keys()]) unmount(tab);
    },
  };
}
