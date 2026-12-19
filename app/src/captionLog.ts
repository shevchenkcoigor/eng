/**
 * The whole text of a video as seen so far, kept as a stream of words: pure functions over the caption
 * messages of the player frame.
 *
 * A word's time is when it first appeared on screen, which is a little after it was spoken (captions
 * are drawn with a delay), so a highlight driven by it runs slightly late.
 */

export interface CaptionWord {
  /** The word as shown, punctuation attached. */
  text: string;
  /** Seconds in the video when the word first appeared, or null when the frame did not know it. */
  time: number | null;
}

/** One caption window as the player frame reports it. */
export interface Caption {
  text: string;
  time: number | null;
}

/** A display line: a run of the stream, starting at stream index `start`. */
export interface CaptionLine {
  start: number;
  words: readonly CaptionWord[];
}

/** A window matches words of the stream whose time is within this many seconds of the window's time. */
const NEAR_SECONDS = 15;
/** A match of at least this many words is trusted over small differences in time. */
const STRONG_MATCH_WORDS = 3;
/** A display line breaks after about this many words... */
const MAX_LINE_WORDS = 11;
/** ...or before a word that appeared more than this many seconds after the previous one. */
const LINE_GAP_SECONDS = 2;

function splitWords(text: string): string[] {
  return text.split(/\s+/).filter((word) => word !== "");
}

/** The word for comparison: lower case, without punctuation at the ends ("Hello." equals "hello"). */
function normalize(word: string): string {
  const lower = word.toLowerCase();
  const bare = lower.replace(/^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$/gu, "");
  return bare === "" ? lower : bare;
}

/** The time of the last word before index `end` that has one, or null. */
function timeBefore(stream: readonly CaptionWord[], end: number): number | null {
  for (let i = end - 1; i >= 0; i--) {
    const time = stream[i]?.time ?? null;
    if (time !== null) return time;
  }
  return null;
}

/** The time of the first word at or after index `start` that has one, or null. */
function timeFrom(stream: readonly CaptionWord[], start: number): number | null {
  for (let i = start; i < stream.length; i++) {
    const time = stream[i]?.time ?? null;
    if (time !== null) return time;
  }
  return null;
}

/** Moves a time into the range its neighbours allow, so that the stream stays in time order. */
function between(time: number, low: number | null, high: number | null): number {
  return Math.max(low ?? -Infinity, Math.min(high ?? Infinity, time));
}

/**
 * Whether new words seen at `time` can follow a match of `length` words ending before index `end`. They
 * cannot when the words already after the match are earlier than `time` (a strong match tolerates a small
 * difference), or when a one-word match is itself later: then the equal words are a coincidence, not the
 * same sentence. A longer match may be later, as after a seek forward that stamped its words late.
 */
function canContinue(stream: readonly CaptionWord[], end: number, length: number, time: number): boolean {
  const strong = length >= STRONG_MATCH_WORDS;
  const before = timeBefore(stream, end);
  const after = timeFrom(stream, end);
  if (after !== null && time - after > (strong ? LINE_GAP_SECONDS : 0)) return false;
  return length > 1 || before === null || before - time <= LINE_GAP_SECONDS;
}

/**
 * Returns the stream with one more caption window seen. The input stream is not changed.
 *
 * The longest start of the window that repeats words already in the stream near the window's time (within
 * 15 s) is found; only the words after it are new, follow it and get the window's time. A repeat whose new
 * words would not fit there in time order does not count (see `canContinue`). A window that is wholly in
 * the stream (a replay after a rewind, a shrinking window) adds nothing, and the same words far in time
 * are a new utterance. A window that overlaps nothing is inserted by its time, so an unseen earlier
 * moment lands at its place. A window without a time is matched against the end of the stream only and
 * appended there. A matched word takes the window's spelling when it only gained punctuation, and the
 * first matched word takes the window's time when that is earlier.
 *
 * The times of the stream never decrease: a time that would break this is moved to the neighbour's.
 */
