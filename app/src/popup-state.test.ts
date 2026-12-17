import { describe, expect, it } from "vitest";
import { beginSave, CLOSED, close, endSave, isSaving, open, popupKey, request, settle } from "./popup-state";

const a = popupKey("cat", "A cat sat.");
const b = popupKey("sat", "A cat sat.");
const idle = () => open(CLOSED, a).state;
const loading = () => request(idle()).state;
const ready = () => settle(loading(), loading().token, true).state;

describe("popup state", () => {
  it("opens idle on a tap without a request", () => {
    const r = open(CLOSED, a);
    expect(r.reset).toBe(true);
    expect(r.state.phase).toBe("idle");
  });

  it("starts the request on the button", () => {
    const r = request(idle());
    expect(r.start).toBe(true);
    expect(r.state.phase).toBe("loading");
  });

  it("does nothing on the button while loading or when ready", () => {
    expect(request(loading()).start).toBe(false);
    expect(request(ready()).start).toBe(false);
  });

  it("does nothing on the button when closed", () => {
    expect(request(CLOSED).start).toBe(false);
  });

  it("allows a retry after an error", () => {
    const failed = settle(loading(), loading().token, false).state;
    expect(failed.phase).toBe("error");
    expect(request(failed).start).toBe(true);
  });

  it("keeps the popup on a repeat tap on the same word in every phase", () => {
    for (const state of [idle(), loading(), ready()]) {
      const r = open(state, a);
      expect(r.reset).toBe(false);
      expect(r.state).toBe(state);
    }
  });

  it("resets to idle for another word and drops the stale reply", () => {
    const first = loading();
    const second = open(first, b);
    expect(second.reset).toBe(true);
    expect(second.state.phase).toBe("idle");
    expect(settle(second.state, first.token, true).applied).toBe(false);
  });

  it("drops the card of the old word when another word is tapped", () => {
    expect(open(ready(), b).state.phase).toBe("idle");
  });

  it("drops a reply that arrives after closing", () => {
    const first = loading();
    expect(settle(close(first), first.token, true).applied).toBe(false);
  });

  it("reopens the same word idle after closing", () => {
    const r = open(close(ready()), a);
    expect(r.reset).toBe(true);
    expect(r.state.phase).toBe("idle");
  });

  it("saves once, and a stale save changes nothing", () => {
    const started = beginSave(ready());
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
    const started = beginSave(ready()).state;
    const failed = endSave(started, started.token, false).state;
    expect(beginSave(failed).start).toBe(true);
  });

  it("does not save before the card is ready", () => {
    expect(beginSave(idle()).start).toBe(false);
  });
});
