// Ledger reads are bounded and tied to one accepted generation/revision. No full source name becomes a URL.
import { fetchCursorPage, getJson, getText, HttpError } from "./api";
import type { LedgerData, LedgerOwners, Snapshot } from "./types";

export const LEDGER_STATUSES = ["active", "ready", "paused", "monitoring", "blocked", "done", "other"];
export interface LedgerFilter { status: string | null; owner: string | null }
export interface LedgerWindow {
  snapshot: Snapshot<LedgerData>;
  owners: LedgerOwners;
  ownerQuery: string;
}
export interface RawField { name: string; raw: string }
export interface LedgerItem {
  generation: string;
  ledger_rev: number;
  key: string;
  rev: number;
  bytes: number;
  truncated: false;
  fields: RawField[];
}

const encoder = new TextEncoder();
type Params = Record<string, string | number | null | undefined>;

export function validHandle(value: string): boolean {
  if (value.startsWith("~")) return value === "~" || /^~[A-Za-z0-9_-]{43}$/.test(value);
  return value.length > 0 && encoder.encode(value).length <= 128 && !/["\\\x00-\x1f]/.test(value);
}

export function ownerQuery(value: string): string {
  let out = "";
  let bytes = 0;
  for (const ch of value) {
    const size = encoder.encode(ch).length;
    if (bytes + size > 128) break;
    out += ch;
    bytes += size;
  }
  return out;
}

function bounded(path: string, params: Params): Params {
  const q = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value !== null && value !== undefined) q.set(key, String(value));
  if (encoder.encode(path + "?" + q.toString()).length >= 2048) throw new Error("Ledger request is too long.");
  return params;
}

function filterParams(filter: LedgerFilter): Params {
  if (filter.status !== null && !LEDGER_STATUSES.includes(filter.status)) throw new HttpError(400, "invalid Ledger status");
  if (filter.owner !== null && !validHandle(filter.owner)) throw new HttpError(400, "invalid owner handle");
  return { view: "ledger", status: filter.status, owner: filter.owner };
}

export async function ledgerHead(filter: LedgerFilter, limit = 200): Promise<Snapshot<LedgerData>> {
  return getJson("api/snapshot", bounded("api/snapshot", { ...filterParams(filter), limit }));
}

export async function ledgerPage(head: Snapshot<LedgerData>, limit = 200): Promise<Snapshot<LedgerData>> {
  const after = head.data.next;
  if (after === null || !validHandle(after)) throw new Error("Ledger has no valid next page.");
  const filter = { status: head.data.filter.status, owner: head.data.filter.owner?.key ?? null };
  const params = bounded("api/page", { ...filterParams(filter), after, gen: head.generation, rev: head.data.rev, limit });
  const page = await fetchCursorPage("ledger", head, after, limit, params);
  if (page.data.total !== head.data.total || page.data.matched !== head.data.matched ||
      page.data.filter.status !== filter.status || (page.data.filter.owner?.key ?? null) !== filter.owner) {
    throw new Error("Ledger page does not match its head.");
  }
  return page;
}

export function appendLedger(head: Snapshot<LedgerData>, page: Snapshot<LedgerData>): Snapshot<LedgerData> {
  const seen = new Set(head.data.tasks.map((row) => row.key));
  if (page.data.tasks.length === 0) throw new Error("Ledger page made no progress.");
  for (const row of page.data.tasks) {
    if (seen.has(row.key)) throw new Error("Ledger page repeated a task.");
    seen.add(row.key);
  }
  const tasks = [...head.data.tasks, ...page.data.tasks];
  if (tasks.length > head.data.matched || (page.data.next === null && tasks.length !== head.data.matched)) {
    throw new Error("Ledger page has an inconsistent end.");
  }
  return { ...head, data: { ...head.data, tasks, next: page.data.next } };
}

