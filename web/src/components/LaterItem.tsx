import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { rpc } from "../api";
import { NameLink, paths } from "../router";
import { useBoard } from "../store";
import type { LaterMessage } from "../types";
import { ago, draftOwnerNow, fullTime, loadDraft, saveDraft } from "../util";
import { fit } from "./Composer";

export const LATER_LIMIT = 65536;

/** An edit is stored once typing pauses for this long. */
export const LATER_SAVE_MS = 800;
/** A save that failed is tried again after this long. */
export const LATER_RETRY_MS = 5000;

const storable = (text: string) => !!text.trim() && new TextEncoder().encode(text).length <= LATER_LIMIT;

/** An edit not yet stored, kept only while the text it started from stands. */
function loadEdit(key: string, stored: string): string {
  try {
    const kept = JSON.parse(loadDraft(key) || "null") as { stored: string; text: string } | null;
    return kept?.stored === stored ? kept.text : stored;
  } catch {
    return stored;
  }
}

/**
 * One saved message: edited in place and stored by itself when typing pauses,
 * sent, or discarded. Send stores the text first, so what is shown is what is
 * sent. The last save wins; text not yet stored is kept in this browser.
 */
export function LaterItem({
  message: m,
  showAgent,
  onError,
}: {
  message: LaterMessage;
  /** Name the agent it is for, where the list spans agents. */
  showAgent?: boolean;
  /** Told why the last call failed, or null; it outlives this item. */
  onError: (error: string | null) => void;
}) {
  const board = useBoard();
  const { putLater, syncLater } = board;
  const { id } = m;
  const editable = board.has("later-edit.v1") && !m.retired;
  const draftKey = `later-edit:${id}`;
  const [text, setText] = useState(() => (editable ? loadEdit(draftKey, m.body) : m.body));
  const [stored, setStored] = useState(m.body);
  const [saved, setSaved] = useState(false);
  const [failed, setFailed] = useState(false);
  const [busy, setBusy] = useState<"send" | "delete" | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  // The same, as of now, for work that outlasts a render.
  const now = useRef({
    text,
    stored,
    owner: draftOwnerNow(),
    mounted: true,
    /** Being sent or discarded: a double click does nothing more. */
    acting: false,
    timer: undefined as number | undefined,
    saving: null as Promise<boolean> | null,
    again: false,
  });

  const keep = useCallback(
    (next: { text?: string; stored?: string }) => {
      const s = Object.assign(now.current, next);
      setText(s.text);
      setStored(s.stored);
      const edit = s.text === s.stored ? "" : JSON.stringify({ stored: s.stored, text: s.text });
      saveDraft(draftKey, edit, s.owner);
    },
    [draftKey],
  );

  /** Store the text as it now stands; resolves whether it is stored. */
  const save = useCallback((): Promise<boolean> => {
    const s = now.current;
    window.clearTimeout(s.timer);
    if (s.saving) {
      // One save at a time, so an older text never lands on a newer one.
      s.again = true;
      return s.saving;
    }
    if (s.text === s.stored) return Promise.resolve(true);
    if (!storable(s.text)) return Promise.resolve(false);
    const run = async () => {
      try {
        do {
          s.again = false;
          const body = s.text;
          const change = await rpc<{ message: LaterMessage; revision: number }>("update_later", { id, body });
          keep({ stored: body });
          putLater(change);
        } while (s.again && s.text !== s.stored && storable(s.text));
        setSaved(true);
        setFailed(false);
        onError(null);
        return s.text === s.stored;
      } catch (e) {
        setFailed(true);
        onError(e instanceof Error ? e.message : String(e));
        // It may have been sent or discarded elsewhere.
        syncLater();
        if (s.mounted) s.timer = window.setTimeout(save, LATER_RETRY_MS);
        return false;
      } finally {
        s.saving = null;
      }
    };
    return (s.saving = run());
  }, [id, keep, putLater, syncLater, onError]);

  const edit = (value: string) => {
    keep({ text: value });
    window.clearTimeout(now.current.timer);
    now.current.timer = window.setTimeout(save, LATER_SAVE_MS);
  };

  // An edit kept from before is stored now, and one still waiting on the way out.
  useEffect(() => {
    const s = now.current;
    s.mounted = true;
    if (editable) void save();
    return () => {
      s.mounted = false;
      window.clearTimeout(s.timer);
      if (editable && !s.acting) void save();
    };
  }, [editable, save]);

  // A change from elsewhere shows unless this text was edited too.
  useEffect(() => {
    const s = now.current;
    if (m.body !== s.stored) keep({ stored: m.body, text: s.text === s.stored ? m.body : s.text });
  }, [m.body, keep]);

  useLayoutEffect(() => {
    if (area.current) fit(area.current);
  }, [text]);

  const act = async (what: "send" | "delete") => {
    const s = now.current;
    if (s.acting) return;
    s.acting = true;
    setBusy(what);
    onError(null);
    try {
      if (what === "send" && editable && !(await save())) return;
      window.clearTimeout(s.timer);
      if (s.saving) await s.saving;
      await rpc(what === "send" ? "send_later" : "delete_later", { id });
      // Gone, so nothing is left to store.
      s.text = s.stored;
      saveDraft(draftKey, "", s.owner);
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
      if (s.text !== s.stored) s.timer = window.setTimeout(save, LATER_SAVE_MS);
    } finally {
      // Listed again whether it worked or not: another tab may have sent it.
      syncLater();
      s.acting = false;
      setBusy(null);
    }
  };

  const status = !text.trim()
    ? "empty text isn't saved"
    : !storable(text)
      ? `too long to save (${LATER_LIMIT} bytes at most)`
      : text !== stored
        ? failed
          ? "not saved; trying again"
          : "saving…"
        : saved
          ? "changes saved"
          : `saved ${ago(m.created_at)}`;

  return (
    <li className="later-item">
      {showAgent && (
        <div className="later-to">
          <span className="faint">to</span>{" "}
          {m.retired ? (
            <>
              <span className="agent">{m.agent}</span> <span className="faint">(retired)</span>
            </>
          ) : (
            <NameLink to={paths.agent(m.agent)} className="agent">
              {m.agent}
            </NameLink>
          )}
        </div>
      )}
      {editable ? (
        <textarea
          ref={area}
          rows={1}
          className="textarea later-text"
          aria-label={`Saved message for ${m.agent}`}
          value={text}
          readOnly={busy !== null}
          onChange={(e) => edit(e.target.value)}
          onBlur={() => void save()}
        />
      ) : (
        <div className="later-body">{m.body}</div>
      )}
      <div className="later-meta">
        <span className={failed && text !== stored ? "error-text" : "faint"} title={fullTime(m.created_at)}>
          {status}
        </span>
        <span className="spacer" />
        <button
          className="btn small primary"
          disabled={busy !== null || m.retired || !storable(text)}
          title={m.retired ? `${m.agent} retired` : `Send to ${m.agent} now`}
          onClick={() => act("send")}
        >
          {busy === "send" ? "Sending…" : "Send"}
        </button>
        <button className="btn small ghost danger" disabled={busy !== null} onClick={() => act("delete")}>
          Delete
        </button>
      </div>
    </li>
  );
}
