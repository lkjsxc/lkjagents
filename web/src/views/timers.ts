// Timers: preserve the table, recurrence and step-back mark; page at parsed-instant order.
import { h, reconcile, replace } from "../dom";
import { InventoryView, TaskDetail, shortened } from "../inventory-view";
import type { PageContext } from "../nav";
import { interval, jstWhen, parseTime } from "../time";
import type { InventoryRow, TimerRow, TimersData } from "../types";
import { SourceLine, chip, ticking } from "../ui";

type Row = TimerRow & InventoryRow;
interface Item { el: HTMLElement; due: HTMLElement; identity: HTMLElement; detail: TaskDetail; signature: string; following?: string[] }

export function mountTimers(ctx: PageContext): void {
  ctx.setTitle("Timers");
  const sources = new SourceLine(ctx.scope);
  const list = h("div", { class: "ttable", "data-timers": "" });
  const columns = h("div", { class: "trow thead" }, ["Due", "From → to", "Text", "Repeat"].map((text) => h("span", null, text)));
  const items = new Map<string, Item>();
  let previousOrder: string[] = [];
  const view = new InventoryView<Row>("timers", ctx, sources, render, (data) =>
    (data as TimersData).timers.map((row) => ({ ...row, rev: 0, bytes: 0, truncated: [] })));
  replace(ctx.main, h("section", { class: "page timers-page" }, sources.el, view.feedback, list, view.footer));

  function render(): void {
    if (!view.current) return;
    const snapshot = view.current;
    list.dataset.rev = String(snapshot.data.rev);
    list.dataset.generation = snapshot.generation;
    const rows = [...snapshot.data.rows];
    if (!view.bounded) rows.sort((a, b) => a.at - b.at);
    const wanted: Node[] = rows.length ? [columns] : [h("p", { class: "muted empty" }, "No timers.")];
    const seen = new Set<string>();
    for (const row of rows) {
      seen.add(row.key);
      let item = items.get(row.key);
      if (!item) {
        const detail = new TaskDetail("timers", row.key, row, snapshot.generation, render, (full) => {
          if (view.current && (full.generation !== view.current.generation || full.ledger_rev !== view.current.data.rev)) view.scheduleRefresh();
        }, () => view.active);
        item = { el: h("div", { class: "trow", "data-timer": row.key }), due: h("span", { class: "t-due" }), identity: h("span", { class: "mono" }), detail, signature: "" };
        items.set(row.key, item);
      }
      item.following = undefined;
      item.detail.update(row, snapshot.generation);
      if (view.bounded && item.detail.button.parentElement !== item.identity) item.identity.append(item.detail.button);
      const ms = parseTime(row.at_iso) ?? (typeof row.at === "number" ? row.at * 1000 : NaN);
      const overdue = ms < Date.now();
      const signature = snapshot.generation + ":" + (view.bounded ? row.rev : JSON.stringify(row)) + ":" + overdue;
      if (item.signature !== signature) {
        item.signature = signature;
        item.el.dataset.rowRev = String(row.rev);
        const every = typeof row.interval === "number" ? `every ${interval(row.interval)}`
          : typeof row.repeat === "string" ? `every ${row.repeat}` : "once";
        item.detail.button.textContent = jstWhen(ms);
        if (!view.bounded) item.identity.textContent = jstWhen(ms);
        reconcile(item.due, [item.identity, document.createTextNode(" "), ticking("age", ms, "", "", overdue ? "amber" : "muted")]);
        reconcile(item.el, [item.due,
          h("span", { class: "t-route" }, `${row.from ?? "?"} → ${row.to ?? "?"}`),
          h("span", { class: "t-text pre-inline" }, row.text ?? "", shortened(row)),
          h("span", { class: "t-repeat" }, every,
            row.step_back !== undefined && row.step_back !== null ? [" ", chip(`step-back ${row.step_back}`, "accent")] : null),
        ]);
      }
      wanted.push(item.el);
      if (item.detail.open) wanted.push(item.detail.el);
    }
    for (const [key, item] of items) {
      if (seen.has(key)) continue;
      item.signature = "";
      if (item.detail.open) {
        item.detail.update(null, snapshot.generation);
        if (item.following === undefined) {
          const at = previousOrder.indexOf(key);
          item.following = at < 0 ? [] : previousOrder.slice(at + 1);
        }
        const next = item.following.find((id) => seen.has(id));
        const at = next ? wanted.indexOf(items.get(next)!.el) : -1;
        if (at < 0) wanted.push(item.detail.el); else wanted.splice(at, 0, item.detail.el);
      } else items.delete(key);
    }
    reconcile(list, wanted);
    previousOrder = snapshot.data.rows.map((row) => row.key);
  }
  view.start();
}
