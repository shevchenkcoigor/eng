import { describe, expect, it } from "vitest";
import { addCaption, extendsLines, formatTime, groupLines, logToText, wordAt, type CaptionWord } from "./captionLog";

const add = (stream: CaptionWord[], text: string, time: number | null = 0) => addCaption(stream, { text, time });
const texts = (stream: readonly CaptionWord[]) => stream.map((word) => word.text).join(" ");
const w = (text: string, time: number | null): CaptionWord => ({ text, time });

describe("addCaption", () => {
  it("splits the first window into words with its time", () => {
    expect(add([], "Hello there", 3)).toEqual([w("Hello", 3), w("there", 3)]);
  });

  it("ignores an empty window", () => {
    const stream = add([], "Hello", 1);
    expect(add(stream, "", 2)).toEqual(stream);
    expect(add(stream, "  \n ", 2)).toEqual(stream);
  });

  it("does not change the input", () => {
    const stream = [w("Hello", 1)];
    add(stream, "Hello there", 2);
    expect(stream).toEqual([w("Hello", 1)]);
  });

  it("gives each word once for rolling windows with different line breaks", () => {
    let stream = add([], "That was despite a strongly awarded reaction earlier\ntoday from his Iranian counterpart", 10);
    stream = add(stream, "reaction earlier today from his Iranian counterpart who\nhad questioned whether anything", 14);
    expect(texts(stream)).toBe(
      "That was despite a strongly awarded reaction earlier today from his Iranian counterpart who had questioned whether anything",
    );
    expect(stream.filter((word) => word.text === "reaction")).toHaveLength(1);
    expect(stream.find((word) => word.text === "who")?.time).toBe(14);
    expect(stream.find((word) => word.text === "reaction")?.time).toBe(10);
  });

  it("gives a window growing word by word each word the time it appeared", () => {
    let stream = add([], "Hello", 1);
    stream = add(stream, "Hello there", 2);
    stream = add(stream, "Hello there my", 3);
    stream = add(stream, "Hello there my friend", 4);
    expect(stream).toEqual([w("Hello", 1), w("there", 2), w("my", 3), w("friend", 4)]);
  });

  it("ignores a shrinking window", () => {
    const stream = add([], "Hello there", 1);
    expect(add(stream, "Hello", 2)).toEqual(stream);
  });

  it("adds nothing for a replay after a rewind", () => {
    let stream = add([], "how are you", 20);
    stream = add(stream, "how are you today", 21);
    const replayed = add(add(stream, "how are you", 20), "how are you today", 21);
    expect(replayed).toEqual(stream);
  });

  it("counts Hello and Hello. as the same word and keeps the punctuation", () => {
    let stream = add([], "Hello", 1);
    stream = add(stream, "Hello.", 2);
    expect(stream).toEqual([w("Hello.", 1)]);
    stream = add(stream, "Hello. Next", 3);
    expect(stream).toEqual([w("Hello.", 1), w("Next", 3)]);
  });

  it("compares words case-insensitively", () => {
    const stream = add(add([], "hello there", 1), "Hello there friend", 2);
    expect(texts(stream)).toBe("hello there friend");
  });

  it("treats the same words far apart in time as a new utterance", () => {
    let stream = add([], "thank you", 5);
    stream = add(stream, "thank you", 60);
    expect(stream).toEqual([w("thank", 5), w("you", 5), w("thank", 60), w("you", 60)]);
  });

  it("appends a window that overlaps nothing and is later", () => {
    const stream = add(add([], "one two", 1), "three four", 3);
    expect(stream).toEqual([w("one", 1), w("two", 1), w("three", 3), w("four", 3)]);
  });

  it("inserts a window for an unseen earlier moment at its place", () => {
    let stream = add([], "late words here", 100);
    stream = add(stream, "early words", 30);
    expect(stream).toEqual([w("early", 30), w("words", 30), w("late", 100), w("words", 100), w("here", 100)]);
  });

  it("moves a word's time only to an earlier sighting", () => {
    let stream = add([], "one two", 10);
    stream = add(stream, "one two", 12);
    expect(stream[0]?.time).toBe(10);
    stream = add(stream, "one two", 8);
    expect(stream[0]?.time).toBe(8);
  });

  it("appends a window without a time after the end", () => {
    let stream = add([], "one two", 1);
    stream = add(stream, "two three", null);
    expect(stream).toEqual([w("one", 1), w("two", 1), w("three", null)]);
    stream = add(stream, "four", null);
    expect(texts(stream)).toBe("one two three four");
  });
});

