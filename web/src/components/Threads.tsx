import { useCallback, useEffect, useRef, useState } from "react";
import { rpc } from "../api";
import { Markdown } from "../Markdown";
import { useBoard, type LiveAgent } from "../store";
import { BlockerStatus, type Blocker, type Thread, type ThreadMessage } from "../types";
import { ago, fullTime, loadDraft, randomKey, same, saveDraft } from "../util";
import { BlockerBody, BlockerReply } from "./BlockerBody";
import { BlockerThread } from "./BlockerThread";
import { MicButton } from "./Dictation";
import { Composer } from "./Composer";
import { useFit } from "./useFit";

/** Threads you open yourself, which the agent answers with blockers. */
export const THREADS = "threads.v1";

/** What the blockers page is called: a server with threads keeps both there. */
export const threadsName = (has: (capability: string) => boolean) => (has(THREADS) ? "Threads" : "Blockers");

/** `seen_blocker_id` is the version shown, 0 for none: a newer one refuses the message. */
type Target = { agent: string } | ({ thread_id: number } | { blocker_id: number }) & { seen_blocker_id: number };

/**
 * Writes in a thread and returns its id. The same text sent again after a
 * failure repeats the same request, which the server takes at most once.
 */
export function useSendThread() {
  const { refreshBlockers } = useBoard();
  const last = useRef<{ what: string; key: string } | null>(null);
  return useCallback(
    async (to: Target, body: string): Promise<number> => {
      const what = JSON.stringify([to, body]);
      if (last.current?.what !== what) last.current = { what, key: randomKey() };
      const r = await rpc<{ thread_id: number }>("send_thread", { ...to, body, request_key: last.current.key })
        // Refused for a reply not shown yet: show it.
        .catch((e) => { refreshBlockers(); throw e; });
      last.current = null;
      refreshBlockers();
      return r.thread_id;
    },
    [refreshBlockers],
  );
}

/** Whether you can open a thread with an agent: a live one of yours that reads mail. */
export function reachable(a: LiveAgent | undefined, me: string): boolean {
  return !!a && a.id !== null && !a.send_only && same(a.owner, me);
}

/** The draft of a thread with no reply yet moves to its chain at the first one. */
export function carryDraft(b: Blocker) {
  if (b.thread_id == null) return;
  const from = `thread:${b.thread_id}`;
  const draft = loadDraft(from);
  if (!draft) return;
  if (!loadDraft(`blocker:${b.root_id}`)) saveDraft(`blocker:${b.root_id}`, draft);
  saveDraft(from, "");
}

/** What a human wrote in a thread. */
export function Written({ messages }: { messages: ThreadMessage[] | undefined }) {
  return (
    <>
      {messages?.map((m) => (
        <section key={m.message_id} className="msg card blocker-reply" aria-label="Your message">
          <div className="msg-head">
            <span className="names human">{m.sender?.name ?? "unknown"}</span>
            <span className="when" title={fullTime(m.created_at)}>{ago(m.created_at)}</span>
          </div>
          <div className="msg-body"><Markdown text={m.body} /></div>
        </section>
      ))}
    </>
  );
}

