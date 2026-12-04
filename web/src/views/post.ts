// Compose addressed messages to concierge; replies appear in the separate timeline.
import { LiveView } from "../api";
import { ownerPostAvailable } from "../capabilities";
import { h, replace, svgIcon } from "../dom";
import { allowedFiles, fileExt, loadFiles, samePost } from "../post-files";
import { OUTBOX_FULL, OUTBOX_LIMIT, type PendingPost, postOutbox, readDraft, SAVE_FAILED, saveDraft } from "../post-outbox";
import type { MountedView, ViewEnv } from "../registry";
import type { Attachment, PostRow, PostsData, ReceivedPost, Source } from "../types";
import { Scope, SourceLine, when } from "../ui";
import { keyLabel, pressed } from "../wm/keys";

export function mountPost(el: HTMLElement, env: ViewEnv): MountedView {
  env.setTitle("Post");
  if (!ownerPostAvailable()) {
    el.append(h("p", { class: "empty", "data-post-unavailable": "" }, "Posting is not available on this server yet."));
    return { dispose() {}, update: (route) => route.page === "post" };
  }
  const scope = new Scope(env.gap);
  const textOutbox = postOutbox(env.instance, false);
  const fileOutbox = postOutbox(env.instance, true);
  const pendingItems = (): PendingPost[] => [...textOutbox.items, ...fileOutbox.items]
    .sort((a, b) => a.at.localeCompare(b.at));
  const received = () => [...textOutbox.received.values(), ...fileOutbox.received.values()];
  const canDiscard = (key: string): boolean => textOutbox.canDiscard(key) || fileOutbox.canDiscard(key);
  const reconcile = (row: PostRow): void => (row.attachments?.length ? fileOutbox : textOutbox).reconcile(row);
  const area = h("textarea", { class: "ctext", rows: 4, enterkeyhint: "enter", "aria-label": "Post",
    placeholder: "A wish, a feeling, a complaint, an idea…", "data-post-compose": "" });
  area.value = readDraft(env.instance); // the only restoration of a draft into this mounted node
  const submit = h("button", { type: "button", class: "btn primary", title: keyLabel("Mod+Enter"), "data-post-submit": "" }, "Send");
  const picker = h("input", { type: "file", multiple: true, hidden: true, "aria-label": "Attachments", "data-post-files": "" });
  const attach = h("button", { type: "button", class: "btn", "data-post-attach": "" }, svgIcon("attach"), "Attach files");
  const chips = h("ul", { class: "post-attachments", "aria-label": "Attachments", "data-post-attachments": "" });
  const result = h("div", { class: "cresult", role: "status", "data-post-result": "" });
  const outbox = h("div", { class: "post-outbox", "data-post-outbox": "" });
  const sources = new SourceLine(scope);
  const sent = h("div", { class: "post-sent", "data-post-sent-line": "" });
  const scroll = h("div", { class: "post-scroll", "data-post-scroll": "", "data-keep-scroll": "" }, outbox, sent, sources.el);
  const compose = h("div", { class: "compose", "data-post-composer": "" }, area, picker, chips,
    h("div", { class: "cbar" }, h("span", { class: "post-private" }, svgIcon("lock"), "Private · to concierge · send anytime"),
      h("div", { class: "post-actions" }, attach, submit)), result);
  el.append(h("section", { class: "post-page" }, compose, scroll));
  const rows = new Map<number, ReceivedPost>(); // this owner's messages only; concierge rows are the timeline's
  let composing = false;
  let inputRevision = 0;
  let admitting = false;
  let compositionEpoch = 0;
  let sendAfterComposition = false;
  let disposed = false;
  let live: LiveView<PostsData> | undefined;
  let sendFrame: number | null = null;
  const attachments: { file: File; preview?: string }[] = [];

  const controls = (): void => {
    const pendingCount = pendingItems().length;
    submit.disabled = admitting || (!area.value.trim() && !attachments.length) || pendingCount >= OUTBOX_LIMIT;
    attach.disabled = admitting;
    for (const button of chips.querySelectorAll("button")) button.disabled = admitting;
    for (const button of outbox.querySelectorAll<HTMLButtonElement>("[data-post-edit]")) {
      button.disabled = admitting || area.value.length > 0 || attachments.length > 0 || !canDiscard(button.dataset.postEdit!);
      button.title = area.value.length || attachments.length ? "Clear the composer first." : "";
    }
    if (pendingCount >= OUTBOX_LIMIT && !result.textContent) result.textContent = OUTBOX_FULL;
    if (pendingCount < OUTBOX_LIMIT && result.textContent === OUTBOX_FULL) result.textContent = "";
  };
  const revoke = (preview?: string): void => { if (preview) URL.revokeObjectURL(preview); };
  const clearAttachments = (): void => {
    for (const item of attachments.splice(0)) revoke(item.preview);
    replace(chips);
  };
  const addFiles = (files: File[]): void => {
    if (admitting || !files.length) return;
    const error = allowedFiles([...attachments.map(({ file }) => file), ...files]);
    if (error) { result.textContent = error; return; }
    for (const file of files) {
      const preview = localPreviewType.test(file.type) ? URL.createObjectURL(file) : undefined;
      const item = { file, preview };
      attachments.push(item);
      const remove = h("button", { class: "btn", type: "button", "aria-label": "Remove " + file.name }, "×");
      const image = preview ? h("img", { src: preview, alt: "" }) : null;
      const chip = h("li", { "data-ext": fileExt(file.name) }, image, h("span", null, file.name + " · " + fileSize(file.size)), remove);
      image?.addEventListener("error", () => image.remove(), { once: true });
      remove.addEventListener("click", () => {
        attachments.splice(attachments.indexOf(item), 1);
        revoke(preview);
        chip.remove();
        result.textContent = "";
        controls();
      });
      chips.append(chip);
    }
    result.textContent = "";
    controls();
  };
  attach.addEventListener("click", () => picker.click());
  picker.addEventListener("change", () => {
    addFiles(Array.from(picker.files ?? []));
    picker.value = "";
  });
  compose.addEventListener("paste", (event) => {
    if (!event.clipboardData) return;
    const files = Array.from(event.clipboardData.items)
      .filter((item) => item.kind === "file").map((item) => item.getAsFile()).filter((file) => file !== null);
    if (!files.length) files.push(...event.clipboardData.files);
    if (!files.length) return;
    if (!event.clipboardData.types.includes("text/plain")) event.preventDefault();
    addFiles(files);
  });
  // Look only: the field shows it is a drop target while files are over it.
  const dropping = (on: boolean): void => { compose.classList.toggle("dropping", on); };
  compose.addEventListener("dragover", (event) => {
    if (event.dataTransfer?.types.includes("Files")) { event.preventDefault(); dropping(!admitting); }
  });
  compose.addEventListener("dragleave", (event) => {
    if (!(event.relatedTarget instanceof Node) || !compose.contains(event.relatedTarget)) dropping(false);
  });
  compose.addEventListener("drop", (event) => {
    dropping(false);
    if (!event.dataTransfer?.types.includes("Files")) return;
    event.preventDefault();
    addFiles(Array.from(event.dataTransfer.files));
  });

  const renderSent = (): void => {
    const latest = Math.max(0, ...rows.keys());
    const row = rows.get(latest);
    const shown = sent.firstElementChild as HTMLElement | null;
    if (!row) { replace(sent); return; }
    if (shown && shown.dataset.postId === String(row.id) && shown.dataset.read === String(Boolean(row.read_at))) return;
    replace(sent, renderSentLine(row));
  };
  const place = (row: ReceivedPost): boolean => {
    if (row.from !== "owner") return false;
    const pending = pendingItems().find((item) => item.key === row.key);
    // A confirmation for a key with queued files must identify that same file intent.
    if (pending && (pending.attachments || row.attachments) && !samePost(pending, row)) return false;
    const prior = rows.get(row.id);
    // Original words and their receipt are immutable; a bad patch must not silently replace them.
    if (prior && (!samePost(prior, row) || prior.at !== row.at)) { scope.gap(); return false; }
    rows.set(row.id, row);
    return true;
  };
  const renderOutbox = (): void => {
    for (const row of received()) if (!rows.has(row.id)) place(row);
    const items = pendingItems();
    const children = items.filter((p) => ![...rows.values()].some((r) => samePost(r, p))).map((item) => {
      const box = item.attachments ? fileOutbox : textOutbox;
      const busy = box.sending === item.key;
      const retry = h("button", { type: "button", class: "btn", disabled: busy }, "Retry");
      const edit = h("button", { type: "button", class: "btn", "data-post-edit": item.key }, "Edit");
      const discard = h("button", { type: "button", class: "btn", disabled: !box.canDiscard(item.key) }, "Discard");
      retry.addEventListener("click", () => box.retry(item.key));
      edit.addEventListener("click", async () => {
        const editing = (): boolean => !disposed && !area.value.length && !attachments.length && !composing && !admitting;
        if (!editing() || !box.canDiscard(item.key)) return;
        let files: File[] = [];
        const manifest = item.attachments;
        try {
          if (manifest) {
            const blobs = await loadFiles(item.key, manifest);
            files = blobs.map((blob, index) => new File([blob], manifest[index].name, { type: manifest[index].mime }));
          }
        } catch {
          if (!disposed) result.textContent = "Saved attachments are unavailable on this device.";
          return;
        }
        let skipped = false;
        // Recheck the composer and the durable send fence after loading the attachment bytes.
        const moved = await box.discard(item.key, () => {
          if (!editing()) { skipped = true; return false; }
          return saveDraft(env.instance, item.text);
        }, () => {
          area.value = item.text;
          addFiles(files);
          inputRevision++;
          area.focus({ preventScroll: true });
          controls();
        });
        if (moved === false && !skipped && !disposed) result.textContent = SAVE_FAILED;
      });
      discard.addEventListener("click", async () => { if (await box.discard(item.key) === false && !disposed) result.textContent = SAVE_FAILED; });
      const reload = item.expired ? h("button", { type: "button", class: "btn", onclick: () => location.reload() }, "Reload") : null;
      return h("div", { class: "cresult cdraft", "data-post-key": item.key },
        h("div", { class: "post-words" }, item.text), attachmentNames(item.attachments),
        h("div", { class: busy ? "muted" : item.blocked ? "red" : "amber", role: "status" }, busy ? "Sending…" : item.error ?? "Sending…"),
        h("div", { class: "draft-buttons" }, retry, edit, discard, reload));
    });
    replace(outbox, children);
    renderSent();
    env.setTitle(items.length ? "Post (" + items.length + " not sent)" : "Post");
    controls();
  };
  const send = async (): Promise<void> => {
    if (disposed || composing || admitting || (!area.value.trim() && !attachments.length) || pendingItems().length >= OUTBOX_LIMIT) return;
    const text = area.value;
    const revision = inputRevision;
    const epoch = compositionEpoch;
    admitting = true;
    controls();
    const box = attachments.length ? fileOutbox : textOutbox;
    const error = await box.enqueue(text, attachments.map(({ file }) => file));
    admitting = false;
    if (disposed) return;
    if (error) result.textContent = error;
    else {
      clearAttachments();
      if (revision === inputRevision && epoch === compositionEpoch && !composing) {
        area.value = "";
        inputRevision++;
        saveDraft(env.instance, "");
        area.focus({ preventScroll: true });
      }
      result.textContent = "";
    }
    controls();
  };
  area.addEventListener("input", () => { inputRevision++; saveDraft(env.instance, area.value); controls(); });
  area.addEventListener("keydown", (event) => {
    if (!composing && pressed(event, "send")) { event.preventDefault(); void send(); }
  });
  area.addEventListener("compositionstart", () => {
    compositionEpoch++;
    if (sendFrame !== null) cancelAnimationFrame(sendFrame);
    sendFrame = null;
    sendAfterComposition = false;
    composing = true;
  });
  area.addEventListener("compositionend", () => {
    // Some mobile IMEs publish the final input after compositionend.
    const epoch = compositionEpoch;
    sendFrame = requestAnimationFrame(() => {
      if (epoch !== compositionEpoch || disposed) return;
      sendFrame = null;
      composing = false;
      saveDraft(env.instance, area.value);
      if (sendAfterComposition) { sendAfterComposition = false; void send(); }
      else controls();
    });
  });
  submit.addEventListener("click", () => {
    if (composing) { sendAfterComposition = true; area.blur(); }
    else void send();
  });
  scope.add(textOutbox.subscribe(renderOutbox));
  scope.add(fileOutbox.subscribe(renderOutbox));
  const start = (): void => {
    live?.stop();
    live = new LiveView<PostsData>("posts", null, {
      snapshot: (snapshot) => {
        sources.set(snapshot.sources);
        rows.clear();
        for (const row of snapshot.data.posts) if (place(row)) reconcile(row);
        for (const row of received()) if (!rows.has(row.id)) place(row);
        renderOutbox();
      },
      patches: (batch) => {
        for (const patch of batch) {
          if (patch.op === "status") sources.update(patch.key, patch.value as Source);
          else if (patch.source === "posts" && (patch.op === "upsert" || patch.op === "append")) {
            const row = patch.value as PostRow;
            if (place(row)) reconcile(row);
          } else if (patch.source === "posts" && patch.op === "remove") rows.delete(Number(patch.key));
        }
        renderOutbox();
      },
      gap: () => scope.gap(),
    }).start();
  };
  start();
  controls();
  return {
    update: (route) => route.page === "post",
    reload: start,
    dispose() {
      disposed = true;
      clearAttachments();
      if (sendFrame !== null) cancelAnimationFrame(sendFrame);
      live?.stop();
      scope.dispose();
    },
  };
}

