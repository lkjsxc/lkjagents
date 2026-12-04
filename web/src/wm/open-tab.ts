// From lkjstr 457bf8c web/src/wm/open-tab.ts, without the composer's quote rule.
// Opening a tab from another: in the same tile right after it, split off to the right (Shift), or behind. Nothing
// ever opens in another tile by itself, and closing a tab still in front brings back the one it was opened from. An
// agent that already has a tab is brought to the front where it is.
import type { Route } from '../nav';
import { freshTab, type OpenOpts, viewOf } from '../registry';
import * as L from './layout';
import type { OwnViews } from './own-views';

export type OpenParts = {
  root(): L.LayoutNode;
  /** The tile last pressed, focused or opened into. */
  touched(): string;
  touch(paneId: string): void;
  set(next: L.LayoutNode): void;
  show(tab: string): void;
  readonly own: Pick<OwnViews, 'fresh' | 'navigate'>;
};
export type Opener = {
  from(from: string): (kind: string, state?: object, opts?: OpenOpts) => void;
  /** The tab `tab` was opened from, and what gets the keyboard back; asked once, as it closes. */
  origin(tab: string): Origin | undefined;
};
type Origin = { readonly view: string; readonly el?: HTMLElement };

export function createOpener(p: OpenParts): Opener {
  const origins = new Map<string, Origin>(); // bound: one per open tab opened from another
  const open = (from: string, kind: string, state?: object, opts: OpenOpts = {}): void => {
    const root = p.root();
    if (!viewOf(kind)) return;
    const used = new Set(L.views(root));
    const route = (state as { route?: Route } | undefined)?.route;
    const id = freshTab(kind, used, state);
    if (used.has(id)) {
      if (route) p.own.navigate(id, route);
      return p.show(id);
    }
    const panes = L.panes(root);
    const t = L.paneOfView(root, from) ?? panes.find((x) => x.id === p.touched()) ?? panes[0];
    if (!t) return;
    const tab = p.own.fresh(kind, used, state);
    p.touch(t.id);
    if (opts.split) {
      p.set(L.addView(root, t.id, tab, 'right'));
      return p.show(tab);
    }
    const at = t.tabs.includes(from) ? t.tabs.indexOf(from) + 1 : t.tabs.length;
    const next = L.moveView(root, tab, t.id, 'center', at);
    origins.set(tab, { view: from, el: opts.from });
    p.set(opts.background ? L.activate(next, t.active) : L.front(next, tab));
    if (!opts.background) p.show(tab);
  };
  return {
    from: (from) => (kind, state, opts) => open(from, kind, state, opts),
    origin(tab) {
      const from = origins.get(tab);
      origins.delete(tab);
      return from;
    },
  };
}
