// From lkjstr 457bf8c web/src/wm/render.ts. Crew's copy adds keyboard tabs (role tab, Enter or Space brings one to
// the front, the arrows walk the bar) and sets flex through the CSSOM, since the page's CSP refuses style attributes.
// Builds pane/split DOM for a layout. Rebuilt only on structural change; resize mutates flex-grow in place.
// A tile that fills the workspace is drawn alone; a folded tile is its strip alone (upright in a row) and holds no body,
// so its tab is off the page like a tab behind another.
import { h, svgIcon } from '../dom';
import { keyCaps } from './keys';
import { filled, type LayoutNode, type PaneNode, type SplitNode, type ViewId, type Zoom } from './layout';
import { closeButton, forgetStrips, strip } from './strip';

export type RenderCtx = {
  title(view: ViewId): string;
  /** A tab whose view lost its stream: its title is marked until it is reloaded. */
  gapped(view: ViewId): boolean;
  onTabDown(view: ViewId, e: PointerEvent, tab: HTMLElement): void;
  onTabKey(view: ViewId): void;
  onClose(view: ViewId): void;
  onPaneMenu(pane: PaneNode, button: HTMLElement): void;
  onAdd(pane: PaneNode): void;
  /** Fills the workspace with the tile, folds it, or (`undefined`) gives it its place again. */
  onZoom(pane: PaneNode, zoom?: Zoom): void;
  canFold(pane: PaneNode): boolean;
  onHandleDown(split: SplitNode, index: number, e: PointerEvent, cells: HTMLElement[]): void;
};
export type Rendered = {
  el: HTMLElement;
  bodies: Map<ViewId, HTMLElement>;
  panes: Map<string, HTMLElement>;
};

/** `only`: the tile drawn alone (a phone shows the focused tile and nothing else). */
export function renderLayout(root: LayoutNode, ctx: RenderCtx, only?: PaneNode): Rendered {
  const out: Rendered = { el: document.createElement('div'), bodies: new Map(), panes: new Map() };
  forgetStrips();
  const max = only ? undefined : filled(root);
  out.el = only
    ? renderPane({ ...only, zoom: undefined }, ctx, out, false, true)
    : max
      ? renderPane(max, ctx, out)
      : root.type === 'pane'
        ? renderPane(root, ctx, out, false, true)
        : renderSplit(root, ctx, out);
  return out;
}

function renderNode(node: LayoutNode, ctx: RenderCtx, out: Rendered, upright = false): HTMLElement {
  return node.type === 'pane'
    ? renderPane(node, ctx, out, node.zoom === 'min' && upright)
    : renderSplit(node, ctx, out);
}

function button(cls: string, label: string, run: () => void, icon: Node | string, extra: Record<string, string | boolean> = {}): HTMLButtonElement {
  return h('button', { type: 'button', class: cls, title: label, 'aria-label': label, onclick: run, ...extra }, icon);
}

/** Between "…" and "+" in every state, so the four never move: maximize, then collapse. The one that is on is accent
 * and undoes itself; the other still acts from there (a collapsed tile maximizes at once). None for a lone tile. */
function zoomButtons(p: PaneNode, ctx: RenderCtx, lone: boolean): HTMLElement[] {
  if (lone) return [];
  const zoomed = (name: string, title: string, on: boolean, zoom?: Zoom, disabled = false): HTMLButtonElement => {
    const b = button(on ? 'tbtn zoom on' : 'tbtn zoom', title, () => ctx.onZoom(p, zoom), svgIcon(name), { 'aria-pressed': on });
    b.disabled = disabled;
    return b;
  };
  const max = p.zoom === 'max';
  const min = p.zoom === 'min';
  return [
    max
      ? zoomed('unfill', `Show every tile (${keyCaps('tileRestore')[0] ?? ''})`, true)
      : zoomed('fill', `Maximize tile (${keyCaps('tileFill')[0] ?? ''})`, false, 'max'),
    min ? zoomed('unfold', 'Open tile', true) : zoomed('fold', 'Collapse tile', false, 'min', !ctx.canFold(p)),
  ];
}

