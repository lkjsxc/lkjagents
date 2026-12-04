import { LiveView, getJson } from "../api";
import type { GeminiData, GeminiRun, Snapshot, Source } from "../types";
import { type Scope, SourceLine } from "../ui";

/**
 * Gemini runs for the unified Agents list: the head from `gemini` on the shared SSE, then older pages by the view's
 * own cursor, merged by run name. Its source state joins the Agents source line.
 */
export interface GeminiWatch {
  runs(): GeminiRun[];
  more(): boolean;
  loading(): boolean;
  error(): string | null;
  older(): Promise<void>;
}

export function watchGemini(scope: Scope, sources: SourceLine, changed: () => void): GeminiWatch {
  const rows = new Map<string, GeminiRun>();
  let before: string | null = null;
  let walked = false;
  let failure: string | null = null;
  let stopped = false;
  let busy = false;

  const takeHead = (data: GeminiData): void => {
      // The head replaces the previous head; older pages already merged stay until a fresh snapshot.
    for (const r of data.runs) rows.set(r.name, r);
    if (!walked) before = data.before;
  };

  async function older(): Promise<void> {
    if (busy || before === null) return;
    busy = true;
    failure = null;
    changed();
    try {
      const page = await getJson<Snapshot<GeminiData>>("api/page", { view: "gemini", before });
      if (!stopped) {
        for (const r of page.data.runs) rows.set(r.name, r);
        before = page.data.before;
        walked = true;
      }
    } catch {
      if (!stopped) failure = "Could not load older Gemini runs.";
    } finally {
      busy = false;
      if (!stopped) changed();
    }
  }

  const live = new LiveView<GeminiData>("gemini", null, {
    snapshot: (snap) => {
      rows.clear();
      walked = false;
      if (snap.sources.gemini) sources.update("gemini", snap.sources.gemini);
      failure = null;
      takeHead(snap.data);
      changed();
    },
    patches: (batch) => {
      let moved = false;
      for (const patch of batch) {
        if (patch.op === "status") sources.update(patch.key, patch.value as Source);
        if (patch.op === "upsert" && patch.key === "head") {
          takeHead(patch.value as GeminiData);
          moved = true;
        }
      }
      if (moved) changed();
    },
    gap: () => scope.gap(),
    error: () => {
      failure = "Could not load Gemini runs.";
      changed();
    },
  }).start();
  scope.add(() => { stopped = true; live.stop(); });
  return { runs: () => [...rows.values()], more: () => before !== null, loading: () => busy, error: () => failure, older };
}
