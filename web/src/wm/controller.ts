// From lkjstr 457bf8c web/src/wm/controller.ts. Crew's copy adds routes (the hash names a tab and what it shows, and
// follows the tab in front), a narrow mode that draws only the focused tile, and a plain reset to the default.
// The controller owns one workspace: its layout, its tabs and the keys that move between them.
import type { Route } from '../nav';
import { routeHash } from '../nav';
import { type OpenOpts, kindOf, routeKind, viewOf } from '../registry';
import { afterComposition, forgetCompositionWork } from './composition';
import { CHOICES } from './choices';
import { createClosed } from './closed';
import type { Choice } from './launcher';
import { NEW_TAB } from './launcher';
import * as L from './layout';
import { parseLayout } from './layout-parse';
import { openMenu } from './menus';
import { createOpener } from './open-tab';
import { createOwnViews } from './own-views';
import { paneMenu } from './pane-menu';
import { presetOf } from './presets';
import { type Rendered, renderLayout } from './render';
import { startResize } from './resize';
import type { Space } from './spaces';
import { keepStrips } from './strip';
import { startTabDrag } from './tab-drag';
import { openTabSearch, type TabFinder } from './tab-search';
import { mountWmKeys } from './wm-keys';

export type Host = { readonly root: HTMLElement; readonly layer: HTMLElement };
export type Front = { tab: string; title: string; route: Route | null };
export type Wm = {
  /** Shows what a route names: its tab if one is open (in this workspace), otherwise a new one beside the tab in front. */
  navigate(route: Route, opts?: OpenOpts & { separate?: boolean }): void;
  /** A tab of this kind: the one that is open, or a new one. */
  go(kind: string): void;
  show(tab: string): void;
  front(): Front | null;
  /** Back to the default arrangement; the tabs it lacks go to the closed tabs. */
  reset(): void;
  search(): void;
  /** Draw again (the narrow mode changed). */
  redraw(): void;
  dispose(): void;
};

const same = (a: Route, b: Route): boolean => routeHash(a) === routeHash(b);
/** `#/agent/lead` is the stream of lead. */
const full = (r: Route): Route => (r.page === 'agent' && r.parts.length === 1 ? { ...r, parts: [...r.parts, 'stream'] } : r);

