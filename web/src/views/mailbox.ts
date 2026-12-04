// One mailbox: its last 200 messages, newest first, each shown exactly as written (design §3 "Mail").

import { LiveView, fetchPage } from "../api";
import { h, replace } from "../dom";
import { parseTime } from "../time";
import type { MailRow, MailboxData, Source } from "../types";
import { Scope, SourceLine, foldedText, nameColour, when } from "../ui";

const FOLD_LINES = 40;

export function mountMailbox(container: HTMLElement, name: string, scope: Scope): void {
  const sources = new SourceLine(scope);
  const count = h("span", { class: "muted", "data-mail-count": "" });
  const list = h("div", { class: "messages", "data-mailbox": name });
  const older = h("button", { type: "button", class: "btn older", hidden: true }, "Load older messages");
  replace(container, h("div", { class: "mailbox" }, h("div", { class: "mailbox-head" }, h("h2", null, name), count), sources.el, list, older));

  const rows = new Map<number, HTMLElement>();
  const data = new Map<number, MailRow>();
  let total = 0;

  const renderCount = () => {
    const unread = [...data.values()].filter((m) => m.read === false).length;
    count.textContent = `${total} ${total === 1 ? "message" : "messages"}${unread ? ` · ${unread} unread` : ""}`;
  };

  const place = (m: MailRow) => {
    const el = renderMessage(m);
    const prev = rows.get(m.id);
    data.set(m.id, m);
    rows.set(m.id, el);
    if (prev) {
      prev.replaceWith(el);
      return;
    }
    // Newest first: insert before the first message with a smaller id.
    let after: HTMLElement | null = null;
    for (const child of list.children) {
      if (Number((child as HTMLElement).dataset.mailId) < m.id) {
        after = child as HTMLElement;
        break;
      }
    }
    list.insertBefore(el, after);
  };

  const live = new LiveView<MailboxData>("mailbox", name, {
    snapshot: (s) => {
      sources.set(s.sources);
      replace(list);
      rows.clear();
      data.clear();
      total = s.data.total;
      for (const m of s.data.messages) place(m);
      if (s.data.messages.length === 0) list.appendChild(h("p", { class: "muted empty" }, "No messages."));
      older.hidden = s.data.messages.length >= total;
      renderCount();
    },
    patches: (batch) => {
      for (const p of batch) {
        if (p.op === "status") sources.update(p.key, p.value as Source);
        else if (p.source === `mail:${name}` && (p.op === "upsert" || p.op === "append")) {
          list.querySelector(".empty")?.remove();
          if (!data.has((p.value as MailRow).id)) total++;
          place(p.value as MailRow);
        } else if (p.source === `mail:${name}` && p.op === "remove") {
          const id = Number(p.key);
          rows.get(id)?.remove();
          rows.delete(id);
          data.delete(id);
        }
      }
      renderCount();
    },
    gap: () => scope.gap(),
  }).start();
  scope.add(() => live.stop());

  older.addEventListener("click", async () => {
    const oldest = Math.min(...data.keys());
    older.disabled = true;
    try {
      const page = await fetchPage<MailRow>("mailbox", name, oldest, 200);
      for (const m of page.items) place(m);
      older.hidden = page.items.length === 0 || data.size >= total;
    } catch (err) {
      older.textContent = `Could not load: ${(err as Error).message}. Retry`;
    } finally {
      older.disabled = false;
    }
  });
}

function renderMessage(m: MailRow): HTMLElement {
  const flags = [
    m.read === true ? h("span", { class: "chip" }, "read") : m.read === false ? h("span", { class: "chip unread" }, "unread") : null,
    m.pushed === true ? h("span", { class: "chip" }, "pushed") : m.pushed === false ? h("span", { class: "chip muted" }, "not pushed") : null,
  ];
  return h(
    "article",
    { class: `msg${m.read === false ? " is-unread" : ""}`, "data-mail-id": m.id },
    h(
      "header",
      { class: "msg-head" },
      h("span", { class: "msg-id" }, `#${m.id}`),
      parseTime(m.ts ?? null) !== null ? when(m.ts ?? null) : null,
      h("span", { class: "msg-route" }, h("span", { class: nameColour(m.from ?? "") }, m.from ?? "?"), " → ", h("span", { class: nameColour(m.to ?? "") }, m.to ?? "?")),
      flags,
    ),
    foldedText(String(m.text ?? ""), FOLD_LINES, "pre msg-text"),
  );
}
