import { describe, expect, it } from "vitest";
import { findTerm, highlights, matchesText, scoreName, terms } from "./search";

describe("search terms", () => {
  it("split on any whitespace", () => {
    expect(terms("  dog \t cat\n")).toEqual(["dog", "cat"]);
    expect(terms("   ")).toEqual([]);
  });

  it("are case-insensitive substrings, inside words too", () => {
    expect(findTerm("Hotdog", "DOG")).toBe(3);
    expect(findTerm("communicate", "cat")).toBe(7);
    expect(findTerm("lib.rs", ".rs")).toBe(3);
    expect(findTerm("dog", "cat")).toBe(-1);
  });

  it("keep indices of the original text and fold case like the server", () => {
    // Lowercasing İ adds a character; indices must not drift.
    expect(findTerm("x İstanbul cat", "cat")).toBe(11);
    expect(highlights("İİ cat", ["cat"])).toEqual([[3, 6]]);
    for (const text of ["a σ", "a ς", "a Σ"]) expect(findTerm(text, "Σ")).toBe(2);
    expect(findTerm("café", "cafe")).toBe(-1);
  });

  it("must all match", () => {
    expect(matchesText("a cat and a dog", ["dog", "cat"])).toBe(true);
    expect(matchesText("a dog alone", ["dog", "cat"])).toBe(false);
  });

  it("score names by their worst term", () => {
    expect(scoreName("Feed", ["feed"])).toBe(0);
    expect(scoreName("Frank", ["fr"])).toBe(1);
    expect(scoreName("Tron", ["ron"])).toBe(2);
    expect(scoreName("kernel_factory", ["kern", "fac"])).toBe(2);
    expect(scoreName("kernel_factory", ["kern", "zz"])).toBeNull();
    // No fuzzy matching: letters must be adjacent.
    expect(scoreName("kernel_factory", ["kf"])).toBeNull();
  });

  it("highlight each term, merging overlaps", () => {
    expect(highlights("a cat and a dog", ["dog", "cat"])).toEqual([[2, 5], [12, 15]]);
    expect(highlights("catalog", ["cat", "catal"])).toEqual([[0, 5]]);
  });
});
