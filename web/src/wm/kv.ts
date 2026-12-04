// What the UI keeps on this device: layouts, closed tabs and each tab's own state, one JSON value per key under
// `crew:` in localStorage. Reads are synchronous, so the first frame already shows the saved arrangement. Storage
// that the browser refuses keeps working for this page only. (lkjstr 457bf8c web/src/shared/storage.ts.)
const PREFIX = "crew:";
const memory = new Map<string, string>(); // bound: used only when the browser refuses storage; one entry per key

const backend = (): Storage | null => {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
};
const parse = (raw: string | null | undefined): unknown => {
  if (raw === null || raw === undefined) return undefined;
  try {
    return JSON.parse(raw);
  } catch {
    return undefined;
  }
};

export const kv = {
  get(key: string): unknown {
    try {
      return parse(memory.get(key) ?? backend()?.getItem(PREFIX + key));
    } catch {
      return undefined;
    }
  },
  /** Persist or fail. Used for owner intent; a success also invalidates any stale WM memory fallback. */
  setDurable(key: string, value: unknown): boolean {
    try {
      const s = backend();
      if (!s) return false;
      s.setItem(PREFIX + key, JSON.stringify(value));
      memory.delete(key);
      return true;
    } catch { return false; }
  },
  set(key: string, value: unknown): void {
    const raw = JSON.stringify(value);
    try {
      const s = backend();
      if (s) {
        s.setItem(PREFIX + key, raw);
        memory.delete(key);
      } else memory.set(key, raw);
    } catch {
      memory.set(key, raw); // quota: this page only
    }
  },
  remove(key: string): void {
    try {
      backend()?.removeItem(PREFIX + key);
    } catch {
      /* nothing kept to remove */
    }
    memory.delete(key);
  },
};
