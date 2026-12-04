// The crew feed: newest at the bottom, following the tail, each line shown exactly as written.

import { LiveView, fetchPage } from "../api";
import { h, replace } from "../dom";
import type { PageContext } from "../nav";
import type { FeedData, FeedLine, Source } from "../types";
import { SourceLine, nameColour } from "../ui";

const LINE = /^(\d\d:\d\d:\d\d )(\S+)( -> )(\S+?)(: )([\s\S]*)$/;
const FOLLOW_SLACK_PX = 48;
const DOM_CAP = 4000;
const DOM_KEEP = 3000;

export function mountFeed(ctx: PageContext): void {
  ctx.setTitle("Feed");
  const scope = ctx.scope;
  const sources = new SourceLine(scope);
  const filter = h("input", { type: "search", class: "filter", placeholder: "Filter loaded lines", "aria-label": "Filter feed lines", "data-feed-filter": "" });
  const count = h("span", { class: "muted filter-count" });
  const older = h("button", { type: "button", class: "btn older", hidden: true }, "Load earlier lines");
  const list = h("div", { class: "feed-lines", "data-feed": "" });
  const chip = h("button", { type: "button", class: "new-chip", hidden: true });
  const pane = h("div", { class: "feed-pane", tabindex: 0, "data-keep-scroll": "" }, older, list, chip);
  replace(
    ctx.main,
    h(
      "section",
      { class: "page feed-page" },
      h("div", { class: "page-head" }, h("div", { class: "filter-wrap" }, filter, count)),
      sources.el,
      pane,
    ),
  );

  const seen = new Set<number>();
  let firstLine = 1;
  let following = true;
  let newCount = 0;
  let needle = "";

  const matches = (el: HTMLElement) => !needle || (el.textContent ?? "").toLowerCase().includes(needle);
  const renderCount = () => {
    if (!needle) {
      count.textContent = "";
      return;
    }
    let n = 0;
    for (const el of list.children) if (!(el as HTMLElement).hidden) n++;
    count.textContent = `${n} of ${list.children.length} loaded lines`;
  };

  const renderLine = (l: FeedLine) => {
    const m = LINE.exec(l.text);
    const el = m
      ? h(
          "div",
          { class: "fl", "data-feed-line": l.line },
          h("span", { class: "muted" }, m[1]!),
          h("span", { class: `who ${nameColour(m[2]!)}` }, m[2]!),
          h("span", { class: "muted" }, m[3]!),
          h("span", { class: `who ${nameColour(m[4]!)}` }, m[4]!),
          m[5]!,
          m[6]!,
        )
      : h("div", { class: "fl", "data-feed-line": l.line }, l.text);
    el.hidden = !matches(el);
    return el;
  };

  const scrollToEnd = () => {
    pane.scrollTop = pane.scrollHeight;
    following = true;
    newCount = 0;
    chip.hidden = true;
  };

  const append = (lines: FeedLine[]) => {
    const frag = document.createDocumentFragment();
    let added = 0;
    for (const l of lines) {
      if (seen.has(l.line)) continue;
      seen.add(l.line);
      frag.appendChild(renderLine(l));
      added++;
    }
    const wasFollowing = following;
    list.appendChild(frag);
    if (wasFollowing) {
      if (list.children.length > DOM_CAP) {
        while (list.children.length > DOM_KEEP) {
          const el = list.firstElementChild as HTMLElement;
          seen.delete(Number(el.dataset.feedLine));
          el.remove();
        }
        firstLine = Number((list.firstElementChild as HTMLElement).dataset.feedLine);
        older.hidden = firstLine <= 1;
      }
      scrollToEnd();
    } else if (added) {
      newCount += added;
      chip.hidden = false;
      chip.textContent = `${newCount} new ↓`;
    }
    renderCount();
  };

  pane.addEventListener("scroll", () => {
    following = pane.scrollTop + pane.clientHeight >= pane.scrollHeight - FOLLOW_SLACK_PX;
    if (following && newCount) {
      newCount = 0;
      chip.hidden = true;
    }
  }, { passive: true });
  chip.addEventListener("click", scrollToEnd);
  filter.addEventListener("input", () => {
    needle = filter.value.trim().toLowerCase();
    for (const el of list.children) (el as HTMLElement).hidden = !matches(el as HTMLElement);
    renderCount();
    if (following) scrollToEnd();
  });
  older.addEventListener("click", async () => {
    older.disabled = true;
    try {
      const page = await fetchPage<FeedLine>("feed", null, firstLine, 200);
      const frag = document.createDocumentFragment();
      for (const l of page.items) {
        if (seen.has(l.line) || l.line >= firstLine) continue;
        seen.add(l.line);
        frag.appendChild(renderLine(l));
      }
      const before = pane.scrollHeight;
      list.insertBefore(frag, list.firstChild);
      pane.scrollTop += pane.scrollHeight - before;
      firstLine = page.items.length ? page.items[0]!.line : 1;
      older.hidden = !page.has_more;
      renderCount();
    } catch (err) {
      older.textContent = `Could not load earlier lines: ${(err as Error).message}. Retry`;
    } finally {
      older.disabled = false;
    }
  });

  const live = new LiveView<FeedData>("feed", null, {
    snapshot: (s) => {
      sources.set(s.sources);
      replace(list);
      seen.clear();
      firstLine = s.data.lines.length ? s.data.lines[0]!.line : s.data.total_lines + 1;
      append(s.data.lines);
      older.hidden = firstLine <= 1;
      if (s.data.lines.length === 0) list.appendChild(h("p", { class: "muted empty" }, "The feed is empty."));
      scrollToEnd();
    },
    patches: (batch) => {
      const lines: FeedLine[] = [];
      for (const p of batch) {
        if (p.op === "status") sources.update(p.key, p.value as Source);
        else if (p.source === "feed" && p.op === "append") lines.push(p.value as FeedLine);
      }
      if (lines.length) {
        list.querySelector(".empty")?.remove();
        append(lines);
      }
    },
    gap: () => scope.gap(),
  }).start();
  scope.add(() => live.stop());
}
