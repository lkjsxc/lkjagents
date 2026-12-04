// Minimal observable value (lkjstr 457bf8c web/src/shared/signal.ts).
export type Signal<T> = {
  get(): T;
  set(value: T): void;
  subscribe(fn: (value: T) => void): () => void;
};

export function createSignal<T>(initial: T): Signal<T> {
  let value = initial;
  const subs = new Set<(value: T) => void>(); // bound: one entry per live subscriber
  return {
    get: () => value,
    set(next) {
      if (Object.is(next, value)) return;
      value = next;
      for (const fn of [...subs]) fn(value);
    },
    subscribe(fn) {
      subs.add(fn);
      return () => subs.delete(fn);
    },
  };
}
