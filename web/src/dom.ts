// Tiny DOM helpers. Text always goes in through textContent, never innerHTML, so crew content is never markup.

export type Child = Node | string | number | null | undefined | false | readonly Child[];
type Attrs = Record<string, string | number | boolean | null | undefined | EventListener | ((e: never) => void)>;

export function h<K extends keyof HTMLElementTagNameMap>(tag: K, attrs?: Attrs | null, ...children: Child[]): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v as EventListener);
      else if (k === "value" && el instanceof HTMLInputElement) el.value = String(v ?? "");
      else if (k === "checked" && el instanceof HTMLInputElement) el.checked = v === true;
      // ARIA states are words: aria-pressed="false" is a switch that is off; a missing one is no switch.
      else if (typeof v === "boolean" && k.startsWith("aria-")) el.setAttribute(k, String(v));
      else if (v === null || v === undefined || v === false) continue;
      else if (k === "class") el.className = String(v);
      else el.setAttribute(k, v === true ? "" : String(v));
    }
  }
  append(el, children);
  return el;
}

export function append(el: Node, children: readonly Child[]): void {
  for (const c of children) {
    if (c === null || c === undefined || c === false) continue;
    if (Array.isArray(c)) append(el, c);
    else if (c instanceof Node) el.appendChild(c);
    else el.appendChild(document.createTextNode(String(c)));
  }
}

export function clear(el: Element): void {
  while (el.firstChild) el.removeChild(el.firstChild);
}

export function replace(el: Element, ...children: Child[]): void {
  clear(el);
  append(el, children);
}

export function svgIcon(name: string): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", `icon i-${name}`);
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", ICONS[name] ?? "");
  svg.appendChild(path);
  return svg;
}

const ICONS: Record<string, string> = {
  post: "M12 20h9M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z",
  timeline: "M4 5h12a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H9l-4 3v-3H4zM8 9h6M8 12h4",
  lock: "M6 10h12v11H6zM8 10V6a4 4 0 0 1 8 0v4",
  attach: "M20 11.5l-8.2 8.2a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7l-8.4 8.4a1.7 1.7 0 0 1-2.4-2.4l7.7-7.7",
  agents: "M8 11a3 3 0 1 0 0-6 3 3 0 0 0 0 6zm8 0a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM2 19c0-3 3-5 6-5s6 2 6 5M14 14.5c.6-.3 1.3-.5 2-.5 3 0 6 2 6 5",
  feed: "M4 6h16M4 12h16M4 18h10",
  mail: "M3 6h18v12H3zM3 7l9 6 9-6",
  ledger: "M6 3h12v18H6zM9 8h6M9 12h6M9 16h4",
  board: "M4 20V10M10 20V4M16 20v-7M22 20H2",
  timers: "M12 21a8 8 0 1 0 0-16 8 8 0 0 0 0 16zM12 9v4l3 2M9 2h6",
  queues: "M4 5h16v4H4zM4 11h16v4H4zM4 17h10v3H4z",
  more: "M5 12h.01M12 12h.01M19 12h.01",
  fill: "M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5",
  unfill: "M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5",
  fold: "M6 15l6-6 6 6",
  unfold: "M6 9l6 6 6-6",
  search: "M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14zM20 20l-4-4",
  files: "M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1z",
  folder: "M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1z",
  file: "M6 3h8l4 4v14H6zM14 3v4h4",
  doc: "M6 3h8l4 4v14H6zM14 3v4h4M9 12h6M9 16h6",
  image: "M4 4h16v16H4zM4 16l5-5 4 4 2-2 5 5M17 9a2 2 0 1 1-4 0 2 2 0 0 1 4 0z",
  clock: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18zM12 7v5l3 2",
  refresh: "M20 11a8 8 0 0 0-14.6-4.5M4 4v3h3M4 13a8 8 0 0 0 14.6 4.5M20 20v-3h-3",
  pin: "M9 4h6l-1 6 3 3H7l3-3zM12 13v7",
  share: "M4 7h6l2 2h8v10H4zM4 7V5h6",
  stream: "M4 6h10M4 10h16M4 14h12M4 18h8",
  close: "M7 7l10 10M17 7L7 17",
};

/** Preserve keyed controls, open folds and focus while updating their order. */
export function reconcile(parent: HTMLElement, wanted: Node[]): void {
  const active = document.activeElement instanceof HTMLElement && parent.contains(document.activeElement)
    ? document.activeElement : null;
  const keep = new Set(wanted);
  for (const old of [...parent.childNodes]) if (!keep.has(old)) old.remove();
  let cursor = parent.firstChild;
  for (const node of wanted) {
    if (node === cursor) cursor = cursor.nextSibling;
    else {
      // A moved disclosure can keep its DOM identity while browsers reset its scrollers.
      const scrolling = node instanceof HTMLElement && node.isConnected
        ? [node, ...node.querySelectorAll<HTMLElement>("*")]
          .filter((element) => element.scrollTop !== 0 || element.scrollLeft !== 0)
          .map((element) => ({ element, top: element.scrollTop, left: element.scrollLeft })) : [];
      parent.insertBefore(node, cursor);
      for (const { element, top, left } of scrolling) {
        element.scrollTop = top;
        element.scrollLeft = left;
      }
    }
  }
  // Moving an existing row can blur its focused control even though its identity survives.
  if (active?.isConnected && document.activeElement !== active) active.focus({ preventScroll: true });
}
