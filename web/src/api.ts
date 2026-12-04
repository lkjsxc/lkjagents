// Snapshots, and one multiplexed SSE stream per page for every live view on it (M2u). Each view loads its own
// snapshot, then joins the page's stream from that snapshot's sequence. Every patch names the views it is for and
// carries the global sequence; a view applies a patch only above its floor, so a replay or a reopen never doubles a
// line. A gap stops one view; the others keep streaming. Every URL is relative, so the page works under any prefix.

import { ownerPostAvailable, postPageToken } from "./capabilities";
import type { Attachment, Patch, PostReceipt, ScreenFrame, Snapshot } from "./types";

export type ConnState = "loading" | "live" | "reconnecting" | "paused" | "stopped";

export class HttpError extends Error {
  constructor(public status: number, public body: string) {
    super(`HTTP ${status}${body ? ": " + body : ""}`);
  }
}

function query(params: Record<string, string | number | null | undefined>): string {
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== null && v !== undefined) q.set(k, String(v));
  return q.toString();
}

export async function getText(path: string, params: Record<string, string | number | null | undefined>): Promise<string> {
  const res = await fetch(`${path}?${query(params)}`, { cache: "no-store", credentials: "same-origin" });
  const text = await res.text();
  if (!res.ok) {
    let msg = text;
    try {
      msg = JSON.parse(text).error ?? text;
    } catch {
      /* keep the raw body */
    }
    throw new HttpError(res.status, msg);
  }
  return text;
}

export async function getJson<T>(path: string, params: Record<string, string | number | null | undefined>): Promise<T> {
  return JSON.parse(await getText(path, params)) as T;
}

/** A forward inventory cursor always carries the generation and revision of its head. */
export async function fetchCursorPage<T extends { rev: number }>(
  view: string, head: Snapshot<T>, after: string, limit = 200,
  filters: Record<string, string | number | null | undefined> = {},
): Promise<Snapshot<T>> {
  const page = await getJson<Snapshot<T>>("api/page", { ...filters, view, after, gen: head.generation, rev: head.data.rev, limit });
  if (page.generation !== head.generation || page.data.rev !== head.data.rev) throw new HttpError(409, "ledger changed");
  return page;
}

/** An older window. The server answers the view's Snapshot shape; this returns its items oldest first. */
export async function fetchPage<T>(view: string, name: string | null, before: number, limit = 200): Promise<{ items: T[]; has_more: boolean }> {
  const snap = await getJson<Snapshot<{ lines?: T[]; messages?: T[]; posts?: T[]; first_line?: number }>>("api/page", { view, name, before, limit });
  if (view === "mailbox" || view === "posts") {
    const items = [...(view === "posts" ? snap.data.posts ?? [] : snap.data.messages ?? [])].sort((a, b) => Number((a as { id: number }).id) - Number((b as { id: number }).id));
    return { items, has_more: items.length >= limit };
  }
  const items = snap.data.lines ?? [];
  const first = items.length ? Number((items[0] as { line: number }).line) : (snap.data.first_line ?? 1);
  return { items, has_more: first > 1 };
}

export function fetchItem<T>(view: string, name: string | null, key: string | number): Promise<T> {
  return getJson("api/item", { view, name, key });
}

export interface LiveHandlers<T> {
  snapshot(s: Snapshot<T>): void;
  patches(batch: Patch[]): void;
  screen?(frame: ScreenFrame): void;
  gap(reason: string): void;
  error?(err: Error): void;
}

export interface LiveOptions {
  /** Stream this view while its tile and the page are visible. */
  visibleOnly?: boolean;
}

const HIDDEN_CLOSE_MS = 30_000; // a page hidden this long closes its stream and reopens from its floors when shown
const WATCHDOG_MS = 45_000; // the server pings every 15 s
const MAX_VIEWS = 32; // the server's limit per stream (crates/web/src/hub.rs)
const listeners = new Set<() => void>();

export function onConnChange(fn: () => void): void {
  listeners.add(fn);
}

function notify(): void {
  for (const fn of listeners) fn();
}

/** The page's one stream: what the top bar shows. */
export function overallState(): ConnState {
  return mux.state;
}

/** The page's live views and the one EventSource that carries them. */
class Mux {
  state: ConnState = "loading";
  /** The generation every joined view's floor is from. */
  private gen: string | null = null;
  private readonly views = new Set<LiveView<unknown>>();
  private es: EventSource | null = null;
  /** Views the open stream carries, and the highest sequence it has delivered. */
  private attached = new Set<LiveView<unknown>>();
  /** The stream's views and the sequence each started from. */
  private keys = new Map<string, number>();
  private last = 0;
  private timer: number | null = null;
  private watchdog: number | null = null;
  private hiddenTimer: number | null = null;
  private asleep = false;
  private backoff = 500;
  private flushQueued = false;

