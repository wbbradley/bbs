import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { rpc } from "../api";
import { Markdown } from "../Markdown";
import { BlockerStatus, Kind, type Blocker } from "../types";
import { ago, fullTime } from "../util";
import { BlockerCreator, statusName } from "./BlockerBody";

const PAGE = 20;
/** Versions shown before the current one are closed, so never change: kept per tab. */
const CACHE_LIMIT = 200;

interface Earlier {
  /** Oldest first. */
  versions: Blocker[];
  /** Cursor for versions older than these, if any. */
  next: number | null;
}

const cache = new Map<number, Earlier>();

function remember(id: number, earlier: Earlier) {
  cache.delete(id);
  cache.set(id, earlier);
  if (cache.size > CACHE_LIMIT) cache.delete(cache.keys().next().value!);
}

/** Test hook: forget every cached thread. */
export function clearBlockerThreads() {
  cache.clear();
}

async function load(id: number, before: number): Promise<Earlier> {
  const r = await rpc<{ history: Blocker[]; has_more: boolean; next_before_id?: number | null }>(
    "get_blocker", { id, before_id: before, limit: PAGE },
  );
  return { versions: [...r.history].reverse(), next: r.has_more ? (r.next_before_id ?? null) : null };
}

/**
 * The versions before `b` in its chain, oldest first, as a conversation:
 * each question with the human's answer, and rewrites nobody answered folded
 * away as edits. Nothing for a chain of one. When the earlier versions first
 * appear, the view scrolls to the current one, so it is what the reader sees.
 */
export function BlockerThread({ b }: { b: Blocker }) {
  const [earlier, setEarlier] = useState<Earlier | null>(() => cache.get(b.id) ?? null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const latest = useRef<HTMLDivElement>(null);
  const scrolled = useRef(false);

  useEffect(() => {
    setEarlier(cache.get(b.id) ?? null);
    setError(null);
    if (b.replaces === null || cache.has(b.id)) return;
    let live = true;
    load(b.id, b.id)
      .then((e) => {
        remember(b.id, e);
        if (live) setEarlier(e);
      })
      .catch((e) => live && setError(e instanceof Error ? e.message : String(e)));
    return () => {
      live = false;
    };
  }, [b.id, b.replaces]);

  // Once per version: later pages of older versions keep the reader's place.
  useLayoutEffect(() => {
    if (scrolled.current || !earlier?.versions.length) return;
    scrolled.current = true;
    latest.current?.scrollIntoView?.({ block: "start" });
  }, [earlier]);

  if (b.replaces === null) return null;

  const more = async () => {
    if (!earlier?.next) return;
    setBusy(true);
    try {
      const older = await load(b.id, earlier.next);
      const next = { versions: [...older.versions, ...earlier.versions], next: older.next };
      remember(b.id, next);
      setEarlier(next);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="blocker-thread" aria-label="Earlier in this blocker">
      {error && <div className="notice error" role="alert">Could not load earlier versions: {error}</div>}
      {!earlier && !error && <div className="faint">Loading earlier versions…</div>}
      {earlier?.next && (
        <button className="btn small" disabled={busy} onClick={more}>{busy ? "Loading…" : "Show earlier"}</button>
      )}
      {earlier?.versions.map((v) => <Version key={v.id} v={v} />)}
      <div ref={latest} className="blocker-thread-latest">Latest</div>
    </section>
  );
}

function Version({ v }: { v: Blocker }) {
  const when = <span title={fullTime(v.created_at)}>{ago(v.created_at)}</span>;
  // A rewrite before anyone answered: the text the human may never have read.
  if (v.status === BlockerStatus.Superseded) {
    return (
      <details className="blocker-thread-item edited">
        <summary className="muted">#{v.id} · edited · {when}</summary>
        <Markdown text={v.body} />
      </details>
    );
  }
  const o = v.outcome;
  return (
    <div className="blocker-thread-item">
      <div className="muted" style={{ fontSize: 12 }}>#{v.id} from <BlockerCreator b={v} />, {when}</div>
      <Markdown text={v.body} />
      <div className="blocker-thread-reply">
        <div className="muted" style={{ fontSize: 12 }}>
          <strong>{statusName(v.status)}</strong>
          {o?.actor && <> by <span className={o.actor.kind === Kind.Agent ? "agent" : "human"}>{o.actor.name}</span></>}
          {o && <> · <span title={fullTime(o.created_at)}>{ago(o.created_at)}</span></>}
        </div>
        {o?.answer && <Markdown text={o.answer} />}
      </div>
    </div>
  );
}
