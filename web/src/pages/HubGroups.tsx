// D134: Hub groups the enrolled homes share with this BBS, read from the
// groups' homes each time a page opens. BBS keeps no copy, and every caller,
// person or agent, sees the same groups.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { rpc } from "../api";
import type { PageProps } from "../App";
import { PageHeader } from "../components/PageHeader";
import { navigate, paths } from "../router";
import type { Agent } from "../types";
import { ago } from "../util";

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

interface Post {
  id: number;
  sender: string;
  body: string;
  state: string;
}

/** A Hub group: members, write grants and history, and a box to post. */
export function HubGroupPage({ namespace, entity, openNav }: { namespace: string; entity: string } & PageProps) {
  const group = useMemo(() => ({ namespace, entity_id: entity }), [namespace, entity]);
  const [info, setInfo] = useState<HubGroupResponse | null>(null);
  const [parties, setParties] = useState<HubParty[]>([]);
  const [partyToken, setPartyToken] = useState("");
  const [records, setRecords] = useState<HubHistoryRecord[]>([]);
  const [historyToken, setHistoryToken] = useState("");
  const [historyNote, setHistoryNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [replyTo, setReplyTo] = useState<ReplyTo | null>(null);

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
        setRecords((old) => (token ? [...old, ...r.records] : r.records));
        setHistoryToken(r.next_page_token);
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setBusy(false);
      }
    },
    [group],
  );
  useEffect(() => {
    void readInfo("");
    void readHistory("");
  }, [readInfo, readHistory]);

  const note = info && outcomeNote(info);
  const g = info?.group;
  // Replies are offered only where posting is; the post box scrolls into view.
  const reply = note
    ? undefined
    : (to: ReplyTo) => {
        setReplyTo(to);
        document.querySelector(".hub-post")?.scrollIntoView?.({ behavior: "smooth" });
      };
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
        {!note && <PostBox group={group} replyTo={replyTo} clearReply={() => setReplyTo(null)} />}
        <section>
          <h2>History</h2>
          {historyNote && <div className="notice">History: {historyNote}.</div>}
          {!historyNote && records.length === 0 && <div className="empty">No messages.</div>}
          <ol className="hub-history">
            {byThread(records, group).map((item) =>
              item.kind === "flat" ? (
                <Record key={idOf(item.record)} r={item.record} />
              ) : (
                <li key={item.root} className="hub-thread">
                  <ol>
                    {item.record ? (
                      <Record r={item.record} onReply={reply && (() => reply({ root: item.root, parent: item.root }))} />
                    ) : (
                      <li className="faint">Thread {item.root}: its first message is older; load older messages to see it.</li>
                    )}
                    {item.followUps.length > 0 && (
                      <li>
                        <ol className="hub-follow-ups">
                          {item.followUps.map((f) => (
                            <Record
                              key={idOf(f)}
                              r={f}
                              onReply={reply && (() => reply({ root: item.root, parent: idOf(f) }))}
                            />
                          ))}
                        </ol>
                      </li>
                    )}
                  </ol>
                </li>
              ),
            )}
          </ol>
          {historyToken && (
            <button className="btn small" disabled={busy} onClick={() => readHistory(historyToken)}>
              Older
            </button>
          )}
        </section>
      </div>
    </>
  );
}

/** One history record, with a reply action when it may be answered. */
function Record({ r, onReply }: { r: HubHistoryRecord; onReply?: () => void }) {
  return (
    <li>
      <div className="faint">
        {ref(r.sender)}
        {r.reported && <span title="reported by the sender's home"> (reported)</span>} ·{" "}
        {new Date(r.authored_at_unix_micros / 1000).toLocaleString()}
        {onReply && (
          <>
            {" "}
            ·{" "}
            <button className="link" onClick={onReply}>
              Reply
            </button>
          </>
        )}
      </div>
      <div className="hub-body">
        {isText(r.content_type) ? r.body : <span className="faint">({r.content_type}, not shown)</span>}
      </div>
    </li>
  );
}

const POLL_MS = 2000;
const POLL_FOR_MS = 30000;
/** Send states that no longer change. */
const FINAL = new Set(["received", "rejected"]);

/** How a mention names an agent in a post (D136): OWNER/NAME. */
export function mentionToken(a: Pick<Agent, "name" | "owner">): string {
  return a.owner ? `${a.owner}/${a.name}` : a.name;
}

/** The agents to offer for `@query`, by name or owner, at most 8. */
export function matching(agents: Agent[], query: string): Agent[] {
  const q = query.toLowerCase();
  return agents.filter((a) => mentionToken(a).toLowerCase().includes(q)).slice(0, 8);
}

