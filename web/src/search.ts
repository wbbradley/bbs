/**
 * The launcher's matching, as the server's message search does it: a query is
 * whitespace-separated terms, and every term must occur somewhere in the text,
 * Unicode case-insensitive.
 */

export function terms(query: string): string[] {
  return query.split(/\s+/).filter(Boolean);
}

const escape = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/**
 * The first [start, end) where `term` occurs in `text`, case-insensitive like
 * the server (so Σ, σ and ς match one another), with indices into the
 * original text; null when it does not occur.
 */
function find(text: string, term: string): [number, number] | null {
  const m = new RegExp(escape(term), "iu").exec(text);
  return m ? [m.index, m.index + m[0].length] : null;
}

/** Where `term` first occurs in `text`, or -1. */
export function findTerm(text: string, term: string): number {
  return find(text, term)?.[0] ?? -1;
}

/** Whether every term occurs in `text`. */
export function matchesText(text: string, ts: string[]): boolean {
  return ts.every((t) => find(text, t) !== null);
}

/**
 * How well every term matches a name, by its worst term: 0 the whole name,
 * 1 its start, 2 elsewhere in it; null unless every term occurs.
 */
export function scoreName(name: string, ts: string[]): number | null {
  let worst = 0;
  for (const t of ts) {
    const at = find(name, t);
    if (!at) return null;
    worst = Math.max(worst, at[0] > 0 ? 2 : at[1] < name.length ? 1 : 0);
  }
  return worst;
}

/** The [start, end) ranges where terms occur, merged, for highlighting. */
export function highlights(text: string, ts: string[]): [number, number][] {
  const ranges = ts.map((t) => find(text, t)).filter((r) => r !== null);
  ranges.sort((a, b) => a[0] - b[0]);
  const merged: [number, number][] = [];
  for (const r of ranges) {
    const last = merged.at(-1);
    if (last && r[0] <= last[1]) last[1] = Math.max(last[1], r[1]);
    else merged.push([...r]);
  }
  return merged;
}
