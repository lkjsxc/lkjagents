// From lkjstr 457bf8c web/src/wm/store.ts and shared/layout-store.ts.
// The layouts, one stored key per workspace, plus the workspace a page last showed. Each page keeps its own layout
// while it is open and saves it as it changes; the next page to open starts from the last one saved. Pages do not
// follow each other live, so two windows can hold different arrangements of the same workspace.
import { kv } from './kv';
import type { Space } from './spaces';

const SAVE_MS = 400; // a layout changes continuously during a drag
export const layoutKey = (space: number): string => `layout:${space}`;
export const SPACES_KEY = 'layout:spaces';

export type WmStore = {
  get(key: string): unknown;
  /** Kept at once, written a moment later. */
  save(key: string, value: unknown): void;
  space(index: number): Space;
  dispose(): void;
};

export function createWmStore(): WmStore {
  const values = new Map<string, unknown>(); // bound: one entry per workspace and the active one
  const timers = new Map<string, ReturnType<typeof setTimeout>>(); // bound: as above
  const write = (key: string): void => {
    clearTimeout(timers.get(key));
    timers.delete(key);
    kv.set(key, values.get(key));
  };
  const flush = (): void => [...timers.keys()].forEach(write);
  const save = (key: string, value: unknown): void => {
    if (JSON.stringify(value) === JSON.stringify(values.get(key))) return;
    values.set(key, value);
    clearTimeout(timers.get(key));
    timers.set(
      key,
      setTimeout(() => write(key), SAVE_MS),
    );
  };
  const get = (key: string): unknown => (values.has(key) ? values.get(key) : kv.get(key));
  window.addEventListener('pagehide', flush);
  return {
    get,
    save,
    space: (index) => ({
      index,
      stored: get(layoutKey(index)),
      save: (layout) => save(layoutKey(index), layout),
    }),
    dispose() {
      flush();
      window.removeEventListener('pagehide', flush);
    },
  };
}