/** Whose turn it is, while it is the agent's; `through` is the last message shown. */
function Waiting({ agent, thread, through }: { agent: string; thread: number; through?: number | null }) {
  const board = useBoard();
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const dismiss = async () => {
    setBusy(true);
    setError(null);
    try {
      await rpc("dismiss_thread", { id: thread, through_message_id: through });
      board.refreshBlockers();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="attention">
      <span>
        {error ? <span className="error-text">{error}</span> : <>Waiting for <span className="agent">{agent}</span></>}
      </span>
      <span className="spacer" />
      <button className="btn small" disabled={busy} onClick={dismiss} title={`Stop waiting. ${agent} isn't told.`}>
        Stop waiting
      </button>
    </div>
  );
}

/** Shows why a message was not sent where a reply arriving can't remove it. */
type Refused = (error: string | null) => void;

function FollowUp({ agent, draftKey, to, onSent, onRefused }: {
  agent: string;
  draftKey: string;
  to: Target;
  onSent: (thread: number) => void;
  onRefused?: Refused;
}) {
  const send = useSendThread();
  return (
    <div className="thread-composer">
      <Composer
        draftKey={draftKey}
        placeholder={`Write to ${agent} in this thread`}
        onSubmit={async (text) => {
          onRefused?.(null);
          let thread: number;
          try {
            thread = await send(to, text);
          } catch (e) {
            if (!onRefused) throw e;
            onRefused(e instanceof Error ? e.message : String(e));
            return false;
          }
          // The composer clears once this returns; the view may change first.
          saveDraft(draftKey, "");
          onSent(thread);
          return true;
        }}
      />
    </div>
  );
}

/**
 * A chain that needs no answer now, read as a conversation: its versions,
 * what was written after each, whose turn it is, and a box to write more.
 */
export function ChainView({ b, onSent, onRefused }: { b: Blocker; onSent: (thread: number) => void; onRefused?: Refused }) {
  const board = useBoard();
  useState(() => carryDraft(b));
  const agent = b.creator?.name ?? "";
  const writable = board.has(THREADS) && reachable(board.agent(agent), board.me.name)
    && board.agent(agent)?.id === b.creator?.id
    && (b.status !== BlockerStatus.Open || !!b.informational);
  return (
    <>
      <BlockerThread key={b.id} b={b} />
      <BlockerBody b={b} />
      {(b.status === BlockerStatus.Answered || b.status === BlockerStatus.Cancelled) && (
        <BlockerReply v={b} label="Blocker outcome" />
      )}
      <Written messages={b.follow_ups} />
      {b.waiting && b.thread_id != null && (
        <Waiting agent={agent} thread={b.thread_id} through={b.follow_ups?.at(-1)?.message_id ?? b.outcome?.message_id} />
      )}
      {writable && (
        <FollowUp agent={agent} draftKey={`blocker:${b.root_id}`} to={{ blocker_id: b.id, seen_blocker_id: b.id }}
          onSent={onSent} onRefused={onRefused} />
      )}
    </>
  );
}

/** A thread by its id, as last listed or fetched; loaded again as threads change. */
export function OpenThread({ id, onSent, onRefused }: { id: number; onSent: (thread: number) => void; onRefused?: Refused }) {
  const board = useBoard();
  const listed = board.threads?.find((t) => t.id === id);
  const [thread, setThread] = useState<Thread | null>(listed ?? null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    rpc<Thread>("get_thread", { id })
      .then((t) => live && (setThread(t), setError(null)))
      .catch((e) => live && setError(e instanceof Error ? e.message : String(e)));
    return () => {
      live = false;
    };
  }, [id, board.blockers, board.threads]);
  if (!thread) return error ? <div className="notice error" role="alert">{error}</div> : <div className="empty">Loading…</div>;
  const agent = thread.agent?.name ?? "";
  return (
    <>
      {error && <div className="notice error" role="alert">{error}</div>}
      {thread.current ? (
        <ChainView key={thread.current.root_id} b={thread.current} onSent={onSent} onRefused={onRefused} />
      ) : (
        <>
          <Written messages={thread.opening} />
          {thread.waiting && <Waiting agent={agent} thread={id} through={thread.opening.at(-1)?.message_id} />}
          {reachable(board.agent(agent), board.me.name) && (
            <FollowUp agent={agent} draftKey={`thread:${id}`} to={{ thread_id: id, seen_blocker_id: 0 }}
              onSent={onSent} onRefused={onRefused} />
          )}
        </>
      )}
    </>
  );
}

/** Text kept in this browser for a thread not opened yet, and its agent. */
export const NEW_THREAD_DRAFT = "thread-new";
const NEW_THREAD_AGENT = "thread-new-agent";

/** Open a thread with one of your agents, at first `suggested`. */
export function NewThread({ suggested, onOpened, onCancel }: {
  suggested?: string;
  onOpened: (thread: number, agent: string) => void;
  /** Told once the text is discarded. */
  onCancel: () => void;
}) {
  const board = useBoard();
  const send = useSendThread();
  const [text, setText] = useState(() => loadDraft(NEW_THREAD_DRAFT));
  const [picked, setPicked] = useState(
    // Text written before keeps its agent, or still needs one chosen.
    () => loadDraft(NEW_THREAD_AGENT) || (loadDraft(NEW_THREAD_DRAFT) ? "" : (suggested ?? "")),
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  useFit(area, text);
  const mine = board.agents
    .filter((a) => reachable(a, board.me.name))
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  const agent = mine.find((a) => same(a.name, picked))?.name ?? "";
  const edit = (value: string) => {
    setText(value);
    saveDraft(NEW_THREAD_DRAFT, value);
    // Kept together: a suggestion may differ when the text is next shown.
    saveDraft(NEW_THREAD_AGENT, value ? agent : "");
  };
  const discard = () => {
    saveDraft(NEW_THREAD_DRAFT, "");
    saveDraft(NEW_THREAD_AGENT, "");
  };
  const start = async () => {
    if (busy || !agent || !text.trim()) return;
    setBusy(true);
    setError(null);
    try {
      const thread = await send({ agent }, text);
      discard();
      onOpened(thread, agent);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  };
  return (
    <div className="later-item later-new thread-new">
      <div className="later-to">
        <span className="faint">to</span>{" "}
        <select
          className="input later-agent"
          aria-label="Agent to start a thread with"
          value={agent}
          disabled={busy}
          onChange={(e) => {
            setPicked(e.target.value);
            saveDraft(NEW_THREAD_AGENT, e.target.value);
          }}
        >
          <option value="">Choose an agent</option>
          {mine.map((a) => <option key={a.id} value={a.name}>{a.name}</option>)}
        </select>
      </div>
      <div className="dictate later-add">
        <textarea
          ref={area}
          className="textarea"
          aria-label="New thread"
          value={text}
          readOnly={busy}
          onChange={(e) => edit(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault();
              start();
            }
          }}
          placeholder="The agent replies here, not in your conversation."
          autoFocus
        />
        <MicButton target={area} value={text} onChange={edit} />
      </div>
      <div className="composer-hint">
        <span className={error ? "error-text" : ""}>{error}</span>
        <span className="spacer" />
        <button className="btn small" disabled={busy} title="Discard this text" onClick={() => (discard(), onCancel())}>
          Cancel
        </button>
        <button className="btn small primary" disabled={busy || !agent || !text.trim()} onClick={start}>
          {busy ? "Sending…" : "Start thread"}
        </button>
      </div>
    </div>
  );
}
