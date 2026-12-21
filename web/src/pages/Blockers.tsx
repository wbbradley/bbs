import { useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { ApiError, rpc, serverInfo } from "../api";
import { answerSelection, BLOCKER_CHOICES, loadSelection, saveSelection } from "../blockerChoices";
import { sendsOnEnter } from "../keys";
import { isCovered } from "../cover";
import type { PageProps } from "../App";
import { BlockerBody, BlockerCreator as Creator, BlockerCreatorLink, statusName } from "../components/BlockerBody";
import { BlockerThread } from "../components/BlockerThread";
import { ClosedBlocker, useClosedBlockers } from "../components/ClosedBlockers";
import { blocksGoal } from "../components/Goal";
import { PageHeader } from "../components/PageHeader";
import { BlockerOptions } from "../components/BlockerOptions";
import { MicButton } from "../components/Dictation";
import { CcField, useCc } from "../components/CcPicker";
import { Link, paths } from "../router";
import { useBoard, usePrefs, type BlockerSort } from "../store";
import { BlockerChoiceMode, BlockerStatus, Kind, type Blocker, type BlockerMutationResponse } from "../types";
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

export function BlockersPage({ openNav }: PageProps) {
  const board = useBoard();
  const unsupported = board.info !== null && !board.has("blockers-mine.v1");
  return <>
    <PageHeader
      title="Blockers"
      sub={`${board.blockers?.active_count ?? 0} open`}
      afterSub={!unsupported && board.has("blockers-order.v1") && <SortControl />}
      openNav={openNav}
    />
    {unsupported
      ? <div className="page"><div className="notice warning">The blockers queue needs a newer server (blockers-mine.v1).</div></div>
      : <section className="blocker-mode" aria-label="Blockers"><Queue /></section>}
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
  const open = b?.status === BlockerStatus.Open;
  return <>
    <PageHeader title={`Blocker #${b?.id ?? id}`} sub={b ? (open ? "open" : undefined) : undefined} openNav={openNav}>
      {open && b.can_answer && <Link to={paths.blockerInQueue(b.root_id)} className="btn small primary">Answer in the queue</Link>}
      <Link to={paths.blockers} className="btn small">All blockers</Link>
    </PageHeader>
    <div className="page">
      {error && <div className="notice error" role="alert">{error}</div>}
      {!b && !error && <div className="empty">Loading…</div>}
      {b && (open ? <><BlockerThread key={b.id} b={b} /><BlockerBody b={b} /></> : <ClosedBlocker b={b} />)}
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

/** Open blockers to answer, then the most recently closed, read only. */
function Queue() {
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
  const listed = (board.blockers?.blockers ?? []).filter((b) => !closedIds.has(b.id));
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
    prefs.showClosedBlockers && board.has("blockers-closed-order.v1") && board.blockers !== null,
    `${board.blockers?.active_count}:${listed.map((b) => b.id).join(",")}`,
  );
  const closedRows = (closed.rows ?? []).filter((b) => !roots.includes(b.root_id));
  // A closed thread the human chose to read; choosing an open one clears it.
  const [reading, setReading] = useState<number | null>(null);
  const read = closedRows.find((b) => b.root_id === reading) ?? null;
  // A closed thread being read that gets a new open version opens there.
  const reopened = reading !== null && roots.includes(reading) ? reading : null;
  useEffect(() => {
    if (reopened !== null) setReading(null);
  }, [reopened]);
  // The open blocker's card stays mounted under a closed one, keeping its draft.
  const active = !read;

  const order = useRef<number[]>([]);
  const asked = wanted.current !== null && roots.includes(wanted.current) ? wanted.current : null;
  const target = asked ?? reopened ?? nearest(selected, order.current, roots);
  const current = rows.find((b) => b.root_id === target) ?? null;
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
    focusAnswer();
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
              <div className="empty">{board.blockers ? "No open blockers." : board.blockersError ?? "Loading…"}</div>
            )}
            {rows.map((b) => (
              <div
                key={b.root_id}
                className={`blocker-row open${!read && current?.root_id === b.root_id ? " sel" : ""}`}
                onClick={() => {
                  setReading(null);
                  setSelected(b.root_id);
                  setDone(null);
                  revealDetail(detail.current);
                  if (b.root_id === target) focusAnswer();
                }}
              >
                <div className="meta">
                  #{b.id} · <Creator b={b} /> · {ago(b.created_at)}
                  {!listedRoots.has(b.root_id) && <span className="faint"> · no longer open</span>}
                </div>
                <div className="preview">{b.body.split("\n")[0].replace(/[*_`#>]/g, "")}</div>
              </div>
            ))}
            {board.blockers?.has_more && <div className="blocker-row faint">More beyond the first 50…</div>}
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
            {read && <ClosedBlocker key={read.id} b={read} />}
            <div hidden={!!read}>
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
              <div className="empty">Nothing needs you.</div>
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
  const [answer, setAnswer] = useState(() => loadDraft(draftKey, owner));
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
