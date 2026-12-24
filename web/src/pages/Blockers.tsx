import { useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { ApiError, rpc, serverInfo } from "../api";
import { answerSelection, BLOCKER_CHOICES, loadSelection, saveSelection } from "../blockerChoices";
import { sendsOnEnter } from "../keys";
import { isCovered, useCovered } from "../cover";
import type { PageProps } from "../App";
import { BlockerBody, BlockerCreator as Creator, BlockerCreatorLink, statusName } from "../components/BlockerBody";
import { BlockerThread } from "../components/BlockerThread";
import { useClosedBlockers } from "../components/ClosedBlockers";
import { carryDraft, ChainView, NEW_THREAD_DRAFT, NewThread, OpenThread, THREADS, threadsName } from "../components/Threads";
import { blocksGoal } from "../components/Goal";
import { PageHeader } from "../components/PageHeader";
import { BlockerOptions } from "../components/BlockerOptions";
import { MicButton } from "../components/Dictation";
import { CcField, useCc } from "../components/CcPicker";
import { go, Link, navigate, paths, useSearch } from "../router";
import { blockerOrderArgs, useBoard, usePrefs, type BlockerSort } from "../store";
import { BlockerChoiceMode, BlockerStatus, Kind, type Blocker, type BlockerMutationResponse, type ListBlockersResponse } from "../types";
import { ago, draftOwnerNow, loadDraft, ownedKey, randomKey, revealDetail, same, saveDraft, storage } from "../util";

/** After a blocker's text changes under the reader, its actions wait this long. */
export const REPLACED_GUARD_MS = 1000;

/**
 * One write per blocker (by root) at a time, kept in this browser for its
 * human until it is settled or dismissed. An unconfirmed write repeats the
 * exact request, its key, version and answer, never an edited one.
 */
export interface Kept {
  root: number;
  /** The version written to. */
  id: number;
  kind: "answer" | "cancel";
  key: string;
  answer?: string;
  selected?: string[];
  /** Who else the answer mail goes to (D138). */
  cc?: string[];
  state: "sending" | "unconfirmed" | "refused";
  error?: string;
  /** The row as it was, to show if the server stops listing it. */
  row: Blocker;
}

function keptKey(owner: string | null): string | null {
  return ownedKey("blocker-writes", "all", owner);
}

export function loadKept(owner: string | null = draftOwnerNow()): Record<number, Kept> {
  const key = keptKey(owner);
  if (key === null) return {};
  try {
    const kept = JSON.parse(storage.get(key) ?? "{}") as Record<number, Kept>;
    // A write cut off mid-flight is unconfirmed: only a repeat can tell.
    for (const k of Object.values(kept)) if (k.state === "sending") k.state = "unconfirmed";
    return kept;
  } catch {
    return {};
  }
}

function storeKept(kept: Record<number, Kept>, owner: string | null) {
  const key = keptKey(owner);
  if (key === null) return;
  if (Object.keys(kept).length === 0) storage.remove(key);
  else storage.set(key, JSON.stringify(kept));
}

/** Where the selection goes when its row leaves: the row now at its place. */
export function nearest(selected: number | null, old: number[], now: number[]): number | null {
  if (now.length === 0) return null;
  if (selected !== null && now.includes(selected)) return selected;
  const at = selected === null ? 0 : Math.max(0, old.indexOf(selected));
  return now[Math.min(at, now.length - 1)];
}

/** The agent whose threads are shown; its id is null until the agents are listed. */
interface Only {
  id: number | null;
  name: string;
}

/** The agent the address asks for (`?agent=`), if it is one of yours. */
function useOnly(): Only | null {
  const { agents, agentsLoaded, me } = useBoard();
  const name = useSearch().get("agent");
  if (!name) return null;
  const agent = agents.find((a) => same(a.name, name) && same(a.owner, me.name));
  return agent ? { id: agent.id, name: agent.name } : agentsLoaded ? null : { id: null, name };
}

const isFrom = (only: Only | null, who: { id: number; name: string; kind?: number } | null | undefined) =>
  !only || (!!who && (who.kind ?? Kind.Agent) === Kind.Agent && (only.id === null ? same(who.name, only.name) : who.id === only.id));

/**
 * One agent's open blockers, asked for only when the queue has more than its
 * first page, which may leave some out; null otherwise and until they arrive.
 */
function useOpenOf(only: Only | null): ListBlockersResponse | null {
  const { blockers, has } = useBoard();
  const [prefs] = usePrefs();
  const sort = has("blockers-order.v1") ? prefs.blockerSort : "oldest";
  const agent = blockers?.has_more && only?.id != null ? only.name : null;
  const [got, setGot] = useState<{ agent: string; page: ListBlockersResponse } | null>(null);
  useEffect(() => {
    if (!agent) return;
    let live = true;
    rpc<ListBlockersResponse>("list_blockers", { agent, limit: 50, ...blockerOrderArgs(sort) })
      .then((page) => live && setGot({ agent, page }))
      // The queue's first page still shows; its next listing asks again.
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [agent, sort, blockers]);
  return agent && got?.agent === agent ? got.page : null;
}

/** Whose threads to show, kept in the address so that a link can choose it. */
function AgentFilter({ only }: { only: Only | null }) {
  const { agents, createdBlockers, me } = useBoard();
  const mine = agents
    .filter((a) => same(a.owner, me.name))
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  return (
    <select
      className="input blocker-agent"
      aria-label="Show threads of"
      value={only?.name ?? ""}
      onChange={(e) => go(e.target.value ? paths.blockersOf(e.target.value) : paths.blockers, true)}
    >
      <option value="">All agents</option>
      {only && !mine.some((a) => a.name === only.name) && <option value={only.name}>{only.name}</option>}
      {mine.map((a) => {
        const open = a.id === null ? 0 : (createdBlockers?.get(a.id) ?? 0);
        return <option key={a.name} value={a.name}>{a.name}{open > 0 && ` (${open})`}</option>;
      })}
    </select>
  );
}

export function BlockersPage({ openNav }: PageProps) {
  const board = useBoard();
  const unsupported = board.info !== null && !board.has("blockers-mine.v1");
  const name = threadsName(board.has);
  // The thread shown, by its id: one a link asked for, or that waits for its agent.
  // It belongs to the filter it was chosen under: another one drops it.
  const only = useOnly();
  const filter = only?.name.toLowerCase() ?? "";
  const [shown, setShown] = useState<{ id: number | null; filter: string }>(
    () => ({ id: Number(new URLSearchParams(location.search).get("thread")) || null, filter }),
  );
  useEffect(() => setShown((s) => (s.filter === filter ? s : { id: null, filter })), [filter]);
  const thread = shown.filter === filter ? shown.id : null;
  const setThread = useCallback((id: number | null) => setShown({ id, filter }), [filter]);
  const open = !only ? (board.blockers?.active_count ?? 0)
    : only.id === null ? 0 : (board.createdBlockers?.get(only.id) ?? 0);
  const canWrite = !unsupported && board.has(THREADS);
  // Text left unsent last time is shown again.
  const [writing, setWriting] = useState(() => !!loadDraft(NEW_THREAD_DRAFT));
  return <>
    <PageHeader
      title={name}
      sub={`${open} open`}
      afterSub={!unsupported && <>
        <AgentFilter only={only} />
        {board.has("blockers-order.v1") && <SortControl />}
      </>}
      openNav={openNav}
    >
      {canWrite && (
        <button className="btn primary small" aria-expanded={writing} onClick={() => setWriting(!writing)}>
          {writing ? "Close" : "New"}
        </button>
      )}
    </PageHeader>
    {canWrite && writing && (
      <NewThread
        suggested={only?.name}
        onOpened={(id, agent) => {
          // One with another agent would be missing from the filtered list.
          const stays = !only || same(only.name, agent);
          setShown({ id, filter: stays ? filter : "" });
          if (!stays) go(paths.blockers, true);
          setWriting(false);
        }}
      />
    )}
    {unsupported
      ? <div className="page"><div className="notice warning">The blockers queue needs a newer server (blockers-mine.v1).</div></div>
      : <section className="blocker-mode" aria-label={name}><Queue only={only} thread={thread} setThread={setThread} /></section>}
  </>;
}

/** One blocker, as the launcher's search finds it: its current version, read only. */
export function BlockerPage({ id, openNav }: { id: number } & PageProps) {
  const [b, setB] = useState<Blocker | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    rpc<{ current: Blocker | null }>("get_blocker", { id, limit: 1 })
      .then((r) => live && setB(r.current))
      .catch((e) => live && setError(e instanceof Error ? e.message : String(e)));
    return () => {
      live = false;
    };
  }, [id]);
  const board = useBoard();
  const open = b?.status === BlockerStatus.Open;
  return <>
    <PageHeader title={`Blocker #${b?.id ?? id}`} sub={b ? (open ? "open" : undefined) : undefined} openNav={openNav}>
      {open && b.can_answer && <Link to={paths.blockerInQueue(b.root_id)} className="btn small primary">{b.informational ? "Open in Threads" : "Answer in the queue"}</Link>}
      <Link to={paths.blockers} className="btn small">All {threadsName(board.has).toLowerCase()}</Link>
    </PageHeader>
    <div className="page">
      {error && <div className="notice error" role="alert">{error}</div>}
      {!b && !error && <div className="empty">Loading…</div>}
      {b && (open ? <><BlockerThread key={b.id} b={b} /><BlockerBody b={b} /></> : <ChainView b={b} onSent={(id) => navigate(paths.thread(id))} />)}
    </div>
  </>;
}

