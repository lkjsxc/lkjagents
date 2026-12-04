// From lkjstr 457bf8c web/src/wm/pane-menu.ts.
// What a tile's "…" menu offers: the tab in front's own items, then splitting, reopening and closing the tile.
// Maximizing and collapsing are the buttons beside it (render.ts); resetting the layout is in Settings.
import { keyCaps } from './keys';
import type { PaneNode, Zone } from './layout';
import type { MenuItem } from './menus';

export type PaneMenuOps = {
  /** The tab in front's own items. */
  readonly own: readonly MenuItem[];
  split(zone: Zone): void;
  /** Absent when there is no closed tab to reopen. */
  readonly reopen?: () => void;
  close(): void;
};

export function paneMenu(p: PaneNode, o: PaneMenuOps): MenuItem[] {
  return [
    ...o.own,
    { label: 'Split right', run: () => o.split('right'), disabled: p.tabs.length < 2 },
    { label: 'Split down', run: () => o.split('bottom'), disabled: p.tabs.length < 2 },
    {
      label: 'Reopen closed tab',
      key: keyCaps('tabReopen')[0],
      run: () => o.reopen?.(),
      disabled: !o.reopen,
    },
    { label: 'Close tile', run: o.close },
  ];
}
