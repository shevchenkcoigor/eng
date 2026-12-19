import { describe, expect, it } from "vitest";
import { formatDuration } from "./duration";

describe("formatDuration", () => {
  it("formats minutes and seconds", () => {
    expect(formatDuration(0)).toBe("00:00");
    expect(formatDuration(5)).toBe("00:05");
    expect(formatDuration(65)).toBe("01:05");
    expect(formatDuration(3599)).toBe("59:59");
  });
  it("adds hours from one hour on", () => {
    expect(formatDuration(3600)).toBe("1:00:00");
    expect(formatDuration(3725)).toBe("1:02:05");
  });
  it("treats bad input as zero and drops fractions", () => {
    expect(formatDuration(-3)).toBe("00:00");
    expect(formatDuration(Number.NaN)).toBe("00:00");
    expect(formatDuration(9.9)).toBe("00:09");
    expect(formatDuration(Number.POSITIVE_INFINITY)).toBe("00:00");
    expect(formatDuration(59.999)).toBe("00:59");
    expect(formatDuration(3599.999)).toBe("59:59");
    expect(formatDuration(36000)).toBe("10:00:00");
  });
});
