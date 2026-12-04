// Default layouts. Workspace 1 shows the crew at a glance; every other workspace starts as a New tab page. A reset
// gives the same arrangement again.
import { agentTab } from '../registry';
import { NEW_TAB } from './launcher';
import { type LayoutNode, pane, split } from './layout';

/** Workspace 1, chosen by the width at first open. From 1200 px: Agents (with Mail, Ledger, Timers and Queues
 * behind it) over Board at the left, lead over concierge in the middle (lead tops the crew), the feed at the right, 30/45/25. From 760 px:
 * Agents over the feed, and lead over concierge. Below 760 px (a phone) one tile, which is all a phone shows. */
export function homePreset(width = globalThis.innerWidth || 1440): LayoutNode {
  const streams = split('col', [pane([agentTab('lead')]), pane([agentTab('concierge')])], [0.5, 0.5]);
  if (width < 760) return pane(['agents', 'feed', 'mail', 'ledger']);
  if (width < 1200)
    return split('row', [split('col', [pane(['agents', 'board', 'mail', 'ledger', 'timers', 'queues']), pane(['feed'])], [0.6, 0.4]), streams], [0.5, 0.5]);
  return split(
    'row',
    [split('col', [pane(['agents', 'mail', 'ledger', 'timers', 'queues']), pane(['board'])], [0.62, 0.38]), streams, pane(['feed'])],
    [0.3, 0.45, 0.25],
  );
}

export const presetOf = (space = 1, width?: number): LayoutNode => (space === 1 ? homePreset(width) : pane([NEW_TAB]));
