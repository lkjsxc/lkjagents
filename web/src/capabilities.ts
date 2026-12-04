// A server must advertise owner posting. Neither a saved tab nor a local preference enables writes.
export interface Capabilities { owner_post: boolean; page_token?: string }
let current: Capabilities = { owner_post: false };
export const ownerPostAvailable = (): boolean => current.owner_post;
export const postPageToken = (): string | undefined => current.page_token;

export async function loadCapabilities(): Promise<void> {
  try {
    const res = await fetch("api/capabilities", { credentials: "same-origin", cache: "no-store", signal: AbortSignal.timeout(10_000) });
    const value: unknown = res.ok ? await res.json() : null;
    if (value && typeof value === "object" && "owner_post" in value && value.owner_post === true &&
        "page_token" in value && typeof value.page_token === "string" && value.page_token.length > 0) {
      current = { owner_post: true, page_token: value.page_token };
    }
  } catch { /* unavailable and read-only servers stay capability-off */ }
}
