// Queues: existing per-stream cards, with complete-cut open counts and stable task identities.
import { h, reconcile, replace } from "../dom";
import { InventoryView, TaskDetail, shortened } from "../inventory-view";
import type { PageContext } from "../nav";
import type { InventoryRow, QueueRow, QueuesData } from "../types";
import { SourceLine, chip, foldedText, when } from "../ui";

type Row = QueueRow & InventoryRow;
interface Item { el: HTMLElement; head: HTMLElement; identity: HTMLElement; detail: TaskDetail; signature: string; stream: string; following?: string[] }

export function mountQueues(ctx: PageContext): void {
  ctx.setTitle("Queues");
  const sources = new SourceLine(ctx.scope);
  const body = h("div", { class: "queues", "data-queues": "" });
  const items = new Map<string, Item>();
  let previousOrder: string[] = [];
  const cards = new Map<string, { el: HTMLElement; title: HTMLElement; list: HTMLElement }>();
  const view = new InventoryView<Row>("queues", ctx, sources, render, (data) =>
    (data as QueuesData).queues.flatMap((section) => section.items.map((item) => ({
      ...item, stream: item.stream ?? section.stream, key: `${item.stream ?? section.stream}:${item.id}`,
      rev: 0, bytes: 0, truncated: [],
    }))));
  replace(ctx.main, h("section", { class: "page queues-page" }, sources.el, view.feedback, body, view.footer));

  function render(): void {
    if (!view.current) return;
    const snapshot = view.current;
    body.dataset.rev = String(snapshot.data.rev);
    body.dataset.generation = snapshot.generation;
    const groups = new Map<string, Row[]>();
    for (const row of snapshot.data.rows) {
      const key = row.stream_key ?? row.stream;
      const group = groups.get(key) ?? [];
      group.push(row);
      groups.set(key, group);
    }
    const sections = [...groups.entries()];
    if (!view.bounded) sections.sort(([a], [b]) => a.localeCompare(b));
    const wanted: Node[] = [];
    const seen = new Set<string>();
    const cardNodes = new Map<string, Node[]>();
    for (const [key, rows] of sections) {
      if (!view.bounded) rows.sort((a, b) => b.id - a.id);
      const first = rows[0];
      const open = view.bounded ? first.stream_open! : rows.filter((row) => row.status === "open").length;
      let card = cards.get(key);
      if (!card) {
        const title = h("h2");
        const list = h("ul", { class: "plain qlist" });
        card = { title, list, el: h("section", { class: "card", "data-queue": key }, title, list) };
        cards.set(key, card);
      }
      replace(card.title, h("span", { class: "mono" }, first.stream ?? ""), " ",
        h("span", { class: open ? "accent-text" : "muted" }, `${open} open`));
      card.el.dataset.open = String(open);
      const nodes: Node[] = [];
      for (const row of rows) {
        seen.add(row.key);
        let item = items.get(row.key);
        if (!item) {
          const detail = new TaskDetail("queues", row.key, row, snapshot.generation, render, (full) => {
            if (view.current && (full.generation !== view.current.generation || full.ledger_rev !== view.current.data.rev)) view.scheduleRefresh();
          }, () => view.active);
          item = { el: h("li"), head: h("div", { class: "q-head" }), identity: h("span", { class: "mono" }), detail, signature: "", stream: key };
          items.set(row.key, item);
        }
        item.following = undefined;
        item.stream = key;
        item.detail.update(row, snapshot.generation);
        if (view.bounded && item.detail.button.parentElement !== item.identity) item.identity.append(item.detail.button);
        const signature = snapshot.generation + ":" + (view.bounded ? row.rev : JSON.stringify(row));
        if (item.signature !== signature) {
          item.signature = signature;
          item.el.className = `qitem q-${row.status ?? "unknown"}`;
          item.el.dataset.queueItem = row.key;
          item.el.dataset.rowRev = String(row.rev);
          item.detail.button.textContent = `#${row.id}`;
          if (!view.bounded) item.identity.textContent = `#${row.id}`;
          reconcile(item.head, [item.identity,
            chip(row.status ?? "unknown", row.status === "open" ? "accent" : ""),
            ...(row.added ? [h("span", null, "added ", when(row.added))] : []),
            ...(row.done ? [h("span", null, "done ", when(row.done))] : []),
          ]);
          const preview: Node[] = [item.head, foldedText(String(row.text ?? ""), 12, "pre")];
          const notice = shortened(row);
          if (notice) preview.push(notice);
          if (typeof row.summary === "string") preview.push(h("details", { class: "fold verbatim" },
            h("summary", null, "Done report (as written by the stream)"), h("div", { class: "pre" }, row.summary)));
          if (item.detail.open) preview.push(item.detail.el);
          reconcile(item.el, preview);
        }
        if (item.detail.open && item.detail.el.parentElement !== item.el) item.el.append(item.detail.el);
        else if (!item.detail.open) item.detail.el.remove();
        nodes.push(item.el);
      }
      cardNodes.set(key, nodes);
      wanted.push(card.el);
    }
    for (const [key, item] of items) {
      if (seen.has(key)) continue;
      item.signature = "";
      if (!item.detail.open) { items.delete(key); continue; }
      item.detail.update(null, snapshot.generation);
      if (item.following === undefined) {
        const at = previousOrder.indexOf(key);
        item.following = at < 0 ? [] : previousOrder.slice(at + 1);
      }
      const next = item.following.find((id) => seen.has(id));
      const own = cardNodes.get(item.stream);
      if (own) {
        delete item.el.dataset.queueItem;
        reconcile(item.el, [item.detail.el]);
        const at = next ? own.indexOf(items.get(next)!.el) : -1;
        if (at < 0) own.push(item.el); else own.splice(at, 0, item.el);
      } else {
        const nextCard = next ? cards.get(items.get(next)!.stream) : undefined;
        const at = nextCard ? wanted.indexOf(nextCard.el) : -1;
        if (at < 0) wanted.push(item.detail.el); else wanted.splice(at, 0, item.detail.el);
      }
    }
    for (const [key, nodes] of cardNodes) reconcile(cards.get(key)!.list, nodes);
    for (const key of cards.keys()) if (!groups.has(key)) cards.delete(key);
    if (snapshot.data.total === 0) wanted.push(h("p", { class: "muted empty" }, "No queue files."));
    reconcile(body, wanted);
    previousOrder = snapshot.data.rows.map((row) => row.key);
  }
  view.start();
}
