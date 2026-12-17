/** Pure state of the word popup: dedupe of taps, stale replies, save progress. No DOM, no Tauri. */

/** `idle`: opened on a word, no card asked for yet. */
export type Phase = "closed" | "idle" | "loading" | "ready" | "error";

/** The translation request is independent of the card one. */
export type TranslationPhase = "idle" | "loading" | "ready" | "error";

export interface PopupState {
  phase: Phase;
  /** Identifies the word and sentence shown now. */
  key: string;
  /** Grows with every open and close; a reply carrying an older token is stale. */
  token: number;
  /** The token of the popup a save is running for, or null. */
  savingToken: number | null;
  saved: boolean;
  /** Grows only when the popup moves to another word or closes (not on a card request), so it guards translations. */
  epoch: number;
  translation: TranslationPhase;
}

export const CLOSED: PopupState = { phase: "closed", key: "", token: 0, savingToken: null, saved: false, epoch: 0, translation: "idle" };

export function popupKey(word: string, sentence: string): string {
  return `${word}\n${sentence}`;
}

/** The popup is waiting for a save of the word it shows now. */
export const isSaving = (state: PopupState): boolean => state.savingToken === state.token;

/**
 * A tap on a word. A tap on another word (or on any word after a close) `reset`s the popup to `idle` with a new
 * token, which drops the old card and any reply still on its way; a repeat tap on the same word changes nothing.
 */
export function open(state: PopupState, key: string): { state: PopupState; reset: boolean } {
  if (state.phase !== "closed" && state.key === key) return { state, reset: false };
  return {
    state: { ...state, phase: "idle", key, token: state.token + 1, saved: false, epoch: state.epoch + 1, translation: "idle" },
    reset: true,
  };
}

/** The "create card" button: `start` is true when the caller must call `explain_word` (with `state.token`). */
export function request(state: PopupState): { state: PopupState; start: boolean } {
  if (state.phase !== "idle" && state.phase !== "error") return { state, start: false };
  return { state: { ...state, phase: "loading", token: state.token + 1 }, start: true };
}

export function close(state: PopupState): PopupState {
  return { ...state, phase: "closed", key: "", token: state.token + 1, saved: false, epoch: state.epoch + 1, translation: "idle" };
}

/** The reply of `explain_word` for `token`; a stale one is dropped (`applied` false). */
export function settle(state: PopupState, token: number, ok: boolean): { state: PopupState; applied: boolean } {
  if (token !== state.token || state.phase !== "loading") return { state, applied: false };
  return { state: { ...state, phase: ok ? "ready" : "error" }, applied: true };
}

/** The save button: starts a save only for a loaded card that is neither saved nor being saved. */
export function beginSave(state: PopupState): { state: PopupState; start: boolean } {
  if (state.phase !== "ready" || state.saved || isSaving(state)) return { state, start: false };
  return { state: { ...state, savingToken: state.token }, start: true };
}

/** The save for `token` finished; a stale one changes nothing. */
export function endSave(state: PopupState, token: number, ok: boolean): { state: PopupState; applied: boolean } {
  if (token !== state.token) return { state, applied: false };
  return { state: { ...state, savingToken: null, saved: ok }, applied: true };
}

/** The "translate" button: `start` is true when the caller must call `translate` (with `state.epoch`). */
export function requestTranslation(state: PopupState): { state: PopupState; start: boolean } {
  if (state.phase === "closed" || (state.translation !== "idle" && state.translation !== "error")) {
    return { state, start: false };
  }
  return { state: { ...state, translation: "loading" }, start: true };
}

/** The reply of `translate` for `epoch`; a stale one is dropped (`applied` false). */
export function settleTranslation(state: PopupState, epoch: number, ok: boolean): { state: PopupState; applied: boolean } {
  if (epoch !== state.epoch || state.translation !== "loading") return { state, applied: false };
  return { state: { ...state, translation: ok ? "ready" : "error" }, applied: true };
}
