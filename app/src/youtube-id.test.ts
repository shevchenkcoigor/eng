import { describe, expect, it } from "vitest";
import { videoId } from "./youtube-id";

const ID = "dQw4w9WgXcQ";

describe("videoId", () => {
  it("reads watch links", () => {
    expect(videoId(`https://www.youtube.com/watch?v=${ID}`)).toBe(ID);
    expect(videoId(`https://www.youtube.com/watch?feature=share&v=${ID}&t=42s`)).toBe(ID);
    expect(videoId(`https://m.youtube.com/watch?v=${ID}`)).toBe(ID);
    expect(videoId(`youtube.com/watch?v=${ID}`)).toBe(ID);
  });

  it("reads youtu.be, shorts, embed and live links", () => {
    expect(videoId(`https://youtu.be/${ID}?t=5`)).toBe(ID);
    expect(videoId(`https://www.youtube.com/shorts/${ID}`)).toBe(ID);
    expect(videoId(`https://www.youtube.com/embed/${ID}`)).toBe(ID);
    expect(videoId(`https://www.youtube.com/live/${ID}?si=x`)).toBe(ID);
  });

  it("accepts a bare id with surrounding spaces", () => {
    expect(videoId(`  ${ID} `)).toBe(ID);
  });

  it("rejects everything else", () => {
    expect(videoId("")).toBeNull();
    expect(videoId("hello world")).toBeNull();
    expect(videoId("https://example.com/watch?v=" + ID)).toBeNull();
    expect(videoId("https://www.youtube.com/watch?v=short")).toBeNull();
    expect(videoId("https://www.youtube.com/")).toBeNull();
  });
});
