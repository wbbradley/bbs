// D134: Hub groups the enrolled homes share with this BBS, read from the
// groups' homes each time a page opens. BBS keeps no copy, and every caller,
// person or agent, sees the same groups.
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { rpc } from "../api";
import type { PageProps } from "../App";
import { Composer } from "../components/Composer";
import { PageHeader } from "../components/PageHeader";
import { Markdown } from "../Markdown";
import { NameLink, navigate, paths } from "../router";
import { useBoardIfAny } from "../store";
import { clock, fullTime, loadDraft, remoteLabel, same, saveDraft } from "../util";

export interface HubEntity {
  namespace: string;
  entity_id: string;
}

export interface HubParty {
  entity: HubEntity | null;
  member: boolean;
  write: boolean;
  sender: string;
}

export interface HubGroupSummary {
  group: HubEntity | null;
  display_name: string;
  description: string;
  member_count: number;
  bbs_members: HubParty[];
}

export interface HubGroupsNamespace {
  namespace: string;
  outcome: number;
  error_code: string;
  detail: string;
  groups: HubGroupSummary[];
  next_page_token: string;
}

interface HubGroupsResponse {
  namespaces: HubGroupsNamespace[];
  next_after: string;
  enrolled_unknown: string[];
}

interface HubGroupResponse {
  outcome: number;
  error_code: string;
  detail: string;
  group: HubGroupSummary | null;
  parties: HubParty[];
  next_page_token: string;
  senders: string[];
  senders_complete: boolean;
  open_thread_replies?: boolean;
}

interface HubHistoryRecord {
  id_namespace: string;
  message_id: string;
  authored_at_unix_micros: number;
  sender: HubEntity | null;
  reported: boolean;
  content_type: string;
  body: string;
  in_reply_to_namespace: string;
  in_reply_to_id: string;
  thread_root_namespace?: string;
  thread_root_id?: string;
  thread_unknown?: boolean;
  /** cc.v1 (D138): the record's cc, shown as messages show theirs. */
  cc?: string[];
}

interface HubGroupHistoryResponse {
  outcome: number;
  error_code: string;
  detail: string;
  records: HubHistoryRecord[];
  next_page_token: string;
}

/** As bbs.v2.FindOutcome. */
export const Outcome = { Complete: 1, More: 2, Offline: 3, Unsupported: 4, NotExposed: 5, TimedOut: 6, Error: 7 };

/** A namespace's or group's outcome, when it isn't simply answered. */
export function outcomeNote(o: { outcome: number; error_code: string; detail: string }): string | null {
  switch (o.outcome) {
    case Outcome.Complete:
    case Outcome.More:
      return null;
    case Outcome.Offline:
      return "offline";
    case Outcome.Unsupported:
      return "doesn't support group reads";
    case Outcome.NotExposed:
      return "doesn't share its groups";
    case Outcome.TimedOut:
      return "didn't answer in time";
    default:
      return o.error_code === "not_found" ? "not found" : `error: ${o.error_code}${o.detail ? ` (${o.detail})` : ""}`;
  }
}

/** MIME types ignore case; a record without one is text. */
const isText = (t: string | undefined) => !t || t.toLowerCase().startsWith("text/");

const ref = (e: HubEntity | null) => (e ? `${e.entity_id}@${e.namespace}` : "?");

/** A record's ID as NAMESPACE:ID. */
const idOf = (r: HubHistoryRecord) => `${r.id_namespace}:${r.message_id}`;

/** What a reply names (D133): the thread's root and the record answered. */
export interface ReplyTo {
  root: string;
  parent: string;
}

/**
 * The loaded history by thread, one level (D133). A notice (sent by the
 * group itself) and a record whose thread is unknown stand alone, with no
 * reply action. A record with a thread follows its root; any other record
 * is a root. A thread shows where its newest loaded record is, with its
 * follow-ups oldest first, under a placeholder when its root isn't loaded.
 */
export type HistoryItem =
  | { kind: "flat"; record: HubHistoryRecord }
  | { kind: "thread"; root: string; record: HubHistoryRecord | null; followUps: HubHistoryRecord[] };

