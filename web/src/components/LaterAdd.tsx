import { useRef, useState } from "react";
import { rpc } from "../api";
import { useBoard } from "../store";
import { loadDraft, saveDraft } from "../util";
import { AgentSelect } from "./AgentSelect";
import { MicButton } from "./Dictation";
import { LATER_LIMIT } from "./LaterItem";
import { useFit } from "./useFit";

/** Text kept in this browser for a new message whose agent is picked here. */
export const LATER_NEW_DRAFT = "later-new";
/** The agent picked for that message, kept from before any text is written. */
const LATER_NEW_AGENT = "later-new-agent";

const NOBODY = { agent_id: 0, agent: "", retired: false };

function loadAgent(): typeof NOBODY {
  try {
    return { ...NOBODY, ...JSON.parse(loadDraft(LATER_NEW_AGENT) || "{}") };
  } catch {
    return NOBODY;
  }
}

/**
 * Write a message to save for later: for `agentId`, or without one for the
 * agent picked here, if any. Unsaved text is kept in this browser.
 */
export function LaterAdd({
  agentId,
  status,
  error,
  onError,
  onBusy,
  onSaved,
}: {
  agentId?: number;
  /** Shown beside the button while there is no error. */
  status: string;
  error: string | null;
  onError: (error: string | null) => void;
  /** Told when a save starts and ends. */
  onBusy?: (busy: boolean) => void;
  onSaved?: () => void;
}) {
  const board = useBoard();
  const draftKey = agentId === undefined ? LATER_NEW_DRAFT : `later:${agentId}`;
  const [text, setText] = useState(() => loadDraft(draftKey));
  const [to, setTo] = useState(loadAgent);
  const [busy, setBusy] = useState(false);
  // Set at once, unlike `busy`, so a fast second click can't start another call.
  const running = useRef(false);
  const area = useRef<HTMLTextAreaElement>(null);
  // The drawer's box fills the drawer instead.
  const unfitted = useRef<HTMLTextAreaElement>(null);
  useFit(agentId === undefined ? area : unfitted, text);
  const bytes = new TextEncoder().encode(text).length;

  const edit = (value: string) => {
    setText(value);
    saveDraft(draftKey, value);
  };

  const add = async () => {
    if (running.current || !text.trim() || bytes > LATER_LIMIT) return;
    running.current = true;
    setBusy(true);
    onBusy?.(true);
    onError(null);
    try {
      await rpc("add_later", { agent_id: agentId ?? to.agent_id, body: text });
      setText("");
      // Text written since, in a form opened anew during the save, stays.
      if (loadDraft(draftKey) === text) {
        saveDraft(draftKey, "");
        if (agentId === undefined) saveDraft(LATER_NEW_AGENT, "");
      }
      onSaved?.();
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
    } finally {
      board.syncLater();
      running.current = false;
      setBusy(false);
      onBusy?.(false);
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
            onChange={(agent_id, agent) => {
              setTo({ agent_id, agent, retired: false });
              saveDraft(LATER_NEW_AGENT, JSON.stringify({ agent_id, agent }));
            }}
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
