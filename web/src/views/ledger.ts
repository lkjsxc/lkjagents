// Ledger: one consistent accepted cut, bounded pages, and complete tasks on explicit disclosure.
import { HttpError, LiveView } from "../api";
import { h, reconcile, replace } from "../dom";
import {
  appendLedger, fieldText, ledgerItem, ledgerOwners, ledgerPage, ledgerWindow,
  LEDGER_STATUSES, ownerQuery as boundedOwnerQuery,
} from "../ledger-api";
import type { LedgerFilter, LedgerItem, LedgerWindow } from "../ledger-api";
import type { PageContext, PageHandle, Route } from "../nav";
import { interval, jstWhen, parseTime } from "../time";
import type { LedgerData, LedgerOwner, LedgerTask, Source } from "../types";
import { SourceLine } from "../ui";

const count = (n: number) => n.toLocaleString("en-US");
const reason = (err: unknown) => err instanceof HttpError ? err.body : err instanceof Error ? err.message : "Request failed.";
const text = (value: unknown): string => value === null || value === undefined ? "" : typeof value === "string" ? value : JSON.stringify(value) ?? "";
const bytes = (n: number) => n >= 1024 * 1024 ? (n / (1024 * 1024)).toFixed(1) + " MB" : n >= 1024 ? Math.ceil(n / 1024) + " KB" : n + " B";
const pause = (ms: number) => new Promise<void>((resolve) => window.setTimeout(resolve, ms));

function routeFilter(route: Route): LedgerFilter {
  const status = route.params.get("status");
  return { status: status !== null && LEDGER_STATUSES.includes(status) ? status : null, owner: route.params.get("owner") };
}
function sameFilter(a: LedgerFilter, b: LedgerFilter): boolean { return a.status === b.status && a.owner === b.owner; }
function ownerLabel(entry: LedgerOwner): string {
  if (entry.label === null) return entry.key === "~" ? "(none)" : "Owner no longer in the ledger";
  return entry.label + (entry.bytes === undefined ? "" : "… #" + entry.key.slice(1, 7));
}
function failure(prefix: string, err: string, retry: () => void): HTMLElement {
  const button = h("button", { type: "button", class: "fold-btn" }, "Retry");
  button.addEventListener("click", retry);
  return h("p", { class: "red", role: "status" }, prefix + ": " + err + ". ", button);
}

