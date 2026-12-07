// From lkjstr 457bf8c web/src/wm/closed.ts, without reset batches (crew tabs hold nothing typed).
// The tabs closed in one workspace, newest last, each with the state it left and where it was, so it can be opened
// again as it was. Kept on this device: a reload does not forget them. Every change starts from what is stored.
import { viewOf } from '../registry';
import { kv } from './kv';

export type ClosedTab = {
  readonly kind: string;
  readonly state: object;
  readonly pane: string;
  readonly index: number;
};
export type Closed = {
  push(tab: ClosedTab): void;
  pop(): ClosedTab | undefined;
  size(): number;
};

const CLOSED_MAX = 20;

/** What is stored, as far as it can still be opened (a kind that no longer exists is dropped). */
export function parseClosed(value: unknown): ClosedTab[] {
  if (!Array.isArray(value)) return [];
  const list: ClosedTab[] = [];
  for (const c of value) {
    const x = c as Partial<ClosedTab> | null;
    if (
      typeof x !== 'object' ||
      x === null ||
      typeof x.kind !== 'string' ||
      typeof x.state !== 'object' ||
      x.state === null ||
      typeof x.pane !== 'string' ||
      !Number.isInteger(x.index) ||
      (x.index ?? -1) < 0
    ) continue;
    const kind = x.kind === 'post' ? 'timeline' : x.kind;
    if (!viewOf(kind)) continue;
    const state = x.kind === 'post' ? { route: { page: 'timeline', parts: [], params: new URLSearchParams() } } : x.state;
    list.push({ kind, state, pane: x.pane, index: x.index as number });
  }
  return list.slice(-CLOSED_MAX);
}

/** The closed tabs of workspace `space`, read from storage on every call. */
export function createClosed(space: string): Closed {
  const key = `closed:${space}`;
  const read = (): ClosedTab[] => parseClosed(kv.get(key));
  const write = (list: readonly ClosedTab[]): void => (list.length ? kv.set(key, list.slice(-CLOSED_MAX)) : kv.remove(key));
  return {
    push: (tab) => write([...read(), tab]),
    pop() {
      const list = read();
      const tab = list.pop();
      if (tab) write(list);
      return tab;
    },
    size: () => read().length,
  };
}
