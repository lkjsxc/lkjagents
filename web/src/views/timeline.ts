// The Concierge timeline shows owner Posts and concierge messages in chronological order.
import { fetchPage, LiveView } from "../api";
import { ownerPostAvailable } from "../capabilities";
import { h, replace } from "../dom";
import { inline, type Refs } from "../markdown";
import { attachmentNames, mountPostComposer } from "../post-composer";
import { samePost } from "../post-files";
import type { MountedView, ViewEnv } from "../registry";
import type { PostRow, PostsData, ReceivedPost, Source } from "../types";
import { Scope, SourceLine, when } from "../ui";

const messageRefs: Refs = { link: () => null, image: () => null };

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

  const atBottom = (): boolean => scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 48;
  let stuckToBottom = true;
  let lastHeight = 0;
  const toBottom = (): void => {
    scroll.scrollTop = scroll.scrollHeight;
    stuckToBottom = true;
  };
  // Follow new messages only while the owner is already at the bottom; never yank them away from history.
  const following = (change: () => void): void => {
    const stick = scroll.clientHeight > 0 ? atBottom() : stuckToBottom;
    change();
    if (stick) toBottom();
  };
  scroll.addEventListener("scroll", () => {
    // Ignore scroll clamping caused by a height change (composer growth / keyboard) before ResizeObserver runs.
    if (scroll.clientHeight === lastHeight) stuckToBottom = atBottom();
  }, { passive: true });
  const ro = new ResizeObserver(() => {
    const height = scroll.clientHeight;
    if (height === 0 || height === lastHeight) return;
    lastHeight = height;
    if (stuckToBottom) toBottom();
  });
  ro.observe(scroll);

  const rows = new Map<number, ReceivedPost>();
  const cards = new Map<number, HTMLElement>();
  let oldest = Infinity; // oldest id of any loaded page row, for the next page cursor
  let more = false;
  let disposed = false;
  let live: LiveView<PostsData> | undefined;

  const empty = (): void => {
    list.querySelector(".empty")?.remove();
    if (!cards.size && !composer.pendingItems().length) list.append(h("p", { class: "empty" }, "No messages yet."));
  };
  const place = (row: ReceivedPost): boolean => {
    if (row.from === "owner") {
      const pending = composer.pendingItems().find((item) => item.key === row.key);
      // A confirmation for a key with queued files must identify that same file intent.
      if (pending && (pending.attachments || row.attachments) && !samePost(pending, row)) return false;
    }
    const prior = rows.get(row.id);
    // Original words and their receipt are immutable; a bad patch must not silently replace them.
    if (prior && (prior.from !== row.from || !samePost(prior, row) || prior.at !== row.at)) { scope.gap(); return false; }
    rows.set(row.id, row);
    oldest = Math.min(oldest, row.id);
    const old = cards.get(row.id);
    if (old && prior && Boolean(prior.read_at) === Boolean(row.read_at) &&
        (prior.attachments?.length ?? 0) === (row.attachments?.length ?? 0)) return true;
    const card = renderMessage(row);
    cards.set(row.id, card);
    if (old) { old.replaceWith(card); return true; }
    list.querySelector(".empty")?.remove();
    const next = [...cards.entries()].filter(([id]) => id > row.id).sort(([a], [b]) => a - b)[0]?.[1] ?? null;
    list.insertBefore(card, next && next.isConnected ? next : null);
    return true;
  };

  const composer = mountPostComposer({
    instance: env.instance,
    scope,
    setPendingCount: (sending, notSent) => {
      const status = [sending ? sending + " sending" : "", notSent ? notSent + " not sent" : ""].filter(Boolean).join(", ");
      env.setTitle(status ? "Concierge (" + status + ")" : "Concierge");
    },
    onReceive: (row) => { if (!rows.has(row.id)) place(row); },
    hasRow: (item) => [...rows.values()].some((r) => r.from === "owner" && samePost(r, item)),
    onOutbox: (update) => following(() => { update(); empty(); }),
    onEnqueued: () => { toBottom(); },
  });
  scroll.append(composer.outbox);
  el.append(h("section", { class: "post-page timeline-page" }, scroll, composer.compose));
  composer.renderOutbox();

  const start = (): void => {
    live?.stop();
    live = new LiveView<PostsData>("posts", null, {
      snapshot: (snapshot) => {
        sources.set(snapshot.sources);
        rows.clear();
        cards.clear();
        replace(list);
        oldest = Infinity;
        for (const row of snapshot.data.posts) if (place(row) && row.from === "owner") composer.reconcile(row);
        for (const row of composer.received()) if (!rows.has(row.id)) place(row);
        more = snapshot.data.posts.length < snapshot.data.total;
        older.hidden = !more;
        composer.renderOutbox();
        empty();
        toBottom();
        lastHeight = scroll.clientHeight;
      },
      patches: (batch) => following(() => {
        for (const patch of batch) {
          if (patch.op === "status") sources.update(patch.key, patch.value as Source);
          else if (patch.source === "posts" && (patch.op === "upsert" || patch.op === "append")) {
            const row = patch.value as PostRow;
            if (place(row) && row.from === "owner") composer.reconcile(row);
          } else if (patch.source === "posts" && patch.op === "remove") {
            const id = Number(patch.key);
            rows.delete(id);
            cards.get(id)?.remove();
            cards.delete(id);
          }
        }
        composer.renderOutbox();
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
      for (const row of page.items) if (place(row) && row.from === "owner") composer.reconcile(row);
      composer.renderOutbox();
      empty();
      scroll.scrollTop = scroll.scrollHeight - fromBottom;
      stuckToBottom = atBottom();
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
      ro.disconnect();
      composer.dispose();
      live?.stop();
      scope.dispose();
    },
  };
}

/** The whole original remains a text node even when CSS folds its display. */
function words(text: string): HTMLElement {
  const lines = text.split("\n").length;
  const body = h("div", { class: "post-words", "data-post-text": "" }, inline(text, messageRefs));
  if (lines <= 12) return body;
  body.classList.add("post-folded");
  const show = h("button", { type: "button", class: "fold-btn" }, "Show all (" + lines + " lines)");
  show.addEventListener("click", () => { body.classList.remove("post-folded"); show.remove(); });
  return h("div", null, body, show);
}

function renderMessage(row: ReceivedPost): HTMLElement {
  const mine = row.from === "owner";
  const names = mine ? attachmentNames(row.attachments, { "data-post-message-files": "" }) : null;
  return h("article", {
    class: "chat-msg " + (mine ? "chat-owner" : "chat-concierge"),
    "data-post-id": row.id,
    "data-post-key": row.key,
    "data-post-from": row.from,
    "data-post-sent": mine ? "" : null,
  },
    h("div", { class: "chat-bubble" }, words(row.text), names),
    h("div", { class: "chat-meta" }, h("span", { class: "chat-who" }, mine ? "You" : "Concierge"), when(row.at),
      mine ? h("span", { class: row.read_at ? "green" : "muted", "data-post-read": row.read_at ? "" : null }, row.read_at ? "Read by concierge" : "Sent") : null));
}
