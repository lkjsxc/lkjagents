// Exact owner words are durable on this device before the first request. Every array mutation re-reads
// storage under the same cross-document lock. A durable unresolved fence precedes fetch and survives
// request loss or document death; another document cannot turn that same intent into a fresh key.
import { HttpError, submitPost } from "./api";
import { ownerPostAvailable } from "./capabilities";
import { allowedFiles, deleteFiles, describeFiles, loadFiles, samePost, saveFiles, validManifest } from "./post-files";
import type { Attachment, PostRow, ReceivedPost } from "./types";
import { kv } from "./wm/kv";

export const OUTBOX_LIMIT = 20;
export const SAVE_FAILED = "Could not save this post on this device, so nothing was sent.";
export const OUTBOX_FULL = "20 posts are waiting to be sent. Send or discard one first.";
export interface PendingPost {
  key: string; text: string; at: string; error?: string; blocked?: boolean; expired?: boolean;
  attachments?: Attachment[];
  unresolved?: boolean; // a request may have admitted these bytes; preserve across uncertain outcomes
}
const boxes = new Map<string, PostOutbox>();
const counts = new Set<() => void>();
const notifyCounts = (): void => { for (const fn of counts) fn(); };
export const onOutboxChange = (fn: () => void): (() => void) => { counts.add(fn); return () => counts.delete(fn); };
export const notSentCount = (): number => [...boxes.values()].reduce((n, b) => n + b.items.length, 0);
const textPrefix = "crew:view:";
// The previous UI ignores attachment intents during a rollback and cannot resend their text alone.
const attachmentPrefix = "crew:post-files:";
const suffix = ":outbox";
const storageKey = (instance: string, attachments: boolean): string =>
  (attachments ? attachmentPrefix : textPrefix) + instance + suffix;

function findOutbox(key: string | null): PostOutbox | undefined {
  if (!key?.endsWith(suffix)) return;
  if (key.startsWith(textPrefix)) return postOutbox(key.slice(textPrefix.length, -suffix.length), false);
  if (key.startsWith(attachmentPrefix)) return postOutbox(key.slice(attachmentPrefix.length, -suffix.length), true);
  return undefined;
}

export function legacyPostInstance(instance: string): string | null {
  const colon = instance.indexOf(":");
  if (colon < 0) return null;
  const space = instance.slice(0, colon);
  const tab = instance.slice(colon + 1);
  if (tab === "timeline") return `${space}:post`;
  if (tab.startsWith("timeline~")) return `${space}:post~${tab.slice(9)}`;
  return null;
}

export function readDraft(instance: string): string {
  const saved = kv.get("view:" + instance);
  const text = saved && typeof saved === "object" && "text" in saved && typeof saved.text === "string" ? saved.text : "";
  if (text) return text;
  const legacy = legacyPostInstance(instance);
  if (!legacy) return "";
  const old = kv.get("view:" + legacy);
  const oldText = old && typeof old === "object" && "text" in old && typeof old.text === "string" ? old.text : "";
  if (!oldText) return "";
  // Carry over a draft saved in the retired Post tab once, clearing the old copy only after durable write.
  if (saveDraft(instance, oldText)) {
    const { text: _dropped, ...rest } = old as Record<string, unknown>;
    if (Object.keys(rest).length) kv.setDurable("view:" + legacy, rest);
    else kv.remove("view:" + legacy);
  }
  return oldText;
}
export function saveDraft(instance: string, text: string): boolean {
  const saved = kv.get("view:" + instance);
  return kv.setDurable("view:" + instance, { ...(saved && typeof saved === "object" ? saved : {}), text });
}
export function postOutbox(instance: string, attachments: boolean): PostOutbox {
  const key = storageKey(instance, attachments);
  let box = boxes.get(key);
  if (!box) { box = new PostOutbox(instance, attachments); boxes.set(key, box); }
  return box;
}
/** Pending intent also retries when its original tab is closed. A storage event never changes a draft. */
export function resumeOutboxes(): void {
  if (!ownerPostAvailable()) return;
  try {
    for (let n = 0; n < localStorage.length; n++) findOutbox(localStorage.key(n));
  } catch { /* the composer reports a storage failure before any new send */ }
  notifyCounts();
}
window.addEventListener("online", () => { for (const box of boxes.values()) box.retryAutomatic(); });
window.addEventListener("storage", (event) => {
  if (ownerPostAvailable()) findOutbox(event.key)?.sync();
});

