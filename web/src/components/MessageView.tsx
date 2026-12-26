import { memo, type ReactNode } from "react";
import { Markdown } from "../Markdown";
import { Link, NameLink, paths } from "../router";
import { useBoardIfAny } from "../store";
import { ReplyAll } from "./ReplyAll";
import { Kind, type Message } from "../types";
import { clock, fullTime, isRemoteName, remoteAddress, same, withMailbox } from "../util";

export type MessageMode =
  /** An agent conversation: mail with the viewer is unadorned. */
  | { kind: "agent"; agent: string }
  /** A group thread: the viewer's posts as replies, others as cards. */
  | { kind: "group" }
  /** The board feed: every message as a card. */
  | { kind: "feed" };

/** Agents and remote correspondents link to their conversation; humans have no page. */
function Name({ name, kind }: { name: string; kind: number }) {
  const board = useBoardIfAny();
  if (kind === Kind.Remote) {
    if (!board?.has("remote-mail.v1")) return <span className="remote">{name}</span>;
    return (
      <NameLink to={paths.agent(remoteAddress(name))} className="remote">
        {name}
      </NameLink>
    );
  }
  if (kind !== Kind.Agent) return <span className="human">{name}</span>;
  return (
    <NameLink to={paths.agent(name)} className="agent">
      {name}
    </NameLink>
  );
}

function Recipient({ m }: { m: Message }) {
  if (m.to_group) {
    return (
      <NameLink to={paths.group(m.to_group)} className="group">
        @{m.to_group}
      </NameLink>
    );
  }
  if (!m.to_name) return null;
  const kind = isRemoteName(m.to_name) ? Kind.Remote : m.to_owner ? Kind.Agent : Kind.Human;
  return <Name name={withMailbox(m.to_name, m.to_mailbox)} kind={kind} />;
}

/** ` cc A, B` after the recipient (D138). */
function CcNames({ m }: { m: Message }) {
  if (!m.cc?.length) return null;
  return (
    <>
      <span className="faint"> cc </span>
      {m.cc.map((c, i) => (
        <span key={c}>
          {i > 0 && <span className="faint">, </span>}
          <span className={isRemoteName(c) ? "remote" : c.startsWith("@") ? "group" : "human"}>{c}</span>
        </span>
      ))}
    </>
  );
}

/**
 * The Hub group thread a message names (D138). A group copy is in it.
 * Anything else, such as a cc of a follow-up, is a direct message that only
 * claims the thread: the group may have refused the follow-up, so it never
 * shows in the thread, which is read from the group's history.
 */
function ThreadNote({ m }: { m: Message }) {
  if (!m.thread_group || !m.thread_root) return null;
  const group = m.thread_group.replace(/^id:/, "");
  const at = group.lastIndexOf("@");
  const link = at > 0 ? paths.hubGroup(group.slice(at + 1), group.slice(0, at)) : null;
  const name = link ? <NameLink to={link} className="remote">{group}</NameLink> : group;
  if (m.original_from || m.group_notice) {
    return <div className="faint thread-note">In thread {m.thread_root} of {name}</div>;
  }
  return (
    <div className="faint thread-note" title="The group may not have taken it; its thread shows what it took.">
      Claims thread {m.thread_root} of {name} (unverified)
    </div>
  );
}

/** The device a message was sent from, by name when known, and its address. */
function sentFrom(m: Message): string | null {
  if (!m.origin_address) return null;
  return m.origin_device ? `${m.origin_device} · ${m.origin_address}` : m.origin_address;
}

/** Where an agent's message was sent from; your own say so in the tooltip. */
function OriginNote({ m }: { m: Message }) {
  const from = sentFrom(m);
  if (!from || m.from_kind !== Kind.Agent) return null;
  return <div className="faint origin-note">from {from}</div>;
}

const when = (m: Message) => {
  const from = sentFrom(m);
  return from ? `${fullTime(m.created_at)}\nfrom ${from}` : fullTime(m.created_at);
};

