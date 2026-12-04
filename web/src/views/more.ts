// The phone's More page: links to the pages the bottom bar has no room for.

import { ownerPostAvailable } from "../capabilities";
import { h, replace, svgIcon } from "../dom";
import { href, type PageContext } from "../nav";
import { sharedTabsAvailable } from "../shared-tabs";

export function mountMore(ctx: PageContext): void {
  ctx.setTitle("More");
  const link = (id: string, label: string, note: string) =>
    h("a", { class: "more-link", href: href(id), "data-more": id }, svgIcon(id), h("span", { class: "more-label" }, label), h("span", { class: "muted" }, note));
  replace(
    ctx.main,
    h(
      "section",
      { class: "page more-page" },
      h("nav", { class: "more-list" }, sharedTabsAvailable() ? link("files", "Files", "Reports and tmp, read-only") : null, ownerPostAvailable() ? [link("feed", "Feed", "Every message, spawn, timer and close"), link("ledger", "Ledger", "Every task in the migration ledger")] : null, link("board", "Board", "Capacity, Codex pace, storage, HOLD"), link("timers", "Timers", "Everything due, with repeats"), link("queues", "Queues", "ChatGPT stream tickets")),
    ),
  );
}
