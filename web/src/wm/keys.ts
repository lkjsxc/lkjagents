// The window keys, in one table (lkjstr 457bf8c web/src/shared/keys.ts and platform.ts, cut to the WM's own).
// Handlers ask `pressed` with an id from this table, so the titles that name a key say what the keys do.
import { SPACES } from "./spaces";

type Binding = {
  /** Any of these (`Mod` is ⌘ on Apple devices and Ctrl elsewhere). */
  readonly combos: readonly string[];
  /** The combos are one run (workspace 1 to 9): listed as the first and the last. */
  readonly run?: boolean;
  /** A press that may repeat while held (moving); everything else acts once per press. */
  readonly held?: boolean;
};
const one = (...combos: string[]): Binding => ({ combos });
const held = (...combos: string[]): Binding => ({ combos, held: true });

export const KEYS = {
  post: one("N"),
  send: one("Mod+Enter"),
  workspace: { combos: Array.from({ length: SPACES }, (_, i) => `Alt+Shift+${i + 1}`), run: true },
  tabPrev: held("Alt+Shift+ArrowLeft"),
  tabNext: held("Alt+Shift+ArrowRight"),
  tilePrev: held("Alt+Shift+ArrowUp"),
  tileNext: held("Alt+Shift+ArrowDown"),
  tabToTile: one("Alt+Shift+Enter"),
  tabNew: one("Alt+Shift+N"),
  tabClose: one("X", "Alt+Shift+W"),
  tabSearch: one("O"),
  tabReopen: one("Alt+Shift+T"),
  tileFill: one("Alt+Shift+F"),
  tileRestore: one("Escape"),
  launcherPick: one("Enter"),
  launcherClose: one("Escape"),
  menuClose: one("Escape"),
  back: one("Escape"),
} as const satisfies Record<string, Binding>;
export type KeyId = keyof typeof KEYS;

export const isApple = (platform = globalThis.navigator?.platform ?? ""): boolean => /Mac|iPhone|iPad|iPod/.test(platform);

/** A combo as this device prints it: ⌘ ⌥ ⇧ only on Apple devices, Ctrl / Alt / Shift everywhere else. */
export function keyLabel(combo: string, apple = isApple()): string {
  const names: Record<string, string> = { ArrowLeft: "←", ArrowRight: "→", ArrowUp: "↑", ArrowDown: "↓", Escape: "Esc" };
  const parts = combo.split("+").map((p) => names[p] ?? p);
  if (!apple) return parts.map((p) => (p === "Mod" ? "Ctrl" : p)).join("+");
  const sym: Record<string, string> = { Mod: "⌘", Ctrl: "⌃", Alt: "⌥", Shift: "⇧", Enter: "↩" };
  return parts.map((p) => sym[p] ?? p).join("");
}

/** Whether a key event is `combo`; letters and digits match the physical key. */
function matches(e: KeyboardEvent, combo: string, apple = isApple()): boolean {
  const parts = combo.split("+");
  const key = parts.pop() ?? "";
  const want = new Set(parts.map((p) => (p === "Mod" ? (apple ? "Meta" : "Ctrl") : p)));
  if (e.altKey !== want.has("Alt") || e.ctrlKey !== want.has("Ctrl") || e.metaKey !== want.has("Meta")) return false;
  if (key.length > 1) return e.shiftKey === want.has("Shift") && e.key === key;
  if (e.shiftKey !== want.has("Shift")) return false;
  return e.code === (/\d/.test(key) ? `Digit${key}` : `Key${key.toUpperCase()}`);
}

/** Whether the key goes into a field: nothing but the field's own keys may act on it. */
export const typing = (e: Event): boolean => Boolean((e.target as Element | null)?.closest?.("input, textarea, select, [contenteditable]"));
/** Text is being composed (Japanese input): the key belongs to the input method. */
const composing = (e: KeyboardEvent): boolean => e.isComposing || e.keyCode === 229;

/** Which of the binding's combos the event is (-1: none). Never during composition, never as a repeat of a key
 * that does not move something. */
export function pressedAt(e: KeyboardEvent, id: KeyId): number {
  const b: Binding = KEYS[id];
  if (composing(e) || (e.repeat && !b.held)) return -1;
  return b.combos.findIndex((c) => matches(e, c));
}
export const pressed = (e: KeyboardEvent, id: KeyId): boolean => pressedAt(e, id) >= 0;

/** The key caps of a binding: each alternative, or the two ends of a run. */
export function keyCaps(id: KeyId): string[] {
  const b: Binding = KEYS[id];
  const caps = b.combos.map((c) => keyLabel(c));
  return b.run ? [`${caps[0]} … ${(b.combos[b.combos.length - 1] ?? "").split("+").pop()}`] : caps;
}
