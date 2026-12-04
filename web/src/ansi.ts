// Renders a terminal screen's SGR colours as spans. No terminal emulation: cursor movement and every other escape
// sequence is dropped, when rendering the session output line by line.

interface Pen {
  fg: string | null;
  bg: string | null;
  bold: boolean;
  dim: boolean;
  italic: boolean;
  underline: boolean;
  inverse: boolean;
  strike: boolean;
}

const BASE = [
  "#1e1e1e", "#d0524d", "#59b36b", "#d6a542", "#4f8fd8", "#b46ad4", "#3fb3b8", "#c8c8c8",
  "#6b6b6b", "#f07a75", "#7fd690", "#f0c96a", "#7fb2f0", "#d293ec", "#6fd6da", "#f2f2f2",
];

function xterm256(n: number): string {
  if (n < 16) return BASE[n]!;
  if (n < 232) {
    const i = n - 16;
    const steps = [0, 95, 135, 175, 215, 255];
    return `rgb(${steps[Math.floor(i / 36)]}, ${steps[Math.floor(i / 6) % 6]}, ${steps[i % 6]})`;
  }
  const v = 8 + (n - 232) * 10;
  return `rgb(${v}, ${v}, ${v})`;
}

function fresh(): Pen {
  return { fg: null, bg: null, bold: false, dim: false, italic: false, underline: false, inverse: false, strike: false };
}

function applySgr(pen: Pen, params: number[]): void {
  if (params.length === 0) params = [0];
  for (let i = 0; i < params.length; i++) {
    const p = params[i]!;
    if (p === 0) Object.assign(pen, fresh());
    else if (p === 1) pen.bold = true;
    else if (p === 2) pen.dim = true;
    else if (p === 3) pen.italic = true;
    else if (p === 4) pen.underline = true;
    else if (p === 7) pen.inverse = true;
    else if (p === 9) pen.strike = true;
    else if (p === 21 || p === 22) { pen.bold = false; pen.dim = false; }
    else if (p === 23) pen.italic = false;
    else if (p === 24) pen.underline = false;
    else if (p === 27) pen.inverse = false;
    else if (p === 29) pen.strike = false;
    else if (p >= 30 && p <= 37) pen.fg = BASE[p - 30]!;
    else if (p === 39) pen.fg = null;
    else if (p >= 40 && p <= 47) pen.bg = BASE[p - 40]!;
    else if (p === 49) pen.bg = null;
    else if (p >= 90 && p <= 97) pen.fg = BASE[p - 90 + 8]!;
    else if (p >= 100 && p <= 107) pen.bg = BASE[p - 100 + 8]!;
    else if (p === 38 || p === 48) {
      const mode = params[i + 1];
      let colour: string | null = null;
      if (mode === 5 && params.length > i + 2) {
        colour = xterm256(params[i + 2]! & 255);
        i += 2;
      } else if (mode === 2 && params.length > i + 4) {
        colour = `rgb(${params[i + 2]! & 255}, ${params[i + 3]! & 255}, ${params[i + 4]! & 255})`;
        i += 4;
      } else {
        i = params.length;
      }
      if (colour) {
        if (p === 38) pen.fg = colour;
        else pen.bg = colour;
      }
    }
  }
}

function styled(text: string, pen: Pen): Node {
  const plain = !pen.fg && !pen.bg && !pen.bold && !pen.dim && !pen.italic && !pen.underline && !pen.inverse && !pen.strike;
  if (plain) return document.createTextNode(text);
  const span = document.createElement("span");
  span.textContent = text;
  let fg = pen.fg;
  let bg = pen.bg;
  if (pen.inverse) {
    [fg, bg] = [bg ?? "var(--screen-bg)", fg ?? "var(--screen-fg)"];
  }
  // CSSOM writes are allowed under the page's CSP; style attributes are not.
  if (fg) span.style.color = fg;
  if (bg) span.style.backgroundColor = bg;
  const cls: string[] = [];
  if (pen.bold) cls.push("a-b");
  if (pen.dim) cls.push("a-d");
  if (pen.italic) cls.push("a-i");
  if (pen.underline) cls.push("a-u");
  if (pen.strike) cls.push("a-s");
  if (cls.length) span.className = cls.join(" ");
  return span;
}

// CSI ... final byte, OSC ... BEL/ST, or a two-byte escape.
const ESCAPE = /\x1b(?:\[([0-9;:?<>=]*)([ -\/]*[@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;

export function renderAnsi(ansi: string): DocumentFragment {
  const frag = document.createDocumentFragment();
  const pen = fresh();
  let last = 0;
  const text = ansi.replace(/\r\n/g, "\n");
  for (const m of text.matchAll(ESCAPE)) {
    const idx = m.index ?? 0;
    if (idx > last) frag.appendChild(styled(stripControls(text.slice(last, idx)), pen));
    last = idx + m[0].length;
    if (m[2] === "m") {
      const params = (m[1] ?? "").split(/[;:]/).filter((s) => s !== "" && /^\d+$/.test(s)).map(Number);
      applySgr(pen, (m[1] ?? "") === "" ? [0] : params);
    }
  }
  if (last < text.length) frag.appendChild(styled(stripControls(text.slice(last)), pen));
  return frag;
}

function stripControls(s: string): string {
  // Keep newlines and tabs; drop other C0 controls (a lone CR becomes a line break so no text is hidden).
  return s.replace(/\r/g, "\n").replace(/[\x00-\x08\x0b-\x1f\x7f]/g, "");
}

/** The widest line in terminal cells (East Asian wide characters count two). */
export function screenColumns(ansi: string): number {
  const plain = ansi.replace(ESCAPE, "").replace(/\r/g, "\n");
  let max = 0;
  for (const line of plain.split("\n")) {
    let w = 0;
    for (const ch of line) w += isWide(ch.codePointAt(0)!) ? 2 : 1;
    if (w > max) max = w;
  }
  return max;
}

function isWide(cp: number): boolean {
  return (
    (cp >= 0x1100 && cp <= 0x115f) ||
    (cp >= 0x2e80 && cp <= 0xa4cf) ||
    (cp >= 0xac00 && cp <= 0xd7a3) ||
    (cp >= 0xf900 && cp <= 0xfaff) ||
    (cp >= 0xfe30 && cp <= 0xfe4f) ||
    (cp >= 0xff00 && cp <= 0xff60) ||
    (cp >= 0xffe0 && cp <= 0xffe6) ||
    (cp >= 0x1f300 && cp <= 0x1faff) ||
    (cp >= 0x20000 && cp <= 0x3fffd)
  );
}
