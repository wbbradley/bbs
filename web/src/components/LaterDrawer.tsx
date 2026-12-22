import { useRef, useState } from "react";
import { rpc } from "../api";
import { useBoard } from "../store";
import { loadDraft, saveDraft } from "../util";
import { MicButton } from "./Dictation";
import { LATER_LIMIT, LaterItem } from "./LaterItem";

/**
 * Your "Later" queue for one agent: messages to send it once it is free. Kept
 * on the server for you alone; the agent sees a message only when you send
 * it, as an ordinary direct message. Unsaved text is kept in this browser.
 */
export function LaterDrawer({ agentId, agent, onClose }: { agentId: number; agent: string; onClose: () => void }) {
  const board = useBoard();
  const saved = (board.later ?? []).filter((m) => m.agent_id === agentId);
  const draftKey = `later:${agentId}`;
  const [text, setText] = useState(() => loadDraft(draftKey));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Set at once, unlike `busy`, so a fast second click can't start another call.
  const running = useRef(false);
  const area = useRef<HTMLTextAreaElement>(null);
  const bytes = new TextEncoder().encode(text).length;

  const edit = (value: string) => {
    setText(value);
    saveDraft(draftKey, value);
  };

  const add = async () => {
    if (running.current || !text.trim() || bytes > LATER_LIMIT) return;
    running.current = true;
    setBusy(true);
    setError(null);
    try {
      await rpc("add_later", { agent_id: agentId, body: text });
      edit("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      board.syncLater();
      running.current = false;
      setBusy(false);
    }
  };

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
        ) : saved.length === 0 ? (
          <div className="faint">Nothing saved. Write something below to send {agent} when it's free.</div>
        ) : (
          <ol className="later-list">
            {saved.map((m) => (
              <LaterItem key={m.id} message={m} onError={setError} />
            ))}
          </ol>
        )}
        <div className="dictate later-add">
          <textarea
            ref={area}
            className="textarea"
            value={text}
            onChange={(e) => edit(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                e.preventDefault();
                add();
              }
            }}
            placeholder="A message to send later. Only you see it until you send it."
            autoFocus
          />
          <MicButton target={area} value={text} onChange={edit} />
        </div>
        <div className="composer-hint">
          <span className={error ? "error-text" : ""}>{error ?? `${saved.length} saved`}</span>
          <span className="spacer" />
          <button
            className="btn small"
            disabled={busy || !text.trim() || bytes > LATER_LIMIT || board.later === null}
            onClick={add}
          >
            {busy ? "Saving…" : "Save for later"}
          </button>
        </div>
      </div>
    </aside>
  );
}
