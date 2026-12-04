import type { Attachment } from "./types";
import { sha256 } from "@noble/hashes/sha256";
import { bytesToHex } from "@noble/hashes/utils";

export const MAX_FILES = 4;
export const MAX_ATTACHMENT_BYTES = 1024 * 1024 * 1024;
const mimePattern = /^[a-z0-9!#$&^_.+-]+\/[a-z0-9!#$&^_.+-]+$/i;
const encoder = new TextEncoder();
const database = "crew-post-attachments";
const store = "files";

function validName(name: string): boolean {
  return name.length > 0 && name !== "." && name !== ".." && encoder.encode(name).length <= 255 &&
    !/[\p{Cc}/\\]/u.test(name);
}

export function allowedFiles(files: readonly File[]): string | null {
  if (files.length > MAX_FILES) return "Attach up to 4 files.";
  if (files.reduce((size, file) => size + file.size, 0) > MAX_ATTACHMENT_BYTES) return "Attachments must total 1 GiB or less.";
  if (files.some((file) => !validName(file.name))) return "One of these filenames cannot be used.";
  return null;
}

export function validManifest(value: unknown): value is Attachment[] {
  return Array.isArray(value) && value.length > 0 && value.length <= MAX_FILES && value.every((entry) =>
    entry && typeof entry.name === "string" && validName(entry.name) && typeof entry.mime === "string" &&
    entry.mime.length <= 127 && mimePattern.test(entry.mime) && Number.isSafeInteger(entry.size) && entry.size >= 0 &&
    typeof entry.sha256 === "string" && /^[a-f0-9]{64}$/.test(entry.sha256)
  ) && value.reduce((size, entry) => size + entry.size, 0) <= MAX_ATTACHMENT_BYTES;
}

async function digest(blob: Blob): Promise<string> {
  const hash = sha256.create();
  const chunkSize = 1024 * 1024;
  for (let offset = 0; offset < blob.size; offset += chunkSize) {
    hash.update(new Uint8Array(await blob.slice(offset, offset + chunkSize).arrayBuffer()));
  }
  return bytesToHex(hash.digest());
}

export async function describeFiles(files: readonly File[]): Promise<Attachment[]> {
  const manifest: Attachment[] = [];
  for (const file of files) manifest.push({
    name: file.name, mime: file.type.length <= 127 && mimePattern.test(file.type) ? file.type : "application/octet-stream",
    size: file.size, sha256: await digest(file),
  });
  return manifest;
}

type Intent = { key: string; text: string; attachments?: readonly Attachment[] };
export function samePost(a: Intent, b: Intent): boolean {
  const left = a.attachments ?? [];
  const right = b.attachments ?? [];
  return a.key === b.key && a.text === b.text && left.length === right.length &&
    left.every((file, index) => {
      const other = right[index];
      return file.name === other.name && file.mime === other.mime && file.size === other.size && file.sha256 === other.sha256;
    });
}

function openFiles(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(database, 1);
    let blocked = false;
    request.onblocked = () => { blocked = true; reject(new Error("Attachment database is blocked")); };
    request.onupgradeneeded = () => request.result.createObjectStore(store);
    request.onerror = () => reject(request.error);
    request.onsuccess = () => {
      const db = request.result;
      if (blocked) { db.close(); return; }
      db.onversionchange = () => db.close();
      resolve(db);
    };
  });
}

async function filesTransaction<T>(mode: IDBTransactionMode, operation: (files: IDBObjectStore) => IDBRequest<T>): Promise<T> {
  const db = await openFiles();
  try {
    return await new Promise<T>((resolve, reject) => {
      const tx = db.transaction(store, mode, { durability: "strict" });
      const request = operation(tx.objectStore(store));
      tx.oncomplete = () => resolve(request.result);
      tx.onabort = () => reject(tx.error ?? new Error("Attachment transaction aborted"));
    });
  } finally {
    db.close();
  }
}

export async function saveFiles(key: string, files: readonly File[]): Promise<void> {
  await filesTransaction("readwrite", (store) => store.add(files.map((file) => file.slice()), key));
}

export async function deleteFiles(key: string): Promise<void> {
  await filesTransaction("readwrite", (store) => store.delete(key));
}

export async function loadFiles(key: string, manifest: readonly Attachment[]): Promise<Blob[]> {
  const stored: unknown = await filesTransaction("readonly", (store) => store.get(key));
  if (!Array.isArray(stored) || stored.length !== manifest.length ||
      !stored.every((blob, index) => blob instanceof Blob && blob.size === manifest[index].size)) {
    throw new Error("Saved attachments are missing");
  }
  for (const [index, blob] of stored.entries()) {
    if (await digest(blob) !== manifest[index].sha256) {
      throw new Error("Saved attachments do not match this Post");
    }
  }
  return stored;
}

/** The short type label an attachment card shows where it has no thumbnail ("png", "md", or "file"). */
export function fileExt(name: string): string {
  const ext = /\.([A-Za-z0-9]{1,4})$/.exec(name)?.[1];
  return ext ? ext.toLowerCase() : "file";
}