  constructor() {
    document.addEventListener("visibilitychange", () => this.visibility());
  }

  /** How many EventSource connections this page holds (the M2u gate reads it). */
  get connections(): number {
    return this.es ? 1 : 0;
  }

  join(v: LiveView<unknown>, generation: string): void {
    if (this.gen !== null && generation !== this.gen) {
      // The server restarted: every view from the old generation has lost its place.
      for (const old of this.views) if (old.generation !== generation && old.isLive()) old.lost("generation");
      this.close();
    }
    this.gen = generation;
    this.views.add(v);
    // A view whose snapshot already covers what the open stream has sent rides on it; otherwise reopen from its floor.
    if (this.es && this.fits(v) && this.wants(v)) this.attached.add(v);
    else {
      // A refreshed snapshot may predate a queued patch. Rejoin must replay from its floor;
      // retaining the old attachment would let open() incorrectly keep the advanced stream.
      this.attached.delete(v);
      this.schedule(0);
    }
  }

  leave(v: LiveView<unknown>): void {
    this.views.delete(v);
    this.attached.delete(v);
    if (this.es && ![...this.attached].some((a) => a.key === v.key)) this.schedule(25);
  }

  changed(): void {
    this.schedule(0);
  }

  /** The open stream has sent, for this view's key, everything above the view's floor. */
  private fits(v: LiveView<unknown>): boolean {
    const from = this.keys.get(v.key);
    return from !== undefined && v.floor >= from && v.floor >= this.last;
  }

  private wants(v: LiveView<unknown>): boolean {
    if (!v.isLive() || this.asleep) return false;
    return !v.options.visibleOnly || (v.visible && document.visibilityState !== "hidden");
  }

  private schedule(ms: number): void {
    if (this.timer !== null) return;
    this.timer = window.setTimeout(() => {
      this.timer = null;
      this.open();
    }, ms);
  }

  private setState(s: ConnState): void {
    if (this.state === s) return;
    this.state = s;
    notify();
  }

  private close(): void {
    if (this.es) {
      this.es.onopen = null;
      this.es.onerror = null;
      this.es.close();
      this.es = null;
    }
    this.attached = new Set();
    this.keys = new Map();
    if (this.watchdog !== null) window.clearTimeout(this.watchdog);
    this.watchdog = null;
  }