export function byThread(records: HubHistoryRecord[], group: HubEntity): HistoryItem[] {
  const items: HistoryItem[] = [];
  const threads = new Map<string, Extract<HistoryItem, { kind: "thread" }>>();
  const thread = (root: string) => {
    let t = threads.get(root);
    if (!t) {
      t = { kind: "thread", root, record: null, followUps: [] };
      threads.set(root, t);
      items.push(t);
    }
    return t;
  };
  for (const r of records) {
    const notice = r.sender?.namespace === group.namespace && r.sender?.entity_id === group.entity_id;
    if (notice || r.thread_unknown) {
      items.push({ kind: "flat", record: r });
    } else if (r.thread_root_id) {
      thread(`${r.thread_root_namespace}:${r.thread_root_id}`).followUps.unshift(r);
    } else {
      thread(idOf(r)).record = r;
    }
  }
  return items;
}

/** The "Hub groups" section of the groups page, by namespace. */
export function HubGroupsSection() {
  const [namespaces, setNamespaces] = useState<HubGroupsNamespace[]>([]);
  const [nextAfter, setNextAfter] = useState("");
  const [unknown, setUnknown] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);

  const load = useCallback(async (req: object, replace: string | null) => {
    setBusy(true);
    setError(null);
    try {
      const r = await rpc<HubGroupsResponse>("hub_groups", req);
      setNamespaces((old) => {
        if (replace === null) return [...old, ...r.namespaces];
        // One namespace's next page: its groups join the ones shown.
        return old.map((n) => {
          const next = r.namespaces.find((m) => m.namespace === replace);
          if (n.namespace !== replace || !next) return n;
          return { ...next, groups: [...n.groups, ...next.groups] };
        });
      });
      if (replace === null) {
        setNextAfter(r.next_after);
        setUnknown(r.enrolled_unknown);
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    void load({}, null);
  }, [load]);

  return (
    <section className="hub-groups">
      <h2>Hub groups</h2>
      <p className="faint">Read from each group's home when this page opens. BBS keeps no copy.</p>
      {error && <div className="notice error">{error}</div>}
      {loaded && !error && namespaces.length === 0 && (
        <div className="empty">{unknown.length > 0 ? "No enrolled namespaces known yet." : "No other namespaces are enrolled."}</div>
      )}
      {!loaded && <div className="empty">Asking Hub…</div>}
      {unknown.length > 0 && (
        <div className="faint">
          Enrollment unknown for {unknown.join(", ")}: Hub may have namespaces not shown here.
        </div>
      )}
      {namespaces.map((n) => {
        const note = outcomeNote(n);
        return (
          <div key={n.namespace} className="hub-namespace">
            <h3>
              {n.namespace}
              {note && <span className="faint"> · {note}</span>}
            </h3>
            {!note && n.groups.length === 0 && <div className="faint">No groups shared.</div>}
            <div className="cards">
              {n.groups.map((g) => (
                <div
                  key={ref(g.group)}
                  className="card-tile"
                  onClick={() => g.group && navigate(paths.hubGroup(g.group.namespace, g.group.entity_id))}
                >
                  <h3 className="group">{g.display_name || g.group?.entity_id}</h3>
                  <div className="faint">{ref(g.group)}</div>
                  <div className="muted">{g.description || <span className="faint">No description</span>}</div>
                  <div className="chips">
                    <span className="faint">{g.member_count} members; here:</span>
                    {g.bbs_members.map((m) => (
                      <span key={ref(m.entity)} className={`chip agent${m.write ? " writer" : ""}`}>
                        {m.sender || m.entity?.entity_id}
                      </span>
                    ))}
                  </div>
                </div>
              ))}
            </div>
            {n.next_page_token && (
              <button
                className="btn small"
                disabled={busy}
                onClick={() => load({ namespace: n.namespace, page_token: n.next_page_token }, n.namespace)}
              >
                More from {n.namespace}
              </button>
            )}
          </div>
        );
      })}
      {nextAfter && (
        <button className="btn small" disabled={busy} onClick={() => load({ after: nextAfter }, null)}>
          More namespaces
        </button>
      )}
    </section>
  );
}

/** A post made here, shown until the group's history has it. */
interface Post {
  id: number;
  sender: string;
  body: string;
  state: string;
  detail: string;
  /** The thread it answers in, or null for a new one. */
  root: string | null;
  /** The records loaded when it was sent, none of which is it. */
  known: Set<string>;
}

/** The posts not among `records` yet. Each record stands for one post. */
export function notIn(posts: Post[], records: HubHistoryRecord[]): Post[] {
  const taken = new Set<string>();
  return posts.filter((p) => {
    const found = records.find((r) => {
      const root = r.thread_root_id ? `${r.thread_root_namespace}:${r.thread_root_id}` : null;
      return r.body === p.body && root === p.root && !p.known.has(idOf(r)) && !taken.has(idOf(r));
    });
    if (found) taken.add(idOf(found));
    return !found;
  });
}

interface History {
  records: HubHistoryRecord[];
  /** The next older page, empty at the end. */
  token: string;
}

/** The newest page over what is loaded, which it replaces when they don't meet. */
export function withNewest(old: History, page: History): History {
  const known = new Set(old.records.map(idOf));
  const fresh = page.records.filter((r) => !known.has(idOf(r)));
  if (fresh.length === page.records.length && old.records.length > 0) return page;
  return { records: [...fresh, ...old.records], token: old.records.length > 0 ? old.token : page.token };
}

const POLL_MS = 2000;
const POLL_FOR_MS = 30000;

/** A Hub group: members, write grants, a box to post, and history by thread. */
export function HubGroupPage({ namespace, entity, openNav }: { namespace: string; entity: string } & PageProps) {
  const board = useBoardIfAny();
  const group = useMemo(() => ({ namespace, entity_id: entity }), [namespace, entity]);
  const [info, setInfo] = useState<HubGroupResponse | null>(null);
  const [parties, setParties] = useState<HubParty[]>([]);
  const [partyToken, setPartyToken] = useState("");
  const [history, setHistory] = useState<History>({ records: [], token: "" });
  const [historyNote, setHistoryNote] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [writing, setWriting] = useState(false);
  const [replyTo, setReplyTo] = useState<ReplyTo | null>(null);
  const [posts, setPosts] = useState<Post[]>([]);
  const started = useRef(0);

  const readInfo = useCallback(
    async (token: string) => {
      setBusy(true);
      try {
        const r = await rpc<HubGroupResponse>("hub_group", { group, page_token: token });
        if (!token) setInfo(r);
        setParties((old) => (token ? [...old, ...r.parties] : r.parties));
        setPartyToken(r.next_page_token);
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setBusy(false);
      }
    },
    [group],
  );
  const readHistory = useCallback(
    async (token: string) => {
      setBusy(true);
      try {
        const r = await rpc<HubGroupHistoryResponse>("hub_group_history", { group, page_token: token });
        setHistoryNote(outcomeNote(r));
        // An older page follows the records it was asked after; a refresh
        // may have replaced them meanwhile.
        setHistory((old) =>
          token && old.token !== token
            ? old
            : { records: token ? [...old.records, ...r.records] : r.records, token: r.next_page_token },
        );
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setBusy(false);
        setLoaded(true);
      }
    },
    [group],
  );
  useEffect(() => {
    void readInfo("");
    void readHistory("");
  }, [readInfo, readHistory]);

  // Posts are read again, for a while after the last one, until each is
  // rejected or in the group's history, whose record then takes its place.
  // A home may say received before its history has the post.
  const [tick, setTick] = useState(0);
  const waiting = posts.filter((p) => p.state !== "rejected");
  const waitingKey = waiting.map((p) => `${p.id} ${p.state}`).join(",");
  useEffect(() => {
    if (!waitingKey || Date.now() - started.current > POLL_FOR_MS) return;
    const t = setTimeout(async () => {
      let now = waiting;
      const unsettled = waiting.filter((p) => p.state !== "received").map((p) => p.id);
      try {
        if (unsettled.length > 0) {
          const r = await rpc<{ states: { message_id: number; state: string; detail?: string }[] }>("hub_post_states", {
            message_ids: unsettled,
          });
          now = waiting.map((p) => {
            const s = r.states.find((s) => s.message_id === p.id);
            return s ? { ...p, state: s.state, detail: s.detail ?? "" } : p;
          });
        }
        const received = now.filter((p) => p.state === "received");
        if (received.length > 0) {
          const r = await rpc<HubGroupHistoryResponse>("hub_group_history", { group, page_token: "" });
          if (!outcomeNote(r)) {
            const missing = new Set(notIn(received, r.records));
            now = now.filter((p) => p.state !== "received" || missing.has(p));
            setHistoryNote(null);
            setHistory((old) => withNewest(old, { records: r.records, token: r.next_page_token }));
          }
        }
      } catch {
        // Read again on the next tick.
      }
      const asked = new Set(waiting.map((p) => p.id));
      setPosts((old) => old.flatMap((p) => (asked.has(p.id) ? now.filter((n) => n.id === p.id) : [p])));
      setTick((n) => n + 1);
    }, POLL_MS);
    return () => clearTimeout(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [waitingKey, tick, group]);

  const posted = (p: Omit<Post, "known">) => {
    started.current = Date.now();
    setPosts((old) => [...old, { ...p, known: new Set(history.records.map(idOf)) }]);
  };
  // The reply box goes away, so focus returns to the button that opened it,
  // unless another box was opened while this one was sending.
  const openReply = useRef(replyTo);
  openReply.current = replyTo;
  const closeReply = (to: ReplyTo) => {
    if (openReply.current?.parent !== to.parent) return;
    setReplyTo(null);
    document.getElementById(replyButton(to.parent))?.focus();
  };

  const note = info && outcomeNote(info);
  const g = info?.group;
  const items = useMemo(() => byThread(history.records, group), [history.records, group]);
  const roots = new Set(items.map((i) => (i.kind === "thread" ? i.root : "")));
  // This BBS's namespace, known from the group's members here.
  const here = g?.bbs_members?.[0]?.entity?.namespace ?? parties.find((p) => p.sender)?.entity?.namespace;
  const me = board?.me.name;

  const record = (r: HubHistoryRecord, root: string | null) => {
    const id = idOf(r);
    const to = root === null || note ? null : { root, parent: id };
    return (
      <Record
        key={id}
        r={r}
        here={here}
        me={me}
        notice={root === null && !r.thread_unknown}
        onReply={to && (() => setReplyTo(to))}
      >
        {to && replyTo?.parent === id && (
          <div className="hub-reply">
            <PostBox
              key={id}
              group={group}
              replyTo={to}
              placeholder={`Reply to ${shortName(r.sender)}`}
              onPosted={posted}
              onClose={() => closeReply(to)}
            />
          </div>
        )}
      </Record>
    );
  };
  const own = (root: string | null) =>
    posts
      .filter((p) => (p.root !== null && roots.has(p.root) ? p.root : null) === root)
      .map((p) => <OwnPost key={`post-${p.id}`} p={p} />);

  return (
    <>
      <PageHeader
        openNav={openNav}
        title={<span className="group">{g?.display_name || entity}</span>}
        sub={`${entity}@${namespace}${g?.description ? ` · ${g.description}` : ""}`}
      >
        <button className="btn small" onClick={() => navigate(paths.groups)}>
          All groups
        </button>
      </PageHeader>
      <div className="page hub-group">
        {error && <div className="notice error">{error}</div>}
        {note && <div className="notice">This group's home {note}.</div>}
        <section>
          <h2>Members and write grants</h2>
          <p className="faint">
            A write grant is explicit. The group's home may let its own people write without one.
          </p>
          <div className="chips">
            {parties.map((p) => (
              <span key={ref(p.entity)} className={`chip agent${p.write ? " writer" : ""}`}>
                {ref(p.entity)}
                {p.member ? "" : " (grant only)"}
                {p.write ? " · can write" : ""}
              </span>
            ))}
          </div>
          {partyToken && (
            <button className="btn small" disabled={busy} onClick={() => readInfo(partyToken)}>
              More members
            </button>
          )}
        </section>
        {!note && (
          <section>
            <h2>Post</h2>
            {writing ? (
              <PostBox
                group={group}
                replyTo={null}
                placeholder={`Post to ${g?.display_name || entity}`}
                onPosted={posted}
                onClose={() => setWriting(false)}
              />
            ) : (
              <button className="btn small" onClick={() => setWriting(true)}>
                Write a post
              </button>
            )}
          </section>
        )}
        <section>
          <h2>History</h2>
          {historyNote && <div className="notice">History: {historyNote}.</div>}
          {!loaded && <div className="empty">Loading…</div>}
          {loaded && !historyNote && !error && items.length === 0 && posts.length === 0 && (
            <div className="empty">No messages.</div>
          )}
          <div className="hub-history">
            {own(null)}
            {items.map((item) =>
              item.kind === "flat" ? (
                record(item.record, null)
              ) : (
                <div key={item.root} className="hub-thread" role="group" aria-label="Thread">
                  {item.record ? (
                    record(item.record, item.root)
                  ) : (
                    <div className="faint hub-older" title={item.root}>
                      This thread's first message is older; load older messages to see it.
                    </div>
                  )}
                  <div className="hub-follow-ups">
                    {item.followUps.map((f) => record(f, item.root))}
                    {own(item.root)}
                  </div>
                </div>
              ),
            )}
          </div>
          {history.token && (
            <button className="btn small" disabled={busy} onClick={() => readHistory(history.token)}>
              Older
            </button>
          )}
        </section>
      </div>
    </>
  );
}

const replyButton = (id: string) => `reply-${id}`;

/** `Theo` of `will/Theo`. */
const shortName = (e: HubEntity | null) => e?.entity_id.split("/").pop() || "?";

/** Who wrote a record: the name, linked for an agent here, then its owner and home. */
function Author({ e, here }: { e: HubEntity | null; here?: string }) {
  const board = useBoardIfAny();
  if (!e) return <span className="faint">?</span>;
  const cut = e.entity_id.lastIndexOf("/");
  const name = e.entity_id.slice(cut + 1);
  const local = e.namespace === here;
  const owner = cut > 0 ? e.entity_id.slice(0, cut) : "";
  const agent = local && owner ? board?.agent(name) : undefined;
  return (
    <span title={ref(e)}>
      {agent && same(agent.owner, owner) ? (
        <NameLink to={paths.agent(agent.name)} className="agent">
          {name}
        </NameLink>
      ) : (
        <span className={!local ? "remote" : owner ? "agent" : "human"}>{name}</span>
      )}
      <span className="faint">
        {" "}
        {owner}@{e.namespace}
      </span>
    </span>
  );
}

/**
 * One history record, as a card: the viewer's own posts, others here, and
 * other homes each have their colours. `children` sits under it.
 */
function Record({
  r,
  here,
  me,
  notice,
  onReply,
  children,
}: {
  r: HubHistoryRecord;
  here?: string;
  me?: string;
  notice: boolean;
  onReply: (() => void) | null;
  children?: ReactNode;
}) {
  // The sender's home sets the time, which may be past what a Date holds.
  const date = new Date(r.authored_at_unix_micros / 1000);
  const at = Number.isNaN(date.getTime()) ? null : date.toISOString();
  const local = !!here && r.sender?.namespace === here;
  const cls = notice ? "card" : !local ? "groupmail" : same(r.sender?.entity_id, me) ? "side own" : "side";
  return (
    <>
      <article className={`msg ${cls}`}>
        <div className="msg-head">
          <span className="names">
            {notice ? <span className="faint">Notice from the group</span> : <Author e={r.sender} here={here} />}
            {r.reported && !local && (
              <span className="faint" title="reported by the sender's home">
                {" "}
                (reported)
              </span>
            )}
          </span>
          <span className="when">
            {at && <span title={fullTime(at)}>{clock(at)}</span>}
            {onReply && (
              <>
                {at && " · "}
                <button id={replyButton(idOf(r))} className="link" onClick={onReply}>
                  Reply
                </button>
              </>
            )}
          </span>
        </div>
        {r.cc && r.cc.length > 0 && <div className="faint hub-cc">cc {r.cc.map(remoteLabel).join(", ")}</div>}
        <div className="msg-body">
          {isText(r.content_type) ? (
            <Markdown text={r.body} />
          ) : (
            <span className="faint">({r.content_type}, not shown)</span>
          )}
        </div>
      </article>
      {children}
    </>
  );
}

/** A post made here that the history doesn't show yet, with its state. */
function OwnPost({ p }: { p: Post }) {
  return (
    <article className="msg side own">
      <div className="msg-head">
        <span className="names">{p.sender}</span>
        <span className={p.state === "rejected" ? "error-text" : "when"}>
          {p.state}
          {p.detail && `: ${p.detail}`}
        </span>
      </div>
      <div className="msg-body">
        <Markdown text={p.body} />
      </div>
    </article>
  );
}

/** Post as the person or one of their agents that may: a new thread, or a reply. */
function PostBox({
  group,
  replyTo,
  placeholder,
  onPosted,
  onClose,
}: {
  group: HubEntity;
  replyTo: ReplyTo | null;
  placeholder: string;
  onPosted: (p: Omit<Post, "known">) => void;
  onClose: () => void;
}) {
  const board = useBoardIfAny();
  const [info, setInfo] = useState<HubGroupResponse | null>(null);
  const [sender, setSender] = useState("");
  const [error, setError] = useState<string | null>(null);
  const draftKey = `hub:${ref(group)}:${replyTo?.parent ?? "new"}`;

  // Who may post differs between a thread reply and a new post when the
  // group takes thread replies from anyone (D137).
  const thread = !!replyTo;
  useEffect(() => {
    let gone = false;
    rpc<HubGroupResponse>("hub_group", { group, senders: true, thread_reply: thread }).then(
      (r) => {
        if (gone) return;
        setInfo(r);
        setSender(r.senders[0] ?? "");
      },
      (e) => !gone && setError(e instanceof Error ? e.message : String(e)),
    );
    return () => {
      gone = true;
    };
  }, [group, thread]);

  const close = (
    <button className="btn small" onClick={onClose}>
      Close
    </button>
  );
  if (!info || info.senders.length === 0) {
    return (
      <div className="hub-post-note">
        <span className={error ? "error-text" : "faint"}>
          {error ??
            (info ? "Neither you nor any of your agents holds a write grant on this group." : "Checking who may post…")}
        </span>
        {close}
      </div>
    );
  }

  const submit = async (body: string, cc: string[]) => {
    const r = await rpc<{ message_id: number; state: string }>("hub_group_post", {
      group,
      sender,
      body,
      ...(replyTo ? { thread_root: replyTo.root, in_reply_to: replyTo.parent } : {}),
      ...(cc.length > 0 ? { cc } : {}),
    });
    onPosted({ id: r.message_id, sender, body, state: r.state, detail: "", root: replyTo?.root ?? null });
    // Closing drops the box before it can clear its draft. Text typed during
    // the send stays, in an open box.
    const draft = loadDraft(draftKey);
    if (!draft || draft === body) {
      saveDraft(draftKey, "");
      onClose();
    }
    return true;
  };

  return (
    <Composer
      draftKey={draftKey}
      placeholder={placeholder}
      cc
      onSubmit={submit}
      hint={`Every member gets it. Type @ to cc someone${thread ? ", who gets it as a direct message that names the thread" : ""}.`}
      above={
        <>
          {!info.senders_complete && (
            <div className="notice">
              Couldn't read every write grant, so every sender is offered. The group's home may refuse the post.
            </div>
          )}
          <div className="hub-post-as">
            <label>
              Post as{" "}
              <select className="input" value={sender} onChange={(e) => setSender(e.target.value)}>
                {info.senders.map((s) => (
                  <option key={s} value={s}>
                    {s}
                  </option>
                ))}
              </select>
            </label>
            {!same(sender, board?.me.name) && <span className="faint">Replies go to {sender}.</span>}
            {thread && info.open_thread_replies && (
              <span className="faint">This group accepts thread replies from anyone.</span>
            )}
            {close}
          </div>
        </>
      }
    />
  );
}
