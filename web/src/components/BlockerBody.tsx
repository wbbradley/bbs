import type { ReactNode } from "react";
import { goalDetails, goalLimit } from "../blockerChoices";
import { Markdown } from "../Markdown";
import { NameLink, paths } from "../router";
import { BlockerStatus, Kind, type Blocker } from "../types";
import { ago, fullTime } from "../util";

export const statusName = (status: number) => status === BlockerStatus.Answered ? "Answered"
  : status === BlockerStatus.Cancelled ? "Cancelled"
  : status === BlockerStatus.Superseded ? "Superseded"
  : status === BlockerStatus.Read ? "Read" : "Closed";

export function BlockerCreator({ b }: { b: Blocker }) {
  if (!b.creator) return <span className="faint">unknown</span>;
  return <span className={b.creator.kind === Kind.Agent ? "agent" : "human"}>{b.creator.name}</span>;
}

/** The creator, linked to the agent's conversation when an agent asked. */
export function BlockerCreatorLink({ b }: { b: Blocker }) {
  if (b.creator?.kind !== Kind.Agent) return <BlockerCreator b={b} />;
  return (
    <NameLink to={paths.agent(b.creator.name)} className="agent">
      {b.creator.name}
    </NameLink>
  );
}

/** A blocker's header and body, as a message from its creator; `onCopied` runs after a code block is copied. */
export function BlockerBody({ b, onCopied }: { b: Blocker; onCopied?: () => void }) {
  return (
    <BlockerMessage b={b} link>
      <Markdown text={b.goal ? goalDetails(b.body, b.goal) : b.body} copyCode onCopied={onCopied} />
      {b.goal && (
        <div className="blocker-goal" aria-label="Proposed goal">
          <div className="blocker-goal-label">
            Proposed goal{b.goal.duration_s ? ` · time limit ${goalLimit(b.goal.duration_s)} from approval` : ""}
          </div>
          <div className="blocker-goal-objective">{b.goal.objective}</div>
          <div className="muted" style={{ fontSize: 12, marginTop: 6 }}>
            Approving sets this goal, replacing any current goal and its deadline.
          </div>
        </div>
      )}
    </BlockerMessage>
  );
}

/** One version of a blocker as a message in its thread. */
export function BlockerMessage({ b, link, children }: { b: Blocker; link?: boolean; children: ReactNode }) {
  return (
    <article className="msg side blocker-msg">
      <div className="msg-head">
        <span className="names">
          <span className="faint">• </span>
          {link ? <BlockerCreatorLink b={b} /> : <BlockerCreator b={b} />}
        </span>
        <span className="when">
          #{b.id} · {ago(b.created_at)} · <span title={fullTime(b.created_at)}>{new Date(b.created_at).toLocaleString()}</span>
          {b.replaces && <> · replaces #{b.replaces}</>}
        </span>
      </div>
      {b.plain_text && (
        <div className="faint thread-note" title={`${b.creator?.name ?? "The agent"} didn't reply in the thread itself, so the last text of its turn is shown.`}>
          Closing text of its turn
        </div>
      )}
      <div className="msg-body">{children}</div>
    </article>
  );
}

/** How a version closed, as a reply under it: who answered or cancelled it, and their answer. */
export function BlockerReply({ v, label = "Reply" }: { v: Blocker; label?: string }) {
  const o = v.outcome;
  const verb = v.status === BlockerStatus.Answered ? "answered" : v.status === BlockerStatus.Cancelled ? "cancelled" : "closed";
  return (
    <section className="msg card blocker-reply" aria-label={label}>
      <div className="msg-head">
        <span className="names">
          {o?.actor
            ? <><span className={o.actor.kind === Kind.Agent ? "agent" : "human"}>{o.actor.name}</span> {verb}</>
            : statusName(v.status)}
          {v.replaced_by && <span className="faint"> · replaced by #{v.replaced_by}</span>}
        </span>
        {o && <span className="when" title={fullTime(o.created_at)}>{ago(o.created_at)}</span>}
      </div>
      {o?.answer && <div className="msg-body"><Markdown text={o.answer} /></div>}
    </section>
  );
}
