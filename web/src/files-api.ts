// Files and the shared tab bar on the wire (the backend's Files and AI tab contract). Every URL is relative.
// Lists and reads are plain GETs; the tab bar's state comes from GET api/ui/tabs and then rides the page's one
// stream as the `ui_tabs` view (api.ts). Owner tab actions POST with actor "owner".

import { HttpError, getJson } from "./api";

export type FileRoot = "reports" | "tmp";
export const FILE_ROOTS: readonly FileRoot[] = ["reports", "tmp"];
export const isFileRoot = (v: unknown): v is FileRoot => v === "reports" || v === "tmp";

/** What the list says a file is. A raster image is previewed from `api/files/raw`; everything else is read as text. */
export type FileKind = "text" | "image";
export interface FileEntry { root: FileRoot; path: string; kind?: FileKind; sizeBytes: number; modifiedAtMs: number }
export interface FileList { files: FileEntry[]; nextCursor: string | null }
export interface FileText extends FileEntry { text: string; tmpRoot: string }

export function listFiles(root: FileRoot | null, after: string | null, limit = 64): Promise<FileList> {
  return getJson<FileList>("api/files", { root, after, limit });
}

export function readFile(root: FileRoot, path: string): Promise<FileText> {
  return getJson<FileText>("api/files/read", { root, path });
}

// The backend's raster allowlist, case-insensitive. SVG is never an image here: it is markup.
const RASTER = /\.(png|jpe?g|webp|gif)$/i;
/** A path the raw route may serve, so a direct link or a `crew ui open --file` tab previews without a list row. */
export const isImagePath = (path: string): boolean => RASTER.test(path);

/** The same-origin preview URL for a raster file: root and path stay raw and are encoded once. */
export const rawFileUrl = (root: FileRoot, path: string): string => `api/files/raw?${new URLSearchParams({ root, path }).toString()}`;

export interface SharedTab { id: string; openedBy: string; title: string; target: string; openedAtMs: number }
export interface TabsState { tabs: SharedTab[]; activeTabId: string | null; rev: number }
/** A state plus the stream position its GET or POST answered at. */
export interface TabsCut { state: TabsState; generation: string; seq: number }

export type TabAction =
  | { action: "open"; target: string; title?: string; focus?: boolean; actor: "owner" }
  | { action: "focus"; id: string; actor: "owner" }
  | { action: "close"; id: string; actor: "owner" };

/** Rejects anything that is not the contract's shape, so a sign-in page or a proxy error never draws a bar. */
export function parseTabs(value: unknown): TabsState | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  if (!Array.isArray(v.tabs) || !Number.isSafeInteger(v.rev) || !(v.activeTabId === null || typeof v.activeTabId === "string")) return null;
  const tabs: SharedTab[] = [];
  for (const t of v.tabs as unknown[]) {
    if (!t || typeof t !== "object") return null;
    const r = t as Record<string, unknown>;
    if (typeof r.id !== "string" || typeof r.target !== "string" || typeof r.title !== "string" || typeof r.openedBy !== "string") return null;
    tabs.push({ id: r.id, target: r.target, title: r.title, openedBy: r.openedBy, openedAtMs: Number(r.openedAtMs) || 0 });
  }
  return { tabs, activeTabId: v.activeTabId as string | null, rev: v.rev as number };
}

async function tabsResponse(res: Response): Promise<TabsCut> {
  const raw = await res.text();
  if (!res.ok) {
    let reason = "";
    try { const p = JSON.parse(raw); if (typeof p.error === "string") reason = p.error; } catch { /* not JSON */ }
    throw new HttpError(res.status, reason || res.statusText);
  }
  let parsed: unknown = null;
  try { parsed = JSON.parse(raw); } catch { /* below */ }
  const state = parseTabs(parsed);
  const generation = res.headers.get("X-Crew-Generation") ?? "";
  const seq = Number(res.headers.get("X-Crew-Sequence"));
  if (!state || !generation || !Number.isSafeInteger(seq)) throw new HttpError(502, "Unexpected tab state");
  return { state, generation, seq };
}

export async function getTabs(): Promise<TabsCut> {
  return tabsResponse(await fetch("api/ui/tabs", { cache: "no-store", credentials: "same-origin" }));
}

export async function actTabs(action: TabAction): Promise<TabsCut> {
  return tabsResponse(await fetch("api/ui/tabs", {
    method: "POST", cache: "no-store", credentials: "same-origin", redirect: "error",
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(action),
  }));
}

/** `file:${root}/${path}` with root and path kept raw. */
export const fileTarget = (root: FileRoot, path: string): string => `file:${root}/${path}`;

/** What a shared tab target names, or null for a target this page does not know. */
export type TargetRoute =
  | { kind: "post" | "timeline" | "files" }
  | { kind: "stream"; agent: string }
  | { kind: "file"; root: FileRoot; path: string };

export function parseTarget(target: string): TargetRoute | null {
  if (target === "post" || target === "timeline" || target === "files") return { kind: target };
  if (target.startsWith("stream:")) {
    const agent = target.slice(7);
    return agent ? { kind: "stream", agent } : null;
  }
  if (target.startsWith("file:")) {
    const rest = target.slice(5);
    const slash = rest.indexOf("/");
    const root = rest.slice(0, slash);
    const path = rest.slice(slash + 1);
    return slash > 0 && isFileRoot(root) && path ? { kind: "file", root, path } : null;
  }
  return null;
}
