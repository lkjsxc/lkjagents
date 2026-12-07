// A small Markdown reader for crew reports. It builds elements and text nodes only, never markup from the file:
// raw HTML in a report shows as the text it is. It covers what reports use: headings, paragraphs, lists, quotes,
// fenced code, pipe tables, rules, inline code, emphasis, links and images. Only http(s) links leave the page; a
// relative link to another readable file opens it in Files; anything else stays plain text. An image loads only when
// the caller resolves it to a same-origin raster preview; remote, SVG, HTML and unknown sources stay `[image: alt]`.

import { append, h, type Child } from "./dom";
import { appRouteHref } from "./nav";

export type LinkResolver = (href: string) => string | null;
/** A same-origin raster preview (`src`) and the Files page that opens it (`href`), or null to keep a placeholder. */
export type ImageResolver = (src: string) => { src: string; href: string } | null;
export interface Refs { link: LinkResolver; image: ImageResolver }

const FENCE = /^ {0,3}(`{3,}|~{3,})\s*([^`\s]*)/;
const HEADING = /^ {0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
const RULE = /^ {0,3}([-*_])(\s*\1){2,}\s*$/;
const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;
const QUOTE = /^ {0,3}>\s?(.*)$/;
const TABLE_SEP = /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$/;

export function renderMarkdown(text: string, refs: Refs): HTMLElement {
  const root = h("div", { class: "md" });
  renderBlocks(text.replace(/\r\n?/g, "\n").split("\n"), root, refs);
  return root;
}

function renderBlocks(lines: string[], out: HTMLElement, refs: Refs): void {
  let i = 0;
  let para: string[] = [];
  const flush = (): void => {
    if (para.length) out.append(h("p", null, inline(para.join(" ").trim(), refs)));
    para = [];
  };
  while (i < lines.length) {
    const line = lines[i]!;
    const fence = FENCE.exec(line);
    if (fence) {
      flush();
      const mark = fence[1]!;
      const body: string[] = [];
      i++;
      while (i < lines.length && !lines[i]!.trimStart().startsWith(mark)) body.push(lines[i++]!);
      i++;
      const lang = fence[2] || null;
      out.append(h("pre", { class: "md-code", "data-lang": lang }, h("code", null, body.join("\n"))));
      continue;
    }
    if (!line.trim()) { flush(); i++; continue; }
    const head = HEADING.exec(line);
    if (head) {
      flush();
      const level = Math.min(head[1]!.length + 1, 6) as 2 | 3 | 4 | 5 | 6; // the reader's own title is the h1
      out.append(h(`h${level}`, { class: "md-h" }, inline(head[2]!, refs)));
      i++;
      continue;
    }
    if (RULE.test(line)) { flush(); out.append(h("hr")); i++; continue; }
    if (QUOTE.test(line)) {
      flush();
      const body: string[] = [];
      while (i < lines.length && QUOTE.test(lines[i]!)) body.push(QUOTE.exec(lines[i++]!)![1]!);
      const q = h("blockquote");
      renderBlocks(body, q, refs);
      out.append(q);
      continue;
    }
    if (line.includes("|") && i + 1 < lines.length && TABLE_SEP.test(lines[i + 1]!) && lines[i + 1]!.includes("-")) {
      flush();
      const head = cells(line);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i]!.includes("|") && lines[i]!.trim()) rows.push(cells(lines[i++]!));
      out.append(h("div", { class: "md-table" }, h("table", null,
        h("thead", null, h("tr", null, head.map((c) => h("th", null, inline(c, refs))))),
        h("tbody", null, rows.map((r) => h("tr", null, head.map((_, n) => h("td", null, inline(r[n] ?? "", refs)))))))));
      continue;
    }
    if (ITEM.test(line)) {
      flush();
      i = renderList(lines, i, out, refs);
      continue;
    }
    para.push(line);
    i++;
  }
  flush();
}

/** One list and the items indented under it; returns the first line after it. */
function renderList(lines: string[], start: number, out: HTMLElement, refs: Refs): number {
  const first = ITEM.exec(lines[start]!)!;
  const indent = first[1]!.length;
  const ordered = /\d/.test(first[2]!);
  const list = ordered ? h("ol", { start: Number.parseInt(first[2]!, 10) === 1 ? null : Number.parseInt(first[2]!, 10) }) : h("ul");
  let i = start;
  let item: HTMLLIElement | null = null;
  while (i < lines.length) {
    const line = lines[i]!;
    const m = ITEM.exec(line);
    if (m && m[1]!.length === indent) {
      const task = /^\[([ xX])\]\s+(.*)$/.exec(m[3]!);
      item = h("li", task ? { class: "md-task", "data-done": task[1] !== " " } : null, task ? [h("span", { class: "md-box", "aria-hidden": "true" }, task[1] !== " " ? "✓" : ""), inline(task[2]!, refs)] : inline(m[3]!, refs));
      list.append(item);
      i++;
      continue;
    }
    if (m && m[1]!.length > indent && item) { i = renderList(lines, i, item, refs); continue; }
    // A lazy continuation line joins the item above it.
    if (item && line.trim() && !m && /^\s+/.test(line)) { append(item, [" ", inline(line.trim(), refs)]); i++; continue; }
    break;
  }
  out.append(list);
  return i;
}

