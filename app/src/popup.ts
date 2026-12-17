/** Pure geometry for the word popup; no DOM, no Tauri. */

/** A rectangle in viewport coordinates (like `DOMRect`). */
export interface Box { left: number; top: number; right: number; bottom: number }
export interface Size { width: number; height: number }

export interface PopupPosition {
  left: number;
  top: number;
  /** Which side of the anchor the popup is on. */
  placement: "below" | "above";
}

/**
 * Places a popup of `size` next to `anchor` inside `viewport`. It goes below the anchor, flips above
 * when it does not fit below, and when it fits on neither side it takes the roomier one and is clamped
 * to the viewport. It never leaves the `margin` strip at the window edges (if it is bigger than the
 * window, its top-left corner stays at the margin).
 */
export function placePopup(anchor: Box, size: Size, viewport: Size, gap = 8, margin = 8): PopupPosition {
  const spaceBelow = viewport.height - anchor.bottom - gap - margin;
  const spaceAbove = anchor.top - gap - margin;
  const below = size.height <= spaceBelow || (size.height > spaceAbove && spaceBelow >= spaceAbove);
  const wantedTop = below ? anchor.bottom + gap : anchor.top - gap - size.height;
  const maxTop = Math.max(margin, viewport.height - size.height - margin);
  const maxLeft = Math.max(margin, viewport.width - size.width - margin);
  return {
    left: Math.min(Math.max(anchor.left, margin), maxLeft),
    top: Math.min(Math.max(wantedTop, margin), maxTop),
    placement: below ? "below" : "above",
  };
}

/** Offsets of a word in the reader text: [start, end). */
export interface Span { start: number; end: number }

/** Indices of the words that overlap the range [start, end); a word that only touches it is left out. */
export function wordsInRange(words: readonly Span[], start: number, end: number): number[] {
  const hit: number[] = [];
  words.forEach((word, i) => {
    if (word.end > start && word.start < end) hit.push(i);
  });
  return hit;
}