describe("addCaption keeps the words in time order", () => {
  const sorted = (stream: readonly CaptionWord[]) => {
    const times = stream.flatMap((word) => (word.time === null ? [] : [word.time]));
    expect(times).toEqual([...times].sort((a, b) => a - b));
  };
  const feed = (...windows: [string, number | null][]) =>
    windows.reduce<CaptionWord[]>((stream, [text, time]) => {
      const next = add(stream, text, time);
      sorted(next);
      return next;
    }, []);

  it("does not continue a one-word match that later words already follow", () => {
    const stream = feed(["Here is the", 40], ["And only a week after", 42], ["the assault on shipping", 54]);
    expect(texts(stream)).toBe("Here is the And only a week after the assault on shipping");
  });

  it("does not continue a one-word match even just after the following words", () => {
    const stream = feed(["Here is the", 40], ["And only a week after", 42], ["the assault", 43]);
    expect(texts(stream)).toBe("Here is the And only a week after the assault");
  });

  it("does not continue a longer match that much earlier words already follow", () => {
    const stream = feed(["you know", 40], ["it was late", 42], ["you know what", 54]);
    expect(texts(stream)).toBe("you know it was late you know what");
  });

  it("inserts a window much earlier than its one-word match by its time", () => {
    const stream = feed(["the end", 50], ["the start", 40]);
    expect(stream).toEqual([w("the", 40), w("start", 40), w("the", 50), w("end", 50)]);
  });

  it("keeps a long match on a replay with slightly later times", () => {
    const stream = feed(["we are going to", 10], ["next week", 12], ["we are going to see", 12.5]);
    expect(texts(stream)).toBe("we are going to see next week");
    expect(stream.find((word) => word.text === "see")?.time).toBe(12);
  });

  it("keeps a two-word match whose second word was first seen late", () => {
    // A seek forward stamps a line late; after a rewind the same words come at their real, earlier time.
    const stream = feed(["no wait it", 36.1], ["we have to", 30.5], ["to no no", 31.4], ["to no no wait", 31.6]);
    expect(texts(stream)).toBe("we have to no no wait it");
  });

  it("continues a one-word match seen again slightly earlier", () => {
    const stream = feed(["Hello", 10], ["Hello there", 9]);
    expect(texts(stream)).toBe("Hello there");
  });

  it("fills an unseen gap after a replayed match", () => {
    const stream = feed(["one two", 10], ["six seven", 20], ["one two three", 11]);
    expect(texts(stream)).toBe("one two three six seven");
  });

  it("does not move the first matched word before the word ahead of it", () => {
    const stream = feed(["one", 10], ["two", 12], ["two", 8]);
    expect(stream).toEqual([w("one", 10), w("two", 10)]);
  });

  it("does not give a word without a time one later than the word after it", () => {
    const stream = feed(["of a", null], ["the", 54], ["a the", 58]);
    expect(stream).toEqual([w("of", null), w("a", 54), w("the", 54)]);
  });

  it("orders new words across words without a time", () => {
    feed(["one", 20], ["two three", null], ["three four", 12]);
    feed(["one", 10], ["two", null], ["three", 30], ["two five", 40]);
  });

  it("stays ordered for random sequences of windows", () => {
    let seed = 1;
    const random = (below: number) => {
      seed = (seed * 48271) % 2147483647;
      return seed % below;
    };
    const vocabulary = ["a", "the", "of", "ship"];
    for (let run = 0; run < 500; run++) {
      const windows = Array.from({ length: 12 }, (): [string, number | null] => [
        Array.from({ length: 1 + random(5) }, () => vocabulary[random(vocabulary.length)]).join(" "),
        random(8) === 0 ? null : random(60),
      ]);
      feed(...windows);
    }
  });
});

