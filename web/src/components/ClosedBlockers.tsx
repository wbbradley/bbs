import { useCallback, useEffect, useRef, useState } from "react";
import { rpc } from "../api";
import { BlockerStatus, type Blocker, type ListBlockersResponse } from "../types";
import { BlockerBody, BlockerReply } from "./BlockerBody";
import { BlockerThread } from "./BlockerThread";

/** Closed threads listed below the open ones, most recently closed first. */
export const CLOSED_LIMIT = 50;

/**
 * The most recently closed blockers in the open queue's scope, loaded again
 * whenever `key` changes (the open queue's versions and count: one that closes
 * leaves it) or on `retry`. Null until the first load, or when `enabled` is false.
 */
export function useClosedBlockers(enabled: boolean, key: string): {
  rows: Blocker[] | null; error: string | null; retry: () => void;
} {
  const [rows, setRows] = useState<Blocker[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const generation = useRef(0);
  useEffect(() => {
    if (!enabled) return;
    const request = ++generation.current;
    rpc<ListBlockersResponse>("list_blockers", { mine: true, closed_only: true, limit: CLOSED_LIMIT })
      .then((page) => {
        if (request !== generation.current) return;
        setRows(page.blockers.filter((b) => b.status !== BlockerStatus.Open));
        setError(null);
      })
      .catch((e) => request === generation.current && setError(e instanceof Error ? e.message : String(e)));
    return () => { generation.current++; };
  }, [enabled, key, attempt]);
  const retry = useCallback(() => setAttempt((n) => n + 1), []);
  return { rows: enabled ? rows : null, error: enabled ? error : null, retry };
}

/** A closed blocker and its outcome, as a thread; read only. */
export function ClosedBlocker({ b }: { b: Blocker }) {
  return <>
    <BlockerThread key={b.id} b={b} />
    <BlockerBody b={b} />
    <BlockerReply v={b} label="Blocker outcome" />
  </>;
}