export function addCaption(stream: readonly CaptionWord[], caption: Caption): CaptionWord[] {
  const incoming = splitWords(caption.text);
  const result = stream.map((word) => ({ ...word }));
  if (incoming.length === 0) return result;
  const time = caption.time;
  const keys = incoming.map(normalize);

  // result[end - length .. end - 1] equal the window's first `length` words: take the largest length,
  // and among equal ones the match closest in time.
  let bestLength = 0;
  let bestEnd = -1;
  let bestDistance = Number.POSITIVE_INFINITY;
  for (let end = 1; end <= result.length; end++) {
    const last = result[end - 1]?.time ?? null;
    if (time === null ? end !== result.length : last !== null && Math.abs(last - time) > NEAR_SECONDS) continue;
    const distance = time === null || last === null ? 0 : Math.abs(last - time);
    for (let length = Math.min(incoming.length, end); length >= Math.max(bestLength, 1); length--) {
      let same = true;
      for (let i = 0; i < length; i++) {
        if (normalize(result[end - length + i]?.text ?? "") !== keys[i]) { same = false; break; }
      }
      if (!same) continue;
      if (time !== null && length < incoming.length && !canContinue(result, end, length, time)) continue;
      if (length > bestLength || distance <= bestDistance) {
        bestLength = length;
        bestEnd = end;
        bestDistance = distance;
      }
      break;
    }
  }

  for (let i = 0; i < bestLength; i++) {
    const word = result[bestEnd - bestLength + i];
    const shown = incoming[i];
    if (word === undefined || shown === undefined) continue;
    if (shown.length > word.text.length && normalize(shown) === normalize(word.text)) word.text = shown;
  }
  const firstAt = bestEnd - bestLength;
  const first = result[firstAt];
  if (bestLength > 0 && first !== undefined && time !== null && (first.time === null || time < first.time)) {
    first.time = between(time, timeBefore(result, firstAt), timeFrom(result, firstAt + 1));
  }

  const added = incoming.slice(bestLength).map((text): CaptionWord => ({ text, time }));
  if (added.length === 0) return result;
  let at = result.length;
  if (bestLength > 0) {
    at = bestEnd;
    if (time !== null) {
      const fitted = between(time, timeBefore(result, at), timeFrom(result, at));
      for (const word of added) word.time = fitted;
    }
  } else if (time !== null) {
    const later = result.findIndex((word) => word.time !== null && word.time > time);
    if (later !== -1) at = later;
  }
  result.splice(at, 0, ...added);
  return result;
}

/**
 * Whether the display lines of `shown` all stay in place in `stream`, so that drawing the new stream only
 * needs words and lines added at the end. Words may have gained punctuation.
 */
export function extendsLines(shown: readonly CaptionWord[], stream: readonly CaptionWord[]): boolean {
  const lines = groupLines(stream);
  return groupLines(shown).every((old, n, all) => {
    const line = lines[n];
    if (line === undefined || line.start !== old.start) return false;
    const length = line.words.length;
    if (n === all.length - 1 ? length < old.words.length : length !== old.words.length) return false;
    return old.words.every((word, i) => {
      const next = line.words[i];
      return next !== undefined && next.time === word.time && normalize(next.text) === normalize(word.text);
    });
  });
}

/**
 * Index of the word being read at the video position: the last one whose time is at or before it,
 * or -1 when the position is before the first word. Words without a time are skipped.
 */
export function wordAt(stream: readonly CaptionWord[], position: number): number {
  let found = -1;
  for (let i = 0; i < stream.length; i++) {
    const time = stream[i]?.time ?? null;
    if (time === null) continue;
    if (time > position) break;
    found = i;
  }
  return found;
}

/**
 * Groups the stream into display lines: a line ends after about 11 words, after a word that ends a
 * sentence (. ? !), or before a word that came more than 2 s after the previous one. A line only depends
 * on the words before it, so adding words at the end changes at most the last line.
 */
export function groupLines(stream: readonly CaptionWord[]): CaptionLine[] {
  const lines: CaptionLine[] = [];
  let start = 0;
  for (let i = 1; i <= stream.length; i++) {
    const previous = stream[i - 1];
    const word = stream[i];
    const gap = previous?.time != null && word?.time != null && word.time - previous.time > LINE_GAP_SECONDS;
    const breaks = word === undefined
      || i - start >= MAX_LINE_WORDS
      || /[.?!]["'”’)\]]*$/.test(previous?.text ?? "")
      || gap;
    if (!breaks) continue;
    lines.push({ start, words: stream.slice(start, i) });
    start = i;
  }
  return lines;
}

/** Formats seconds as m:ss; null becomes an empty string. */
export function formatTime(time: number | null): string {
  if (time === null || !Number.isFinite(time) || time < 0) return "";
  const whole = Math.floor(time);
  return `${Math.floor(whole / 60)}:${String(whole % 60).padStart(2, "0")}`;
}

/** The text as display lines, one per line, each prefixed with its first word's time when known. */
export function logToText(stream: readonly CaptionWord[]): string {
  return groupLines(stream)
    .map((line) => {
      const text = line.words.map((word) => word.text).join(" ");
      const time = formatTime(line.words[0]?.time ?? null);
      return time === "" ? text : `[${time}] ${text}`;
    })
    .join("\n");
}
