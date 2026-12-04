// What a new tab could be (the New tab page and tab search): each view kind once, and every live agent by name.
import { ownerPostAvailable } from '../capabilities';
import { sharedTabsAvailable } from '../shared-tabs';
import { getJson } from '../api';
import type { Route } from '../nav';
import { VIEWS } from '../registry';
import type { AgentsData, Snapshot } from '../types';
import type { Choice, LauncherApi } from './launcher';

const KINDS = ['agents', 'feed', 'board', 'mail', 'ledger', 'timers', 'queues'];
let names: string[] = [];
const listeners = new Set<() => void>(); // bound: one per open New tab page or tab search

/** Asks the server who is live, once per New tab page or tab search, and redraws the choices. */
export function loadAgents(then: () => void): () => void {
  listeners.add(then);
  void getJson<Snapshot<AgentsData>>('api/snapshot', { view: 'agents' }).then(
    (s) => {
      names = s.data.agents.map((a) => a.name);
      for (const fn of listeners) fn();
    },
    () => undefined,
  );
  return () => listeners.delete(then);
}

const agentRoute = (name: string): Route => ({ page: 'agent', parts: [name, 'stream'], params: new URLSearchParams() });

export const CHOICES: Pick<LauncherApi, 'choices' | 'typed'> = {
  choices: (): Choice[] => [
    ...[...KINDS, ...(ownerPostAvailable() ? ["post", "timeline"] : []), ...(sharedTabsAvailable() ? ["files"] : [])].map((kind) => {
      const v = VIEWS[kind]!;
      return { kind, title: v.title, hint: v.hint, search: `${v.title} ${kind} ${v.hint}`.toLowerCase() };
    }),
    ...names.map((name) => ({ kind: 'agent', title: name, hint: 'Agent', search: `${name} agent`.toLowerCase(), state: { name, route: agentRoute(name) } })),
  ],
  typed: () => [],
};
