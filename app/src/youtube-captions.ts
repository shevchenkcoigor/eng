/** Pure helper: messages from the script injected into the YouTube player frame. No DOM, no Tauri. */

const ORIGINS: ReadonlySet<string> = new Set([
  "https://www.youtube.com",
  "https://www.youtube-nocookie.com",
]);
const SOURCE = "eng-yt-captions";

/** What the injected script reported. */
export type CaptionMessage =
  | { kind: "ready" }
  | { kind: "caption"; text: string; time: number | null };

/**
 * Reads a `message` event from the player frame. Returns null for a foreign origin,
 * a foreign source or a malformed payload.
 */
export function parseCaptionMessage(event: { origin: string; data: unknown }): CaptionMessage | null {
  if (!ORIGINS.has(event.origin)) return null;
  const data = event.data;
  if (typeof data !== "object" || data === null) return null;
  const message = data as Record<string, unknown>; // narrowed to a non-null object just above
  if (message.source !== SOURCE) return null;
  if (message.ready === true) return { kind: "ready" };
  if (typeof message.text !== "string") return null;
  const time = typeof message.time === "number" && Number.isFinite(message.time) ? message.time : null;
  return { kind: "caption", text: message.text, time };
}
