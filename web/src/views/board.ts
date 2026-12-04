// Board: capacity against occupancy, Codex weekly pace, storage against its two lines, timers due soon, HOLD.

import { LiveView } from "../api";
import { h, replace } from "../dom";
import { href, type PageContext } from "../nav";
import { jstWhen, parseTime } from "../time";
import type { BoardData, BoardTimerRow, Source } from "../types";
import { SourceLine, chip, ticking } from "../ui";

const GB = 1e9;
const ALERT_GB = 250;
const FLOOR_GB = 150;

export function mountBoard(ctx: PageContext): void {
  ctx.setTitle("Board");
  const sources = new SourceLine(ctx.scope);
  const body = h("div", { class: "board" });
  replace(ctx.main, h("section", { class: "page board-page" }, sources.el, body));

  let data: BoardData | null = null;
  const render = () => {
    if (data) replace(body, renderBoard(data));
  };
  const live = new LiveView<BoardData>("board", null, {
    snapshot: (s) => {
      sources.set(s.sources);
      data = s.data;
      render();
    },
    patches: (batch) => {
      for (const p of batch) {
        if (p.op === "status") sources.update(p.key, p.value as Source);
        else if (p.source === "board" && p.op === "upsert") data = p.value as BoardData;
      }
      render();
    },
    gap: () => ctx.scope.gap(),
  }).start();
  ctx.scope.add(() => live.stop());
}

function meter(value: number, max: number, cls = "", marker?: number): HTMLElement {
  const bar = h("div", { class: `meter ${cls}`, role: "meter", "aria-valuemin": 0, "aria-valuemax": max, "aria-valuenow": value });
  const fill = h("div", { class: "meter-fill" });
  fill.style.width = `${Math.max(0, Math.min(100, (value / Math.max(max, 1e-9)) * 100))}%`;
  bar.appendChild(fill);
  if (marker !== undefined) {
    const m = h("div", { class: "meter-mark" });
    m.style.left = `${Math.max(0, Math.min(100, (marker / Math.max(max, 1e-9)) * 100))}%`;
    bar.appendChild(m);
  }
  return bar;
}