export function createWmController(
  host: Host,
  at: Space,
  opts: {
    narrow(): boolean;
    onFront(front: Front | null): void;
    other?: Pick<TabFinder, 'tabs' | 'show'>;
  },
): Wm {
  const preset = (): L.LayoutNode => presetOf(at.index);
  const known = { has: (tab: string): boolean => kindOf(tab) === NEW_TAB || Boolean(viewOf(tab)) };
  const load = (value: unknown): L.LayoutNode | null => {
    const saved = value === undefined ? preset() : parseLayout(value);
    return saved && L.retainViews(saved, known);
  };
  let root: L.LayoutNode = load(at.stored) ?? preset();
  let rendered: Rendered | undefined;
  let drawn = ''; // the tile drawn alone in narrow mode
  let disposed = false;
  let touched = ''; // the pane last pressed, focused or opened into

  const closed = createClosed(String(at.index));
  const retire = (view: string): void => {
    const p = L.paneOfView(root, view);
    const state = own.retire(view);
    if (kindOf(view) === NEW_TAB) return;
    closed.push({ kind: kindOf(view), state: { ...state, name: view.includes('~') ? view.slice(view.indexOf('~') + 1) : undefined }, pane: p?.id ?? '', index: p?.tabs.indexOf(view) ?? 0 });
  };
  const reopen = (): void => {
    const c = closed.pop();
    const p = L.panes(root).find((x) => x.id === c?.pane) ?? cur();
    if (!c || !p) return;
    const used = used_();
    const tab = own.fresh(c.kind, used, c.state);
    if (used.has(tab)) return show(tab);
    set(L.moveView(root, tab, p.id, 'center', Math.min(c.index, p.tabs.length)));
    show(tab);
  };
  const cur = (): L.PaneNode | undefined => L.panes(root).find((x) => x.id === touched) ?? L.panes(root)[0];
  const show = (tab: string): void => {
    const p = L.paneOfView(root, tab);
    if (!p) return;
    const next = L.front(root, tab);
    if (next !== root) set(next);
    mark(p.id);
    own.focus(tab);
  };
  const used_ = (): Set<string> => new Set(L.views(root));
  const set = (next: L.LayoutNode | null, save = true): void => {
    root = next ?? L.pane([own.fresh(NEW_TAB, new Set())]);
    render();
    if (save) at.save(root);
  };
  const close = (view: string): void => {
    const p = L.paneOfView(root, view);
    const i = p?.tabs.indexOf(view) ?? -1;
    const from = opener.origin(view);
    const isFront = p?.active === view;
    // Closing a tab still in front brings back the one it was opened from, as it was.
    const back = isFront && from && p.tabs.includes(from.view);
    const prior = back ? from.view : isFront ? (p.tabs[i + 1] ?? p.tabs[i - 1]) : undefined;
    retire(view);
    const next = L.removeView(root, view);
    set(next && prior ? L.activate(next, prior) : next);
    if (back && from.el?.isConnected) from.el.focus({ preventScroll: true });
  };
  const openFrom =
    (from: string) =>
    (kind: string, state?: object, o?: OpenOpts): void =>
      opener.from(from)(kind, state, o);

  const launcher = (tab: string) => ({
    ...CHOICES,
    pick: (c: Choice) => {
      const used = used_();
      const next = own.fresh(c.kind, used, c.state);
      if (used.has(next)) {
        close(tab);
        show(next);
      } else set(L.replaceView(root, tab, next));
    },
    close: () => close(tab),
  });
  const front = (): Front | null => {
    const tab = cur()?.active;
    if (!tab) return null;
    return { tab, title: own.title(tab), route: kindOf(tab) === NEW_TAB ? null : own.route(tab) };
  };
  let lastFront = '';
  const announce = (): void => {
    const f = front();
    const id = f ? `${f.tab} ${f.title} ${f.route ? routeHash(f.route) : ''}` : '';
    if (id === lastFront) return;
    lastFront = id;
    opts.onFront(f);
  };
  const own = createOwnViews(
    String(at.index),
    launcher,
    {
      title(tab, title) {
        for (const span of rendered?.el.querySelectorAll(`.tab[data-view="${CSS.escape(tab)}"] > span`) ?? []) {
          span.textContent = title;
          span.parentElement?.setAttribute('title', title);
        }
        announce();
      },
      gap(tab, on) {
        for (const el of rendered?.el.querySelectorAll(`.tab[data-view="${CSS.escape(tab)}"]`) ?? []) el.classList.toggle('gapped', on);
      },
      route: () => announce(),
    },
    openFrom,
    close,
  );
  const opener = createOpener({
    root: () => root,
    touched: () => touched,
    touch: (id) => void (touched = id),
    set,
    show,
    own,
  });

  const ctx = {
    title: own.title,
    gapped: own.gapped,
    onTabDown(view: string, e: PointerEvent, tab: HTMLElement) {
      startTabDrag(e, tab, ctx.title(view), {
        panes: rendered?.panes ?? new Map(),
        layer: host.layer,
        onClick: () => show(view),
        onDrop: (paneId, zone, index) => set(L.moveView(root, view, paneId, zone, index)),
      });
    },
    onTabKey: (view: string) => show(view),
    onClose: close,
    onPaneMenu(p: L.PaneNode, button: HTMLElement) {
      const menu = paneMenu(p, {
        own: own.menu(p.active),
        split: (zone) => set(L.moveView(root, p.active, p.id, zone)),
        reopen: closed.size() ? reopen : undefined,
        close: () => (p.tabs.forEach(retire), set(L.closePane(root, p.id))),
      });
      openMenu(host.layer, button, menu);
    },
    onZoom(p: L.PaneNode, zoom?: L.Zoom) {
      set(L.zoomPane(root, p.id, zoom));
      mark(p.id);
      if (zoom !== 'min') own.focus(p.active);
    },
    canFold: (p: L.PaneNode) => L.canFold(root, p.id),
    onAdd(p: L.PaneNode) {
      const tab = p.tabs.find((x) => kindOf(x) === NEW_TAB) ?? own.fresh(NEW_TAB, used_());
      // A New tab already there is brought to the front, which opens a collapsed tile as adding one does.
      set(p.tabs.includes(tab) ? L.front(root, tab) : L.addView(root, p.id, tab, 'center'));
      mark(p.id);
      own.focus(tab);
    },
    onHandleDown(s: L.SplitNode, index: number, e: PointerEvent, cells: HTMLElement[]) {
      startResize(e, s.dir, index, cells, (sizes) => set(L.resize(root, s.id, sizes)));
    },
  };

  const mark = (id: string): void => {
    const all = L.panes(root);
    touched = all.some((x) => x.id === id) ? id : (all[0]?.id ?? '');
    if (opts.narrow() && touched !== drawn) return render();
    for (const [pid, el] of rendered?.panes ?? []) el.classList.toggle('cur', pid === touched);
    announce();
  };
  function render(): void {
    if (disposed || afterComposition(host, render)) return;
    own.stash();
    const focused = host.root.contains(document.activeElement) ? (document.activeElement as HTMLElement) : null;
    const field = focused instanceof HTMLTextAreaElement || focused instanceof HTMLInputElement ? focused : null;
    const selection = field && field.selectionStart !== null ? [field.selectionStart, field.selectionEnd, field.selectionDirection] as const : null;
    const strips = keepStrips(rendered?.panes ?? new Map());
    const only = opts.narrow() ? cur() : undefined;
    drawn = only?.id ?? '';
    rendered = renderLayout(root, ctx, only);
    host.root.replaceChildren(rendered.el);
    strips(rendered.panes);
    for (const [view, body] of rendered.bodies) {
      const el = own.el(view);
      if (el) body.append(el);
    }
    own.sync(used_());
    mark(touched);
    if (focused?.isConnected && !host.root.contains(document.activeElement)) focused.focus({ preventScroll: true });
    if (field?.isConnected && selection) field.setSelectionRange(selection[0], selection[1], selection[2] ?? undefined);
  }
  const onPress = (e: Event): void => mark((e.target as Element).closest?.('.pane')?.getAttribute('data-pane') ?? touched);
  host.root.addEventListener('pointerdown', onPress, true);
  host.root.addEventListener('focusin', onPress);

  const finder: TabFinder = {
    anchor: () => rendered?.panes.get(cur()?.id ?? '')?.querySelector<HTMLElement>('.strip') ?? host.root,
    tabs: () => [
      ...L.views(root)
        .filter((v) => kindOf(v) !== NEW_TAB)
        .map((tab) => ({ tab, title: own.title(tab), here: cur()?.tabs.includes(tab) === true })),
      ...(opts.other?.tabs() ?? []),
    ],
    show: (tab, workspace) => (workspace ? opts.other?.show(tab, workspace) : show(tab)),
    open: (kind, state) => openFrom(cur()?.active ?? '')(kind, state),
  };
  const beside = (dir: number): L.PaneNode | undefined => L.beside(root, cur()?.id, dir);
  const offKeys = mountWmKeys({
    tab(dir) {
      const p = cur();
      const next = p && L.step(p.tabs, p.tabs.indexOf(p.active), dir);
      if (next) show(next);
    },
    tile(dir) {
      const next = beside(dir);
      if (next) show(next.active);
    },
    send() {
      const p = cur();
      const to = beside(1);
      if (!p || !to || to.id === p.id) return;
      const tab = p.active;
      set(L.moveView(root, tab, to.id, 'center', to.tabs.length));
      show(tab);
    },
    newTab: () => void (cur() && ctx.onAdd(cur() as L.PaneNode)),
    fill() {
      const p = cur();
      if (p) ctx.onZoom(p, p.zoom === 'max' ? undefined : 'max');
    },
    restore() {
      const p = L.filled(root);
      return p ? (ctx.onZoom(p), true) : false;
    },
    close: () => void (cur() && close((cur() as L.PaneNode).active)),
    reopen,
    search: () => openTabSearch(host.layer, finder),
  });
  render();
  at.save(root);

  return {
    navigate(route, o) {
      const r = full(route);
      const { kind, tab } = routeKind(r);
      const views = L.views(root);
      const matchingKind = (v: string): boolean => kindOf(v) === kind;
      const exact = views.find((v) => matchingKind(v) && same(own.route(v), r));
      const sameKind = o?.separate ? undefined : (cur()?.tabs.find(matchingKind) ?? views.find(matchingKind));
      const there = tab ? (views.includes(tab) ? tab : undefined) : (exact ?? sameKind);
      if (there) {
        if (!same(own.route(there), r)) own.navigate(there, r);
        return show(there);
      }
      openFrom(cur()?.active ?? '')(kind, { name: tab ? r.parts[0] : undefined, route: r }, o);
    },
    go(kind) {
      const views = L.views(root);
      const there = cur()?.tabs.find((v) => kindOf(v) === kind) ?? views.find((v) => kindOf(v) === kind);
      if (there) show(there);
      else openFrom(cur()?.active ?? '')(kind);
    },
    show,
    front,
    reset() {
      const next = preset();
      const keep = new Set(L.views(next));
      for (const v of L.views(root)) if (!keep.has(v)) retire(v);
      touched = '';
      set(next);
    },
    search: () => openTabSearch(host.layer, finder),
    redraw: render,
    dispose() {
      disposed = true;
      forgetCompositionWork(host);
      offKeys();
      host.root.removeEventListener('pointerdown', onPress, true);
      host.root.removeEventListener('focusin', onPress);
      own.dispose();
      host.root.replaceChildren();
    },
  };
}
