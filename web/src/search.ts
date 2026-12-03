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

/** Where `term` first matches in `text`, or -1. */
export function findTerm(text: string, term: string): number {
  const t = text.toLowerCase();
  const q = term.toLowerCase();
  const word = ALNUM.test(term[0] ?? "");
  for (let at = t.indexOf(q); at >= 0; at = t.indexOf(q, at + 1)) {
    if (!word || startsWord(text, at)) return at;
  }
  return -1;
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
  const t = name.toLowerCase();
  const q = term.toLowerCase();
  const at = t.indexOf(q);
  if (at >= 0) return at === 0 ? (t === q ? 0 : 1) : 2;
  // Each letter continues the previous match or starts a word.
  const fits = (i: number, from: number, joined: boolean): boolean => {
    if (i === q.length) return true;
    for (let j = from; j < t.length; j++) {
      if (t[j] === q[i] && ((joined && j === from) || startsWord(name, j)) && fits(i + 1, j + 1, true)) return true;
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
  const ranges: [number, number][] = [];
  const lower = text.toLowerCase();
  for (const t of ts) {
    const at = anywhere ? lower.indexOf(t.toLowerCase()) : findTerm(text, t);
    if (at >= 0) ranges.push([at, at + t.length]);
  }
  ranges.sort((a, b) => a[0] - b[0]);
  const merged: [number, number][] = [];
  for (const r of ranges) {
    const last = merged.at(-1);
    if (last && r[0] <= last[1]) last[1] = Math.max(last[1], r[1]);
    else merged.push([...r]);
  }
  return merged;
}