export function mountLedger(ctx: PageContext): PageHandle {
  ctx.setTitle("Ledger");
  const sources = new SourceLine(ctx.scope);
  const header = h("p", { class: "ledger-head", "data-ledger-head": "" }, "Loading…");
  const feedback = h("div", { "data-ledger-error": "" });
  const chips = h("div", { class: "chips", role: "group", "aria-label": "Filter by status", "data-status-chips": "" });
  const owner = h("select", { "aria-label": "Filter by owner", "data-owner-filter": "" });
  const search = h("input", { type: "search", class: "filter", "aria-label": "Find owner", "data-owner-search": "" });
  const ownerSearch = h("label", { class: "owner-filter" }, "Find owner ", search);
  const ownerInfo = h("div", { "data-owner-progress": "", "aria-live": "polite" });
  const ownerError = h("div", { "data-owner-error": "" });
  const moreOwners = h("button", { type: "button", class: "btn", "data-more-owners": "" }, "More owners");
  const ownerTools = h("div", { class: "ledger-owner-tools", hidden: true }, ownerSearch, ownerInfo, moreOwners, ownerError);
  const table = h("div", { class: "ltable", "data-ledger": "" });
  const columns = h("div", { class: "lrow lhead" }, ["Task", "Owner", "Status", "Project", "Title and next action", "Schedule", "Sources"].map((t) => h("span", null, t)));
  const empty = h("p", { class: "muted empty" }, "No task matches these filters.");
  const pageInfo = h("p", { class: "muted", "data-ledger-progress": "" });
  const moreTasks = h("button", { type: "button", class: "btn", "data-more-tasks": "" }, "Load more tasks");
  const loadError = h("div", { "data-ledger-load-error": "" });
  const footer = h("div", { class: "ledger-pages", hidden: true }, pageInfo, moreTasks, loadError);
  replace(ctx.main, h("section", { class: "page ledger-page" },
    header, sources.el, feedback,
    h("div", { class: "ledger-filters" }, chips, h("label", { class: "owner-filter" }, "Owner ", owner)),
    ownerTools, table, footer,
  ));

  let current: LedgerWindow | null = null;
  let requested = routeFilter(ctx.route);
  let query = "";
  let disposed = false;
  let epoch = 0;
  let ownerEpoch = 0;
  let refreshing = false;
  let updating = false;
  let loadingMore = false;
  let loadingOwners = false;
  let refreshError = "";
  let pageError = "";
  let facetError = "";
  let facetAfter: string | null = null;
  let refreshTimer: number | null = null;
  let searchTimer: number | null = null;
  let updatingTimer: number | null = null;
  let previousOrder: string[] = [];
  const rows = new Map<string, TaskView>();

  function setRoute(): void {
    const params = new URLSearchParams();
    if (requested.status !== null) params.set("status", requested.status);
    if (requested.owner !== null) params.set("owner", requested.owner);
    ctx.setRoute({ page: "ledger", parts: [], params });
  }

  function renderHeader(): void {
    if (!current) { header.textContent = "Loading…" + (updating ? " · updating…" : ""); return; }
    const data = current.snapshot.data;
    const generated = typeof data.generated_at === "string" ? parseTime(data.generated_at) : null;
    const cut = data.cutover && typeof data.cutover === "object" && "status" in data.cutover
      ? text(data.cutover.status) : data.cutover === null ? "—" : text(data.cutover);
    header.textContent = count(data.total) + (data.total === 1 ? " task" : " tasks") +
      " · generated " + (generated === null ? "—" : jstWhen(generated)) + " · cutover: " + cut + (updating ? " · updating…" : "");
    header.dataset.rev = String(data.rev);
    header.dataset.generation = current.snapshot.generation;
  }

  function renderFeedback(): void {
    replace(feedback, refreshError ? failure(current ? "Could not update" : "Could not load", refreshError, () => void refresh(current?.snapshot.data.tasks.length ?? null)) : null);
    replace(loadError, pageError ? failure("Could not load", pageError, () => void loadMore()) : null);
    replace(ownerError, facetError ? failure("Could not load", facetError, () => void searchOwners(facetAfter)) : null);
  }

  function renderFilters(): void {
    if (!current) return;
    const data = current.snapshot.data;
    const chosen = data.filter.status;
    const chipButton = (value: string | null, label: string, n: number) => {
      const button = h("button", { type: "button", class: "chip-btn" + (chosen === value ? " active" : ""),
        "aria-pressed": String(chosen === value), "data-status-chip": value ?? "all", "data-count": n }, label + " " + count(n));
      button.addEventListener("click", () => changeFilter({ status: value, owner: data.filter.owner?.key ?? null }));
      return button;
    };
    replace(chips, chipButton(null, "All", data.total), LEDGER_STATUSES.filter((s) => data.counts_by_status[s] > 0 || s === chosen)
      .map((s) => chipButton(s, s, data.counts_by_status[s] ?? 0)));
    renderOwners();
  }

  function renderOwners(): void {
    if (!current) return;
    const data = current.snapshot.data;
    const selected = data.filter.owner;
    const values = current.owners.values.filter((entry) => entry.key !== selected?.key);
    const option = (entry: LedgerOwner) => h("option", { value: entry.key, "data-owner-count": entry.count }, ownerLabel(entry) + " (" + count(entry.count) + ")");
    replace(owner, h("option", { value: "" }, "All owners (" + count(data.owners.groups) + ")"),
      selected ? option(selected) : null, values.map(option));
    owner.value = selected?.key ?? "";
    ownerTools.hidden = data.owners.next === null && !query;
    const facet = current.owners;
    owner.dataset.rev = String(facet.rev);
    owner.dataset.generation = current.snapshot.generation;
    const q = current.ownerQuery;
    ownerInfo.textContent = q && facet.matched_groups === 0
      ? 'No owner matches "' + q + '".'
      : facet.next !== null
        ? "Showing " + count(facet.values.length) + " of " + count(facet.matched_groups) + ' owners' + (q ? ' matching "' + q + '"' : "") + "."
        : "";
    ownerInfo.hidden = ownerInfo.textContent === "";
    moreOwners.hidden = facet.next === null;
    moreOwners.disabled = refreshing || loadingOwners || q !== query;
    ownerTools.setAttribute("aria-busy", String(loadingOwners));
  }

  function renderRows(): void {
    if (!current) return;
    const snap = current.snapshot;
    const keys = new Set(snap.data.tasks.map((task) => task.key));
    const wanted: Node[] = [columns];
    for (const task of snap.data.tasks) {
      let row = rows.get(task.key);
      if (!row) {
        row = new TaskView(task, snap.generation, () => renderRows(), (item) => {
          if (current && (item.generation !== current.snapshot.generation || item.ledger_rev !== current.snapshot.data.rev)) scheduleRefresh();
        }, () => !disposed);
        rows.set(task.key, row);
      }
      row.update(task, snap.generation);
      wanted.push(row.el);
      if (row.open) wanted.push(row.detail);
    }
    // Keep a removed open disclosure before its original next surviving key across later refreshes too.
    for (const [key, row] of rows) {
      if (keys.has(key)) { row.following = undefined; continue; }
      if (!row.open) continue;
      row.update(null, snap.generation);
      if (row.following === undefined) {
        const at = previousOrder.indexOf(key);
        row.following = at < 0 ? [] : previousOrder.slice(at + 1);
      }
      const next = row.following.find((id) => keys.has(id));
      const at = next ? wanted.indexOf(rows.get(next)!.el) : -1;
      if (at < 0) wanted.push(row.detail); else wanted.splice(at, 0, row.detail);
    }
    if (snap.data.matched === 0) wanted.push(empty);
    reconcile(table, wanted);
    table.dataset.rev = String(snap.data.rev);
    table.dataset.generation = snap.generation;
    previousOrder = snap.data.tasks.map((task) => task.key);
  }

  function renderFooter(): void {
    if (!current) return;
    const data = current.snapshot.data;
    footer.hidden = data.next === null && !pageError;
    pageInfo.hidden = data.next === null;
    moreTasks.hidden = data.next === null;
    moreTasks.disabled = refreshing || loadingMore;
    pageInfo.textContent = "Showing " + count(data.tasks.length) + " of " + count(data.matched) +
      (data.filter.status !== null || data.filter.owner !== null ? " matching" : "");
  }

  function render(): void {
    renderHeader();
    renderFilters();
    renderRows();
    renderFooter();
    renderFeedback();
  }

  const live = new LiveView<LedgerData>("ledger", null, {
    snapshot: (snapshot) => { sources.set(snapshot.sources); render(); },
    patches: (batch) => {
      for (const patch of batch) {
        if (patch.op === "status") sources.update(patch.key, patch.value as Source);
        else if (patch.source === "ledger" && patch.key === "_meta" &&
          typeof patch.value?.rev === "number" && (!current || patch.value.rev > current.snapshot.data.rev)) scheduleRefresh();
      }
    },
    gap: () => ctx.scope.gap(),
  });

  function scheduleRefresh(): void {
    if (disposed || refreshTimer !== null) return;
    refreshTimer = window.setTimeout(() => {
      refreshTimer = null;
      void refresh(current?.snapshot.data.tasks.length ?? null);
    }, 0);
  }

  async function refresh(target: number | null): Promise<void> {
    if (disposed) return;
    const run = ++epoch;
    ownerEpoch++;
    const filter = { ...requested };
    const ownerSearchText = query;
    const active = () => !disposed && epoch === run && query === ownerSearchText;
    refreshing = true;
    loadingOwners = false;
    updating = false;
    refreshError = pageError = facetError = "";
    facetAfter = null;
    if (updatingTimer !== null) window.clearTimeout(updatingTimer);
    updatingTimer = window.setTimeout(() => {
      if (active()) { updating = true; renderHeader(); }
    }, 1000);
    renderFeedback();
    renderFooter();
    renderOwners();
    try {
      for (let attempt = 0; ; attempt++) {
        try {
          const staged = await ledgerWindow(filter, target, ownerSearchText, active);
          if (!active()) return;
          current = staged;
          live.acceptSnapshot(staged.snapshot);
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
      if (active()) refreshError = reason(err);
    } finally {
      if (!disposed && epoch === run) {
        refreshing = false;
        updating = false;
        if (updatingTimer !== null) window.clearTimeout(updatingTimer);
        updatingTimer = null;
        renderHeader();
        renderFeedback();
        renderFooter();
        renderOwners();
      }
    }
  }

  function changeFilter(filter: LedgerFilter): void {
    if (sameFilter(requested, filter)) return;
    requested = filter;
    for (const row of rows.values()) row.close();
    renderRows();
    setRoute();
    renderFilters();
    void refresh(null);
  }

  async function loadMore(): Promise<void> {
    if (!current || current.snapshot.data.next === null || loadingMore || refreshing) return;
    const base = current.snapshot;
    const run = epoch;
    loadingMore = true;
    pageError = "";
    renderFooter();
    renderFeedback();
    try {
      const page = await ledgerPage(base);
      if (disposed || epoch !== run || !current) return;
      current = { ...current, snapshot: appendLedger(current.snapshot, page) };
      renderRows();
    } catch (err) {
      if (disposed || epoch !== run) return;
      if (err instanceof HttpError && err.status === 409) void refresh(current?.snapshot.data.tasks.length ?? null);
      else pageError = reason(err);
    } finally {
      loadingMore = false;
      if (!disposed) { renderFooter(); renderFeedback(); }
    }
  }

  async function searchOwners(after: string | null = null): Promise<void> {
    if (disposed) return;
    if (!current || refreshing || !sameFilter(requested, { status: current.snapshot.data.filter.status, owner: current.snapshot.data.filter.owner?.key ?? null })) {
      void refresh(current && sameFilter(requested, { status: current.snapshot.data.filter.status, owner: current.snapshot.data.filter.owner?.key ?? null }) ? current.snapshot.data.tasks.length : null);
      return;
    }
    const base = current.snapshot;
    const run = ++ownerEpoch;
    const asked = query;
    facetAfter = after;
    loadingOwners = true;
    facetError = "";
    renderOwners();
    renderFeedback();
    try {
      const facet = await ledgerOwners(base, asked, after);
      if (disposed || ownerEpoch !== run || asked !== query || !current ||
        current.snapshot.generation !== base.generation || current.snapshot.data.rev !== base.data.rev) return;
      if (after !== null) {
        const seen = new Set(current.owners.values.map((entry) => entry.key));
        if (facet.values.some((entry) => seen.has(entry.key))) throw new Error("Owner page repeated a value.");
        facet.values = [...current.owners.values, ...facet.values];
      }
      current = { ...current, owners: facet, ownerQuery: asked };
      renderOwners();
    } catch (err) {
      if (disposed || ownerEpoch !== run) return;
      if (err instanceof HttpError && err.status === 409) void refresh(current?.snapshot.data.tasks.length ?? null);
      else facetError = reason(err);
    } finally {
      if (!disposed && ownerEpoch === run) {
        loadingOwners = false;
        renderOwners();
        renderFeedback();
      }
    }
  }

  owner.addEventListener("change", () => {
    changeFilter({ status: current?.snapshot.data.filter.status ?? null, owner: owner.value || null });
  });
  moreTasks.addEventListener("click", () => void loadMore());
  moreOwners.addEventListener("click", () => {
    if (current && current.owners.next !== null && !loadingOwners) void searchOwners(current.owners.next);
  });
  search.addEventListener("input", () => {
    query = boundedOwnerQuery(search.value);
    if (search.value !== query) search.value = query;
    ownerEpoch++;
    loadingOwners = false;
    if (searchTimer !== null) window.clearTimeout(searchTimer);
    searchTimer = window.setTimeout(() => { searchTimer = null; void searchOwners(); }, 200);
    renderOwners();
  });

  if (ctx.route.params.get("status") !== requested.status) setRoute();
  void refresh(null);
  ctx.scope.add(() => {
    disposed = true;
    epoch++;
    ownerEpoch++;
    for (const timer of [refreshTimer, searchTimer, updatingTimer]) if (timer !== null) window.clearTimeout(timer);
    live.stop();
  });

  return {
    update(route) {
      if (route.page !== "ledger") return false;
      const filter = routeFilter(route);
      if (!sameFilter(filter, requested)) {
        requested = filter;
        for (const row of rows.values()) row.close();
        renderRows();
        void refresh(null);
      }
      if (route.params.get("status") !== filter.status) setRoute();
      return true;
    },
  };
}

class TaskView {
  readonly el = h("div", { class: "lrow" });
  readonly detail = h("div", { class: "ledger-detail", "data-task-detail": "" });
  private readonly button = h("button", { type: "button", class: "ledger-task-button mono", "aria-expanded": "false" });
  private readonly idCell = h("span", { class: "l-id mono" }, this.button);
  private readonly body = h("div", { "data-task-fields": "" });
  private readonly notice = h("div", { "data-task-notice": "" });
  private readonly identity = h("span", { class: "mono", hidden: true });
  private row: LedgerTask | null;
  private generation: string;
  private item: LedgerItem | null = null;
  private error = "";
  private loading = false;
  private read = 0;
  private noticeState = "";
  open = false;
  following: string[] | undefined;

  constructor(
    row: LedgerTask, generation: string, private readonly changed: () => void,
    private readonly newCut: (item: LedgerItem) => void, private readonly active: () => boolean,
  ) {
    this.row = row;
    this.generation = generation;
    this.el.dataset.taskKey = row.key;
    this.detail.dataset.taskDetail = row.key;
    this.button.dataset.taskDisclosure = row.key;
    this.button.addEventListener("click", () => {
      this.open = !this.open;
      this.button.setAttribute("aria-expanded", String(this.open));
      if (this.open && !this.loading) void this.load();
      this.changed();
    });
    replace(this.detail, h("div", { class: "ledger-detail-head" }, this.identity), this.notice, this.body);
    this.update(row, generation);
  }

  close(): void {
    this.open = false;
    this.button.setAttribute("aria-expanded", "false");
  }

  update(row: LedgerTask | null, generation: string): void {
    const unchanged = row !== null && this.row?.rev === row.rev && this.generation === generation && this.el.childElementCount > 0;
    this.row = row;
    this.generation = generation;
    this.identity.hidden = row !== null;
    const host = row === null ? this.identity : this.idCell;
    if (this.button.parentElement !== host) host.append(this.button);
    if (row && !unchanged) {
      const status = row.status && LEDGER_STATUSES.includes(row.status) ? row.status : "other";
      this.el.className = "lrow st-" + status;
      this.el.dataset.rowRev = String(row.rev);
      this.button.textContent = row.id;
      this.button.setAttribute("aria-label", row.id || "Task");
      const due = typeof row.due_at === "string" || typeof row.due_at === "number" ? parseTime(row.due_at) : null;
      const schedule: string[] = [];
      if (due !== null) schedule.push("due " + jstWhen(due));
      if (typeof row.interval_seconds === "number") schedule.push("every " + interval(row.interval_seconds));
      const refs = Array.isArray(row.source_refs) ? row.source_refs.map(text).join("\n") : text(row.source_refs);
      reconcile(this.el, [
        this.idCell,
        h("span", { class: "l-owner" }, row.owner ?? "—"),
        h("span", { class: "l-status" }, h("span", { class: "chip s-" + status }, row.status ?? "—")),
        h("span", { class: "l-project" }, row.project ?? "—"),
        h("span", { class: "l-title" },
          h("span", { class: "title" }, text(row.title)),
          text(row.next_action) ? h("span", { class: "next" }, h("span", { class: "muted" }, "Next: "), text(row.next_action)) : null,
          row.status === "paused" ? h("span", { class: "resume" }, h("span", { class: "muted" }, "Resume when: "), text(row.resume_when) || "—") : null,
          row.truncated.length ? h("span", { class: "muted", "data-task-shortened": "" }, "Shortened; the whole task is " + bytes(row.bytes) + ".") : null,
        ),
        h("span", { class: "l-sched" + (schedule.length ? "" : " is-empty") }, schedule.join(", ") || "—"),
        h("span", { class: "l-refs mono" }, refs || "—"),
      ]);
    }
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
    this.detail.setAttribute("aria-busy", String(this.loading));
  }

  private async load(): Promise<void> {
    const run = ++this.read;
    const key = this.el.dataset.taskKey!;
    this.loading = true;
    this.error = "";
    this.renderNotice();
    try {
      const item = await ledgerItem(key);
      if (!this.active() || run !== this.read) return;
      this.item = item;
      const fields = item.fields.map((field) => {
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
      });
      replace(this.body, fields);
      this.detail.dataset.itemRev = String(item.rev);
      this.detail.dataset.itemGeneration = item.generation;
      this.newCut(item);
    } catch (err) {
      if (this.active() && run === this.read) this.error = reason(err);
    } finally {
      if (this.active() && run === this.read) { this.loading = false; this.renderNotice(); }
    }
  }
}
