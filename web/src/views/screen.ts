import { LiveView } from "../api";
import { renderAnsi, screenColumns } from "../ansi";
import { h, replace } from "../dom";
import { isPhone } from "../nav";
import { jstHMS, parseTime } from "../time";
import type { ScreenFrame, Source } from "../types";
import { Scope, SourceLine, ticking } from "../ui";
import type { Signal } from "../wm/signal";

const FIT_KEY = "crew.screen.fit";

function loadFit(): boolean {
  try {
    const v = localStorage.getItem(FIT_KEY);
    if (v !== null) return v === "1";
  } catch {
    /* storage can be unavailable */
  }
  return isPhone();
}

export function mountScreen(container: HTMLElement, name: string, scope: Scope, visible: Signal<boolean>): void {
  const at = h("span", { class: "screen-at", "data-screen-at": "" }, "Waiting for the first screen…");
  const fit = h("input", { type: "checkbox", "data-fit": "" });
  fit.checked = loadFit();
  const error = h("div", { class: "screen-error red", hidden: true, "data-screen-error": "" });
  const pre = h("pre", { class: "screen", "data-screen": name });
  const box = h("div", { class: "screen-box", "data-keep-scroll": "" }, pre);
  const sources = new SourceLine(scope);
  replace(
    container,
    h("div", { class: "screen-panel" }, h("div", { class: "screen-bar" }, at, h("label", { class: "fit" }, fit, " Fit width")), error, sources.el, box),
  );

  let ansi = "";
  let charRatio = 0;

  const refit = () => {
    if (!fit.checked || !ansi) {
      pre.style.fontSize = "";
      box.classList.remove("fitted");
      return;
    }
    if (!charRatio) {
      const probe = h("span", { class: "screen-probe" }, "0".repeat(20));
      pre.appendChild(probe);
      pre.style.fontSize = "100px";
      charRatio = probe.getBoundingClientRect().width / 20 / 100;
      probe.remove();
    }
    const cols = Math.max(20, screenColumns(ansi));
    const width = box.clientWidth - 16;
    const size = Math.max(4, Math.min(14, width / (cols * (charRatio || 0.6))));
    pre.style.fontSize = `${size.toFixed(2)}px`;
    box.classList.add("fitted");
  };

  fit.addEventListener("change", () => {
    try {
      localStorage.setItem(FIT_KEY, fit.checked ? "1" : "0");
    } catch {
      /* not kept; the toggle still works for this view */
    }
    refit();
  });
  const ro = new ResizeObserver(() => refit());
  ro.observe(box);
  scope.add(() => ro.disconnect());

  const show = (frame: ScreenFrame) => {
    const ms = parseTime(frame.captured_at);
    if (frame.ansi === null || ms === null) return;
    ansi = frame.ansi;
    replace(pre, renderAnsi(frame.ansi));
    at.dataset.capturedAt = frame.captured_at ?? "";
    at.dataset.screenSource = "native_output";
    replace(at, `Output at ${jstHMS(ms)} · `, ticking("age", ms));
    refit();
  };

  const showError = (srcs: Record<string, Source>) => {
    const s = srcs[`screen:${name}`];
    if (s && (s.state === "unavailable" || s.state === "malformed" || s.state === "missing")) {
      const ms = parseTime(s.changed_at) ?? parseTime(s.read_at) ?? Date.now();
      error.textContent = `Screen unavailable: ${s.label} is ${s.error ?? s.state} at ${jstHMS(ms)}.`;
      error.hidden = false;
    } else {
      error.hidden = true;
    }
  };

  const live = new LiveView<ScreenFrame>(
    "screen",
    name,
    {
      snapshot: (s) => {
        sources.set(s.sources);
        showError(s.sources);
        show(s.data);
      },
      patches: (batch) => {
        for (const p of batch) {
          if (p.op === "status") {
            sources.update(p.key, p.value as Source);
            showError(sources.all());
          }
        }
      },
      screen: (frame) => {
        if (frame.name === name) show(frame);
      },
      gap: () => scope.gap(),
    },
    { visibleOnly: true },
  );
  live.setVisible(visible.get());
  scope.add(visible.subscribe((on) => live.setVisible(on)));
  live.start();
  scope.add(() => live.stop());
}