/** Post as the person or one of their agents that holds a write grant. */
function PostBox({
  group,
  replyTo,
  clearReply,
}: {
  group: HubEntity;
  replyTo: ReplyTo | null;
  clearReply: () => void;
}) {
  const [senders, setSenders] = useState<string[] | null>(null);
  const [complete, setComplete] = useState(true);
  // Whether the senders were read for a thread reply, and whether the group
  // takes thread replies from anyone (D137).
  const [forThread, setForThread] = useState(false);
  const [openReplies, setOpenReplies] = useState(false);
  const [sender, setSender] = useState("");
  const [body, setBody] = useState("");
  const [posts, setPosts] = useState<Post[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const started = useRef(0);
  // D136: `@` in a thread reply offers this BBS's agents to mention.
  const [agents, setAgents] = useState<Agent[] | null>(null);
  const [query, setQuery] = useState<string | null>(null);
  const [picked, setPicked] = useState<string[]>([]);
  const box = useRef<HTMLTextAreaElement>(null);

  const edit = (text: string, caret: number) => {
    setBody(text);
    const at = replyTo ? /@([^\s@]*)$/.exec(text.slice(0, caret)) : null;
    setQuery(at ? at[1] : null);
    if (at && agents === null) {
      setAgents([]);
      rpc<{ agents: Agent[] }>("list_agents", { all: false })
        .then((r) => setAgents(r.agents.filter((a) => !a.retired)))
        .catch(() => setAgents(null));
    }
  };

  const choose = (a: Agent) => {
    const token = mentionToken(a);
    const caret = box.current?.selectionStart ?? body.length;
    const before = body.slice(0, caret).replace(/@[^\s@]*$/, `@${token} `);
    setBody(before + body.slice(caret));
    setPicked((old) => (old.includes(token) ? old : [...old, token]));
    setQuery(null);
    box.current?.focus();
  };

  const open = async () => {
    setError(null);
    try {
      const thread = !!replyTo;
      const r = await rpc<HubGroupResponse>("hub_group", { group, senders: true, thread_reply: thread });
      setSenders(r.senders);
      setComplete(r.senders_complete);
      setForThread(thread);
      setOpenReplies(thread && !!r.open_thread_replies);
      setSender(r.senders[0] ?? "");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const post = async () => {
    setBusy(true);
    setError(null);
    try {
      const thread = replyTo ? { thread_root: replyTo.root, in_reply_to: replyTo.parent } : {};
      const mentions = replyTo ? picked.filter((t) => body.includes(`@${t}`)) : [];
      const r = await rpc<{ message_id: number; state: string }>("hub_group_post", {
        group,
        sender,
        body,
        ...thread,
        ...(mentions.length > 0 ? { mentions } : {}),
      });
      setPosts((old) => [{ id: r.message_id, sender, body, state: r.state }, ...old]);
      setBody("");
      setPicked([]);
      clearReply();
      started.current = Date.now();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  // A reply opens the box. Who may post differs between a thread reply and a
  // new post when the group takes thread replies from anyone, so switching
  // between them reads the senders again.
  useEffect(() => {
    if (replyTo ? senders === null || !forThread : senders !== null && forThread) void open();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [replyTo]);

  // Posts are read again until each is received or rejected (a sent post
  // can still be rejected), for a while after the last post.
  const [tick, setTick] = useState(0);
  const open_ = posts.filter((p) => !FINAL.has(p.state)).map((p) => p.id);
  const key = open_.join(",");
  useEffect(() => {
    if (!key || Date.now() - started.current > POLL_FOR_MS) return;
    const t = setTimeout(async () => {
      try {
        const r = await rpc<{ states: { message_id: number; state: string }[] }>("hub_post_states", {
          message_ids: key.split(",").map(Number),
        });
        setPosts((old) =>
          old.map((p) => ({ ...p, state: r.states.find((s) => s.message_id === p.id)?.state ?? p.state })),
        );
      } catch {
        // Read again on the next tick.
      }
      setTick((n) => n + 1);
    }, POLL_MS);
    return () => clearTimeout(t);
  }, [key, tick]);

  return (
    <section className="hub-post">
      <h2>Post</h2>
      {senders === null ? (
        <button className="btn small" onClick={open}>
          Write a post
        </button>
      ) : senders.length === 0 ? (
        <div className="faint">Neither you nor any of your agents holds a write grant on this group.</div>
      ) : (
        <>
          {!complete && (
            <div className="notice">
              Couldn't read every write grant, so every sender is offered. The group's home may refuse the post.
            </div>
          )}
          <label className="field">
            <span>Post as</span>
            <select className="input" value={sender} onChange={(e) => setSender(e.target.value)}>
              {senders.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </select>
          </label>
          {openReplies && <p className="faint">This group accepts thread replies from anyone.</p>}
          <p className="faint">A post through an agent is the agent's: replies go to it.</p>
          {replyTo && (
            <div className="notice">
              Replying in thread {replyTo.root}
              {replyTo.parent !== replyTo.root && <>, to {replyTo.parent}</>}.{" "}
              <button className="link" onClick={clearReply}>
                Cancel
              </button>
            </div>
          )}
          <textarea
            ref={box}
            className="input"
            value={body}
            onChange={(e) => edit(e.target.value, e.target.selectionStart)}
            rows={3}
            aria-label="Post"
          />
          {query !== null && agents !== null && (
            <ul className="hub-mentions" role="listbox" aria-label="Mention an agent">
              {matching(agents, query).map((a) => (
                <li key={mentionToken(a)}>
                  <button className="link" role="option" aria-selected={false} onClick={() => choose(a)}>
                    {a.name}
                  </button>
                  <span className="faint">
                    {a.owner ? ` · ${a.owner}` : ""} · sent {ago(a.last_sent_at)}
                  </span>
                </li>
              ))}
            </ul>
          )}
          {replyTo && <p className="faint">Type @ to mention an agent: it gets a direct message with your reply and the thread.</p>}
          <button className="btn primary small" disabled={busy || !body.trim() || !sender} onClick={post}>
            Post
          </button>
        </>
      )}
      {error && <div className="notice error">{error}</div>}
      {posts.length > 0 && (
        <ul className="hub-posts">
          {posts.map((p) => (
            <li key={p.id}>
              <span className="faint">
                {p.sender} · {p.state}
              </span>{" "}
              {p.body}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
