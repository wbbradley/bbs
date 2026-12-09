import { goalDetails, goalLimit } from "../blockerChoices";
import { Markdown } from "../Markdown";
import { NameLink, paths } from "../router";
import { BlockerStatus, Kind, type Blocker } from "../types";
import { ago, fullTime } from "../util";

export const statusName = (status: number) => status === BlockerStatus.Answered ? "Answered"
  : status === BlockerStatus.Cancelled ? "Cancelled"
  : status === BlockerStatus.Superseded ? "Superseded" : "Closed";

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

/** A blocker's header and body; `onCopied` runs after a code block is copied. */
export function BlockerBody({ b, onCopied }: { b: Blocker; onCopied?: () => void }) {
  return (
    <>
      <div className="muted" style={{ fontSize: 12, marginBottom: 8 }}>
        #{b.id} from <BlockerCreatorLink b={b} />, {ago(b.created_at)} ·{" "}
        <span title={fullTime(b.created_at)}>{new Date(b.created_at).toLocaleString()}</span>
        {b.replaces && <span> · replaces #{b.replaces}</span>}
      </div>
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
    </>
  );
}
