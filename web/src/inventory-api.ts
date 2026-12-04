// The Ledger cursor contract, shared by bounded Store Queues and Timers.
import { fetchCursorPage, getJson, HttpError } from "./api";
import { validHandle } from "./ledger-api";
import type { InventoryData, InventoryRow, Snapshot } from "./types";

export type InventoryKind = "queues" | "timers";

export async function inventoryHead<T extends InventoryRow>(view: InventoryKind, limit = 200): Promise<Snapshot<InventoryData<T>>> {
  return getJson("api/snapshot", { view, limit });
}

export async function inventoryPage<T extends InventoryRow>(
  view: InventoryKind, head: Snapshot<InventoryData<T>>, limit = 200,
): Promise<Snapshot<InventoryData<T>>> {
  const after = head.data.next;
  if (after === null || !validHandle(after)) throw new Error("Inventory has no valid next page.");
  const page = await fetchCursorPage(view, head, after, limit);
  if (page.data.total !== head.data.total) throw new Error("Inventory page does not match its head.");
  return page;
}

export function appendInventory<T extends InventoryRow>(
  head: Snapshot<InventoryData<T>>, page: Snapshot<InventoryData<T>>,
): Snapshot<InventoryData<T>> {
  if (head.generation !== page.generation || head.data.rev !== page.data.rev) throw new HttpError(409, "ledger changed");
  const seen = new Set(head.data.rows.map((row) => row.key));
  if (page.data.rows.length === 0) throw new Error("Inventory page made no progress.");
  for (const row of page.data.rows) {
    if (seen.has(row.key)) throw new Error("Inventory page repeated a task.");
    seen.add(row.key);
  }
  const rows = [...head.data.rows, ...page.data.rows];
  if (rows.length > head.data.total || (page.data.next === null && rows.length !== head.data.total)) {
    throw new Error("Inventory page has an inconsistent end.");
  }
  // Keep the original head's stream floor, even when later pages cover newer unrelated events.
  return { ...head, data: { ...head.data, rows, next: page.data.next } };
}
