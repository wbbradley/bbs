import { useRef, useState } from "react";
import { rpc } from "../api";
import { useBoard } from "../store";
import { ago, fullTime, loadDraft, saveDraft } from "../util";
import { MicButton } from "./Dictation";

const LIMIT = 65536;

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
  // The message being sent or discarded, or "add" while saving one.
  const [busy, setBusy] = useState<number | "add" | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Set at once, unlike `busy`, so a fast second click can't start another call.
  const running = useRef(false);
  const area = useRef<HTMLTextAreaElement>(null);
  const bytes = new TextEncoder().encode(text).length;

  const edit = (value: string) => {
    setText(value);
    saveDraft(draftKey, value);
  };

  const run = async (what: number | "add", call: () => Promise<unknown>) => {
    if (running.current) return;
    running.current = true;
    setBusy(what);
    setError(null);
    try {
      await call();
      return true;
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      return false;
    } finally {
      // Listed again whether it worked or not: another tab may have sent it.
      board.syncLater();
      running.current = false;
      setBusy(null);
    }
  };

  const add = async () => {
    if (!text.trim() || bytes > LIMIT) return;
    if (await run("add", () => rpc("add_later", { agent_id: agentId, body: text }))) edit("");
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
              <li key={m.id} className="later-item">
                <div className="later-body">{m.body}</div>
                <div className="later-meta">
                  <span className="faint" title={fullTime(m.created_at)}>
                    saved {ago(m.created_at)}
                  </span>
                  <span className="spacer" />
                  <button
                    className="btn small primary"
                    disabled={busy !== null || m.retired}
                    title={m.retired ? `${m.agent} retired` : `Send to ${m.agent} now`}
                    onClick={() => run(m.id, () => rpc("send_later", { id: m.id }))}
                  >
                    {busy === m.id ? "Sending…" : "Send"}
                  </button>
                  <button
                    className="btn small ghost danger"
                    disabled={busy !== null}
                    onClick={() => run(m.id, () => rpc("delete_later", { id: m.id }))}
                  >
                    Delete
                  </button>
                </div>
              </li>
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
            disabled={busy !== null || !text.trim() || bytes > LIMIT || board.later === null}
            onClick={add}
          >
            {busy === "add" ? "Saving…" : "Save for later"}
          </button>
        </div>
      </div>
    </aside>
  );
}
