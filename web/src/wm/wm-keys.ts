// From lkjstr 457bf8c web/src/wm/wm-keys.ts, with crew's window keys only.
// The keys that work in every tab: moving between tabs and tiles, closing and reopening one, searching them, and
// Escape out of a field. Single keys never fire while typing; the Alt+Shift ones do not either.
import { isComposingText } from './composition';
import { type KeyId, pressed, typing } from './keys';
import { popoverOpen } from './menus';

export type WmKeyOps = {
  /** The tab beside the one in front of the current tile (wrapping). */
  tab(dir: 1 | -1): void;
  tile(dir: 1 | -1): void;
  /** The tab in front moves to the next tile. */
  send(): void;
  newTab(): void;
  /** The current tile fills the workspace, or all tiles show again. */
  fill(): void;
  /** All tiles show again; false when none was filling the workspace (Escape then means nothing here). */
  restore(): boolean;
  close(): void;
  reopen(): void;
  /** The field that searches the open tabs and what a new one could be. */
  search(): void;
};

export function mountWmKeys(ops: WmKeyOps): () => void {
  // An action that returns false did not take the key, which goes on to the browser.
  const table: readonly (readonly [KeyId, () => unknown])[] = [
    ['tabPrev', () => ops.tab(-1)],
    ['tabNext', () => ops.tab(1)],
    ['tilePrev', () => ops.tile(-1)],
    ['tileNext', () => ops.tile(1)],
    ['tabToTile', ops.send],
    ['tabNew', ops.newTab],
    ['tabClose', ops.close],
    ['tabReopen', ops.reopen],
    ['tileFill', ops.fill],
    ['tileRestore', ops.restore],
    ['tabSearch', ops.search],
  ];
  const key = (e: KeyboardEvent): void => {
    if (e.defaultPrevented || popoverOpen() || isComposingText()) return;
    const field = e.target as HTMLElement | null;
    if (typing(e)) {
      // One level out of a field: the keyboard goes to the tab it is in, and the single keys work again.
      if (!pressed(e, 'back') || !field?.isConnected) return;
      const view = field.closest<HTMLElement>('.view');
      if (!view) return;
      e.preventDefault();
      if (view.tabIndex < 0) view.tabIndex = -1;
      view.focus({ preventScroll: true });
      if (document.activeElement !== view) field.blur();
      return;
    }
    const hit = table.find(([id]) => pressed(e, id));
    if (hit && hit[1]() !== false) e.preventDefault();
  };
  window.addEventListener('keydown', key);
  return () => window.removeEventListener('keydown', key);
}
