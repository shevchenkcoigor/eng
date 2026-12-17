/** Pure helper: which subtitle cue is on screen. No DOM, no Tauri. */

/** One subtitle line; times are in seconds. */
export interface Cue { start: number; end: number; text: string }

/**
 * Index of the cue showing at `time`, or -1 in a gap or outside the track.
 * `cues` must be sorted by `start`; a cue covers [start, end).
 * With overlapping cues the latest one that started wins.
 */
export function cueAt(cues: readonly Cue[], time: number): number {
  let low = 0;
  let high = cues.length - 1;
  let found = -1;
  while (low <= high) {
    const mid = (low + high) >> 1;
    if (cues[mid].start <= time) {
      found = mid;
      low = mid + 1;
    } else {
      high = mid - 1;
    }
  }
  return found >= 0 && time < cues[found].end ? found : -1;
}