function num(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

function renderBoard(d: BoardData): Node[] {
  const out: Node[] = [];

  // Capacity
  const cap = d.capacity ?? {};
  const rows = (["codex", "claude", "pro"] as const).map((k) => {
    const used = d.occupancy?.[k] ?? 0;
    const limit = num(cap[k]);
    const max = k === "codex" ? num(cap["codex_max"]) : null;
    const over = limit !== null && used > limit;
    const label = k === "codex" ? "Codex" : k === "claude" ? "Claude" : "ChatGPT Pro";
    return h(
      "div",
      { class: "brow", "data-capacity": k },
      h("span", { class: "b-label" }, label),
      meter(used, Math.max(limit ?? used, used, 1), over ? "over" : used < (limit ?? 0) ? "under" : ""),
      h("span", { class: "b-value" }, `${used} of ${limit ?? "?"}`, max !== null ? h("span", { class: "muted" }, ` (max ${max})`) : null, over ? " " : "", over ? chip("over capacity", "amber") : null),
    );
  });
  const known = new Set(["codex", "claude", "pro", "codex_max"]);
  const rest = Object.entries(cap).filter(([k]) => !known.has(k));
  out.push(
    h(
      "section",
      { class: "card" },
      h("h2", null, "Capacity"),
      rows,
      cap["paused"] === true ? h("p", { class: "amber" }, "capacity.json has paused set: idle-capacity nudges are off.") : null,
      rest.length ? h("details", { class: "fold" }, h("summary", null, "Other capacity.json settings"), h("dl", { class: "kv" }, rest.flatMap(([k, v]) => [h("dt", null, k), h("dd", { class: "mono" }, JSON.stringify(v))]))) : null,
    ),
  );

  // Codex pace
  const pace = d.codex_pace;
  const resetsMs = pace ? parseTime(pace.resets_at) : null;
  out.push(
    h(
      "section",
      { class: "card", "data-board": "codex-pace" },
      h("h2", null, "Codex weekly use"),
      pace
        ? [
            h(
              "div",
              { class: "brow" },
              h("span", { class: "b-label" }, "Used"),
              meter(pace.used_percent, 100, pace.ahead > 0 ? "over" : "", pace.pace_percent),
              h("span", { class: "b-value" }, `${pace.used_percent.toFixed(0)} %`),
            ),
            h(
              "p",
              { class: "muted" },
              `Even pace ${pace.pace_percent.toFixed(0)} % (`,
              h("span", { class: pace.ahead > 0 ? "amber" : "" }, `${pace.ahead >= 0 ? "+" : ""}${pace.ahead.toFixed(0)}`),
              ")",
              resetsMs !== null ? [`. Resets ${jstWhen(resetsMs)}, `, ticking("age", resetsMs)] : null,
              ".",
            ),
          ]
        : h("p", { class: "muted" }, "No Codex rate-limit reading found in the newest rollouts."),
    ),
  );

  // Storage
  const st = d.storage;
  if (st) {
    const free = st.free_bytes / GB;
    const total = st.total_bytes / GB;
    const level = free < FLOOR_GB ? "red" : free < ALERT_GB ? "amber" : "";
    out.push(
      h(
        "section",
        { class: "card", "data-board": "storage" },
        h("h2", null, "Storage"),
        h("div", { class: "brow" }, h("span", { class: "b-label" }, "Free"), meter(free, Math.max(total, 1), `free ${level}`, ALERT_GB), h("span", { class: `b-value ${level}` }, `${fmtGb(free)} free`)),
        h("p", { class: "muted" }, `${fmtGb(total)} total on ${st.path}. Alert below ${ALERT_GB} GB; new builds refused below ${FLOOR_GB} GB.`),
        level === "red" ? h("p", { class: "red" }, `Below the ${FLOOR_GB} GB build floor: crew storage refuses new builds, GPU captures and media jobs.`) : level === "amber" ? h("p", { class: "amber" }, `Below the ${ALERT_GB} GB alert line.`) : null,
      ),
    );
  }

  // Timers in the next 6 h
  const timers = d.timers_next_6h ?? [];
  const total = d.timers_next_6h_total ?? timers.length;
  const clipped = timers.some((timer) => (timer.truncated ?? []).length > 0);
  out.push(
    h(
      "section",
      { class: "card", "data-board": "timers" },
      h("h2", null, "Timers in the next 6 h"),
      timers.length ? h("ul", { class: "plain tlist" }, timers.map(timerLine)) : total === 0 ? h("p", { class: "muted" }, "None due.") : null,
      timers.length < total || clipped
        ? h("p", { class: "muted" }, timers.length < total ? `Showing ${timers.length} of ${total} due timers. ` : "", h("a", { href: href("timers") }, "All timers"))
        : null,
    ),
  );

  // HOLD
  out.push(
    h(
      "section",
      { class: "card", "data-board": "hold" },
      h("h2", null, "HOLD"),
      d.hold ? h("p", { class: "amber", "data-hold": "on" }, "HOLD is on: crew keep is paused (crew hold off resumes it).") : h("p", { class: "muted", "data-hold": "off" }, "Off: crew keep runs every minute."),
    ),
  );

  for (const item of d.not_shown ?? []) {
    out.push(h("p", { class: "muted not-shown", "data-not-shown": "" }, `Not shown yet: ${item} (crew board has them)`));
  }
  return out;
}

function timerLine(t: BoardTimerRow): HTMLElement {
  const ms = (parseTime(t.at_iso) ?? t.at * 1000);
  return h("li", null, h("span", { class: "mono" }, jstWhen(ms)), " ", ticking("age", ms, "(", ")", "muted"), " ", h("span", null, `${t.from ?? "?"} → ${t.to ?? "?"}`), ": ", h("span", { class: "pre-inline" }, t.text ?? ""), (t.truncated ?? []).length ? h("span", { class: "muted" }, " (preview clipped)") : null);
}

function fmtGb(gb: number): string {
  return gb >= 1000 ? `${(gb / 1000).toFixed(2)} TB` : `${gb.toFixed(0)} GB`;
}
