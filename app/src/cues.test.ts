import { describe, expect, it } from "vitest";
import { type Cue, cueAt } from "./cues";

const cues: Cue[] = [
  { start: 1, end: 2, text: "a" },
  { start: 2, end: 4, text: "b" },
  { start: 5, end: 6, text: "c" },
];

describe("cueAt", () => {
  it("finds the cue covering the time", () => {
    expect(cueAt(cues, 1)).toBe(0);
    expect(cueAt(cues, 1.5)).toBe(0);
    expect(cueAt(cues, 2)).toBe(1);
    expect(cueAt(cues, 3.9)).toBe(1);
    expect(cueAt(cues, 5.5)).toBe(2);
  });

  it("returns -1 before, between and after cues", () => {
    expect(cueAt(cues, 0)).toBe(-1);
    expect(cueAt(cues, 4)).toBe(-1);
    expect(cueAt(cues, 4.5)).toBe(-1);
    expect(cueAt(cues, 6)).toBe(-1);
  });

  it("handles an empty track", () => {
    expect(cueAt([], 1)).toBe(-1);
  });
});