  /** Opens the stream for exactly the views that want one, unless the open stream already carries them all. */
  private open(force = false): void {
    // The views seen most recently on screen go first if a page ever has more than a stream may carry.
    const wanted = [...this.views].filter((v) => this.wants(v)).sort((a, b) => b.seenAt - a.seenAt);
    const floors = new Map<string, number>();
    for (const v of wanted) {
      if (!floors.has(v.key) && floors.size >= MAX_VIEWS) continue;
      floors.set(v.key, Math.min(floors.get(v.key) ?? Infinity, v.floor));
    }
    const same = this.es && !force && floors.size === this.keys.size && [...floors.keys()].every((k) => this.keys.has(k)) && wanted.every((v) => this.attached.has(v) || this.fits(v));
    if (same) {
      for (const v of wanted) if (floors.has(v.key)) this.attached.add(v);
      return;
    }
    this.close();
    if (floors.size === 0 || this.gen === null) {
      const loading = [...this.views].some((v) => v.state === "loading");
      this.setState(this.asleep ? "paused" : loading ? "loading" : "stopped");
      return;
    }
    this.attached = new Set(wanted.filter((v) => floors.has(v.key)));
    this.keys = new Map(floors);
    this.last = 0;
    const views = [...floors].map(([k, s]) => `${k}~${s}`).join(",");
    const es = new EventSource(`api/events?${query({ views, gen: this.gen })}`);
    this.es = es;
    if (this.state !== "live" && this.state !== "loading") this.setState("reconnecting");
    this.kick();
    es.onopen = () => {
      this.backoff = 500;
      this.setState("live");
      this.kick();
    };
    es.onerror = () => {
      if (this.es !== es) return;
      // A dropped stream, a 503 at the limit, or a stream the server ended: reopen ourselves from the floors, which
      // also leaves out any view that has gapped since.
      this.close();
      this.setState("reconnecting");
      const wait = this.backoff;
      this.backoff = Math.min(this.backoff * 2, 15_000);
      this.schedule(wait);
    };
    es.addEventListener("patch", (ev) => {
      if (this.es !== es) return;
      this.kick();
      let wire: { to: string[]; patch: Patch };
      try {
        wire = JSON.parse((ev as MessageEvent<string>).data);
      } catch {
        return;
      }
      const seq = wire.patch.seq;
      for (const v of this.attached) if (wire.to.includes(v.key)) v.offer(wire.patch);
      this.raise(seq);
      this.queueFlush();
    });
    // The shared tab bar's state arrives whole, as a named event whose SSE id is `generation:sequence`. It is
    // offered like a patch, so the ui_tabs view's floor drops a replay and every other view's floor rises with it.
    es.addEventListener("ui_tabs", (ev) => {
      if (this.es !== es) return;
      this.kick();
      const msg = ev as MessageEvent<string>;
      const seq = Number(msg.lastEventId.slice(msg.lastEventId.lastIndexOf(":") + 1));
      let value: unknown;
      try {
        value = JSON.parse(msg.data);
      } catch {
        return;
      }
      if (!Number.isSafeInteger(seq) || seq <= 0) return;
      const patch: Patch = { seq, source: "ui_tabs", op: "replace", key: "ui_tabs", value };
      for (const v of this.attached) if (v.key === "ui_tabs") v.offer(patch);
      this.raise(seq);
      this.queueFlush();
    });
    es.addEventListener("ping", (ev) => {
      if (this.es !== es) return;
      this.kick();
      try {
        const seq = JSON.parse((ev as MessageEvent<string>).data).seq;
        if (typeof seq === "number") this.raise(seq);
      } catch {
        /* a heartbeat all the same */
      }
    });
    es.addEventListener("screen", (ev) => {
      if (this.es !== es) return;
      this.kick();
      let frame: ScreenFrame;
      try {
        frame = JSON.parse((ev as MessageEvent<string>).data) as ScreenFrame;
      } catch {
        return; // a malformed frame is skipped; the next one replaces it
      }
      for (const v of this.attached) if (v.key === `screen:${frame.name}`) v.frame(frame);
    });
    es.addEventListener("gap", (ev) => {
      if (this.es !== es) return;
      let gap: { reason?: string; view?: string } = {};
      try {
        gap = JSON.parse((ev as MessageEvent<string>).data);
      } catch {
        /* treat as the whole stream */
      }
      this.flush();
      // The server has stopped this key on this stream: a view reloaded for it needs a new stream.
      if (gap.view !== undefined) this.keys.delete(gap.view);
      const hit = [...this.attached].filter((v) => gap.view === undefined || v.key === gap.view);
      for (const v of hit) {
        this.attached.delete(v);
        v.lost(gap.reason ?? "unknown");
      }
      if (gap.view === undefined || ![...this.attached].some((v) => v.isLive())) {
        this.close();
        this.open();
      }
    });
  }

  /** Everything this stream carries up to `seq` has been delivered, in order, to every attached view. */
  private raise(seq: number): void {
    if (seq > this.last) this.last = seq;
    for (const v of this.attached) if (v.floor < seq) v.floor = seq;
  }

  private queueFlush(): void {
    if (this.flushQueued) return;
    this.flushQueued = true;
    // setTimeout rather than requestAnimationFrame, so patches still apply in a hidden tab.
    window.setTimeout(() => this.flush(), 0);
  }

  private flush(): void {
    this.flushQueued = false;
    for (const v of this.views) v.flush();
  }

  private kick(): void {
    if (this.watchdog !== null) window.clearTimeout(this.watchdog);
    this.watchdog = window.setTimeout(() => {
      // Nothing for three ping intervals: the connection is dead even if the browser has not noticed.
      this.watchdog = null;
      if (!this.es) return;
      this.close();
      this.setState("reconnecting");
      this.open(true);
    }, WATCHDOG_MS);
  }

  private visibility(): void {
    if (document.visibilityState === "hidden") {
      // Screens stop at once; the rest after HIDDEN_CLOSE_MS.
      this.changed();
      if (this.hiddenTimer === null) {
        this.hiddenTimer = window.setTimeout(() => {
          this.hiddenTimer = null;
          this.flush();
          this.asleep = true;
          this.close();
          this.setState("paused");
        }, HIDDEN_CLOSE_MS);
      }
    } else {
      if (this.hiddenTimer !== null) window.clearTimeout(this.hiddenTimer);
      this.hiddenTimer = null;
      this.asleep = false;
      this.changed();
    }
  }
}

const mux = new Mux();
declare global {
  interface Window {
    __crewStreams?: () => number;
  }
}
window.__crewStreams = () => mux.connections;