describe("wordAt", () => {
  const stream = [w("a", 1), w("b", 2), w("c", null), w("d", 5)];

  it("is -1 before the first word and for an empty stream", () => {
    expect(wordAt(stream, 0.5)).toBe(-1);
    expect(wordAt([], 3)).toBe(-1);
  });

  it("returns the last word at or before the position, skipping words without a time", () => {
    expect(wordAt(stream, 1)).toBe(0);
    expect(wordAt(stream, 4.9)).toBe(1);
    expect(wordAt(stream, 5)).toBe(3);
    expect(wordAt(stream, 999)).toBe(3);
  });
});

describe("groupLines", () => {
  it("is empty for an empty stream", () => {
    expect(groupLines([])).toEqual([]);
  });

  it("breaks after about 11 words", () => {
    const stream = Array.from({ length: 25 }, (_, i) => w(`w${i}`, i * 0.5));
    expect(groupLines(stream).map((line) => [line.start, line.words.length])).toEqual([[0, 11], [11, 11], [22, 3]]);
  });

  it("breaks at a gap of more than 2 s", () => {
    const lines = groupLines([w("a", 0), w("b", 1), w("c", 3.5), w("d", 4)]);
    expect(lines.map((line) => line.words.map((word) => word.text))).toEqual([["a", "b"], ["c", "d"]]);
  });

  it("breaks after a word ending in . ? or !", () => {
    const lines = groupLines([w("Hi.", 0), w("how", 0.5), w("are", 1), w("you?", 1.5), w("fine", 2)]);
    expect(lines.map((line) => line.words.length)).toEqual([1, 3, 1]);
  });

  it("does not move earlier lines when words are added at the end", () => {
    const stream = Array.from({ length: 14 }, (_, i) => w(`w${i}`, i * 0.5));
    const more = [...stream, w("w14", 7.5)];
    expect(groupLines(more)[0]).toEqual(groupLines(stream)[0]);
  });
});

describe("extendsLines", () => {
  const shown = [w("one", 1), w("two", 1)];

  it("is true for words added at the end and for gained punctuation", () => {
    expect(extendsLines([], shown)).toBe(true);
    expect(extendsLines(shown, [w("one", 1), w("two.", 1), w("three", 2)])).toBe(true);
  });

  it("is false for a word inserted at the same time as its neighbours", () => {
    expect(extendsLines(shown, [w("one", 1), w("new", 1), w("two", 1)])).toBe(false);
  });

  it("is false when a shown word moves to another line", () => {
    expect(extendsLines(shown, [w("one.", 1), w("two", 1)])).toBe(false);
  });

  it("is false for a shorter stream or a changed time", () => {
    expect(extendsLines(shown, [w("one", 1)])).toBe(false);
    expect(extendsLines(shown, [w("one", 0), w("two", 1)])).toBe(false);
  });
});

describe("formatTime", () => {
  it("formats seconds as m:ss", () => {
    expect(formatTime(0)).toBe("0:00");
    expect(formatTime(65.9)).toBe("1:05");
    expect(formatTime(3600)).toBe("60:00");
  });

  it("gives an empty string for a missing or bad time", () => {
    expect(formatTime(null)).toBe("");
    expect(formatTime(Number.NaN)).toBe("");
  });
});

describe("logToText", () => {
  it("joins words into lines prefixed with the first word's time", () => {
    const stream = [w("Hi.", 5), w("how", 9), w("are", 9.5), w("you", 10)];
    expect(logToText(stream)).toBe("[0:05] Hi.\n[0:09] how are you");
  });

  it("leaves out the time of a line without one", () => {
    expect(logToText([w("a", null), w("b", null)])).toBe("a b");
  });
});
