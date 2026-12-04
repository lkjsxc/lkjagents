// Mail: mailboxes for live agents first, with unread counts, and a name filter that reaches all of them.

import { LiveView } from "../api";
import { h, replace } from "../dom";
import { href, type PageContext, type PageHandle } from "../nav";
import type { MailData, Mailbox, Source } from "../types";
import { Scope, SourceLine } from "../ui";
import { mountMailbox } from "./mailbox";

export function mountMail(ctx: PageContext): PageHandle {
  ctx.setTitle("Mail");
  const sources = new SourceLine(ctx.scope);
  const filter = h("input", { type: "search", class: "filter", placeholder: "Filter mailboxes by name", "aria-label": "Filter mailboxes", "data-mail-filter": "" });
  const list = h("div", { class: "mailboxes", "data-mailboxes": "" });
  const side = h("div", { class: "mail-side" }, sources.el, filter, list);
  const detail = h("div", { class: "mail-detail" });
  const back = h("a", { class: "back phone-only", href: href("mail") }, "← All mailboxes");
  const page = h("section", { class: "page mail-page" }, h("div", { class: "mail-layout" }, side, h("div", { class: "mail-main" }, back, detail)));
  replace(ctx.main, page);

  const boxes = new Map<string, Mailbox>();
  let selected: string | null = null;
  let needle = "";
  let queued = false;

  const render = () => {
    queued = false;
    const rows = [...boxes.values()]
      .filter((b) => !needle || b.name.toLowerCase().includes(needle))
      .sort((a, b) => Number(b.live) - Number(a.live) || b.unread - a.unread || a.name.localeCompare(b.name));
    const live = rows.filter((b) => b.live);
    const others = rows.filter((b) => !b.live);
    const row = (b: Mailbox) =>
      h(
        "a",
        { class: `mbrow${b.name === selected ? " active" : ""}`, href: href("mail", b.name), "data-mailbox-row": b.name },
        h("span", { class: "mono mb-name" }, b.name),
        b.live ? h("span", { class: "chip live" }, "live") : null,
        h("span", { class: b.unread ? "unread-count" : "muted" }, b.unread ? `${b.unread} unread` : `${b.messages}`),
      );
    replace(
      list,
      live.length ? [h("h2", null, "Live agents"), live.map(row)] : null,
      others.length ? [h("h2", null, needle ? "Other mailboxes" : `Other mailboxes (${others.length})`), others.map(row)] : null,
      rows.length === 0 ? h("p", { class: "muted empty" }, boxes.size ? "No mailbox matches." : "No mailboxes.") : null,
    );
  };
  const queue = () => {
    if (!queued) {
      queued = true;
      window.setTimeout(render, 0);
    }
  };
  filter.addEventListener("input", () => {
    needle = filter.value.trim().toLowerCase();
    render();
  });

  const live = new LiveView<MailData>("mail", null, {
    snapshot: (s) => {
      sources.set(Object.fromEntries(Object.entries(s.sources)));
      boxes.clear();
      for (const b of s.data.mailboxes) boxes.set(b.name, b);
      render();
    },
    patches: (batch) => {
      for (const p of batch) {
        if (p.op === "status") sources.update(p.key, p.value as Source);
        else if (p.source === "mailboxes" && p.op === "remove") boxes.delete(p.key);
        else if (p.source === "mailboxes") boxes.set(p.key, p.value as Mailbox);
      }
      queue();
    },
    gap: () => ctx.scope.gap(),
  }).start();
  ctx.scope.add(() => live.stop());

  let boxScope: Scope | null = null;
  ctx.scope.add(() => boxScope?.dispose());
  const select = (name: string | null) => {
    selected = name;
    page.classList.toggle("has-selection", name !== null);
    boxScope?.dispose();
    boxScope = null;
    replace(detail);
    if (name) {
      boxScope = ctx.scope.child();
      mountMailbox(detail, name, boxScope);
      ctx.setTitle(`Mail · ${name}`);
    } else {
      detail.appendChild(h("p", { class: "muted empty desktop-only" }, "Choose a mailbox."));
      ctx.setTitle("Mail");
    }
    render();
  };
  select(ctx.route.parts[0] ?? null);

  return {
    update(route) {
      if (route.page !== "mail") return false;
      select(route.parts[0] ?? null);
      return true;
    },
  };
}
