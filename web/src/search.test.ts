import { describe, expect, it } from "vitest";
import { findTerm, highlights, matchesText, scoreName, terms } from "./search";

describe("search terms", () => {
  it("split on any whitespace", () => {
    expect(terms("  dog \t cat\n")).toEqual(["dog", "cat"]);
    expect(terms("   ")).toEqual([]);
  });

  it("in text, start a word unless they start with punctuation", () => {
    expect(findTerm("Dog communicates", "cat")).toBe(-1);
    expect(findTerm("locate cat", "cat")).toBe(7);
    expect(findTerm("a catalog", "CAT")).toBe(2);
    expect(findTerm("kernel_factory", "factory")).toBe(7);
    expect(findTerm("PRReviewBot", "bot")).toBe(8);
    expect(findTerm("PRReviewBot", "eview")).toBe(-1);
    expect(findTerm("lib.rs PR#12", "#12")).toBe(9);
    expect(findTerm("lib.rs", ".rs")).toBe(3);
  });

  it("keep indices of the original text and fold case like the server", () => {
    // Lowercasing İ adds a character; indices must not drift.
    expect(findTerm("x İstanbul cat", "cat")).toBe(11);
    expect(highlights("İİ cat", ["cat"])).toEqual([[3, 6]]);
    for (const text of ["a σ", "a ς", "a Σ"]) expect(findTerm(text, "Σ")).toBe(2);
    expect(findTerm("café", "cafe")).toBe(-1);
    expect(scoreName("Σigma", ["σi"])).toBe(1);
    expect(scoreName("big_Σtar", ["bς"])).toBe(3);
  });

  it("must all match", () => {
    expect(matchesText("a cat and a dog", ["dog", "cat"])).toBe(true);
    expect(matchesText("a dog alone", ["dog", "cat"])).toBe(false);
    expect(matchesText("dogma catalog", ["dog", "cat"])).toBe(true);
  });

  it("match names exactly anywhere, or by letters from word starts", () => {
    expect(scoreName("Feed", ["feed"])).toBe(0);
    expect(scoreName("Frank", ["fr"])).toBe(1);
    expect(scoreName("Tron", ["ron"])).toBe(2);
    expect(scoreName("kernel_factory", ["kf"])).toBe(3);
    expect(scoreName("kernel_factory", ["kefa"])).toBe(3);
    expect(scoreName("PRReviewBot", ["rb"])).toBe(3);
    // Letters inside words no longer count.
    expect(scoreName("Timers", ["es"])).toBeNull();
    expect(scoreName("Blockers", ["blkr"])).toBeNull();
    expect(scoreName("kernel_factory", ["ra"])).toBeNull();
    // Every term must match; the worst term decides.
    expect(scoreName("kernel_factory", ["kern", "fac"])).toBe(2);
    expect(scoreName("kernel_factory", ["kern", "zz"])).toBeNull();
  });

  it("highlight each matching term, merging overlaps", () => {
    expect(highlights("a cat and a dog", ["dog", "cat"])).toEqual([[2, 5], [12, 15]]);
    expect(highlights("communicate cat", ["cat"])).toEqual([[12, 15]]);
    expect(highlights("Tron", ["ron"], true)).toEqual([[1, 4]]);
    expect(highlights("catalog", ["cat", "catal"])).toEqual([[0, 5]]);
  });
});
