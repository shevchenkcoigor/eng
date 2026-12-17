/** Pure helper: the video id out of a YouTube link. No DOM, no Tauri. */

const BARE_ID = /^[\w-]{11}$/;

/**
 * Video id from a watch, youtu.be, shorts, embed or live link, or a bare 11-character id.
 * Returns null when the input is neither.
 */
export function videoId(input: string): string | null {
  const text = input.trim();
  if (BARE_ID.test(text)) return text;
  let url: URL;
  try {
    url = new URL(/^[a-z]+:\/\//i.test(text) ? text : `https://${text}`);
  } catch {
    return null;
  }
  const host = url.hostname.replace(/^(www|m|music)\./, "");
  let candidate: string | null = null;
  if (host === "youtu.be") {
    candidate = url.pathname.split("/")[1] ?? null;
  } else if (host === "youtube.com" || host === "youtube-nocookie.com") {
    const [kind, id] = url.pathname.split("/").filter(Boolean);
    if (kind === "watch") candidate = url.searchParams.get("v");
    else if (kind === "shorts" || kind === "embed" || kind === "live" || kind === "v") candidate = id ?? null;
  }
  return candidate !== null && BARE_ID.test(candidate) ? candidate : null;
}
