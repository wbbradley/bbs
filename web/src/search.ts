/**
 * The launcher's matching, as the server's message search does it: a query is
 * whitespace-separated terms, and every term must match.
 *
 * In text (messages, statuses, notes), a term starting with a letter or digit
 * must start a word: at the text's start, after a character that is neither,
 * or at a capital that follows lowercase or begins a word after an acronym
 * (the R and B of "PRReviewBot"). One starting otherwise
 * ("#12", ".rs") may occur anywhere. Names (pages, agents, groups) also match a
 * term anywhere, or its letters in order where each continues the previous
 * one or starts a word, so `kf` finds kernel_factory.
 */

export function terms(query: string): string[] {
  return query.split(/\s+/).filter(Boolean);
}

const ALNUM = /[\p{L}\p{N}]/u;
const LOWER = /\p{Ll}/u;
const UPPER = /\p{Lu}/u;

function startsWord(text: string, at: number): boolean {
  if (at === 0) return true;
  const before = text[at - 1];
  const here = text[at] ?? "";
  return (
    !ALNUM.test(before) ||
    (LOWER.test(before) && UPPER.test(here)) ||
    // An acronym's end: the R of "PRReview".
    (UPPER.test(before) && UPPER.test(here) && LOWER.test(text[at + 1] ?? ""))
  );
}

const escape = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/**
 * The first [start, end) where `term` matches `text`, Unicode case-insensitive
 * like the server (so Σ, σ and ς match one another), with indices into the
 * original text; with `wordStart`, a term starting with a letter or digit
 * must start a word. Null when it does not match.
 */
function find(text: string, term: string, wordStart: boolean): [number, number] | null {
  const re = new RegExp(escape(term), "giu");
  const word = wordStart && ALNUM.test(term[0] ?? "");
  for (let m = re.exec(text); m; m = re.exec(text)) {
    if (!word || startsWord(text, m.index)) return [m.index, m.index + m[0].length];
    // Try again one character on: a later match may start a word.
    re.lastIndex = m.index + (text.codePointAt(m.index)! > 0xffff ? 2 : 1);
  }
  return null;
}

/** Where `term` first matches in `text` (see find), or -1. */
export function findTerm(text: string, term: string): number {
  return find(text, term, true)?.[0] ?? -1;
}

/** Whether every term matches `text`. */
export function matchesText(text: string, ts: string[]): boolean {
  return ts.every((t) => findTerm(text, t) >= 0);
}

/**
 * How well one term matches a name: 0 the whole name, 1 its start, 2 anywhere
 * in it, 3 its letters in order from word starts; null when none of these.
 */
function nameTerm(name: string, term: string): number | null {
  const at = find(name, term, false);
  if (at) return at[0] === 0 ? (at[1] === name.length ? 0 : 1) : 2;
  // Each letter continues the previous match or starts a word.
  const letters = [...term].map((c) => new RegExp(`^${escape(c)}$`, "iu"));
  const chars = [...name];
  // Word starts by character, not UTF-16 unit.
  const starts: boolean[] = [];
  for (let i = 0, at = 0; i < chars.length; at += chars[i].length, i++) starts.push(startsWord(name, at));
  const fits = (i: number, from: number, joined: boolean): boolean => {
    if (i === letters.length) return true;
    for (let j = from; j < chars.length; j++) {
      if (letters[i].test(chars[j]) && ((joined && j === from) || starts[j]) && fits(i + 1, j + 1, true)) return true;
    }
    return false;
  };
  return fits(0, 0, false) ? 3 : null;
}

/** A name's worst term score (see nameTerm), or null unless every term matches. */
export function scoreName(name: string, ts: string[]): number | null {
  let worst = 0;
  for (const t of ts) {
    const s = nameTerm(name, t);
    if (s === null) return null;
    worst = Math.max(worst, s);
  }
  return worst;
}

/** The [start, end) ranges where terms match, merged, for highlighting. */
export function highlights(text: string, ts: string[], anywhere = false): [number, number][] {
  const ranges = ts.map((t) => find(text, t, !anywhere)).filter((r) => r !== null);
  ranges.sort((a, b) => a[0] - b[0]);
  const merged: [number, number][] = [];
  for (const r of ranges) {
    const last = merged.at(-1);
    if (last && r[0] <= last[1]) last[1] = Math.max(last[1], r[1]);
    else merged.push([...r]);
  }
  return merged;
}