export class LiveView<T> {
  state: "loading" | "live" | "gap" | "stopped" = "loading";
  /** The highest sequence this view holds: its snapshot's, then whatever its stream has delivered. */
  floor = 0;
  generation = "";
  visible = true;
  seenAt = Date.now();
  readonly key: string;
  private stopped = false;
  private pending: Patch[] = [];
  private retryTimer: number | null = null;
  private backoff = 1000;

  constructor(
    readonly view: string,
    readonly name: string | null,
    private readonly handlers: LiveHandlers<T>,
    readonly options: LiveOptions = {},
  ) {
    this.key = name === null ? view : `${view}:${name}`;
  }

  /** Commit a complete, revision-consistent window before joining the shared stream from its head. */
  acceptSnapshot(snap: Snapshot<T>): void {
    if (this.stopped) return;
    if (this.retryTimer !== null) window.clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.pending = [];
    this.floor = snap.seq;
    this.generation = snap.generation;
    this.backoff = 1000;
    this.state = "live";
    this.handlers.snapshot(snap);
    mux.join(this as LiveView<unknown>, snap.generation);
  }

  start(): this {
    void this.loadSnapshot();
    return this;
  }

  stop(): void {
    this.stopped = true;
    this.state = "stopped";
    if (this.retryTimer !== null) window.clearTimeout(this.retryTimer);
    mux.leave(this as LiveView<unknown>);
  }

  /** Whether the tile showing this view is on screen (a Screen streams only then). */
  setVisible(on: boolean): void {
    if (on) this.seenAt = Date.now();
    if (this.visible === on) return;
    this.visible = on;
    if (this.options.visibleOnly) mux.changed();
  }

  isLive(): boolean {
    return this.state === "live" && !this.stopped;
  }

  offer(p: Patch): void {
    if (this.isLive() && p.seq > this.floor) this.pending.push(p);
  }

  frame(f: ScreenFrame): void {
    if (this.isLive()) this.handlers.screen?.(f);
  }

  flush(): void {
    if (this.pending.length === 0) return;
    const batch = this.pending;
    this.pending = [];
    if (this.isLive()) this.handlers.patches(batch);
  }

  lost(reason: string): void {
    if (!this.isLive()) return;
    this.flush();
    this.state = "gap";
    this.handlers.gap(reason);
  }

  private async loadSnapshot(): Promise<void> {
    if (this.stopped) return;
    try {
      const snap = await getJson<Snapshot<T>>("api/snapshot", { view: this.view, name: this.name });
      if (this.stopped) return;
      this.acceptSnapshot(snap);
    } catch (err) {
      if (this.stopped) return;
      if (err instanceof HttpError && err.status === 404) {
        this.state = "stopped";
        this.handlers.error?.(err);
        return;
      }
      this.handlers.error?.(err as Error);
      this.retryTimer = window.setTimeout(() => {
        this.retryTimer = null;
        void this.loadSnapshot();
      }, this.backoff);
      this.backoff = Math.min(this.backoff * 2, 15_000);
    }
  }
}

/** Retry callers keep the same key, exact text and ordered file bytes. */
export async function submitPost(
  intent: { key: string; text: string; attachments?: Attachment[] },
  files: Blob[], signal: AbortSignal,
): Promise<PostReceipt> {
  const { key, text, attachments } = intent;
  const token = postPageToken();
  if (!ownerPostAvailable() || !token) throw new HttpError(403, "Chat is not available on this server yet");
  const headers: Record<string, string> = { "X-Crew-Page-Token": token };
  let body: string | FormData;
  if (attachments?.length) {
    if (files.length !== attachments.length) throw new Error("Saved attachments are missing");
    const form = new FormData();
    form.append("meta", JSON.stringify({ key, text, attachments }));
    for (const file of files) form.append("file", file, "upload");
    body = form;
  } else {
    headers["Content-Type"] = "application/json";
    body = JSON.stringify({ key, text });
  }
  const response = await fetch("api/posts", {
    method: "POST", credentials: "same-origin", cache: "no-store", redirect: "error", signal, headers, body,
  });
  const raw = await response.text();
  if (!response.ok) {
    let reason = "";
    try { const parsed = JSON.parse(raw); if (typeof parsed.error === "string") reason = parsed.error; } catch { /* a sign-in page is never shown as an error body */ }
    throw new HttpError(response.status, reason || response.statusText || "Request failed");
  }
  const receipt: unknown = JSON.parse(raw);
  if (!receipt || typeof receipt !== "object" || !("id" in receipt) || !Number.isSafeInteger(receipt.id) || Number(receipt.id) <= 0 ||
      !("at" in receipt) || typeof receipt.at !== "string" || !Number.isFinite(Date.parse(receipt.at))) throw new Error("Invalid Post receipt");
  return receipt as PostReceipt;
}
