// Structural work waits until the IME has committed its final input event. Status and list updates can
// continue in place. This protects the retained textarea from a same-turn detach/reappend by the WM.
const active = new Map<EventTarget, number>();
let epoch = 0;
const pending = new Map<object, () => void>();
export const isComposingText = (): boolean => active.size > 0;
export function afterComposition(owner: object, action: () => void): boolean {
  if (!active.size) return false;
  pending.set(owner, action);
  return true;
}
export function forgetCompositionWork(owner: object): void { pending.delete(owner); }
document.addEventListener("compositionstart", (event) => {
  if ((event.target as Element | null)?.closest?.("textarea, input, [contenteditable]")) active.set(event.target!, ++epoch);
}, true);
document.addEventListener("compositionend", (event) => {
  const target = event.target;
  const ended = target ? active.get(target) : undefined;
  requestAnimationFrame(() => {
    if (!target || ended === undefined || active.get(target) !== ended) return;
    active.delete(target);
    if (active.size) return;
    const actions = [...pending.values()];
    pending.clear();
    for (const action of actions) action();
  });
}, true);
