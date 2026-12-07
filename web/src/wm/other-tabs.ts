// From lkjstr 457bf8c web/src/wm/other-tabs.ts: the tabs of the other workspaces, for tab search.
import { kindOf, titleOf } from '../registry';
import { NEW_TAB } from './launcher';
import { views } from './layout';
import { parseLayout } from './layout-parse';
import { SPACES } from './spaces';
import { layoutKey, type WmStore } from './store';
import { loadViewState } from './view-state';

export function otherTabs(store: WmStore, current: number): { tab: string; title: string; workspace: number }[] {
  return Array.from({ length: SPACES }, (_, i) => i + 1)
    .filter((n) => n !== current)
    .flatMap((n) => {
      const stored = store.get(layoutKey(n));
      // Unvisited presets are possible new tabs, not open tabs.
      const root = stored === undefined ? null : parseLayout(stored);
      if (!root) return [];
      return [...new Set(views(root))]
        .filter((tab) => kindOf(tab) !== NEW_TAB)
        .map((tab) => ({ tab, workspace: n, title: loadViewState<{ title: string }>(`${n}:${tab}`).title || titleOf(tab) }));
    });
}
