import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { rpc } from "../api";
import { Markdown } from "../Markdown";
import { BlockerStatus, type Blocker, type Thread, type ThreadMessage } from "../types";
import { ago, fullTime } from "../util";
import { BlockerMessage, BlockerReply } from "./BlockerBody";
import { Written } from "./Threads";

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
  openings.clear();
}

/** What opened each thread, by its id: settled by the agent's first reply. */
const openings = new Map<number, ThreadMessage[]>();

function useOpening(id: number | null | undefined): ThreadMessage[] {
  const [opening, setOpening] = useState<ThreadMessage[]>(() => (id && openings.get(id)) || []);
  useEffect(() => {
    if (!id || openings.has(id)) return setOpening((id && openings.get(id)) || []);
    let live = true;
    rpc<Thread>("get_thread", { id })
      .then((t) => {
        openings.set(id, t.opening);
        if (openings.size > CACHE_LIMIT) openings.delete(openings.keys().next().value!);
        if (live) setOpening(t.opening);
      })
      // Without it the replies still read.
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [id]);
  return opening;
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
  const opening = useOpening(b.thread_id);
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

  if (b.replaces === null) return opening.length ? <section className="blocker-thread" aria-label="How this thread began"><Written messages={opening} /></section> : null;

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
      {earlier && !earlier.next && <Written messages={opening} />}
      {earlier?.versions.map((v) => <Version key={v.id} v={v} />)}
      <div ref={latest} className="blocker-thread-latest">Latest</div>
    </section>
  );
}

function Version({ v }: { v: Blocker }) {
  const when = <span title={fullTime(v.created_at)}>{ago(v.created_at)}</span>;
  // A rewrite before anyone answered: the text the human may never have read.
  if (v.status === BlockerStatus.Superseded && !v.informational && !v.follow_ups?.length) {
    return (
      <details className="blocker-thread-item edited">
        <summary className="muted">#{v.id} · edited · {when}</summary>
        <Markdown text={v.body} />
      </details>
    );
  }
  return (
    <div className="blocker-thread-item">
      <BlockerMessage b={v}><Markdown text={v.body} /></BlockerMessage>
      {(v.status === BlockerStatus.Answered || v.status === BlockerStatus.Cancelled) && <BlockerReply v={v} />}
      <Written messages={v.follow_ups} />
    </div>
  );
}
