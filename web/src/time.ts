// Times arrive as RFC 3339 UTC (or epoch seconds for timers). The owner reads them in JST with the zone named.

const JST_OFFSET_MS = 9 * 3600 * 1000;

export function parseTime(t: string | number | null | undefined): number | null {
  if (t === null || t === undefined || t === "") return null;
  if (typeof t === "number") return t < 1e12 ? t * 1000 : t;
  const ms = Date.parse(t);
  return Number.isNaN(ms) ? null : ms;
}

function jstParts(ms: number): Date {
  return new Date(ms + JST_OFFSET_MS);
}

const pad = (n: number) => String(n).padStart(2, "0");

/** "21:42 JST" */
export function jstHM(ms: number): string {
  const d = jstParts(ms);
  return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} JST`;
}

/** "21:42:13 JST" */
export function jstHMS(ms: number): string {
  const d = jstParts(ms);
  return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())} JST`;
}

/** "21:42:13", for dense per-line stamps where the zone is named once in the pane header. */
export function jstClock(ms: number): string {
  const d = jstParts(ms);
  return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())}`;
}

/** "11-22 21:42 JST" when not today (JST), else "21:42 JST". */
export function jstWhen(ms: number, now = Date.now()): string {
  const d = jstParts(ms);
  const today = jstParts(now);
  const sameDay = d.getUTCFullYear() === today.getUTCFullYear() && d.getUTCMonth() === today.getUTCMonth() && d.getUTCDate() === today.getUTCDate();
  if (sameDay) return jstHM(ms);
  return `${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${jstHM(ms)}`;
}

/** Compact relative age: "4 s ago", "9 min ago", "3 h ago", "2 d ago"; future: "in 9 min". */
export function relAge(ms: number, now = Date.now()): string {
  const diff = now - ms;
  const future = diff < 0;
  const s = Math.abs(diff) / 1000;
  let text: string;
  if (s < 60) text = `${Math.floor(s)} s`;
  else if (s < 3600) text = `${Math.floor(s / 60)} min`;
  else if (s < 86400 * 2) text = `${Math.floor(s / 3600)} h`;
  else text = `${Math.floor(s / 86400)} d`;
  return future ? `in ${text}` : `${text} ago`;
}

/** Elapsed clock: "0:07", "4:12", "1:04:12". */
export function elapsed(fromMs: number, now = Date.now()): string {
  const total = Math.max(0, Math.floor((now - fromMs) / 1000));
  const hh = Math.floor(total / 3600);
  const mm = Math.floor((total % 3600) / 60);
  const ss = total % 60;
  return hh > 0 ? `${hh}:${pad(mm)}:${pad(ss)}` : `${mm}:${pad(ss)}`;
}

/** Idle duration: "40 s", "9 min", "2 h". */
export function idleFor(fromMs: number, now = Date.now()): string {
  const s = Math.max(0, (now - fromMs) / 1000);
  if (s < 60) return `${Math.floor(s)} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400 * 2) return `${Math.floor(s / 3600)} h`;
  return `${Math.floor(s / 86400)} d`;
}

export function interval(seconds: number): string {
  if (seconds % 86400 === 0) return `${seconds / 86400} d`;
  if (seconds % 3600 === 0) return `${seconds / 3600} h`;
  if (seconds % 60 === 0) return `${seconds / 60} min`;
  return `${seconds} s`;
}