function renderPane(p: PaneNode, ctx: RenderCtx, out: Rendered, upright = false, lone = false): HTMLElement {
  const tab = (view: ViewId): HTMLElement => {
    const close = closeButton(() => 1, () => ctx.onClose(view));
    const front = view === p.active;
    const el: HTMLElement = h(
      'div',
      {
        class: `tab${front ? ' active' : ''}${ctx.gapped(view) ? ' gapped' : ''}`,
        role: 'tab',
        'aria-selected': front,
        tabindex: front ? 0 : -1,
        'data-view': view,
        title: ctx.title(view),
      },
      h('span', null, ctx.title(view)),
      close,
    );
    el.addEventListener('pointerdown', (e) => ctx.onTabDown(view, e, el));
    // Middle click closes at once (and never starts the browser's autoscroll).
    el.addEventListener('mousedown', (e) => void (e.button === 1 && e.preventDefault()));
    el.addEventListener('auxclick', (e) => void (e.button === 1 && ctx.onClose(view)));
    el.addEventListener('keydown', (e) => {
      if (e.target !== el) return;
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        ctx.onTabKey(view);
      } else if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
        const tabs = [...(el.parentElement?.querySelectorAll<HTMLElement>('.tab') ?? [])];
        const next = tabs[(tabs.indexOf(el) + (e.key === 'ArrowRight' ? 1 : -1) + tabs.length) % tabs.length];
        e.preventDefault();
        next?.focus();
      }
    });
    return el;
  };
  const folded = p.zoom === 'min';
  const menu: HTMLElement = button('tbtn', 'Tile menu', () => ctx.onPaneMenu(p, menu), '…', { 'aria-haspopup': 'menu' });
  const add = button('tbtn', 'New tab', () => ctx.onAdd(p), '+');
  const zoom = zoomButtons(p, ctx, lone);
  // The four buttons stand first in every state and never scroll; folded, a press anywhere else on the bar that is not
  // a tab opens the tile too.
  const bar = strip([menu, ...zoom, add], p.tabs.map(tab));
  if (folded) {
    bar.title = 'Open tile';
    const row = bar.querySelector('.tabrow');
    bar.addEventListener('click', (e) => void ((e.target === bar || e.target === row) && ctx.onZoom(p)));
  }
  const cls = `pane${folded ? ' min' : ''}${upright ? ' upright' : ''}${p.zoom === 'max' ? ' max' : ''}`;
  const el = h('div', { class: cls, 'data-pane': p.id }, bar);
  if (!folded) {
    const body = h('div', { class: 'body own', role: 'tabpanel', 'aria-label': ctx.title(p.active), 'data-view': p.active });
    out.bodies.set(p.active, body);
    el.append(body);
  }
  out.panes.set(p.id, el);
  return el;
}

function renderSplit(s: SplitNode, ctx: RenderCtx, out: Rendered): HTMLElement {
  const el = h('div', { class: `split ${s.dir}` });
  const cells: HTMLElement[] = [];
  // A handle moves the nearest open tiles on either side; with none on one side it is only a line.
  const open = s.children.map((c) => !(c.type === 'pane' && c.zoom === 'min'));
  // The open tiles share all the room (flex-grow summing to less than 1 would leave some empty).
  const share = s.sizes.reduce((sum, z, i) => sum + (open[i] ? z : 0), 0) || 1;
  s.children.forEach((child, i) => {
    if (i > 0) {
      const live = open.slice(0, i).includes(true) && open.slice(i).includes(true);
      const handle = h('div', { class: live ? 'handle' : 'handle still', role: 'separator', 'aria-orientation': s.dir === 'row' ? 'vertical' : 'horizontal' });
      if (live) handle.addEventListener('pointerdown', (e) => ctx.onHandleDown(s, i - 1, e, cells));
      el.append(handle);
    }
    const cell = h('div', { class: open[i] ? 'cell' : 'cell min' }, renderNode(child, ctx, out, s.dir === 'row'));
    cell.style.flex = `${(s.sizes[i] ?? 1) / (open[i] ? share : 1)} 1 0px`;
    cells.push(cell);
    el.append(cell);
  });
  return el;
}
