// The Concierge timeline shows owner Posts and concierge messages in chronological order.
import { fetchPage, LiveView } from "../api";
import { ownerPostAvailable } from "../capabilities";
import { h, replace } from "../dom";
import { href } from "../nav";
import { fileExt } from "../post-files";
import type { MountedView, ViewEnv } from "../registry";
import type { PostRow, PostsData, Source } from "../types";
import { Scope, SourceLine, when } from "../ui";

export function mountTimeline(el: HTMLElement, env: ViewEnv): MountedView {
  env.setTitle("Concierge");
  if (!ownerPostAvailable()) {
    el.append(h("p", { class: "empty", "data-timeline-unavailable": "" }, "The concierge timeline is not available on this server yet."));
    return { dispose() {}, update: (route) => route.page === "timeline" };
  }
  const scope = new Scope(env.gap);
  const sources = new SourceLine(scope);
  const list = h("div", { class: "chat", "data-timeline-list": "", role: "log", "aria-label": "Conversation with concierge" });
  const older = h("button", { type: "button", class: "btn older", hidden: true, "data-timeline-older": "" }, "Load older");
  const scroll = h("div", { class: "post-scroll", "data-timeline-scroll": "", "data-keep-scroll": "" }, older, sources.el, list);
  const foot = h("div", { class: "timeline-foot" }, h("a", { href: href("post"), "data-nav": "post" }, "Write in Post"));
  el.append(h("section", { class: "post-page timeline-page" }, scroll, foot));

  const atBottom = (): boolean => scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 48;
  const toBottom = (): void => { scroll.scrollTop = scroll.scrollHeight; };
  // Follow new messages only while the owner is already at the bottom; never yank them away from history.
  const following = (change: () => void): void => {
    const stick = atBottom();
    change();
    if (stick) toBottom();
  };
  const cards = new Map<number, HTMLElement>();
  let oldest = Infinity; // oldest id of any loaded page row, for the next page cursor
  let more = false;
  let disposed = false;
  let live: LiveView<PostsData> | undefined;

  const empty = (): void => {
    list.querySelector(".empty")?.remove();
    if (!cards.size) list.append(h("p", { class: "empty" }, "No messages yet. Write in Post."));
  };
  const place = (row: PostRow): void => {
    oldest = Math.min(oldest, row.id);
    const old = cards.get(row.id);
    const card = renderMessage(row);
    cards.set(row.id, card);
    if (old) { old.replaceWith(card); return; }
    list.querySelector(".empty")?.remove();
    const next = [...cards.entries()].filter(([id]) => id > row.id).sort(([a], [b]) => a - b)[0]?.[1] ?? null;
    list.insertBefore(card, next && next.isConnected ? next : null);
  };
  const start = (): void => {
    live?.stop();
    live = new LiveView<PostsData>("posts", null, {
      snapshot: (snapshot) => {
        sources.set(snapshot.sources);
        cards.clear(); replace(list); oldest = Infinity;
        for (const row of snapshot.data.posts) place(row);
        more = snapshot.data.posts.length < snapshot.data.total;
        older.hidden = !more;
        empty();
        toBottom();
      },
      patches: (batch) => following(() => {
        for (const patch of batch) {
          if (patch.op === "status") sources.update(patch.key, patch.value as Source);
          else if (patch.source === "posts" && (patch.op === "upsert" || patch.op === "append")) place(patch.value as PostRow);
          else if (patch.source === "posts" && patch.op === "remove") { cards.get(Number(patch.key))?.remove(); cards.delete(Number(patch.key)); }
        }
        empty();
      }),
      gap: () => scope.gap(),
    }).start();
  };
  older.addEventListener("click", async () => {
    older.disabled = true;
    try {
      const page = await fetchPage<PostRow>("posts", null, oldest, 50);
      if (disposed) return;
      // Keep the message the owner was reading in place while older ones arrive above it.
      const fromBottom = scroll.scrollHeight - scroll.scrollTop;
      for (const row of page.items) place(row);
      empty();
      scroll.scrollTop = scroll.scrollHeight - fromBottom;
      older.hidden = !page.has_more;
      older.textContent = "Load older";
    } catch (err) { if (!disposed) older.textContent = "Could not load: " + (err as Error).message + ". Retry"; }
    finally { older.disabled = false; }
  });
  start();
  return {
    update: (route) => route.page === "timeline",
    reload: start,
    dispose() {
      disposed = true;
      live?.stop();
      scope.dispose();
    },
  };
}

/** The whole original remains a text node even when CSS folds its display. */
function words(text: string): HTMLElement {
  const lines = text.split("\n").length;
  const body = h("div", { class: "post-words", "data-post-text": "" }, text);
  if (lines <= 12) return body;
  body.classList.add("post-folded");
  const show = h("button", { type: "button", class: "fold-btn" }, "Show all (" + lines + " lines)");
  show.addEventListener("click", () => { body.classList.remove("post-folded"); show.remove(); });
  return h("div", null, body, show);
}
function renderMessage(row: PostRow): HTMLElement {
  const mine = row.from === "owner";
  const names = mine && row.attachments?.length
    ? h("ul", { class: "post-attachment-names", "data-post-files": "" }, ...row.attachments.map((file) => h("li", { "data-ext": fileExt(file.name) }, file.name)))
    : null;
  return h("article", { class: "chat-msg " + (mine ? "chat-owner" : "chat-concierge"), "data-post-id": row.id, "data-post-key": row.key, "data-post-from": row.from },
    h("div", { class: "chat-bubble" }, words(row.text), names),
    h("div", { class: "chat-meta" }, h("span", { class: "chat-who" }, mine ? "You" : "Concierge"), when(row.at),
      mine ? h("span", { class: row.read_at ? "green" : "muted", "data-post-read": row.read_at ? "" : null }, row.read_at ? "Read by concierge" : "Sent") : null));
}
