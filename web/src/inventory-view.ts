// Reuse Ledger's staged window, disclosure, errors and paging controls without changing view layout.
import { HttpError, LiveView } from "./api";
import { h, replace } from "./dom";
import { appendInventory, inventoryHead, inventoryPage } from "./inventory-api";
import type { InventoryKind } from "./inventory-api";
import { fieldText, ledgerItem } from "./ledger-api";
import type { LedgerItem } from "./ledger-api";
import type { PageContext } from "./nav";
import type { InventoryData, InventoryRow, Snapshot, Source } from "./types";
import type { SourceLine } from "./ui";

export const reason = (err: unknown): string => err instanceof HttpError ? err.body : err instanceof Error ? err.message : "Request failed.";
const pause = (ms: number) => new Promise<void>((resolve) => window.setTimeout(resolve, ms));
export function failure(prefix: string, error: string, retry: () => void): HTMLElement {
  const button = h("button", { type: "button", class: "fold-btn" }, "Retry");
  button.addEventListener("click", retry);
  return h("p", { class: "red", role: "status" }, prefix + ": " + error + ". ", button);
}

export function shortened(row: InventoryRow): HTMLElement | null {
  if (!row.truncated.length) return null;
  const size = row.bytes >= 1024 * 1024 ? (row.bytes / (1024 * 1024)).toFixed(1) + " MB"
    : row.bytes >= 1024 ? Math.ceil(row.bytes / 1024) + " KB" : row.bytes + " B";
  return h("span", { class: "muted", "data-task-shortened": "" }, "Shortened; the whole task is " + size + ".");
}

export class InventoryView<T extends InventoryRow> {
  readonly feedback = h("div", { "data-inventory-error": "" });
  private readonly progress = h("p", { class: "muted", "data-inventory-progress": "" });
  private readonly more = h("button", { type: "button", class: "btn", "data-more-tasks": "" }, "Load more tasks");
  private readonly pageError = h("div", { "data-inventory-load-error": "" });
  readonly footer = h("div", { class: "ledger-pages", hidden: true }, this.progress, this.more, this.pageError);
  current: Snapshot<InventoryData<T>> | null = null;
  bounded = true;
  private epoch = 0;
  private disposed = false;
  private refreshing = false;
  private loadingMore = false;
  private refreshTimer: number | null = null;
  private readonly live: LiveView<InventoryData<T>>;

  constructor(
    readonly kind: InventoryKind, ctx: PageContext, sources: SourceLine,
    private readonly changed: () => void,
    private readonly fixtureRows: (data: unknown) => T[],
  ) {
    this.live = new LiveView(kind, null, {
      snapshot: (snapshot) => { sources.set(snapshot.sources); changed(); this.controls(); },
      patches: (batch) => {
        let fixtureChanged = false;
        const rows = new Map(this.current?.data.rows.map((row) => [row.key, row]));
        for (const patch of batch) {
          if (patch.op === "status") sources.update(patch.key, patch.value as Source);
          else if (patch.source === kind) {
            if (this.bounded) {
              if (patch.key === "_meta" && typeof patch.value?.rev === "number" &&
                (!this.current || patch.value.rev > this.current.data.rev)) this.scheduleRefresh();
            } else {
              // File fixtures have an independent, actively tested row source.
              if (patch.op === "remove") rows.delete(patch.key);
              else rows.set(patch.key, { ...patch.value, key: patch.key, rev: 0, bytes: 0, truncated: [] } as T);
              fixtureChanged = true;
            }
          }
        }
        if (fixtureChanged && this.current) {
          this.current = { ...this.current, data: { ...this.current.data, rows: [...rows.values()], total: rows.size } };
          changed();
        }
      },
      gap: () => ctx.scope.gap(),
    });
    this.more.addEventListener("click", () => void this.loadMore());
    ctx.scope.add(() => {
      this.disposed = true;
      this.epoch++;
      if (this.refreshTimer !== null) window.clearTimeout(this.refreshTimer);
      this.live.stop();
    });
  }

  get active(): boolean { return !this.disposed; }
  start(): void { void this.refresh(null); }

  scheduleRefresh(): void {
    if (this.disposed || this.refreshTimer !== null) return;
    this.refreshTimer = window.setTimeout(() => {
      this.refreshTimer = null;
      void this.refresh(this.current?.data.rows.length ?? null);
    }, 0);
  }

  private controls(): void {
    const data = this.current?.data;
    this.footer.hidden = !this.bounded || !data || (data.next === null && !this.pageError.childElementCount);
    this.more.hidden = !data || data.next === null;
    this.more.disabled = this.refreshing || this.loadingMore;
    this.progress.hidden = !data || data.next === null;
    this.progress.textContent = data ? "Showing " + data.rows.length.toLocaleString("en-US") + " of " + data.total.toLocaleString("en-US") : "";
  }