function cells(row: string): string[] {
  let r = row.trim();
  if (r.startsWith("|")) r = r.slice(1);
  if (r.endsWith("|") && !r.endsWith("\\|")) r = r.slice(0, -1);
  return r.split(/(?<!\\)\|/).map((c) => c.trim().replace(/\\\|/g, "|"));
}

// Inline: code spans first (their contents are literal), then links, then emphasis, then bare URLs.
const INLINE = /(`+)([\s\S]*?[^`])\1(?!`)|!\[([^\]]*)\]\(([^)\s]*)[^)]*\)|\[([^\]]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)|<(https?:\/\/[^>\s]+)>|\*\*(.+?)\*\*|__(.+?)__|(?<![\w*])\*(?!\s)(.+?)(?<!\s)\*(?![\w*])|(?<![\w_])_(?!\s)(.+?)(?<!\s)_(?![\w_])|~~(.+?)~~|(https?:\/\/[^\s<>()。、！？）」』]+[^\s<>().,;:!?'"。、！？）」』])/g;

export function inline(text: string, refs: Refs, allowLinks = true): Child[] {
  const out: Child[] = [];
  let last = 0;
  const re = new RegExp(INLINE.source, "g"); // its own cursor: emphasis and link labels recurse
  for (let m = re.exec(text); m; m = re.exec(text)) {
    if (m.index > last) out.push(unescape(text.slice(last, m.index)));
    last = re.lastIndex;
    if (m[1]) out.push(h("code", null, m[2]!.replace(/^ (.*) $/, "$1")));
    else if (m[4] !== undefined) out.push(allowLinks ? image(m[3]!, m[4], refs) : unescape(m[3]!));
    else if (m[5] !== undefined) out.push(allowLinks ? anchor(m[6]!, inline(m[5], refs, false), refs) : m[0]);
    else if (m[7]) out.push(allowLinks ? anchor(m[7], [m[7]], refs) : m[7]);
    else if (m[8] !== undefined || m[9] !== undefined) out.push(h("strong", null, inline(m[8] ?? m[9]!, refs, allowLinks)));
    else if (m[10] !== undefined || m[11] !== undefined) out.push(h("em", null, inline(m[10] ?? m[11]!, refs, allowLinks)));
    else if (m[12] !== undefined) out.push(h("del", null, inline(m[12], refs, allowLinks)));
    else if (m[13]) out.push(allowLinks ? anchor(m[13], [m[13]], refs) : m[13]);
  }
  if (last < text.length) out.push(unescape(text.slice(last)));
  return out;
}

const unescape = (s: string): string => s.replace(/\\([\\`*_{}[\]()#+\-.!|~<>])/g, "$1");

function anchor(raw: string, label: Child[], refs: Refs): HTMLElement {
  const local = appRouteHref(raw) ?? refs.link(raw);
  if (local) return h("a", { href: local, class: "md-link", "data-open-tab": "" }, label);
  if (/^https?:\/\//i.test(raw)) {
    try {
      const url = new URL(raw);
      return h("a", { href: url.href, target: "_blank", rel: "noopener noreferrer", class: "md-link external" }, label);
    } catch { /* falls through to text */ }
  }
  return h("span", { class: "md-link dead", title: raw }, label);
}

const placeholder = (alt: string, raw: string, broken = false): HTMLElement =>
  h("span", { class: `md-image${broken ? " broken" : ""}`, title: raw || null, "data-md-image": broken ? "broken" : "placeholder" },
    `[image${alt ? ": " + alt : ""}${broken ? " (could not be shown)" : ""}]`);

/** A resolved local image is a lazy `<img>` that opens in Files; a source that fails to draw becomes a placeholder. */
function image(alt: string, raw: string, refs: Refs): HTMLElement {
  const local = raw ? refs.image(raw) : null;
  if (!local) return placeholder(alt, raw);
  const img = h("img", { class: "md-img", src: local.src, alt, loading: "lazy", decoding: "async" });
  const a = h("a", { class: "md-img-link", href: local.href, "data-open-tab": "", title: alt ? `${alt} — open in Files` : "Open in Files", "data-md-image": "image" }, img);
  img.addEventListener("error", () => a.replaceWith(placeholder(alt, raw, true)), { once: true });
  return a;
}
