import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { buildActivity, mergeTimeline, type ActivityEntry } from "../activity";
import { rpc, useWatch } from "../api";
import type { PageProps } from "../App";
import { ActivityView, ToolRun } from "../components/ActivityView";
import { AnswerDialog } from "../components/AnswerDialog";
import type { RemoteEntity } from "../components/CcPicker";
import { Composer, type ComposerHandle } from "../components/Composer";
import { EffortControl } from "../components/Effort";
import { GoalDialog, GoalStrip } from "../components/Goal";
import { FocusMark, FocusToggle } from "../components/Focus";
import { MessageView } from "../components/MessageView";
import { LaterDrawer } from "../components/LaterDrawer";
import { DevicesButton } from "../components/Devices";
import { NoteDrawer, type NoteHandle } from "../components/NoteDrawer";
import { PageHeader } from "../components/PageHeader";
import { Timeline } from "../components/Timeline";
import { go, Link, navigate, paths, useSearch } from "../router";
import { isCovered, useCovered } from "../cover";
import { empty, mergeWindow, type Held } from "../merge";
import { SeekNote } from "../components/SeekNote";
import { THREADS, useSendThread } from "../components/Threads";
import { useMessages } from "../useMessages";
import { laterFor, useBoard, usePrefs } from "../store";
import { Control, ContextSource, InputStatus, Kind, type Activity, type SideReport } from "../types";
import { ago, isRemoteName, remoteEntity, remoteLabel, same } from "../util";

const FEED_BACKLOG = 300;
const ACTIVITY_BACKLOG = 200;
const SIDE_POLL_MS = 1500;
/** Unfinished activity shows as running only this long after it arrives. */
const RUNNING_FRESH_MS = 60000;

type Show = "all" | "messages" | "activity";

/**
 * Your conversation with an agent of this board, or with a correspondent on
 * another installation, named by its `id:` address: mail alone, since nothing
 * else of it is known here.
 */
