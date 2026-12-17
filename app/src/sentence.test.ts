import { describe, expect, it } from "vitest";
import { sentenceAround } from "./sentence";

const at = (text: string, needle: string, length = needle.length) =>
  sentenceAround(text, text.indexOf(needle), text.indexOf(needle) + length);

describe("sentenceAround", () => {
  it("finds the sentence around a word", () => {
    expect(at("Hello world. It works! Really? Yes.", "works")).toBe("It works!");
    expect(at("Hello world. It works!", "Hello")).toBe("Hello world.");
  });

  it("keeps hard-wrapped text in one sentence", () => {
    expect(at("The quick brown\nfox jumps\r\nover. Next one.", "fox")).toBe("The quick brown fox jumps over.");
  });

  it("splits at a blank line", () => {
    const text = "A title without a stop\n\nFirst sentence here.";
    expect(at(text, "title")).toBe("A title without a stop");
    expect(at(text, "First")).toBe("First sentence here.");
  });

  it("does not leak a closing quote into the next sentence", () => {
    const text = 'He said "no." Then he left.';
    expect(at(text, "Then")).toBe("Then he left.");
    expect(at(text, "said")).toBe('He said "no."');
  });

  it("does not split after abbreviations", () => {
    expect(at("I met Mr. Smith today. He left.", "Smith")).toBe("I met Mr. Smith today.");
    expect(at("Use fruit, e.g. apples, daily. Ok.", "apples")).toBe("Use fruit, e.g. apples, daily.");
  });

  it("does not split inside numbers", () => {
    expect(at("It costs 3.5 dollars. Fine.", "dollars")).toBe("It costs 3.5 dollars.");
  });

  it("handles ?! as one terminator", () => {
    const text = "Really?! Yes.";
    expect(at(text, "Really")).toBe("Really?!");
    expect(at(text, "Yes")).toBe("Yes.");
  });

  it("returns every sentence of a multi-sentence range", () => {
    const text = "One two. Three four. Five six.";
    expect(sentenceAround(text, text.indexOf("two"), text.indexOf("four") + 4)).toBe("One two. Three four.");
  });

  it("handles empty and out-of-range input", () => {
    expect(sentenceAround("", 0, 1)).toBe("");
    expect(sentenceAround("No stop", 0)).toBe("No stop");
    expect(sentenceAround("No stop", 100, 200)).toBe("No stop");
    expect(sentenceAround("Hi. Bye.", 3)).toBe("Bye.");
    expect(sentenceAround("Hi. Bye.", -5, 2)).toBe("Hi.");
  });
});
