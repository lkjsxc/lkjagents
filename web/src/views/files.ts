// Files: the reports and tmp roots, read-only. A list on the left (grouped by folder, or newest first) and the open
// file on the right; below 760 px of tile one of the two at a time. `#/files` is the list, `#/files/<root>/<path>`
// opens a file, `?in=reports|tmp` keeps the root filter and `?q=` the name filter. Markdown is rendered by
// markdown.ts from text nodes only, raster images (PNG, JPEG, WebP, GIF) preview from `api/files/raw`, and every other
// file shows as the text it is. An image is never sent to the text route.

import { HttpError } from "../api";
import { h, replace, svgIcon } from "../dom";
import { FILE_ROOTS, type FileEntry, type FileKind, type FileRoot, type FileText, fileTarget, isFileRoot, isImagePath, listFiles, rawFileUrl, readFile } from "../files-api";
import { renderMarkdown } from "../markdown";
import { href, type PageContext, type PageHandle, type Route } from "../nav";
import { openShared, sharedTabsAvailable, sharedTargetOpen } from "../shared-tabs";
import { jstWhen } from "../time";
import { ticking } from "../ui";

const MAX_SEARCH_PAGES = 64; // "Search all files" stops after this many pages (4,096 files)
const READABLE = /\.(txt|text|md|markdown|json|jsonl|ndjson|log)$/i;
const MARKDOWN = /\.(md|markdown)$/i;

