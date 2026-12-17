import { describe, expect, it } from "vitest";
import { placePopup, wordsInRange } from "./popup";

const viewport = { width: 600, height: 800 };
const size = { width: 300, height: 200 };
const box = (left: number, top: number, w = 40, h = 24) => ({ left, top, right: left + w, bottom: top + h });

describe("placePopup", () => {
  it("opens below the word when it fits", () => {
    expect(placePopup(box(100, 100), size, viewport)).toEqual({ left: 100, top: 132, placement: "below" });
  });

  it("flips above near the bottom edge", () => {
    expect(placePopup(box(100, 700), size, viewport)).toEqual({ left: 100, top: 492, placement: "above" });
  });

  it("shifts left so the right edge stays inside the window", () => {
    expect(placePopup(box(500, 100), size, viewport).left).toBe(292);
  });

  it("keeps the margin on the left", () => {
    expect(placePopup(box(-30, 100), size, viewport).left).toBe(8);
  });

  it("takes the roomier side and clamps when neither side fits", () => {
    const tall = { width: 300, height: 600 };
    const result = placePopup(box(100, 350), tall, viewport);
    expect(result.placement).toBe("below");
    expect(result.top).toBe(192);
    expect(result.top + tall.height).toBeLessThanOrEqual(viewport.height - 8);
  });

  it("pins a popup bigger than the window to the margin", () => {
    expect(placePopup(box(100, 100), { width: 900, height: 900 }, viewport)).toMatchObject({ left: 8, top: 8 });
  });
});

describe("wordsInRange", () => {
  const words = [{ start: 0, end: 3 }, { start: 4, end: 7 }, { start: 8, end: 12 }];

  it("returns the tapped word", () => {
    expect(wordsInRange(words, 4, 7)).toEqual([1]);
  });

  it("returns every word of a phrase", () => {
    expect(wordsInRange(words, 2, 9)).toEqual([0, 1, 2]);
  });

  it("leaves out a word that only touches the range", () => {
    expect(wordsInRange(words, 3, 8)).toEqual([1]);
  });

  it("returns nothing outside the words", () => {
    expect(wordsInRange(words, 20, 30)).toEqual([]);
  });
});
