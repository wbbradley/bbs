import { useState } from "react";
import { useBoard } from "../store";
import { LaterAdd } from "./LaterAdd";
import { LaterList } from "./LaterList";

/**
 * Your "Later" queue for one agent: messages to send it once it is free. Kept
 * on the server for you alone; the agent sees a message only when you send
 * it, as an ordinary direct message. Unsaved text is kept in this browser.
 */
export function LaterDrawer({ agentId, agent, onClose }: { agentId: number; agent: string; onClose: () => void }) {
  const board = useBoard();
  const saved = (board.later ?? []).filter((m) => m.agent_id === agentId);
  const [error, setError] = useState<string | null>(null);

  return (
    <aside className="drawer">
      <div className="drawer-head">
        <span>
          Later for <span className="agent">{agent}</span>
        </span>
        <span className="spacer" />
        <button className="btn small" onClick={onClose}>
          Close
        </button>
      </div>
      <div className="drawer-body later">
        {board.later === null ? (
          <div className="faint">{board.laterError ? `unavailable: ${board.laterError}` : "loading…"}</div>
        ) : (
          saved.length === 0 && (
            <div className="faint">Nothing saved. Write something below to send {agent} when it's free.</div>
          )
        )}
        <LaterList agentId={agentId} onError={setError} />
        <LaterAdd agentId={agentId} status={`${saved.length} saved`} error={error} onError={setError} />
      </div>
    </aside>
  );
}