export function formatBytes(n: number): string {
  if (n < 1000) return `${n} B`;
  if (n < 1000 * 1000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)} KB`;
  return `${(n / 1_000_000).toFixed(1)} MB`;
}

/** What the owner reads for each refusal of the text route or the image route. */
export function readProblem(err: unknown, kind: FileKind = "text"): { title: string; detail: string; retry: boolean } {
  const status = err instanceof HttpError ? err.status : 0;
  if (status === 404) return { title: "This file isn't available", detail: "It may have been moved or deleted, or it is outside what Files can show.", retry: false };
  if (status === 409) return { title: "The file changed while it was being read", detail: "Something is still writing to it. Try again in a moment.", retry: true };
  if (status === 413) return kind === "image"
    ? { title: "Too large to preview here", detail: "Files previews images up to 10 MiB. Open this one from a shell.", retry: false }
    : { title: "Too large to show here", detail: "Files shows text files up to 512 KiB. Open this one from a shell.", retry: false };
  if (status === 415) return kind === "image"
    ? { title: "Not a readable image", detail: "Its contents don't match its name. Files previews PNG, JPEG, WebP and GIF images.", retry: false }
    : { title: "Not a file Files can show", detail: "Files shows text, Markdown, JSON and log files, and previews PNG, JPEG, WebP and GIF images.", retry: false };
  if (kind === "image" && status === 0 && !(err instanceof Error)) return { title: "This image could not be shown", detail: "The browser could not draw it. The file may be damaged or still being written.", retry: true };
  return { title: "Could not open the file", detail: err instanceof Error ? err.message : String(err), retry: true };
}

/** An image by list kind or, for a direct link or a shared tab with no list row, by its raster extension. */
const isImage = (path: string, entry?: FileEntry | null): boolean => entry?.kind === "image" || isImagePath(path);

const baseName = (path: string): string => path.slice(path.lastIndexOf("/") + 1);
const dirOf = (path: string): string => (path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : "");
const fileHref = (root: FileRoot, path: string): string => href("files", root, ...path.split("/"));

/** A reference relative to the file, or an absolute reference inside the server's tmp root. */
function localTarget(file: FileText, raw: string): { root: FileRoot; path: string } | null {
  if (!raw || raw.startsWith("#") || raw.startsWith("//") || /^[a-z][a-z0-9+.-]*:/i.test(raw)) return null;
  let clean = raw.split(/[?#]/, 1)[0]!;
  try { clean = decodeURIComponent(clean); } catch { return null; }
  if (/[\\\u0000-\u001f\u007f]/.test(clean)) return null;
  if (clean.startsWith("/")) {
    const prefix = `${file.tmpRoot}/`;
    const path = clean.slice(prefix.length);
    return clean.startsWith(prefix) && path ? { root: "tmp", path } : null;
  }
  const parts = dirOf(file.path).split("/").filter(Boolean);
  for (const p of clean.split("/")) {
    if (p === "" || p === ".") continue;
    if (p === "..") { if (!parts.length) return null; parts.pop(); }
    else parts.push(p);
  }
  return parts.length ? { root: file.root, path: parts.join("/") } : null;
}

/** Only readable files and raster images become links. */
export function resolveLink(file: FileText, raw: string): string | null {
  const target = localTarget(file, raw);
  if (!target || !(READABLE.test(target.path) || isImagePath(target.path))) return null;
  return fileHref(target.root, target.path);
}

/** A report's local raster image previews from the raw route and opens in Files; anything else stays a placeholder. */
export function resolveImage(file: FileText, raw: string): { src: string; href: string } | null {
  const target = localTarget(file, raw);
  if (!target || !isImagePath(target.path)) return null;
  return { src: rawFileUrl(target.root, target.path), href: fileHref(target.root, target.path) };
}

export function mountFiles(ctx: PageContext): PageHandle {
  ctx.setTitle("Files");
  if (!sharedTabsAvailable()) {
    replace(ctx.main, h("p", { class: "empty", "data-files-unavailable": "" }, "Files is not available on this server."));
    return { update: (route) => route.page === "files" };
  }
  let rootFilter: FileRoot | null = null;
  let needle = "";
  let sort: "folder" | "recent" = "folder";
  let open: { root: FileRoot; path: string } | null = null;
  let browsing = !isFileRoot(ctx.route.parts[0]) || ctx.route.parts.length < 2;

  const seg = (value: FileRoot | null, label: string) => h("button", { type: "button", class: "seg", "data-files-root": value ?? "all" }, label);
  const roots = h("div", { class: "segmented", role: "group", "aria-label": "Root" }, seg(null, "All"), ...FILE_ROOTS.map((r) => seg(r, r === "reports" ? "Reports" : "tmp")));
  const sortBtn = h("button", { type: "button", class: "btn quiet files-sort", "data-files-sort": "", title: "Change the order" });
  const filter = h("input", { type: "search", class: "filter", placeholder: "Filter by name or folder", "aria-label": "Filter files", "data-files-filter": "" });
  const refresh = h("button", { type: "button", class: "btn quiet", title: "Read the folders again", "aria-label": "Refresh list", "data-files-refresh": "" }, svgIcon("refresh"));
  const status = h("p", { class: "files-status muted", role: "status" });
  const list = h("div", { class: "files-list", "data-files-list": "" });
  const more = h("button", { type: "button", class: "btn files-more", hidden: true, "data-files-more": "" }, "Load more");
  const side = h("div", { class: "files-side" },
    h("div", { class: "files-tools" }, roots, h("span", { class: "grow" }), sortBtn, refresh),
    filter, status, list, more);
  const back = h("a", { class: "back phone-only", href: href("files"), "data-files-back": "" }, "← All files");
  const reader = h("div", { class: "files-reader", "data-files-reader": "" });
  const main = h("div", { class: "files-main" }, back, reader);
  const page = h("section", { class: "page files-page" }, h("div", { class: "files-layout" }, side, main));
  replace(ctx.main, page);

  let files: FileEntry[] = [];
  let cursor: string | null = null;
  let listToken = 0;
  let readToken = 0;
  let loading = false;
  let disposed = false;
  ctx.scope.add(() => { disposed = true; listToken++; readToken++; });

  const routeNow = (): Route => {
    const params = new URLSearchParams();
    if (rootFilter) params.set("in", rootFilter);
    if (needle) params.set("q", needle);
    return { page: "files", parts: open ? [open.root, ...open.path.split("/")] : [], params };
  };
  const keepRoute = (): void => ctx.setRoute(routeNow());

  const matches = (f: FileEntry): boolean => !needle || `${f.root}/${f.path}`.toLowerCase().includes(needle.toLowerCase());
  const row = (f: FileEntry, label: string): HTMLElement => {
    const on = open?.root === f.root && open.path === f.path;
    return h("a", { class: `frow${on ? " active" : ""}`, href: fileHref(f.root, f.path), "data-file-row": `${f.root}/${f.path}`, "aria-current": on ? "page" : null, title: `${f.root}/${f.path}` },
      svgIcon(isImage(f.path, f) ? "image" : MARKDOWN.test(f.path) ? "doc" : "file"),
      h("span", { class: "frow-name" }, label),
      h("span", { class: "frow-meta" }, formatBytes(f.sizeBytes), " · ", ticking("age", f.modifiedAtMs)));
  };

  const render = (): void => {
    for (const b of roots.querySelectorAll<HTMLButtonElement>(".seg")) {
      const on = (b.dataset.filesRoot === "all" ? null : b.dataset.filesRoot) === rootFilter;
      b.classList.toggle("active", on);
      b.setAttribute("aria-pressed", String(on));
    }
    sortBtn.replaceChildren(svgIcon(sort === "folder" ? "folder" : "clock"), h("span", null, sort === "folder" ? "By folder" : "Newest"));
    const shown = files.filter(matches);
    const nodes: HTMLElement[] = [];
    if (sort === "recent") {
      for (const f of [...shown].sort((a, b) => b.modifiedAtMs - a.modifiedAtMs)) nodes.push(row(f, `${f.root === "tmp" ? "tmp/" : ""}${f.path}`));
    } else {
      // Server order is by root, then path components, so each folder's files arrive together.
      let group = "";
      for (const f of shown) {
        const top = f.path.includes("/") ? f.path.slice(0, f.path.indexOf("/")) : "";
        const key = `${f.root}/${top}`;
        if (key !== group) {
          group = key;
          nodes.push(h("h2", { class: "files-group", "data-files-group": key }, h("span", { class: "files-root" }, f.root), top ? [" / ", h("span", { class: "files-dir" }, top)] : null));
        }
        nodes.push(row(f, top ? f.path.slice(top.length + 1) : f.path));
      }
    }
    if (!nodes.length && !loading) nodes.push(h("p", { class: "empty" }, files.length ? "No loaded file matches." : rootFilter === "tmp" ? "Nothing readable in tmp." : "No files yet."));
    replace(list, nodes);
    more.hidden = cursor === null;
    more.disabled = loading;
    more.textContent = needle ? "Search all files" : "Load more";
    const count = `${shown.length}${needle ? ` of ${files.length}` : ""} file${(needle ? files.length : shown.length) === 1 ? "" : "s"}${cursor ? " loaded" : ""}`;
    status.textContent = loading && !files.length ? "Reading folders…" : count;
  };

  const load = async (reset: boolean, all = false): Promise<void> => {
    const token = reset ? ++listToken : listToken;
    if (reset) { files = []; cursor = null; }
    loading = true;
    render();
    try {
      let pages = 0;
      do {
        const page = await listFiles(rootFilter, reset && pages === 0 ? null : cursor);
        if (token !== listToken || disposed) return;
        files.push(...page.files);
        cursor = page.nextCursor;
        pages++;
        if (all) render();
      } while (all && cursor !== null && pages < MAX_SEARCH_PAGES);
    } catch (err) {
      if (token !== listToken || disposed) return;
      loading = false;
      render();
      status.textContent = `Could not read the list: ${(err as Error).message}`;
      status.classList.add("amber");
      return;
    }
    status.classList.remove("amber");
    loading = false;
    render();
  };

  const entryFor = (target: { root: FileRoot; path: string }): FileEntry | null =>
    files.find((f) => f.root === target.root && f.path === target.path) ?? null;

  let stopStage = (): void => {};
  ctx.scope.add(() => stopStage());

  const showFile = async (target: { root: FileRoot; path: string }): Promise<void> => {
    const token = ++readToken;
    stopStage();
    ctx.setTitle(baseName(target.path));
    page.classList.add("has-selection");
    const entry = entryFor(target);
    if (isImage(target.path, entry)) { showImage(target, entry, token); return; }
    replace(reader, head(target, null), h("p", { class: "muted files-loading" }, "Opening…"));
    try {
      const file = await readFile(target.root, target.path);
      if (token !== readToken || disposed) return;
      replace(reader, head(target, file), body(file));
    } catch (err) {
      if (token !== readToken || disposed) return;
      replace(reader, head(target, null), problem(err, "text", target));
    }
  };

  // An image is drawn by the browser from the raw route. Reload asks again under a fresh URL: an image the document
  // already decoded would otherwise be reused from the browser's in-page image cache.
  let reloads = 0;
  const showImage = (target: { root: FileRoot; path: string }, entry: FileEntry | null, token: number): void => {
    const name = baseName(target.path);
    const url = rawFileUrl(target.root, target.path);
    const dims = h("span", { class: "files-dims", "data-files-dims": "" });
    const img = h("img", { class: "files-img", alt: name, src: reloads ? `${url}&reload=${reloads}` : url, decoding: "async", "data-files-image": "" });
    const hint = h("span", { class: "files-zoom-hint" });
    const stage = h("button", { type: "button", class: "files-stage loading", "aria-pressed": false, "aria-label": `${name}: loading`, "data-files-stage": "" }, img);
    const caption = h("figcaption", { class: "files-caption" }, h("span", { class: "files-caption-name" }, name), hint);
    const figure = h("figure", { class: "files-body files-figure", "data-files-figure": "" }, stage, caption);
    let zoomed = false;
    let zoomable = false;
    const paint = (): void => {
      stage.classList.toggle("zoomed", zoomed);
      stage.classList.toggle("zoomable", zoomable || zoomed);
      stage.setAttribute("aria-pressed", String(zoomed));
      stage.disabled = !zoomable && !zoomed;
      const label = zoomed ? "Actual size · click to fit" : zoomable ? "Fit to view · click for actual size" : "Actual size";
      hint.textContent = label;
      stage.title = zoomable || zoomed ? label : "";
      stage.setAttribute("aria-label", `${name}, ${img.naturalWidth} × ${img.naturalHeight} pixels. ${label}`);
    };
    // Fit shows the whole picture; a picture larger than the stage can be opened at one image pixel per CSS pixel.
    const measure = (): void => { if (!zoomed) zoomable = img.naturalWidth > img.clientWidth + 0.5 || img.naturalHeight > img.clientHeight + 0.5; };
    img.addEventListener("load", () => {
      if (token !== readToken || disposed) return;
      stage.classList.remove("loading");
      dims.textContent = `${img.naturalWidth} × ${img.naturalHeight}`;
      dims.title = `${img.naturalWidth} × ${img.naturalHeight} pixels`;
      measure();
      paint();
    }, { once: true });
    img.addEventListener("error", () => {
      if (token !== readToken || disposed) return;
      void imageProblem(url).then((err) => {
        if (token !== readToken || disposed) return;
        replace(reader, head(target, entry, null, false), problem(err, "image", target));
      });
    }, { once: true });
    stage.addEventListener("click", () => {
      if (!zoomable && !zoomed) return;
      zoomed = !zoomed;
      paint();
      if (!zoomed) measure();
      stage.scrollTo({ left: 0, top: 0 });
    });
    const resize = new ResizeObserver(() => { if (img.complete && img.naturalWidth && !zoomed) { measure(); paint(); } });
    resize.observe(stage);
    stopStage = () => resize.disconnect();
    replace(reader, head(target, entry, dims), figure);
  };

  /** After a failed draw, ask the raw route for its status (headers only) so the notice says why. */
  const imageProblem = async (url: string): Promise<unknown> => {
    const ctl = new AbortController();
    try {
      const res = await fetch(url, { cache: "no-store", credentials: "same-origin", redirect: "error", signal: ctl.signal });
      ctl.abort();
      return res.ok ? "undecodable" : new HttpError(res.status, res.statusText);
    } catch (err) {
      return err instanceof Error && err.name !== "AbortError" ? err : "undecodable";
    }
  };

  const problem = (err: unknown, kind: FileKind, target: { root: FileRoot; path: string }): HTMLElement => {
    const p = readProblem(err, kind);
    const retry = p.retry ? h("button", { type: "button", class: "btn", "data-files-retry": "" }, "Try again") : null;
    retry?.addEventListener("click", () => { reloads++; void showFile(target); });
    return h("div", { class: "notice files-error", "data-files-error": err instanceof HttpError ? err.status : kind === "image" && !(err instanceof Error) ? "image" : "network", role: "alert" },
      h("strong", null, p.title), h("p", { class: "muted" }, p.detail), retry);
  };

  let mode: "rendered" | "source" = "rendered";
  const head = (target: { root: FileRoot; path: string }, file: FileEntry | FileText | null, extra: HTMLElement | null = null, shown = true): HTMLElement => {
    const crumbs = [target.root, ...target.path.split("/")];
    const tools: HTMLElement[] = [];
    const image = isImage(target.path, file);
    if (file && "text" in file && MARKDOWN.test(file.path)) {
      const toggle = h("div", { class: "segmented", role: "group", "aria-label": "View" },
        ...(["rendered", "source"] as const).map((m) => {
          const b = h("button", { type: "button", class: `seg${mode === m ? " active" : ""}`, "aria-pressed": mode === m, "data-files-mode": m }, m === "rendered" ? "Rendered" : "Source");
          b.addEventListener("click", () => { mode = m; void showFile(target); });
          return b;
        }));
      tools.push(toggle);
    }
    // A text file is pinnable once it reads; an image while its preview stands, since the browser loads it separately.
    if ((file && "text" in file || image && shown) && sharedTabsAvailable()) {
      const target_ = fileTarget(target.root, target.path);
      const pinned = sharedTargetOpen(target_);
      const pin = h("button", { type: "button", class: "btn quiet", "data-files-pin": "", disabled: pinned, title: pinned ? "Already in the shared tab bar" : "Add to the shared tab bar, where the crew can see it" }, svgIcon("pin"), h("span", null, pinned ? "In tab bar" : "Add to tab bar"));
      pin.addEventListener("click", () => { pin.disabled = true; void openShared(target_, baseName(target.path)).catch(() => { pin.disabled = false; }); });
      tools.push(pin);
    }
    const reload = h("button", { type: "button", class: "btn quiet", title: image ? "Load the image again" : "Read the file again", "aria-label": "Reload file", "data-files-reload": "" }, svgIcon("refresh"));
    reload.addEventListener("click", () => { if (image) reloads++; void showFile(target); });
    tools.push(reload);
    return h("header", { class: "files-head" },
      h("nav", { class: "files-crumbs", "aria-label": "Path" }, crumbs.map((c, n) => [n ? h("span", { class: "sep", "aria-hidden": "true" }, "/") : null, h("span", { class: n === crumbs.length - 1 ? "here" : "" }, c)])),
      h("div", { class: "files-facts" },
        extra,
        file ? [h("span", null, formatBytes(file.sizeBytes)), h("span", { title: new Date(file.modifiedAtMs).toISOString() }, "Modified ", jstWhen(file.modifiedAtMs), " · ", ticking("age", file.modifiedAtMs))] : null,
        h("span", { class: "grow" }), tools));
  };

  const body = (file: FileText): HTMLElement => {
    if (!file.text) return h("p", { class: "empty" }, "This file is empty.");
    if (MARKDOWN.test(file.path) && mode === "rendered") return h("article", { class: "files-body" }, renderMarkdown(file.text, {
      link: (raw) => resolveLink(file, raw),
      image: (raw) => resolveImage(file, raw),
    }));
    let text = file.text;
    if (/\.json$/i.test(file.path)) {
      try { text = JSON.stringify(JSON.parse(text), null, 2); } catch { /* shown as written */ }
    }
    return h("pre", { class: "files-body files-text", "data-files-text": "" }, text);
  };

  const apply = (route: Route): void => {
    const want = route.params.get("in");
    const nextRoot = isFileRoot(want) ? want : null;
    const nextNeedle = route.params.get("q") ?? "";
    const [r, ...rest] = route.parts;
    const nextOpen = isFileRoot(r) && rest.length ? { root: r, path: rest.join("/") } : null;
    if (!nextOpen) browsing = true;
    const relist = browsing && (nextRoot !== rootFilter || files.length === 0 && !loading);
    rootFilter = nextRoot;
    if (nextNeedle !== needle) { needle = nextNeedle; filter.value = needle; }
    const changed = nextOpen?.root !== open?.root || nextOpen?.path !== open?.path;
    open = nextOpen;
    page.classList.toggle("files-reader-only", !browsing);
    back.toggleAttribute("data-open-tab", !browsing);
    if (relist) void load(true);
    else render();
    if (!open) {
      readToken++;
      stopStage();
      page.classList.remove("has-selection");
      ctx.setTitle("Files");
      replace(reader, h("div", { class: "files-blank" }, svgIcon("doc"), h("p", null, "Pick a file to read it here."), h("p", { class: "muted" }, "Reports and tmp, read-only. Markdown is shown formatted and images are previewed.")));
    } else if (changed) { mode = "rendered"; void showFile(open); }
  };

  roots.addEventListener("click", (e) => {
    const b = (e.target as Element).closest<HTMLButtonElement>(".seg");
    if (!b) return;
    const next = b.dataset.filesRoot === "all" ? null : (b.dataset.filesRoot as FileRoot);
    if (next === rootFilter) return;
    rootFilter = next;
    keepRoute();
    void load(true);
  });
  sortBtn.addEventListener("click", () => { sort = sort === "folder" ? "recent" : "folder"; render(); });
  refresh.addEventListener("click", () => void load(true));
  more.addEventListener("click", () => void load(false, needle !== ""));
  let typingTimer = 0;
  filter.addEventListener("input", () => {
    needle = filter.value.trim();
    render();
    window.clearTimeout(typingTimer);
    typingTimer = window.setTimeout(keepRoute, 300);
  });
  ctx.scope.add(() => window.clearTimeout(typingTimer));
  // A row is a link (so Shift-click and the address work), but a plain click opens the file in this tab.
  list.addEventListener("click", (e) => {
    const a = (e.target as Element).closest<HTMLAnchorElement>("a.frow");
    if (!a || e.button !== 0 || e.ctrlKey || e.metaKey || e.altKey || e.shiftKey) return;
    e.preventDefault();
    e.stopPropagation();
    const [r, ...rest] = (a.dataset.fileRow ?? "").split("/");
    if (!isFileRoot(r)) return;
    open = { root: r, path: rest.join("/") };
    mode = "rendered";
    keepRoute();
    render();
    void showFile(open);
  });

  apply(ctx.route);
  return {
    update: (route) => {
      if (route.page !== "files") return false;
      apply(route);
      return true;
    },
  };
}