export async function ledgerOwners(head: Snapshot<LedgerData>, query: string, after: string | null = null): Promise<LedgerOwners> {
  if (ownerQuery(query) !== query || (after !== null && !validHandle(after))) throw new HttpError(400, "invalid owner page query");
  const page = await getJson<LedgerOwners>("api/page", bounded("api/page", {
    view: "ledger", facet: "owner", gen: head.generation, rev: head.data.rev, q: query || null, after, limit: 100,
  }));
  if (page.rev !== head.data.rev) throw new HttpError(409, "ledger changed");
  return page;
}

/** A null target loads one head. Refreshing a window walks to its previous length before exposing anything. */
export async function ledgerWindow(
  filter: LedgerFilter, target: number | null, query: string, active: () => boolean,
): Promise<LedgerWindow> {
  const check = () => { if (!active()) throw new DOMException("Superseded Ledger read", "AbortError"); };
  check();
  let snapshot = await ledgerHead(filter, target === null || target === 0 ? 200 : Math.min(200, target));
  check();
  while (target !== null && snapshot.data.tasks.length < target && snapshot.data.next !== null) {
    const page = await ledgerPage(snapshot, Math.min(200, target - snapshot.data.tasks.length));
    check();
    snapshot = appendLedger(snapshot, page);
  }
  const owners = query
    ? await ledgerOwners(snapshot, query)
    : { ...snapshot.data.owners, rev: snapshot.data.rev, matched_groups: snapshot.data.owners.groups };
  check();
  return { snapshot, owners, ownerQuery: query };
}

export async function ledgerItem(key: string, view: "ledger" | "queues" | "timers" = "ledger"): Promise<LedgerItem> {
  if (!validHandle(key)) throw new HttpError(400, "invalid task handle");
  const text = await getText("api/item", bounded("api/item", { view, key }));
  // Metadata can be parsed normally. The task must retain stored field order and exact numeric tokens.
  const meta = JSON.parse(text) as Omit<LedgerItem, "fields">;
  const task = rawFields(text).find((field) => field.name === "task");
  if (!task || meta.key !== key || meta.truncated !== false) throw new Error("Invalid Ledger item.");
  return {
    generation: meta.generation, ledger_rev: meta.ledger_rev, key: meta.key, rev: meta.rev,
    bytes: meta.bytes, truncated: false, fields: rawFields(task.raw),
  };
}

/** Scan already validated JSON without materializing a task object (integer-like keys and wide numbers stay exact). */
export function rawFields(text: string): RawField[] {
  let at = 0;
  const space = () => { while (/\s/.test(text[at] ?? "") && at < text.length) at++; };
  space();
  if (text[at++] !== "{") throw new Error("Ledger task is not an object.");
  const fields: RawField[] = [];
  for (;;) {
    space();
    if (text[at] === "}") return fields;
    const start = at;
    if (text[at++] !== '"') throw new Error("Invalid Ledger field.");
    while (at < text.length) {
      const ch = text[at++];
      if (ch === "\\") at++;
      else if (ch === '"') break;
    }
    const name = JSON.parse(text.slice(start, at)) as string;
    space();
    if (text[at++] !== ":") throw new Error("Invalid Ledger field.");
    space();
    const valueStart = at;
    let depth = 0;
    let quoted = false;
    while (at < text.length) {
      const ch = text[at];
      if (quoted) {
        if (ch === "\\") { at += 2; continue; }
        if (ch === '"') quoted = false;
      } else if (ch === '"') quoted = true;
      else if (ch === "{" || ch === "[") depth++;
      else if (ch === "}" || ch === "]") {
        if (depth === 0) break;
        depth--;
      } else if (ch === "," && depth === 0) break;
      at++;
    }
    fields.push({ name, raw: text.slice(valueStart, at).trim() });
    space();
    if (text[at] === "}") return fields;
    if (text[at++] !== ",") throw new Error("Invalid Ledger field.");
  }
}

export function fieldText(field: RawField): string {
  return field.raw.startsWith('"') ? JSON.parse(field.raw) as string : field.raw;
}