/** The one confirmation Post shows: the latest sent message, folded to a few lines, with Sent or Read. */
function renderSentLine(row: ReceivedPost): HTMLElement {
  return h("div", { class: "sent-line", "data-post-sent": "", "data-post-id": row.id, "data-post-key": row.key, "data-read": String(Boolean(row.read_at)) },
    h("div", { class: "sent-meta" }, h("span", { class: row.read_at ? "green" : "muted", "data-post-read": row.read_at ? "" : null }, row.read_at ? "Read by concierge" : "Sent"),
      h("span", { class: "muted" }, " · "), when(row.at)),
    h("div", { class: "post-words sent-words", "data-post-text": "" }, row.text), attachmentNames(row.attachments));
}

const localPreviewType = /^image\/(avif|gif|jpeg|png|webp)$/i;

function fileSize(bytes: number): string {
  if (bytes < 1024) return bytes + " B";
  if (bytes < 1024 * 1024) return (bytes / 1024).toFixed(1) + " KiB";
  return (bytes / (1024 * 1024)).toFixed(1) + " MiB";
}

function attachmentNames(files?: readonly Attachment[]): HTMLElement | null {
  return files?.length ? h("ul", { class: "post-attachment-names", "aria-label": "Attachments" },
    files.map((file) => h("li", { "data-ext": fileExt(file.name) }, file.name + " · " + fileSize(file.size)))) : null;
}
