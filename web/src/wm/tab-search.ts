// From lkjstr 457bf8c web/src/wm/tab-search.ts, without people search. One key opens a small field over the current
// tile. It filters the tabs open in every workspace and, under them, everything a new tab could be (the same choices
// as the New tab page). The arrows walk the list, Enter goes to the first or the chosen one: an open tab comes to the
// front, a kind opens beside it.
import { h, replace } from '../dom';
import { kindOf } from '../registry';
import { CHOICES, loadAgents } from './choices';
import { matchesWords, titleRank } from './launcher';
import { openPopover } from './menus';

export type TabFinder = {
  /** The tile the field opens over. */
  anchor(): HTMLElement;
  /** Every open tab with its title, in tile order; `here`: in the current tile; `workspace`: in another one. */
  tabs(): readonly { tab: string; title: string; here?: boolean; workspace?: number }[];
  show(tab: string, workspace?: number): void;
  /** A new tab in the current tile, in front. */
  open(kind: string, state?: object): void;
};
type Hit = { title: string; hint: string; go(): void; open: boolean; workspace?: number };

/** What the typed text finds: open tabs first, then the kinds a tab can be. */
export function tabHits(api: Pick<TabFinder, 'tabs' | 'show' | 'open'>, typed: string): Hit[] {
  const text = typed.trim();
  const tabs = api
    .tabs()
    .filter(({ tab, title }) => matchesWords(`${title} ${kindOf(tab)} ${tab}`.toLowerCase(), text))
    .map(({ tab, title, workspace }): Hit => ({ title, hint: '', open: true, workspace, go: () => api.show(tab, workspace) }));
  const open = new Set(api.tabs().filter((t) => !t.workspace).map((t) => t.title));
  const kinds = CHOICES.choices()
    .filter((c) => !open.has(c.title))
    .filter((c) => matchesWords(c.search, text))
    .sort((a, b) => titleRank(b.title, text) - titleRank(a.title, text));
  return [...tabs, ...kinds.map((c): Hit => ({ title: c.title, hint: c.hint, open: false, go: () => api.open(c.kind, c.state) }))];
}

let closeSearch: (() => void) | undefined;
export function openTabSearch(layer: HTMLElement, api: TabFinder): void {
  if (closeSearch) return closeSearch();
  const list = h('div', { class: 'tlist', role: 'listbox' });
  let hits: Hit[] = [];
  let at = 0;
  const pick = (hit: Hit | undefined): void => {
    if (!hit) return;
    close();
    hit.go();
  };
  const draw = (): void => {
    hits = tabHits(api, field.value);
    at = Math.min(at, Math.max(0, hits.length - 1));
    replace(
      list,
      hits.length
        ? hits.map((hit, i) =>
            h(
              'button',
              {
                type: 'button',
                class: `titem${i === at ? ' on' : ''}${hit.open ? ' open' : ''}${!hit.open && hits[i - 1]?.open ? ' first' : ''}`,
                role: 'option',
                'aria-selected': i === at,
                tabindex: -1,
                onclick: () => pick(hit),
              },
              h('span', { class: 'clip', title: hit.title }, hit.title),
              hit.workspace ? h('span', { class: 'tworkspace' }, String(hit.workspace)) : null,
              hit.hint ? h('span', { class: 'muted clip', title: hit.hint }, hit.hint) : null,
            ),
          )
        : h('div', { class: 'empty' }, 'Nothing matches.'),
    );
    list.querySelector('.on')?.scrollIntoView({ block: 'nearest' });
  };
  const field = h('input', {
    type: 'search',
    placeholder: 'Find a tab, view or agent',
    'aria-label': 'Find a tab, view or agent',
    oninput: () => {
      at = 0;
      draw();
    },
    onkeydown: (e: Event) => {
      const ev = e as KeyboardEvent;
      if (ev.isComposing || ev.keyCode === 229) return; // Enter that confirms Japanese input is not a choice
      const dir = ev.key === 'ArrowDown' ? 1 : ev.key === 'ArrowUp' ? -1 : 0;
      if (dir && hits.length) ev.preventDefault(), (at = (at + dir + hits.length) % hits.length), draw();
      if (ev.key === 'Enter') ev.preventDefault(), pick(hits[at]);
    },
  });
  const off = loadAgents(draw);
  const el = h('div', { class: 'tsearch' }, field, list);
  const close = openPopover(layer, api.anchor(), el, {
    panel: true,
    closed: () => {
      off();
      closeSearch = undefined;
    },
  });
  closeSearch = close;
  draw();
  field.focus({ preventScroll: true });
}