export const MessageView = memo(function MessageView({
  m,
  me,
  mode,
  highlight,
}: {
  m: Message;
  me: string;
  mode: MessageMode;
  highlight?: boolean;
}) {
  const fromMe = m.from_kind === Kind.Human && same(m.from_name, me);
  const board = useBoardIfAny();
  // Mail delivered to the viewer, as recipient or cc, may be replied to all.
  const toMe =
    !fromMe &&
    !m.group_notice &&
    m.control == null &&
    ((!m.to_group && same(m.to_name, me) && !m.to_mailbox) || !!m.cc?.some((c) => same(c, me)));
  const replyAll = toMe && !!board?.has("cc.v1") && <ReplyAll id={m.id} />;
  const hl = highlight ? " highlight" : "";
  const id = `msg-${m.id}`;

  // Mail of a reply mailbox shows as a card naming it, never as the
  // viewer's own chat.
  const mailbox = !!(m.from_mailbox || m.to_mailbox);
  if (mode.kind === "agent" && !mailbox) {
    const remote = isRemoteName(mode.agent);
    const is = (name: string | null) => (remote ? !!name && remoteAddress(name) === mode.agent : same(name, mode.agent));
    const toAgent = !m.to_group && is(m.to_name);
    const fromAgent = m.from_kind === (remote ? Kind.Remote : Kind.Agent) && is(m.from_name);
    if (fromMe && toAgent) {
      return (
        <div className={`msg mine${hl}`} id={id} title={when(m)}>
          <div className="msg-body">
            <Markdown text={m.body} />
          </div>
          {m.thread_id != null && (
            <div className="thread-link">
              <Link to={paths.thread(m.thread_id)}>In a thread ›</Link>
            </div>
          )}
          {/* Another installation never says when its entity reads mail. */}
          {!remote && !m.read_at && <span className="unread">unread</span>}
        </div>
      );
    }
    // A group's copy is a card, which names its author.
    const plain = !m.cc?.length && !m.thread_group && !m.original_from;
    if (fromAgent && !m.to_group && same(m.to_name, me) && plain) {
      return (
        <div className={`msg reply${hl}`} id={id} title={when(m)}>
          <div className="msg-body">
            <Markdown text={m.body} />
          </div>
          <OriginNote m={m} />
          {replyAll}
        </div>
      );
    }
  }

  if (mode.kind === "group" && fromMe) {
    return (
      <div className={`msg mine${hl}`} id={id} title={when(m)}>
        <div className="msg-body">
          <Markdown text={m.body} />
        </div>
      </div>
    );
  }

  // Cards as connect and bbs view draw them: group mail on the group's
  // colours, other mail on the side-card surface, and on the feed your own
  // on yours. Names are bare: the card says who, not whose.
  const own = mode.kind === "feed" && fromMe;
  const cls = own ? "side own" : m.to_group ? "groupmail" : "side";
  const showTo = mode.kind !== "group";
  // Group mail in a conversation shows no time, as in connect.
  const showTime = !(mode.kind === "agent" && m.to_group);
  // The feed marks direct mail its one reader has not read yet.
  const unread = mode.kind === "feed" && !m.to_group && !m.read_at;
  return (
    <div className={`msg ${cls}${unread ? " unread-mail" : ""}${hl}`} id={id}>
      <div className="msg-head">
        <span className="names">
          <span className="faint">• </span>
          {m.original_from && (
            <>
              <Name
                name={m.original_from}
                kind={
                  isRemoteName(m.original_from)
                    ? Kind.Remote
                    : board?.agent(m.original_from)
                      ? Kind.Agent
                      : Kind.Human
                }
              />
              <span className="faint"> via </span>
            </>
          )}
          <Name name={withMailbox(m.from_name, m.from_mailbox)} kind={m.from_kind} />
          {showTo && (
            <>
              <span className="faint"> → </span>
              <Recipient m={m} />
              <CcNames m={m} />
            </>
          )}
          {m.auto_reply && <span className="faint"> (auto)</span>}
        </span>
        {showTime && (
          <span className="when" title={when(m)}>
            {clock(m.created_at)}
          </span>
        )}
      </div>
      <ThreadNote m={m} />
      <div className="msg-body">
        <Markdown text={m.body} />
      </div>
      <OriginNote m={m} />
      {unread && <span className="unread">unread</span>}
      {replyAll}
    </div>
  );
});

/** Rows of a message thread, with a mark where messages may be missing. */
export function messageRows(
  held: { rows: Message[]; gaps: Set<number> },
  me: string,
  mode: MessageMode,
  focus: number | null,
): { key: string; at: string; node: ReactNode }[] {
  const out: { key: string; at: string; node: ReactNode }[] = [];
  for (const m of held.rows) {
    if (held.gaps.has(m.id)) {
      out.push({ key: `g${m.id}`, at: m.created_at, node: <div className="gap">⋯ messages may be missing here</div> });
    }
    out.push({
      key: `m${m.id}`,
      at: m.created_at,
      node: <MessageView m={m} me={me} mode={mode} highlight={focus === m.id} />,
    });
  }
  return out;
}

