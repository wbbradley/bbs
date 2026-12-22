import { useRef, useState } from "react";
import { rpc } from "../api";
import { useBoard } from "../store";
import { loadDraft, saveDraft } from "../util";
import { AgentSelect } from "./AgentSelect";
import { MicButton } from "./Dictation";
import { LATER_LIMIT } from "./LaterItem";

/** Text kept in this browser for a new message whose agent is picked here. */
export const LATER_NEW_DRAFT = "later-new";

/**
 * Write a message to save for later: for `agentId`, or without one for the
 * agent picked here, if any. Unsaved text is kept in this browser.
 */
export function LaterAdd({
  agentId,
  status,
  error,
  onError,
  onSaved,
}: {
  agentId?: number;
  /** Shown beside the button while there is no error. */
  status: string;
  error: string | null;
  onError: (error: string | null) => void;
  onSaved?: () => void;
}) {
  const board = useBoard();
  const draftKey = agentId === undefined ? LATER_NEW_DRAFT : `later:${agentId}`;
  const [text, setText] = useState(() => loadDraft(draftKey));
  const [to, setTo] = useState({ agent_id: 0, agent: "", retired: false });
  const [busy, setBusy] = useState(false);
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
    onError(null);
    try {
      await rpc("add_later", { agent_id: agentId ?? to.agent_id, body: text });
      edit("");
      onSaved?.();
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
    } finally {
      board.syncLater();
      running.current = false;
      setBusy(false);
    }
  };

  return (
    <>
      {agentId === undefined && (
        <div className="later-to">
          <span className="faint">to</span>{" "}
          <AgentSelect
            agent={to}
            disabled={busy}
            onChange={(agent_id, agent) => setTo({ agent_id, agent, retired: false })}
          />
        </div>
      )}
      <div className="dictate later-add">
        <textarea
          ref={area}
          className="textarea"
          aria-label="New message"
          value={text}
          readOnly={busy}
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
        <span className={error ? "error-text" : ""}>{error ?? status}</span>
        <span className="spacer" />
        <button
          className="btn small"
          disabled={busy || !text.trim() || bytes > LATER_LIMIT || board.later === null}
          onClick={add}
        >
          {busy ? "Saving…" : "Save for later"}
        </button>
      </div>
    </>
  );
}
