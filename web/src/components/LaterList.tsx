import { useEffect, useState } from "react";
import { useBoard } from "../store";
import type { LaterMessage } from "../types";
import { ownedKey, saveDraft, storage } from "../util";
import { LaterItem, laterEditKey, loadLaterEdit, type LaterEdit } from "./LaterItem";

type LostEdit = LaterEdit & { id: number };

/** Edits this browser keeps for messages no longer listed. */
function lostEdits(later: LaterMessage[]): LostEdit[] {
  const prefix = ownedKey("draft", "later-edit:");
  if (prefix === null) return [];
  const listed = new Set(later.map((m) => m.id));
  return storage
    .keys()
    .filter((key) => key.startsWith(prefix))
    .map((key) => Number(key.slice(prefix.length)))
    .filter((id) => !listed.has(id))
    .sort((a, b) => a - b)
    .flatMap((id) => {
      const edit = loadLaterEdit(id);
      return edit ? [{ ...edit, id }] : [];
    });
}

/**
 * Your saved messages, for one agent or for all. An edit whose message was
 * sent or deleted elsewhere before it was stored is shown, to copy, until it
 * is dismissed.
 */
export function LaterList({ agentId, onError }: { agentId?: number; onError: (error: string | null) => void }) {
  const { later } = useBoard();
  const [lost, setLost] = useState<LostEdit[]>([]);
  useEffect(() => {
    if (later) setLost(lostEdits(later));
  }, [later]);
  if (!later) return null;
  const mine = (m: { agent_id: number }) => agentId === undefined || m.agent_id === agentId;
  const messages = later.filter(mine);
  const edits = lost.filter(mine);
  if (messages.length + edits.length === 0) return null;
  return (
    <ol className="later-list">
      {edits.map((e) => (
        <li key={`lost-${e.id}`} className="later-item">
          <div className="later-to error-text">
            A message for {e.agent} was sent or deleted elsewhere before this edit was saved:
          </div>
          <div className="later-body">{e.text}</div>
          <div className="later-meta">
            <span className="spacer" />
            <button
              className="btn small"
              onClick={() => {
                saveDraft(laterEditKey(e.id), "");
                setLost((old) => old.filter((o) => o.id !== e.id));
              }}
            >
              Dismiss
            </button>
          </div>
        </li>
      ))}
      {messages.map((m) => (
        <LaterItem key={m.id} message={m} showAgent={agentId === undefined} onError={onError} />
      ))}
    </ol>
  );
}
