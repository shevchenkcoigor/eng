import { describe, expect, it } from "vitest";
import { parseCaptionMessage } from "./youtube-captions";

const YT = "https://www.youtube.com";

describe("parseCaptionMessage", () => {
  it("reads the ready message", () => {
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", ready: true } }))
      .toEqual({ kind: "ready" });
  });

  it("reads a caption with a time", () => {
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", text: "Hello", time: 12.5 } }))
      .toEqual({ kind: "caption", text: "Hello", time: 12.5 });
  });

  it("accepts the nocookie origin", () => {
    expect(parseCaptionMessage({
      origin: "https://www.youtube-nocookie.com",
      data: { source: "eng-yt-captions", text: "Hi", time: 1 },
    })).toEqual({ kind: "caption", text: "Hi", time: 1 });
  });

  it("keeps an empty caption and maps a missing time to null", () => {
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", text: "", time: null } }))
      .toEqual({ kind: "caption", text: "", time: null });
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", text: "x" } }))
      .toEqual({ kind: "caption", text: "x", time: null });
  });

  it("rejects a foreign origin", () => {
    expect(parseCaptionMessage({ origin: "https://evil.example", data: { source: "eng-yt-captions", ready: true } }))
      .toBeNull();
    expect(parseCaptionMessage({ origin: "https://www.youtube.com.evil.example", data: { source: "eng-yt-captions", ready: true } }))
      .toBeNull();
  });

  it("rejects a foreign source and malformed data", () => {
    expect(parseCaptionMessage({ origin: YT, data: { source: "other", text: "x" } })).toBeNull();
    expect(parseCaptionMessage({ origin: YT, data: null })).toBeNull();
    expect(parseCaptionMessage({ origin: YT, data: "eng-yt-captions" })).toBeNull();
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions" } })).toBeNull();
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", text: 5 } })).toBeNull();
    expect(parseCaptionMessage({ origin: YT, data: { source: "eng-yt-captions", ready: "yes" } })).toBeNull();
  });
});