  private async refresh(target: number | null): Promise<void> {
    const run = ++this.epoch;
    const active = () => !this.disposed && this.epoch === run;
    this.refreshing = true;
    replace(this.feedback);
    replace(this.pageError);
    this.controls();
    try {
      for (let attempt = 0; ; attempt++) {
        try {
          // A short, exhausted window must admit new rows on a live refresh.
          let snapshot = await inventoryHead<T>(this.kind, 200);
          if (!active()) return;
          const bounded = typeof snapshot.data.rev === "number" && Array.isArray(snapshot.data.rows);
          if (!bounded) {
            const rows = this.fixtureRows(snapshot.data);
            snapshot = { ...snapshot, data: { rev: 0, total: rows.length, rows, next: null } };
          } else {
            while (target !== null && snapshot.data.rows.length < target && snapshot.data.next !== null) {
              const page = await inventoryPage(this.kind, snapshot, Math.min(200, target - snapshot.data.rows.length));
              if (!active()) return;
              snapshot = appendInventory(snapshot, page);
            }
          }
          if (!active()) return;
          this.current = snapshot;
          this.bounded = bounded;
          this.live.acceptSnapshot(snapshot);
          return;
        } catch (err) {
          if (!active()) return;
          if (err instanceof HttpError && err.status === 409 && attempt < 6) {
            await pause(Math.min(1500, 100 * 2 ** attempt));
            continue;
          }
          throw err;
        }
      }
    } catch (err) {
      if (active()) replace(this.feedback, failure(this.current ? "Could not update" : "Could not load", reason(err), () => void this.refresh(target)));
    } finally {
      if (active()) { this.refreshing = false; this.controls(); }
    }
  }

  private async loadMore(): Promise<void> {
    if (!this.current || this.current.data.next === null || this.loadingMore || this.refreshing) return;
    const base = this.current;
    const run = this.epoch;
    this.loadingMore = true;
    replace(this.pageError);
    this.controls();
    try {
      const page = await inventoryPage(this.kind, base);
      if (this.disposed || run !== this.epoch || !this.current) return;
      this.current = appendInventory(this.current, page);
      this.changed();
    } catch (err) {
      if (this.disposed || run !== this.epoch) return;
      if (err instanceof HttpError && err.status === 409) void this.refresh(this.current?.data.rows.length ?? null);
      else replace(this.pageError, failure("Could not load", reason(err), () => void this.loadMore()));
    } finally {
      this.loadingMore = false;
      if (!this.disposed) this.controls();
    }
  }
}

/** Whole-task fields use the exact Ledger read, lazy folds and explicit stale-item reload. */
export class TaskDetail {
  readonly button = h("button", { type: "button", class: "ledger-task-button mono", "aria-expanded": "false" });
  readonly el = h("div", { class: "ledger-detail", "data-task-detail": "" });
  private readonly identity = h("span", { class: "mono", hidden: true });
  private readonly notice = h("div", { "data-task-notice": "" });
  private readonly body = h("div", { "data-task-fields": "" });
  private item: LedgerItem | null = null;
  private row: InventoryRow | null;
  private generation: string;
  private read = 0;
  private loading = false;
  private error = "";
  private noticeState = "";
  open = false;

  constructor(
    private readonly kind: InventoryKind, readonly key: string, row: InventoryRow, generation: string,
    private readonly changed: () => void, private readonly newCut: (item: LedgerItem) => void,
    private readonly active: () => boolean,
  ) {
    this.row = row;
    this.generation = generation;
    this.el.dataset.taskDetail = key;
    this.button.dataset.taskDisclosure = key;
    this.button.addEventListener("click", () => {
      this.open = !this.open;
      this.button.setAttribute("aria-expanded", String(this.open));
      if (this.open && !this.loading) void this.load();
      this.changed();
    });
    replace(this.el, h("div", { class: "ledger-detail-head" }, this.identity), this.notice, this.body);
  }

  update(row: InventoryRow | null, generation: string): void {
    this.row = row;
    this.generation = generation;
    this.identity.hidden = row !== null;
    if (row === null && this.button.parentElement !== this.identity) this.identity.append(this.button);
    this.renderNotice();
  }

  private renderNotice(): void {
    const stale = this.item && (this.item.generation !== this.generation || this.item.rev !== this.row?.rev);
    const state = JSON.stringify([Boolean(stale), this.error, this.loading, this.item !== null]);
    if (state === this.noticeState) return;
    this.noticeState = state;
    const reload = h("button", { type: "button", class: "fold-btn", "data-reload-task": "", disabled: this.loading }, "Reload task");
    reload.addEventListener("click", () => void this.load());
    replace(this.notice,
      stale ? h("p", { class: "amber", "data-task-changed": "" }, "Changed since opened. ", reload) : null,
      this.error ? (this.error === "This task is no longer in the ledger." || this.error.startsWith("This task is ")
        ? h("p", { class: "red" }, this.error)
        : failure("Could not load", this.error, () => void this.load())) : null,
      this.loading && !this.item ? h("p", { class: "muted" }, "Loading…") : null,
    );
    this.el.setAttribute("aria-busy", String(this.loading));
  }

  private async load(): Promise<void> {
    const run = ++this.read;
    this.loading = true;
    this.error = "";
    this.renderNotice();
    try {
      const item = await ledgerItem(this.key, this.kind);
      if (!this.active() || run !== this.read) return;
      this.item = item;
      replace(this.body, item.fields.map((field) => {
        const value = fieldText(field);
        if (value.length > 512 || value.split("\n", 14).length > 12) {
          const pre = h("pre", { class: "pre" });
          const fold = h("details", { class: "fold ledger-field", "data-field-name": field.name },
            h("summary", { class: "mono" }, field.name), pre);
          fold.addEventListener("toggle", () => { if (fold.open && pre.textContent === "") pre.textContent = value; });
          return fold;
        }
        return h("div", { class: "ledger-field", "data-field-name": field.name },
          h("div", { class: "muted mono" }, field.name), h("pre", { class: "pre" }, value));
      }));
      this.el.dataset.itemRev = String(item.rev);
      this.el.dataset.itemGeneration = item.generation;
      this.newCut(item);
    } catch (err) {
      if (this.active() && run === this.read) this.error = reason(err);
    } finally {
      if (this.active() && run === this.read) { this.loading = false; this.renderNotice(); }
    }
  }
}
