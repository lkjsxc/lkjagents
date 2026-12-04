// Small per-tab state (which sub-page a tab shows, its filters, where it was scrolled), one stored key per tab
// instance (lkjstr 457bf8c web/src/shared/view-state.ts, without the composer companions).
import { kv } from "./kv";

const key = (instance: string): string => `view:${instance}`;

export function loadViewState<T extends object>(instance: string): Partial<T> {
  const value = kv.get(key(instance));
  return typeof value === "object" && value !== null ? (value as Partial<T>) : {};
}
export const saveViewState = (instance: string, state: object): void => kv.set(key(instance), state);
export const saveViewSlice = (instance: string, slice: string, value: unknown): void =>
  kv.set(key(instance), { ...loadViewState(instance), [slice]: value });
export const dropViewState = (instance: string): void => kv.remove(key(instance));
