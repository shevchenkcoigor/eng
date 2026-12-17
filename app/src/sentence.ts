/** Pure text helpers for the reader; no DOM, no Tauri. */

/** A word: letters (any script), digits, with inner apostrophes and hyphens ("don't", "well-known"). */
export const WORD = /[\p{L}\p{N}]+(?:['’-][\p{L}\p{N}]+)*/gu;

const TERMINATOR = /[.!?]/;
/** Closing quotes and brackets that belong to the sentence they follow. */
const CLOSER = /[.!?"'”’)\]]/;
/** A period after one of these does not end a sentence. */
const ABBREVIATION = /(?:^|[^\p{L}.])(?:Mr|Mrs|Ms|Dr|Prof|Sr|Jr|St|vs|Inc|Ltd|Co|No|e\.g|i\.e)$/iu;

/**
 * End offsets (exclusive) of every sentence in `text`. A sentence ends after a terminator (`.`, `!`, `?`)
 * and the closing quotes that follow it, when whitespace or the end of the text comes next, and at a blank line.
 * A single line break is plain whitespace, so hard-wrapped text stays in one sentence.
 */
function boundaries(text: string): number[] {
  const ends: number[] = [];
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (TERMINATOR.test(ch)) {
      let j = i + 1;
      while (j < text.length && CLOSER.test(text[j])) j++;
      const abbreviation = ch === "." && j === i + 1 && ABBREVIATION.test(text.slice(Math.max(0, i - 6), i));
      if (!abbreviation && (j >= text.length || /\s/.test(text[j]))) ends.push(j);
      i = j;
    } else if (ch === "\n" && /^\n[^\S\n]*\n/.test(text.slice(i, i + 64).replace(/\r/g, ""))) {
      ends.push(i);
      i++;
    } else {
      i++;
    }
  }
  return ends;
}

/**
 * Finds the sentence that contains the range [start, end) of `text`; a range over several sentences
 * returns all of them. Line breaks inside the sentence become spaces.
 * Returns an empty string for an empty text or a range outside it.
 */
export function sentenceAround(text: string, start: number, end: number = start + 1): string {
  if (text === "") return "";
  const first = Math.max(0, Math.min(start, text.length - 1));
  const last = Math.max(first, Math.min(end - 1, text.length - 1));
  const ends = boundaries(text);
  let left = 0;
  let right = text.length;
  for (const b of ends) {
    if (b <= first) left = b;
    if (b > last) {
      right = b;
      break;
    }
  }
  return text.slice(left, right).replace(/\s+/g, " ").trim();
}
