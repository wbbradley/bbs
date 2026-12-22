import { useEffect, useState } from "react";
import { useBoard } from "../store";
import type { LaterMessage } from "../types";
import { ownedKey, saveDraft, storage } from "../util";
import { LaterItem, laterEditKey, laterLostKey, loadLaterEdit, type LaterEdit } from "./LaterItem";

interface LostEdit extends LaterEdit {
  /** Its draft key. */
  key: string;
  /** What happened to the message elsewhere. */
  fate: string;
}

/** The ids with a draft kept under `prefix`. */
function keptIds(prefix: string): number[] {
  const owned = ownedKey("draft", prefix);
  if (owned === null) return [];
  return storage
    .keys()
    .filter((key) => key.startsWith(owned))
    .map((key) => Number(key.slice(owned.length)))
    .sort((a, b) => a - b);
}

/** Edits this browser keeps that can no longer be stored. */
function lostEdits(later: LaterMessage[]): LostEdit[] {
  const listed = new Set(later.map((m) => m.id));
  const lost = [
    ...keptIds("later-lost:").map((id) => ({ key: laterLostKey(id), fate: "changed" })),
    ...keptIds("later-edit:")
      .filter((id) => !listed.has(id))
      .map((id) => ({ key: laterEditKey(id), fate: "sent or deleted" })),
  ];
  return lost.flatMap((l) => {
    const edit = loadLaterEdit(l.key);
    return edit ? [{ ...edit, ...l }] : [];
  });
}

/**
 * Your saved messages, for one agent or for all. An edit whose message was
 * changed, sent or deleted elsewhere before it was stored is shown, to copy,
 * until it is dismissed.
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
        <li key={e.key} className="later-item">
          <div className="later-to error-text">
            A message for {e.agent || "no agent yet"} was {e.fate} elsewhere before this edit was saved:
          </div>
          <div className="later-body">{e.text}</div>
          <div className="later-meta">
            <span className="spacer" />
            <button
              className="btn small"
              onClick={() => {
                saveDraft(e.key, "");
                setLost((old) => old.filter((o) => o.key !== e.key));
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
