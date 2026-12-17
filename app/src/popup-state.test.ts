import { describe, expect, it } from "vitest";
import { beginSave, CLOSED, close, endSave, isSaving, open, popupKey, settle } from "./popup-state";

const a = popupKey("cat", "A cat sat.");
const b = popupKey("sat", "A cat sat.");

describe("popup state", () => {
  it("starts a request on the first tap", () => {
    const r = open(CLOSED, a);
    expect(r.request).toBe(true);
    expect(r.state.phase).toBe("loading");
  });

  it("ignores a second tap on the same word while loading", () => {
    const first = open(CLOSED, a).state;
    const second = open(first, a);
    expect(second.request).toBe(false);
    expect(second.state).toBe(first);
  });

  it("ignores a repeat tap once the card is ready", () => {
    const ready = settle(open(CLOSED, a).state, 1, true).state;
    expect(open(ready, a).request).toBe(false);
  });

  it("starts a new request for a different word", () => {
    const first = open(CLOSED, a).state;
    const second = open(first, b);
    expect(second.request).toBe(true);
    expect(second.state.token).toBeGreaterThan(first.token);
  });

  it("allows a retry after an error", () => {
    const failed = settle(open(CLOSED, a).state, 1, false).state;
    expect(failed.phase).toBe("error");
    expect(open(failed, a).request).toBe(true);
  });

  it("drops a stale reply after the popup moved to another word", () => {
    const first = open(CLOSED, a).state;
    const second = open(first, b).state;
    expect(settle(second, first.token, true).applied).toBe(false);
    expect(settle(second, second.token, true).applied).toBe(true);
  });

  it("drops a reply that arrives after closing", () => {
    const first = open(CLOSED, a).state;
    expect(settle(close(first), first.token, true).applied).toBe(false);
  });

  it("reopens the same word after closing", () => {
    expect(open(close(open(CLOSED, a).state), a).request).toBe(true);
  });

  it("saves once, and a stale save changes nothing", () => {
    const ready = settle(open(CLOSED, a).state, 1, true).state;
    const started = beginSave(ready);
    expect(started.start).toBe(true);
    expect(isSaving(started.state)).toBe(true);
    expect(beginSave(started.state).start).toBe(false);
    const moved = open(started.state, b).state;
    expect(isSaving(moved)).toBe(false);
    expect(endSave(moved, started.state.token, true).applied).toBe(false);
    const done = endSave(started.state, started.state.token, true).state;
    expect(done.saved).toBe(true);
    expect(beginSave(done).start).toBe(false);
  });

  it("allows saving again after a failed save", () => {
    const ready = settle(open(CLOSED, a).state, 1, true).state;
    const started = beginSave(ready).state;
    const failed = endSave(started, started.token, false).state;
    expect(beginSave(failed).start).toBe(true);
  });
});