export function Conversation({ agent, openNav }: { agent: string } & PageProps) {
  const board = useBoard();
  const [prefs, setPrefs] = usePrefs();
  const info = board.agent(agent);
  const owned = same(info?.owner, board.me.name);
  const me = board.me.name;
  const remote = isRemoteName(agent);
  const correspondent = remote ? board.remotes.find((r) => r.address === agent) : undefined;
  const name = remote ? remoteLabel(agent) : agent;
  const readable = !remote || board.has("remote-mail.v1");
  const search = useSearch();
  const focusMessage = search.get("m");

  const [activityHeld, setActivityHeld] = useState<Held<Activity>>(empty);
  const [show, setShow] = useState<Show>("all");
  const [following, setFollowing] = useState(true);
  const [noteOpen, setNoteOpen] = useState(false);
  const [laterOpen, setLaterOpen] = useState(false);
  const [answering, setAnswering] = useState(false);
  const [side, setSide] = useState<SideReport | null>(null);
  const [sideError, setSideError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // The goal dialog, for a new goal or for editing the current one.
  const [goalOpen, setGoalOpen] = useState<"new" | "edit" | null>(null);
  const [visible, setVisible] = useState(document.visibilityState === "visible");
  const [, tick] = useState(0);
  const composer = useRef<ComposerHandle>(null);
  const note = useRef<NoteHandle>(null);
  // Closing the note stores a change first, and keeps it open if it cannot.
  const toggleNote = async () => {
    if (!noteOpen) {
      setLaterOpen(false);
      return setNoteOpen(true);
    }
    if (!note.current || (await note.current.requestClose())) setNoteOpen(false);
  };
  // One drawer at a time: the note closes first, and stays if it cannot.
  const toggleLater = async () => {
    if (laterOpen) return setLaterOpen(false);
    if (noteOpen) {
      if (note.current && !(await note.current.requestClose())) return;
      setNoteOpen(false);
    }
    setLaterOpen(true);
  };

  useEffect(() => {
    const onVisibility = () => setVisible(document.visibilityState === "visible");
    document.addEventListener("visibilitychange", onVisibility);
    const t = window.setInterval(() => tick((n) => n + 1), 5000);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.clearInterval(t);
    };
  }, []);

  const seekId = focusMessage !== null && /^\d+$/.test(focusMessage) ? Number(focusMessage) : null;
  const feedReq = useMemo(
    () => (readable ? { with: agent, include_group_deliveries: true } : null),
    [agent, readable],
  );
  const {
    held,
    loaded: feedLoaded,
    state: feed,
    seek,
  } = useMessages(feedReq, FEED_BACKLOG, seekId);
  const messages = held.rows;
  // Activity is merged, never replaced: a reconnect's newest window joins
  // what is held, with a mark where records may be missing between.
  // A reopened stream carries on after the newest record held, so nothing
  // is missed or sent twice.
  const newestActivity = useRef(0);
  newestActivity.current = activityHeld.rows.at(-1)?.id ?? 0;
  const activity = useWatch<{ events: Activity[] }>(
    "activity",
    !remote && board.has("agent-activity.v1") ? { backlog: ACTIVITY_BACKLOG, agent } : null,
    (snap, fresh) => setActivityHeld((h) => mergeWindow(h, snap.events, fresh ? ACTIVITY_BACKLOG : Infinity)),
    () => (newestActivity.current > 0 ? { backlog: ACTIVITY_BACKLOG, agent, after_id: newestActivity.current } : null),
  );
  const records = activityHeld.rows;

  // The owner's side state: questions waiting on them, and context.
  const sideSupported = owned && board.has("agent-interactions.v1");
  useEffect(() => {
    if (!sideSupported) return;
    let stopped = false;
    let timer: number | undefined;
    const poll = async () => {
      try {
        const r = await rpc<SideReport>("side_report", { agent });
        if (stopped) return;
        setSide(r);
        setSideError(null);
      } catch (e) {
        if (stopped) return;
        const err = e as { status?: number; message?: string };
        // A refusal stops asking; a transient failure is retried.
        if (err.status && err.status < 500 && err.status !== 429) {
          setSideError(err.message ?? "side state unavailable");
          return;
        }
      }
      timer = window.setTimeout(poll, SIDE_POLL_MS);
    };
    poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [agent, sideSupported]);

  const entries = useMemo(() => buildActivity(records), [records]);

  // Reading: mail to you is read, and activity seen, once the live view shows
  // it to a reader following the newest, as connect does: not under an
  // overlay, nor while a found message holds the view, nor before a
  // reconnected stream has sent what is new.
  const covered = useCovered();
  const reading = visible && following && !covered && !noteOpen && !laterOpen && seekId === null;
  // What is unread is the server's count, as the sidebar shows, since the
  // unread mail may be older than the messages held here.
  const unread = (remote ? correspondent?.unread_messages : info?.unread) ?? 0;
  const oldestUnread = (remote ? correspondent?.oldest_unread_message : info?.oldestUnread) ?? null;
  // What was unread when last asked to mark it: asked again only for more
  // mail, or other mail, or once reading resumes. So a call that fails, or
  // leaves mail unread, is not repeated by itself.
  const asked = useRef<{ unread: number; oldest: string | null }>({ unread: 0, oldest: null });
  useEffect(() => {
    if (!reading || !feedLoaded || feed.state !== "live") {
      asked.current = { unread: 0, oldest: null };
      return;
    }
    const last = asked.current;
    if (unread === 0 || (unread <= last.unread && oldestUnread === last.oldest)) {
      last.unread = Math.min(last.unread, unread);
      return;
    }
    // Asked again now: an overlay may have opened in this very commit.
    if (isCovered()) return;
    asked.current = { unread, oldest: oldestUnread };
    rpc("mark_read", { from: agent }).catch(() => {});
  }, [reading, feedLoaded, feed.state, unread, oldestUnread, agent]);
  const markedSeen = useRef(0);
  useEffect(() => {
    if (!reading || records.length === 0 || activity.state !== "live") return;
    const newest = records[records.length - 1].id;
    if (newest > markedSeen.current && !isCovered()) {
      markedSeen.current = newest;
      rpc("mark_seen", { agent, through_id: newest }).catch(() => (markedSeen.current = 0));
    }
  }, [reading, records, activity.state, agent]);

  const compact = prefs.compact && !remote;
  const rows = useMemo(() => {
    // Activity places mail where it was delivered even when only messages show.
    const items = mergeTimeline(show === "activity" ? [] : messages, entries, agent).filter(
      (item) => show !== "messages" || item.type === "message",
    );
    const out: { key: string; at: string; node: ReactNode }[] = [];
    let tools: Extract<ActivityEntry, { kind: "tool" }>[] = [];
    const activityGaps = [...activityHeld.gaps].sort((a, b) => a - b);
    const gap = (key: string, at: string, what: string) =>
      out.push({ key, at, node: <div className="gap">⋯ {what} may be missing here</div> });
    const flush = () => {
      if (tools.length === 0) return;
      const run = tools;
      out.push({ key: `t${run[0].id}`, at: run[0].at, node: <ToolRun calls={run} /> });
      tools = [];
    };
    for (const item of items) {
      if (item.type === "message") {
        const m = item.message;
        if (held.gaps.has(m.id) && show !== "activity") {
          flush();
          gap(`g${m.id}`, item.at, "messages");
        }
        const withMe =
          (same(m.from_name, me) && m.from_kind === Kind.Human) || (!m.to_group && same(m.to_name, me));
        // Compact view keeps your mail with the agent and its replies.
        if (compact && !withMe) continue;
        flush();
        out.push({
          key: item.key,
          at: item.at,
          node: (
            <MessageView m={m} me={me} mode={{ kind: "agent", agent }} highlight={focusMessage === String(m.id)} />
          ),
        });
        continue;
      }
      const e = item.entry;
      if (activityGaps.length > 0 && e.id >= activityGaps[0]) {
        while (activityGaps.length > 0 && e.id >= activityGaps[0]) activityGaps.shift();
        flush();
        gap(`ga${e.id}`, item.at, "activity");
      }
      if (e.kind === "tool") {
        if (compact) continue;
        tools.push(e);
        continue;
      }
      if (compact && e.kind === "thought" && prefs.compactHidesThoughts) continue;
      flush();
      out.push({ key: item.key, at: item.at, node: <ActivityView entry={e} /> });
    }
    flush();
    return out;
  }, [messages, entries, show, compact, prefs.compactHidesThoughts, me, agent, focusMessage, held.gaps, activityHeld.gaps]);

  // Writing to a group reaches every member, so a remote address is written
  // to here only once it is known to be none: by the summary, else by its
  // home's directory, else by your word. A stored "group" is checked too, since
  // a stored kind may be out of date.
  const reported = correspondent && correspondent.kind !== "unknown" ? correspondent.kind : null;
  const [checked, setChecked] = useState<{ kind: string } | { failed: string } | null>(null);
  const [writeAnyway, setWriteAnyway] = useState(false);
  const checking = useRef(false);
  const mustCheck = remote && feedLoaded && board.summary.state === "live" && (reported === null || reported === "group");
  useEffect(() => {
    if (!mustCheck || checking.current) return;
    checking.current = true;
    const { namespace, entity_id } = remoteEntity(agent);
    rpc<{ entities: RemoteEntity[] }>("remote_directory", { namespace, entity_id })
      .then(({ entities }) => {
        const kind = entities?.[0]?.kind;
        setChecked(kind && kind !== "unknown" ? { kind } : { failed: `${namespace} doesn't say what it is` });
      })
      .catch((e) => setChecked({ failed: e instanceof Error ? e.message : String(e) }));
  }, [mustCheck, agent]);
  const kind = (checked && "kind" in checked ? checked.kind : null) ?? reported;
  const uncertain = remote && readable && feed.state !== "failed" && kind === null && !writeAnyway;

  const turn = turnState(entries);
  const pendingInput =
    side?.pending_input && side.pending_input.status === InputStatus.Pending ? side.pending_input : null;

  const send = useCallback(
    async (text: string, cc: string[] = []) => {
      setNotice(null);
      // Until then Enter doesn't know whether it starts a thread.
      if (!remote && (!board.agentsLoaded || !board.info)) throw new Error("Still loading. Nothing was sent; try again.");
      if (owned && text.trim() === "/answer") {
        if (pendingInput) setAnswering(true);
        else setNotice(`${agent} has no questions waiting.`);
        return true;
      }
      if (owned && text.trim() === "/context") {
        setNotice(contextLabel(side) ?? "Context not reported.");
        return true;
      }
      await rpc("send", { to: agent, body: text, ...(cc.length > 0 ? { cc } : {}) });
      return true;
    },
    [agent, owned, remote, board.agentsLoaded, board.info, side, pendingInput],
  );

  const cancelTurn = async () => {
    try {
      await rpc("send", {
        to: agent,
        body: "Cancel your running turn (bbs web).",
        control: Control.Cancel,
      });
      setNotice(`Asked ${agent} to cancel its running turn.`);
    } catch (e) {
      setNotice(e instanceof Error ? e.message : String(e));
    }
  };

  const retire = async () => {
    if (!window.confirm(`Retire ${agent}? Its token stops working and it leaves its groups.`)) return;
    try {
      await rpc("retire", { agent });
      board.refreshAgents();
      navigate(paths.agents);
    } catch (e) {
      setNotice(e instanceof Error ? e.message : String(e));
    }
  };

  const noteId = info?.id ?? null;
  const laterCount = noteId === null ? 0 : laterFor(board.later, noteId);

  const later = useCallback(
    async (text: string) => {
      if (noteId === null) return false;
      // Commands run as they do on Enter; only messages are saved.
      if (owned && ["/answer", "/context"].includes(text.trim())) return send(text);
      setNotice(null);
      try {
        await rpc("add_later", { agent_id: noteId, body: text });
      } finally {
        // Listed again whether it worked or not, as the Later drawer does.
        board.syncLater();
      }
      setNotice(`Saved to Later for ${agent}.`);
      return true;
    },
    [agent, noteId, board, owned, send],
  );

  const sendThread = useSendThread();
  const startThread = useCallback(
    async (text: string) => {
      // Commands are never messages, whichever button.
      if (["/answer", "/context"].includes(text.trim())) return send(text);
      setNotice(null);
      await sendThread({ agent }, text);
      setNotice(`Sent in a thread. ${agent} replies on the Threads page.`);
      return true;
    },
    [agent, send, sendThread],
  );

  const context = contextLabel(side);
  const streamTrouble =
    (feed.state === "retrying" || feed.state === "failed")
      ? `messages: ${feed.error}`
      : activity.state === "retrying" || activity.state === "failed"
        ? `activity: ${activity.error}`
        : null;

  return (
    <>
      <PageHeader
        openNav={openNav}
        title={
          <>
            <span className={remote ? "remote" : "agent"}>{name}</span> <FocusMark owner={info?.owner ?? null} since={info?.focused_at ?? null} turnEvent={info?.turn_event} />
          </>
        }
        sub={
          info ? (
            <>
              <span className="human">{info.owner ?? "?"}</span>
              {info.groups.length > 0 && <span className="group"> {info.groups.map((g) => `@${g}`).join(" ")}</span>}
              {info.status && <span> · {info.status}</span>}
            </>
          ) : remote ? (
            `${correspondent ? `${correspondent.display_name}, ` : ""}on another installation`
          ) : board.agentsLoaded ? (
            "not live"
          ) : undefined
        }
        controls={remote ? undefined : (
          <>
            {info && <EffortControl agent={agent} report={info.effort} owned={owned} />}
            <div className="segmented" title="What the timeline shows">
              {(["all", "messages", "activity"] as Show[]).map((s) => (
                <button key={s} className={show === s ? "on" : ""} onClick={() => setShow(s)}>
                  {s === "all" ? "All" : s === "messages" ? "Mail" : "Activity"}
                </button>
              ))}
            </div>
            <button
              className={`btn small${compact ? " primary" : ""}`}
              onClick={() => setPrefs({ compact: !compact })}
              title="Compact view hides tool calls and others' mail"
            >
              Compact
            </button>
            {noteId !== null && board.has("agent-notes.v1") && (
              <button className={`btn small${noteOpen ? " primary" : ""}`} onClick={toggleNote}>
                Note{board.notes.get(noteId)?.body ? " •" : ""}
              </button>
            )}
            {noteId !== null && board.has("later-queue.v1") && (
              <button
                className={`btn small${laterOpen ? " primary" : ""}`}
                onClick={toggleLater}
                title="Messages to send this agent once it's free"
              >
                Later{laterCount > 0 ? ` (${laterCount})` : ""}
              </button>
            )}
            {owned && noteId !== null && <DevicesButton agent={{ id: noteId, name: agent }} />}
            {owned && info && !info.goal && info.goal_reported_at && board.has("agent-goal.v1") && (
              <button className="btn small" onClick={() => setGoalOpen("new")} title="Give the agent a goal to work toward across turns">
                Goal
              </button>
            )}
            {owned && info && board.has("agent-focus.v1") && (
              <FocusToggle agent={agent} since={info.focused_at ?? null} onNotice={setNotice} />
            )}
            {owned && turn.running && (
              <button className="btn small danger" onClick={cancelTurn}>
                Cancel turn
              </button>
            )}
            <span className="spacer" />
            {owned && (
              <button className="btn small ghost danger" onClick={retire} title="Retire this agent">
                Retire
              </button>
            )}
          </>
        )}
      />
      <div className="split">
        <div className="conversation">
          <Timeline
            rows={rows}
            version={rows}
            onFollowing={(f) => {
              setFollowing(f);
              // Back at the newest, a found message lets go of the view.
              if (f && seekId !== null) go(location.pathname, true);
            }}
            scrollTo={seekId !== null ? `msg-${seekId}` : null}
            empty={<div className="empty">
                {feedLoaded ? `No conversation with ${name} yet.` : feed.state === "failed" ? feed.error : "Loading…"}
              </div>}
          />
          {remote && kind === "group" ? (
            <div className="composer">
              <div className="attention">
                <span>
                  <span className="remote">{name}</span> is a group: a post goes to all its members, so it's written on
                  the group's page.
                </span>
                <span className="spacer" />
                <Link to={paths.hubGroup(remoteEntity(agent).namespace, remoteEntity(agent).entity_id)} className="btn small">
                  Open the group
                </Link>
              </div>
            </div>
          ) : (
          <Composer
            ref={composer}
            draftKey={`agent:${agent.toLowerCase()}`}
            placeholder={info?.send_only ? `${agent} is send-only` : `Message ${name}`}
            disabled={remote ? !readable || feed.state === "failed" || uncertain : (!info && board.agentsLoaded) || !!info?.send_only}
            onSubmit={send}
            onThread={owned && info && !info.send_only && board.has(THREADS) ? startThread : undefined}
            onLater={noteId !== null && board.has("later-queue.v1") ? later : undefined}
            cc={board.has("cc.v1")}
            hint={
              notice ??
              (info?.send_only
                ? `${agent} is send-only: nothing reads its mail, so it can't be messaged`
                : owned
                ? "/answer · /context"
                : info?.focused_at
                  ? `${agent} is in focus mode with ${info.owner ?? "its owner"} and is not accepting messages`
                  : info
                    ? `${agent} belongs to ${info.owner}`
                    : "")
            }
            above={
              <>
                {uncertain && feedLoaded && (
                  <div className="attention">
                    {checked && "failed" in checked ? (
                      <>
                        <span>
                          Couldn't check whether {name} is a group ({checked.failed}). If it is, what you write goes to
                          all its members.
                        </span>
                        <span className="spacer" />
                        <button className="btn small" onClick={() => setWriteAnyway(true)}>
                          Write anyway
                        </button>
                      </>
                    ) : (
                      <span>Checking whether {name} is a group…</span>
                    )}
                  </div>
                )}
                {info?.goal && (
                  <GoalStrip
                    agent={agent}
                    goal={info.goal}
                    owned={owned}
                    onEdit={() => setGoalOpen("edit")}
                    onNew={() => setGoalOpen("new")}
                    onNotice={setNotice}
                  />
                )}
                {pendingInput && (
                  <div className="attention">
                    <span>
                      <span className="agent">{agent}</span>{" "}
                      {pendingInput.is_blocking ? "asks" : "has"}{" "}
                      {pendingInput.questions.length === 1 ? "a question" : `${pendingInput.questions.length} questions`}
                      {pendingInput.is_blocking ? "" : " available"}
                    </span>
                    <span className="spacer" />
                    <button className="btn small primary" onClick={() => setAnswering(true)}>
                      Answer
                    </button>
                  </div>
                )}
              </>
            }
          />
          )}
          <div className="statusbar">
            {!remote && (
              <span>
                <TurnMark turn={turn} /> {turn.label}
              </span>
            )}
            {info && <span>active {ago(info.last_sent_at)}</span>}
            {context && <span>{context}</span>}
            {compact && <span>compact</span>}
            {!following && <span>paused</span>}
            <span className="spacer" />
            {sideError && <span className="warning-text">{sideError}</span>}
            {streamTrouble && <span className="error-text">{streamTrouble}</span>}
            {seekId !== null && <SeekNote seek={seek} />}
            {!board.info && <span>checking what the server offers…</span>}
            {board.info && !readable && <span>mail from other installations needs a newer server</span>}
            {!remote && board.info && !board.has("agent-activity.v1") && <span>activity needs a newer server</span>}
          </div>
        </div>
        {noteOpen && noteId !== null && (
          <NoteDrawer ref={note} agentId={noteId} agent={agent} onClose={() => setNoteOpen(false)} />
        )}
        {laterOpen && noteId !== null && (
          <LaterDrawer agentId={noteId} agent={agent} onClose={() => setLaterOpen(false)} />
        )}
      </div>
      {goalOpen && (
        <GoalDialog
          agent={agent}
          current={info?.goal ?? null}
          edit={goalOpen === "edit"}
          onClose={() => setGoalOpen(null)}
          onNotice={setNotice}
        />
      )}
      {answering && pendingInput && (
        // A new request is a new form: nothing chosen for another carries over.
        <AnswerDialog
          key={pendingInput.request_id}
          agent={agent}
          input={pendingInput}
          onClose={() => setAnswering(false)}
        />
      )}
    </>
  );
}

interface Turn {
  running: boolean;
  label: string;
  mark: "spin" | "done" | "unknown";
}

/** Turn state from the newest activity: running, finished, or unknown. */
function turnState(entries: ActivityEntry[]): Turn {
  for (let i = entries.length - 1; i >= 0; i--) {
    const e = entries[i];
    if (e.kind === "turn_end") return { running: false, label: "idle", mark: "done" };
    if (e.kind === "event" && /^(turn_error|cancel|stopped)/.test(e.text))
      return { running: false, label: "stopped", mark: "unknown" };
    if (["prompt", "steer", "tool", "thought", "text"].includes(e.kind)) {
      const fresh = Date.now() - Date.parse(entries[entries.length - 1].at) < RUNNING_FRESH_MS;
      return fresh
        ? { running: true, label: "working", mark: "spin" }
        : { running: true, label: "quiet", mark: "unknown" };
    }
  }
  return { running: false, label: entries.length ? "idle" : "no activity", mark: "unknown" };
}

function TurnMark({ turn }: { turn: Turn }) {
  const frames = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
  const [frame, setFrame] = useState(0);
  useEffect(() => {
    if (turn.mark !== "spin") return;
    const t = window.setInterval(() => setFrame((f) => (f + 1) % frames.length), 120);
    return () => window.clearInterval(t);
  }, [turn.mark]);
  if (turn.mark === "spin") return <span className="agent">{frames[frame]}</span>;
  if (turn.mark === "done") return <span className="success-text">✓</span>;
  return <span>·</span>;
}

function contextLabel(side: SideReport | null): string | null {
  const usage = side?.usage;
  if (!usage) return null;
  const what = usage.source === ContextSource.LastRequest ? "last request" : "context";
  const k = (n: number) => (n >= 1000 ? `${Math.round(n / 1000)}k` : String(n));
  if (usage.used_tokens === null) return `${what} not reported`;
  if (!usage.limit_tokens) return `${what} ${k(usage.used_tokens)}`;
  const pct = Math.round((usage.used_tokens / usage.limit_tokens) * 100);
  return `${what} ${k(usage.used_tokens)}/${k(usage.limit_tokens)} (${pct}%)`;
}