export class PostOutbox {
  items: PendingPost[] = [];
  readonly received = new Map<string, ReceivedPost>();
  sending: string | null = null;
  private readonly listeners = new Set<() => void>();
  private readonly due = new Map<string, number>();
  private readonly backoff = new Map<string, number>();
  private readonly halted = new Set<string>(); // keep 4xx stopped even if its error cannot be saved
  private timer: number | null = null;
  private pumping = false;
  private readonly lock: string;
  private readonly key: string;
  constructor(readonly instance: string, private readonly attachments: boolean) {
    // Both kinds share the same mutation and send locks as the text-only outbox.
    this.lock = storageKey(instance, false);
    this.key = storageKey(instance, attachments);
    try { this.items = this.read(); } catch { /* never overwrite unreadable storage */ }
    if (this.items.some((item) => item.expired)) {
      // A new page has a fresh capability token/sign-in. Other 4xx failures stay stopped after reload.
      void this.mutate((items) => items.map((p) => p.expired ? this.forRetry(p) : p)).then(() => this.schedule());
    } else this.schedule();
  }
  private read(attachments = this.attachments, instance = this.instance): PendingPost[] {
    const saved: unknown = JSON.parse(localStorage.getItem(storageKey(instance, attachments)) ?? '{"items":[]}');
    if (!saved || typeof saved !== "object" || !("items" in saved) || !Array.isArray(saved.items) || saved.items.length > OUTBOX_LIMIT) throw new Error("Invalid outbox");
    const seen = new Set<string>();
    return saved.items.map((item) => {
      if (!item || typeof item.key !== "string" || typeof item.text !== "string" || typeof item.at !== "string" || ("unresolved" in item && typeof item.unresolved !== "boolean") || seen.has(item.key)) throw new Error("Invalid outbox item");
      if (attachments ? !validManifest(item.attachments) : "attachments" in item) throw new Error("Invalid attachment manifest");
      seen.add(item.key);
      return { key: item.key, text: item.text, at: item.at,
        ...(item.attachments ? { attachments: item.attachments } : {}),
        ...(typeof item.error === "string" ? { error: item.error } : {}),
        ...(item.blocked === true ? { blocked: true } : {}),
        ...(item.expired === true ? { expired: true } : {}),
        ...(item.unresolved === true ? { unresolved: true } : {}) };
    });
  }
  private acknowledged(item: PendingPost): boolean {
    const receipt = this.received.get(item.key);
    return Boolean(receipt && samePost(receipt, item));
  }
  private forRetry(item: PendingPost): PendingPost {
    return { key: item.key, text: item.text, at: item.at, ...(item.attachments ? { attachments: item.attachments } : {}), ...(item.unresolved ? { unresolved: true } : {}) };
  }
  canDiscard(key: string): boolean {
    const item = this.items.find((p) => p.key === key);
    return Boolean(item && !item.unresolved && !this.acknowledged(item) && this.sending !== key);
  }
  subscribe(fn: () => void): () => void {
    this.listeners.add(fn); fn();
    return () => this.listeners.delete(fn);
  }
  private changed(): void { for (const fn of this.listeners) fn(); notifyCounts(); }
  sync(): void {
    try { this.items = this.read().filter((p) => !this.acknowledged(p)); } catch { return; }
    this.changed(); this.schedule();
  }
  private async mutate(fn: (items: PendingPost[]) => PendingPost[] | null | Promise<PendingPost[] | null>, afterSave?: () => void): Promise<boolean> {
    if (!navigator.locks) return false; // no unsafe in-memory or unlocked fallback
    let saved = false;
    try {
      saved = await navigator.locks.request(this.lock, async () => {
        const current = this.read();
        const next = await fn(current);
        if (next === null) { this.items = current; return false; }
        localStorage.setItem(this.key, JSON.stringify({ items: next }));
        this.items = next.filter((p) => !this.acknowledged(p));
        afterSave?.();
        return true;
      });
    } catch { /* a failed durable write never authorizes a send */ }
    this.changed();
    return saved;
  }
  async enqueue(text: string, files: readonly File[]): Promise<string | null> {
    const invalid = allowedFiles(files);
    if (invalid) return invalid;
    if (this.attachments !== Boolean(files.length)) return SAVE_FAILED;
    const item: PendingPost = { key: crypto.randomUUID(), text, at: new Date().toISOString() };
    let full = false;
    let blobsSaved = false;
    try {
      if (files.length) item.attachments = await describeFiles(files);
    } catch { return SAVE_FAILED; }
    const saved = await this.mutate(async (items) => {
      const legacy = legacyPostInstance(this.instance);
      const legacyCount = legacy ? this.read(false, legacy).length + this.read(true, legacy).length : 0;
      if (items.length + this.read(!this.attachments).length + legacyCount >= OUTBOX_LIMIT) { full = true; return null; }
      if (item.attachments) {
        await saveFiles(item.key, files);
        blobsSaved = true;
      }
      return [...items, item];
    });
    if (!saved) {
      if (blobsSaved) void deleteFiles(item.key).catch(() => {});
      return full ? OUTBOX_FULL : SAVE_FAILED;
    }
    this.schedule();
    return null;
  }
  /** A journal row acknowledges the exact key, text, and ordered attachment manifest. */
  reconcile(row: PostRow): void {
    if (row.from !== "owner") return;
    const pending = this.items.find((p) => p.key === row.key);
    if (pending && !samePost(pending, row)) return;
    const prior = this.received.get(row.key);
    if (prior && !samePost(prior, row)) return;
    this.received.set(row.key, row);
    if (pending) void this.finish(row);
  }
  private async finish(receipt: ReceivedPost): Promise<void> {
    let removed: PendingPost | undefined;
    const saved = await this.mutate((items) => {
      removed = items.find((p) => samePost(p, receipt));
      return removed ? items.filter((p) => p !== removed) : null;
    });
    // If removal cannot persist, reload safely repeats this same already-admitted key.
    if (saved && removed?.attachments) void deleteFiles(removed.key).catch(() => {});
    this.items = this.items.filter((p) => !samePost(p, receipt));
    this.due.delete(receipt.key); this.backoff.delete(receipt.key); this.halted.delete(receipt.key); this.changed();
  }
  /** null is a stale/unsafe action, false is a storage failure. Neither moves text into the draft. */
  async discard(key: string, allowed: () => boolean = () => true, afterSave?: () => void): Promise<boolean | null> {
    if (this.sending === key) return null;
    let skipped = false;
    let removed: PendingPost | undefined;
    const saved = await this.mutate((items) => {
      const item = items.find((p) => p.key === key);
      // This check and the send fence share the storage lock. Check existence too: an acknowledgement
      // in another document must not let a stale Edit callback restore already-admitted text.
      if (!item || item.unresolved || this.acknowledged(item) || !allowed()) { skipped = true; return null; }
      removed = item;
      return items.filter((p) => p.key !== key);
    }, afterSave);
    if (saved) {
      if (removed?.attachments) void deleteFiles(key).catch(() => {});
      this.due.delete(key); this.halted.delete(key);
    }
    return skipped ? null : saved;
  }
  async retry(key: string): Promise<void> {
    if (this.sending === key) return;
    const saved = await this.mutate((items) => items.map((p) => p.key === key ? this.forRetry(p) : p));
    if (!saved) return;
    this.due.delete(key); this.backoff.delete(key); this.halted.delete(key); this.schedule();
  }
  retryAutomatic(): void {
    for (const item of this.items) if (!item.blocked) this.due.delete(item.key);
    this.schedule();
  }
  private schedule(): void {
    if (this.timer !== null) window.clearTimeout(this.timer);
    this.timer = null;
    if (!ownerPostAvailable() || this.pumping || !navigator.locks) return;
    const eligible = this.items.filter((p) => !p.blocked && !this.halted.has(p.key) && !this.acknowledged(p));
    if (!eligible.length) return;
    const next = Math.min(...eligible.map((p) => this.due.get(p.key) ?? 0));
    this.timer = window.setTimeout(() => { this.timer = null; void this.pump(); }, Math.max(0, next - Date.now()));
  }
  private defer(key: string): void {
    const wait = this.backoff.get(key) ?? 500;
    this.due.set(key, Date.now() + wait); this.backoff.set(key, Math.min(wait * 2, 15_000));
  }
  private async pump(): Promise<void> {
    if (this.pumping || !ownerPostAvailable() || !navigator.locks) return;
    this.pumping = true;
    try {
      // One request at a time across documents. The storage lock is released before fetch.
      await navigator.locks.request(this.lock + ":send", async () => {
        const selected: { item?: PendingPost; online?: boolean; inspected?: boolean; missing?: boolean } = {};
        let files: Blob[] = [];
        const saved = await this.mutate(async (items) => {
          selected.inspected = true;
          const item = items.find((p) => !p.blocked && !this.halted.has(p.key) && !this.acknowledged(p) &&
            (this.due.get(p.key) ?? 0) <= Date.now());
          if (!item) return null;
          selected.item = item; selected.online = navigator.onLine;
          if (selected.online && item.attachments) {
            try { files = await loadFiles(item.key, item.attachments); }
            catch {
              selected.missing = true;
              this.halted.add(item.key);
              return items.map((p) => p === item ? { ...p, blocked: true, error: "Saved attachments are unavailable on this device." } : p);
            }
          }
          // If this save fails, no fetch is permitted. Offline-only failures have not sent anything.
          return items.map((p) => p.key === item.key && selected.online ? { ...p, unresolved: true } : p);
        });
        const item = selected.item;
        if (!item) {
          // Unreadable storage must not leave a cached eligible item spinning at a zero-delay timer.
          if (!selected.inspected) for (const pending of this.items) this.defer(pending.key);
          return;
        }
        if (!saved) { this.defer(item.key); return; }
        if (selected.missing || this.acknowledged(item)) return;
        this.sending = item.key; this.changed();
        const controller = new AbortController();
        const deadline = window.setTimeout(() => controller.abort(), item.attachments ? 31 * 60_000 : 10_000);
        try {
          if (!selected.online) throw new Error("offline");
          const receipt = await submitPost(item, files, controller.signal);
          const row: ReceivedPost = {
            ...receipt, from: "owner", key: item.key, text: item.text, read_at: null,
            ...(item.attachments ? { attachments: item.attachments } : {}),
          };
          if (!this.acknowledged(item)) this.received.set(item.key, row);
          await this.finish(row);
        } catch (err) {
          if (!this.acknowledged(item)) {
            const stopped = err instanceof HttpError && err.status >= 400 && err.status < 500;
            const expired = stopped && err.status === 401;
            if (stopped) this.halted.add(item.key);
            const error = expired ? "Sign-in expired. Reload to sign in. " + (item.attachments ? "Your Post is kept." : "Your text is kept.") :
              stopped ? "Not sent: " + (err as HttpError).body.replace(/\.$/, "") + "." : "Not sent yet. Retrying…";
            await this.mutate((items) => items.map((p) => {
              if (!samePost(p, item)) return p;
              const next = { ...p, error, ...(stopped ? { blocked: true, expired } : {}) };
              // A first, definitive rejection allows Edit/Discard. A later 4xx cannot disprove an
              // earlier timed-out/lost request: keep that fence until an exact receipt arrives.
              if (stopped && !item.unresolved) delete next.unresolved;
              return next;
            }));
            if (!stopped) this.defer(item.key);
            else {
              // Stop this page even if storing the failure was denied; retain the durable fence.
              const current = this.items.find((p) => samePost(p, item));
              if (current) Object.assign(current, { blocked: true, expired, error });
            }
          }
        } finally {
          window.clearTimeout(deadline);
        }
      });
    } catch {
      // A refused Web Lock never falls back to an unlocked request or a busy retry loop.
      for (const item of this.items) this.defer(item.key);
    } finally {
      this.pumping = false; this.sending = null; this.changed(); this.schedule();
    }
  }
}