const SORTS: [BlockerSort, string, string][] = [
  ["oldest", "Oldest", "Oldest first; a rewritten blocker keeps its place"],
  ["newest", "Newest", "Newest first; a rewritten blocker keeps its place"],
  ["updated", "Updated", "Most recently written or rewritten first"],
];

/** The open queue's order, shown in the page header beside the open count. */
function SortControl() {
  const [prefs, setPrefs] = usePrefs();
  return (
    <div className="blocker-sort">
      <span className="faint">Sort</span>
      <div className="segmented" role="group" aria-label="Sort open blockers">
        {SORTS.map(([sort, label, title]) => (
          <button
            key={sort}
            className={prefs.blockerSort === sort ? "on" : ""}
            aria-pressed={prefs.blockerSort === sort}
            title={title}
            onClick={() => setPrefs({ blockerSort: sort })}
          >
            {label}
          </button>
        ))}
      </div>
    </div>
  );
}

/** Open blockers to answer, then the most recently closed, read only; of one agent with `only`. */
function Queue({ only, thread, setThread }: { only: Only | null; thread: number | null; setThread: (id: number | null) => void }) {
  const board = useBoard();
  // The human this page is for; a write ends as theirs even if another
  // human has signed in by the time it does.
  const [owner] = useState(draftOwnerNow);
  const [kept, setKept] = useState<Record<number, Kept>>(() => loadKept(owner));
  // Set on every mount, as StrictMode mounts twice in development.
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const stillTheirs = () => mounted.current && draftOwnerNow() === owner;
  const [selected, setSelected] = useState<number | null>(null);
  // The chain a link asked for (`?root=`), until the first listing settles it.
  const wanted = useRef(Number(new URLSearchParams(location.search).get("root")) || null);
  // A successful write closes this version immediately. Older list responses
  // must not show it again, but a new version in the same chain can reopen it.
  const [closedIds, setClosedIds] = useState<Set<number>>(() => new Set());
  const [done, setDone] = useState<string | null>(null);
  const [guardUntil, setGuardUntil] = useState(0);
  const [, tick] = useState(0);

  // Kept writes change for this page's human only: shown if the page is
  // still theirs, and stored under their name either way.
  const update = useCallback(
    (f: (k: Record<number, Kept>) => Record<number, Kept>) => {
      if (mounted.current && draftOwnerNow() === owner) {
        setKept((old) => {
          const next = f(old);
          storeKept(next, owner);
          return next;
        });
      } else {
        storeKept(f(loadKept(owner)), owner);
      }
    },
    [owner],
  );

  // The server's rows, then rows it no longer lists that hold a write's
  // outcome, until dismissed.
  const openOf = useOpenOf(only);
  const open = openOf ?? board.blockers;
  const inScope = (open?.blockers ?? []).filter((b) => isFrom(only, b.creator));
  // Another agent's blocker stays while it holds a write's outcome: it is
  // still open, so a refused answer can be corrected.
  const others = (board.blockers?.blockers ?? []).filter(
    (b) => kept[b.root_id] && !inScope.some((o) => o.root_id === b.root_id),
  );
  const listed = [...inScope, ...others].filter((b) => !closedIds.has(b.id));
  const listedRoots = new Set(listed.map((b) => b.root_id));
  const held = Object.values(kept)
    .filter((k) => !listedRoots.has(k.root))
    .map((k) => k.row);
  const rows = [...listed, ...held];
  const roots = rows.map((b) => b.root_id);
  // A version that closes leaves the open listing, so a change there may add
  // to the closed one.
  const [prefs] = usePrefs();
  const closed = useClosedBlockers(
    // Not before a filter's agent is known to exist.
    prefs.showClosedBlockers && board.has("blockers-closed-order.v1") && board.blockers !== null && only?.id !== null,
    `${board.blockers?.active_count}:${listed.map((b) => b.id).join(",")}`,
    only?.name,
  );
  // Threads whose agent has the turn; one with an earlier reply is in the
  // closed listing too, but shows here.
  const threads = (board.threads ?? []).filter((t) => isFrom(only, t.agent));
  const waiting = new Set((board.threads ?? []).map((t) => t.id));
  const closedRows = (closed.rows ?? []).filter(
    (b) => isFrom(only, b.creator) && !roots.includes(b.root_id) && !(b.thread_id && waiting.has(b.thread_id)),
  );
  // A closed thread the human chose to read; choosing an open one clears it.
  const [reading, setReading] = useState<number | null>(null);
  // An informational reply being read: reading it closed it, so it left the
  // open rows, and it stays in view until something else is chosen.
  const [informed, setInformed] = useState<Blocker | null>(null);
  // The version the human chose to read, so it needs no other sign of them.
  const [picked, setPicked] = useState<number | null>(null);
  // What went wrong with reading or writing in a thread.
  const [problem, setProblem] = useState<string | null>(null);
  // Another filter starts over: what was being read may not be in it.
  const filter = only?.name.toLowerCase() ?? "";
  const filtered = useRef(filter);
  useEffect(() => {
    if (filtered.current === filter) return;
    filtered.current = filter;
    setReading(null);
    setInformed(null);
    setPicked(null);
    setProblem(null);
    setDone(null);
  }, [filter]);
  const read = reading === null ? null
    : informed?.root_id === reading ? informed
    : (closedRows.find((b) => b.root_id === reading) ?? null);
  // A closed or waiting thread being read that gets a new open version opens there.
  const answered = thread === null ? null : (rows.find((b) => b.thread_id === thread)?.root_id ?? null);
  const reopened = answered ?? (reading !== null && roots.includes(reading) ? reading : null);
  useEffect(() => {
    if (reopened === null) return;
    setReading(null);
    setThread(null);
  }, [reopened, setThread]);
  // The open blocker's card stays mounted under a closed one, keeping its draft.
  const following = thread !== null && answered === null ? thread : null;

  const order = useRef<number[]>([]);
  const asked = wanted.current !== null && roots.includes(wanted.current) ? wanted.current : null;
  const target = asked ?? reopened ?? nearest(selected, order.current, roots);
  const chosen = rows.find((b) => b.root_id === target) ?? null;
  // An informational reply is only read; the rest is answered.
  const news = chosen?.informational ? chosen : null;
  const current = news ? null : chosen;
  const active = !read && !news && following === null;
  const covered = useCovered();
  const [visible, setVisible] = useState(document.visibilityState === "visible");
  useEffect(() => {
    const onVisibility = () => setVisible(document.visibilityState === "visible");
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);
  const showsNews = !read && following === null && visible && !covered ? news : null;
  // Being on an open page is no sign that someone saw it: it counts as read
  // once chosen, or at the first key, click or scroll while it is shown.
  useEffect(() => {
    if (!showsNews) return;
    const { id, root_id } = showsNews;
    const read = (e?: Event) => {
      // Choosing an agent passes over others' replies.
      if (e?.target instanceof Element && e.target.closest(".blocker-agent")) return;
      setPicked(null);
      setProblem(null);
      setInformed(showsNews);
      setReading(root_id);
      setClosedIds((ids) => new Set(ids).add(id));
      rpc("read_blocker", { id })
        .then(() => mounted.current && board.refreshBlockers())
        .catch((e) => {
          if (!mounted.current) return;
          setClosedIds((ids) => new Set([...ids].filter((i) => i !== id)));
          setProblem(`Could not mark #${id} read: ${e instanceof Error ? e.message : e}`);
        });
    };
    if (picked === id || asked === root_id) return read();
    const onKey = (e: KeyboardEvent) => {
      // Alone they may only be leaving the window, as in Alt-Tab.
      if (!["Alt", "Control", "Meta", "Shift"].includes(e.key)) read(e);
    };
    // Not `scroll`, which the page's own scrolling fires too. Captured, so
    // that it is read before a click on another row replaces it.
    document.addEventListener("keydown", onKey, true);
    for (const type of ["click", "wheel", "touchmove"]) document.addEventListener(type, read, { capture: true, passive: true });
    return () => {
      document.removeEventListener("keydown", onKey, true);
      for (const type of ["click", "wheel", "touchmove"]) document.removeEventListener(type, read, true);
    };
    // Once per version, whatever else changes.
  }, [showsNews?.id, picked]);
  const answerInput = useRef<HTMLTextAreaElement>(null);
  const detail = useRef<HTMLDivElement>(null);
  // Only a copy scrolls the box into view: the copied command's output is
  // pasted there next.
  const focusAnswer = useCallback(
    (scroll = false) => {
      if (!active || isCovered()) return;
      const input = answerInput.current;
      if (input && !input.readOnly && !input.disabled) input.focus({ preventScroll: !scroll });
    },
    [active],
  );
  const focusAfterCopy = useCallback(() => focusAnswer(true), [focusAnswer]);
  useEffect(() => {
    // Still choosing an agent with the keyboard, perhaps.
    if (!(document.activeElement instanceof HTMLSelectElement)) focusAnswer();
  }, [target, focusAnswer]);
  useEffect(() => {
    order.current = roots;
    if (board.blockers) wanted.current = null;
    if (target !== selected) setSelected(target);
  });

  // A replaced or reworded blocker holds its actions briefly.
  const seen = useRef<{ root: number; id: number; body: string } | null>(null);
  useEffect(() => {
    if (!current) return;
    const was = seen.current;
    seen.current = { root: current.root_id, id: current.id, body: current.body };
    if (was && was.root === current.root_id && (was.id !== current.id || was.body !== current.body)) {
      setGuardUntil(Date.now() + REPLACED_GUARD_MS);
      setDone("Blocker updated.");
      const t = window.setTimeout(() => tick((n) => n + 1), REPLACED_GUARD_MS);
      return () => window.clearTimeout(t);
    }
  }, [current]);
  const guarded = Date.now() < guardUntil;

  const write = async (b: Blocker, kind: Kept["kind"], answer?: string, selected: string[] = [], cc: string[] = []) => {
    const prior = kept[b.root_id];
    // A repeat is the very request that went unconfirmed.
    const op: Kept =
      prior && prior.state === "unconfirmed"
        ? { ...prior, state: "sending", error: undefined }
        : { root: b.root_id, id: b.id, kind, key: randomKey(), answer, selected: [...selected], cc: [...cc], state: "sending", row: b };
    update((k) => ({ ...k, [b.root_id]: op }));
    setDone(null);
    let submitted = false;
    try {
      if (op.kind === "answer" && op.selected?.length) {
        // A tab can outlive its server version. Check the current server,
        // not the capability snapshot held by the page, before sending IDs.
        const info = await serverInfo();
        if (!info?.capabilities?.includes(BLOCKER_CHOICES)) {
          throw new ApiError("This server cannot accept option selections right now. This attempt did not send an answer.", 409);
        }
        if (!stillTheirs()) throw new ApiError("Sign-in changed before this answer could be sent.", 409);
      }
      submitted = true;
      const r =
        op.kind === "answer"
          ? await rpc<BlockerMutationResponse>("answer_blocker", {
              id: op.id, answer: op.answer, request_key: op.key,
              ...(op.selected?.length ? { selected: op.selected } : {}),
              ...(op.cc?.length ? { cc: op.cc } : {}),
            })
          : await rpc<BlockerMutationResponse>("cancel_blocker", { id: op.id, request_key: op.key });
      update((k) => {
        const next = { ...k };
        delete next[op.root];
        return next;
      });
      if (op.kind === "answer") {
        saveDraft(`blocker:${op.root}`, "", owner);
        saveSelection(op.id, [], owner);
      }
      if (!stillTheirs()) return;
      setClosedIds((ids) => new Set(ids).add(op.id));
      setDone(`${op.kind === "answer" ? "Answered" : "Cancelled"} #${r.blocker?.id ?? op.id}.`);
      board.refreshBlockers();
    } catch (e) {
      const err = e as { status?: number; message?: string };
      const state = !submitted
        ? prior?.state === "unconfirmed" ? "unconfirmed" : "refused"
        : !err.status || err.status >= 500 || err.status === 429 ? "unconfirmed" : "refused";
      update((k) => ({ ...k, [op.root]: { ...op, state, error: err.message } }));
    }
  };

  const dismiss = (root: number) => {
    update((k) => {
      const next = { ...k };
      delete next[root];
      return next;
    });
    if (!listedRoots.has(root)) {
      saveDraft(`blocker:${root}`, "", owner);
      if (kept[root]) saveSelection(kept[root].id, [], owner);
    }
  };

  return (
        <div className="blockers">
          <div className="blocker-list">
            <div className="blocker-list-title">Open</div>
            {rows.length === 0 && (
              <div className="empty">{board.blockers ? only ? `Nothing open from ${only.name}.` : board.has(THREADS) ? "Nothing open." : "No open blockers." : board.blockersError ?? "Loading…"}</div>
            )}
            {rows.map((b) => (
              <div
                key={b.root_id}
                className={`blocker-row open${!read && following === null && chosen?.root_id === b.root_id ? " sel" : ""}`}
                onClick={() => {
                  // Shown already, so this click has just marked it read.
                  if (b.id === showsNews?.id) return revealDetail(detail.current);
                  setReading(null);
                  setThread(null);
                  setSelected(b.root_id);
                  setPicked(b.id);
                  setProblem(null);
                  setDone(null);
                  revealDetail(detail.current);
                  if (b.root_id === target) focusAnswer();
                }}
              >
                <div className="meta">
                  #{b.id} · <Creator b={b} /> · {ago(b.created_at)}
                  {b.informational && <span className="blocker-status">For information</span>}
                  {!listedRoots.has(b.root_id) && <span className="faint"> · no longer open</span>}
                </div>
                <div className="preview">{b.body.split("\n")[0].replace(/[*_`#>]/g, "")}</div>
              </div>
            ))}
            {open?.has_more && <div className="blocker-row faint">More beyond the first 50…</div>}
            {threads.length > 0 && <div className="blocker-list-title">Waiting for an agent</div>}
            {threads.map((t) => {
              const answer = t.current?.outcome;
              const last = t.current?.follow_ups?.at(-1)
                ?? (answer?.answer ? { body: answer.answer, created_at: answer.created_at } : t.opening.at(-1));
              return (
                <button type="button" key={`t${t.id}`}
                  className={`blocker-row closed${following === t.id ? " sel" : ""}`}
                  aria-pressed={following === t.id}
                  onClick={() => {
                    setReading(null);
                    setProblem(null);
                    setThread(t.id);
                    revealDetail(detail.current);
                  }}>
                  <div className="meta">
                    <span className="agent">{t.agent?.name}</span> · {ago(last?.created_at ?? t.created_at)}
                    <span className="blocker-status">Waiting</span>
                  </div>
                  <div className="preview">{last?.body.split("\n")[0].replace(/[*_`#>]/g, "")}</div>
                </button>
              );
            })}
            <div className="blocker-closed">
            {(closedRows.length > 0 || closed.error) && <div className="blocker-list-title">Recently closed</div>}
            {closed.error && (
              <div className="notice error" role="alert">
                Could not load closed blockers: {closed.error}{" "}
                <button className="btn small" onClick={closed.retry}>Retry</button>
              </div>
            )}
            {closedRows.map((b) => (
              <button type="button" key={b.root_id}
                className={`blocker-row closed${read?.root_id === b.root_id ? " sel" : ""}`}
                aria-pressed={read?.root_id === b.root_id}
                onClick={() => {
                  setThread(null);
                  setInformed(null);
                  setProblem(null);
                  setReading(b.root_id);
                  revealDetail(detail.current);
                }}>
                <div className="meta">
                  #{b.id} · <Creator b={b} /> · {ago(b.outcome?.created_at ?? b.created_at)}
                  <span className={`blocker-status ${statusName(b.status).toLowerCase()}`}>{statusName(b.status)}</span>
                </div>
                <div className="preview">{b.body.split("\n")[0].replace(/[*_`#>]/g, "")}</div>
              </button>
            ))}
            </div>
          </div>
          <div className="blocker-detail" ref={detail}>
            {following !== null
              ? <OpenThread key={`t${following}`} id={following} onSent={setThread} onRefused={setProblem} />
              : (read ?? news) && <ChainView key={(read ?? news)!.id} b={(read ?? news)!} onRefused={setProblem} onSent={(id) => {
                setReading(null);
                setThread(id);
              }} />}
            {!active && problem && <div className="notice error" role="alert">{problem}</div>}
            <div hidden={!active}>
            {done && <div className="notice info">{done}</div>}
            {current ? (
              <BlockerCard
                key={current.id}
                answerInput={answerInput}
                onCopied={focusAfterCopy}
                b={current}
                held={!listedRoots.has(current.root_id)}
                kept={kept[current.root_id]}
                guarded={guarded || !active}
                onWrite={write}
                onDismiss={dismiss}
              />
            ) : (
              <div className="empty">{only ? `Nothing from ${only.name} needs you.` : "Nothing needs you."}</div>
            )}
            </div>
          </div>
        </div>
  );
}

function BlockerCard({
  answerInput,
  onCopied,
  b,
  held,
  kept,
  guarded,
  onWrite,
  onDismiss,
}: {
  answerInput: RefObject<HTMLTextAreaElement | null>;
  /** After a code block in the body is copied: focus the answer box. */
  onCopied: () => void;
  b: Blocker;
  /** Listed only for its write's outcome: read only until dismissed. */
  held: boolean;
  kept?: Kept;
  guarded: boolean;
  onWrite: (b: Blocker, kind: Kept["kind"], answer?: string, selected?: string[], cc?: string[]) => void;
  onDismiss: (root: number) => void;
}) {
  const board = useBoard();
  const [owner] = useState(draftOwnerNow);
  const draftKey = `blocker:${b.root_id}`;
  const [answer, setAnswer] = useState(() => {
    carryDraft(b);
    return loadDraft(draftKey, owner);
  });
  const [selection, setSelection] = useState(() => loadSelection(b.id, owner));
  useEffect(() => saveDraft(draftKey, answer, owner), [draftKey, answer, owner]);
  useEffect(() => saveSelection(b.id, selection, owner), [b.id, selection, owner]);
  const sending = kept?.state === "sending";
  const unconfirmed = kept?.state === "unconfirmed";
  // While a write is out or unsettled, its answer is the one shown, unchanged.
  const frozen = sending || unconfirmed;
  const shown = frozen && kept?.kind === "answer" ? (kept.answer ?? "") : answer;
  const choices = frozen && kept?.kind === "answer" ? kept.row.choices : b.choices;
  const shownSelection = frozen && kept?.kind === "answer" ? (kept.selected ?? []) : selection;
  const creatorAgent = b.creator?.kind === Kind.Agent ? b.creator : null;
  const agent = creatorAgent && board.agents.find((a) => a.id === creatorAgent.id && same(a.name, creatorAgent.name));
  const live = !!agent;
  // Whether the asking agent's goal waits on this blocker, as its runner last reported.
  const blocking = agent && board.has("agent-goal.v1") ? blocksGoal(agent.goal, b.root_id) : null;
  const open = !held && b.status === BlockerStatus.Open;
  const reason = !b.can_answer
    ? creatorAgent && !live
      ? "The agent that asked is gone, so it cannot be answered."
      : b.goal && creatorAgent
        ? `Only ${creatorAgent.owner ?? "its owner"} can approve ${creatorAgent.name}'s goal.`
        : `Only ${creatorAgent?.name ?? "the creator"}'s owner can answer it.`
    : null;
  const canAnswer = open && b.can_answer && !frozen;
  const supportsChoices = board.has(BLOCKER_CHOICES);
  // Single-choice buttons send themselves. Send remains the note-only path.
  const sendSelection = answerSelection(choices, choices?.mode === BlockerChoiceMode.SelectOne ? [] : selection, answer);
  const canSend = sendSelection !== null && (sendSelection.length === 0 || supportsChoices);
  // D138: `@` in the answer offers people to cc on the answer mail.
  const withCc = board.has("cc.v1");
  const cc = useCc(answerInput, (v) => canAnswer && setAnswer(v));
  const [checking, setChecking] = useState(false);
  const answerWith = async (selected: string[]) => {
    if (!withCc) return onWrite(b, "answer", answer, selected);
    setChecking(true);
    const list = await cc.settle();
    setChecking(false);
    // A cc that could not be checked holds the answer; its chip says why.
    if (list === null) return;
    onWrite(b, "answer", answer, selected, list);
    cc.clear();
  };
  const send = () => {
    if (canAnswer && !guarded && canSend && !checking) void answerWith(sendSelection!);
  };
  const pick = (id: string) => {
    const selected = answerSelection(choices, [id], answer);
    if (canAnswer && !guarded && supportsChoices && selected && !checking) void answerWith(selected);
  };

  return (
    <div>
      <BlockerThread key={b.id} b={b} />
      <BlockerBody b={b} onCopied={onCopied} />
      <div style={{ marginTop: 18 }}>
        {!open && <div className="notice warning">No longer open.</div>}
        {open && reason && <div className="notice info">{reason}</div>}
        {open && agent && blocking === true && (
          <div className="notice warning">
            Blocking <BlockerCreatorLink b={b} />'s goal: answering it lets the goal continue.
            <div className="blocker-blocked-goal" title={agent.goal!.objective}>{agent.goal!.objective}</div>
          </div>
        )}
        {open && agent && blocking === false && (
          <div className="muted" style={{ fontSize: 12, marginBottom: 8 }}>Not blocking a goal.</div>
        )}
        {choices && (
          <>
            <BlockerOptions
              choices={choices}
              selected={shownSelection}
              disabled={!canAnswer || guarded || !supportsChoices}
              onPick={pick}
              onChange={(ids) => canAnswer && !guarded && supportsChoices && setSelection(ids)}
            />
            {!supportsChoices && <div className="notice info">Options are unavailable from this server. You can still write an answer.</div>}
            {frozen && kept?.id !== b.id && <div className="notice info">This selection belongs to the unconfirmed answer to #{kept?.id}.</div>}
            {shownSelection.length > 0 && choices.mode !== BlockerChoiceMode.SelectOne && (
              <button className="btn" disabled={!canAnswer || guarded} onClick={() => setSelection([])}>Clear selection</button>
            )}
          </>
        )}
        {(b.can_answer || shown) && (
          <>
            <div className="muted" style={{ fontSize: 12, marginBottom: 4 }}>
              answer → <BlockerCreatorLink b={b} />
            </div>
            <div className="dictate">
              <textarea
                ref={answerInput}
                className="textarea"
                value={shown}
                readOnly={!canAnswer}
                onChange={(e) => {
                  if (!canAnswer) return;
                  setAnswer(e.target.value);
                  if (withCc) cc.edit(e.target.value, e.target.selectionStart);
                }}
                placeholder="Your answer goes to the agent as mail."
                onBlur={() => cc.close()}
                onKeyDown={(e) => {
                  if (withCc && cc.key(e)) return;
                  if (sendsOnEnter(e.nativeEvent)) {
                    e.preventDefault();
                    send();
                  }
                }}
              />
              <MicButton target={answerInput} value={shown} onChange={(v) => canAnswer && setAnswer(v)} disabled={!canAnswer} />
            </div>
            {withCc && canAnswer && <CcField cc={cc} disabled={checking} />}
            {frozen && kept?.kind === "answer" && !!kept.cc?.length && (
              <div className="faint" style={{ fontSize: 12 }}>cc {kept.cc.join(", ")}</div>
            )}
          </>
        )}
        <div style={{ display: "flex", gap: 8, marginTop: 8, alignItems: "center", flexWrap: "wrap" }}>
          {unconfirmed && (
            <button className="btn primary" disabled={guarded} onClick={() => onWrite(b, kept!.kind)}>
              Retry the same {kept!.kind === "answer" ? "answer" : "cancel"}
            </button>
          )}
          {open && b.can_answer && !unconfirmed && (
            <button className="btn primary" disabled={!canAnswer || guarded || !canSend} onClick={send}>
              Send answer
            </button>
          )}
          {sending && <span className="muted">Sending…</span>}
          {creatorAgent && live && (
            <Link to={paths.agent(creatorAgent.name)} className="btn">
              Discuss with {creatorAgent.name}
            </Link>
          )}
          {open && b.can_cancel && !unconfirmed && (
            <button className="btn danger" disabled={sending || guarded} onClick={() => onWrite(b, "cancel")}>
              Cancel blocker
            </button>
          )}
          {kept && !sending && (
            <button className="btn ghost" onClick={() => onDismiss(b.root_id)}>
              Dismiss
            </button>
          )}
          {open && b.can_answer && !unconfirmed && (
            <span className="faint" style={{ fontSize: 12 }}>
              Enter sends · Shift-Enter new line
            </span>
          )}
        </div>
        {unconfirmed && (
          <div className="notice warning">
            Not confirmed: {kept!.error}. Retrying repeats the same request, which the server applies at most once.
          </div>
        )}
        {kept?.state === "refused" && <div className="notice error">{kept.error}</div>}
      </div>
    </div>
  );
}
