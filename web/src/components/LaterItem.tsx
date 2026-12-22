import { useCallback, useEffect, useRef, useState, type ComponentProps } from "react";
import { rpc } from "../api";
import { NameLink, paths } from "../router";
import { useBoard } from "../store";
import type { LaterMessage } from "../types";
import { ago, draftOwnerNow, fullTime, loadDraft, same, saveDraft } from "../util";
import { useFit } from "./useFit";

export const LATER_LIMIT = 65536;

/** An edit is stored once typing pauses for this long. */
export const LATER_SAVE_MS = 800;
/** A save that failed is tried again after this long. */
export const LATER_RETRY_MS = 5000;

const storable = (text: string) => !!text.trim() && new TextEncoder().encode(text).length <= LATER_LIMIT;

/** An edit not yet stored, as this browser keeps it. */
export interface LaterEdit {
  agent_id: number;
  agent: string;
  /** The stored text it started from: it applies only while that stands. */
  stored: string;
  text: string;
}

export const laterEditKey = (id: number) => `later-edit:${id}`;
/** Where an edit goes when the text it started from changed elsewhere. */
export const laterLostKey = (id: number) => `later-lost:${id}`;

export function loadLaterEdit(key: string): LaterEdit | null {
  try {
    return JSON.parse(loadDraft(key) || "null") as LaterEdit | null;
  } catch {
    return null;
  }
}

/** The editable text, fitted from the moment it replaces a retired agent's plain text. */
function LaterText(props: ComponentProps<"textarea"> & { value: string }) {
  const area = useRef<HTMLTextAreaElement>(null);
  useFit(area, props.value);
  return <textarea ref={area} rows={1} className="textarea later-text" {...props} />;
}

/** Which agent a saved message is for: any live one that reads its mail. */
function AgentSelect({
  message: m,
  picked,
  disabled,
  onChange,
}: {
  message: LaterMessage;
  /** The agent it is being moved to, if any. */
  picked: number | null;
  disabled: boolean;
  onChange: (agentId: number) => void;
}) {
  const { agents, me } = useBoard();
  const offered = agents
    .filter((a) => a.id !== null && !a.send_only)
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  const mine = offered.filter((a) => same(a.owner, me.name));
  const others = offered.filter((a) => !same(a.owner, me.name));
  const options = (list: typeof offered) =>
    list.map((a) => (
      <option key={a.id} value={a.id!}>
        {a.name}
      </option>
    ));
  return (
    <select
      className="input later-agent"
      aria-label="Agent this message is for"
      value={picked ?? m.agent_id}
      disabled={disabled}
      onChange={(e) => onChange(Number(e.target.value))}
    >
      {!offered.some((a) => a.id === m.agent_id) && (
        <option value={m.agent_id}>
          {m.agent}
          {m.retired && " (retired)"}
        </option>
      )}
      {mine.length > 0 && <optgroup label="Your agents">{options(mine)}</optgroup>}
      {others.length > 0 && <optgroup label="Other agents">{options(others)}</optgroup>}
    </select>
  );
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
  /** Show the agent it is for, to change, where the list spans agents. */
  showAgent?: boolean;
  /** Told why the last Send, Delete or change of agent failed, or null; it outlives this item. */
  onError: (error: string | null) => void;
}) {
  const board = useBoard();
  const { putLater, syncLater } = board;
  const { id, agent_id, agent } = m;
  const editable = board.has("later-edit.v1") && !m.retired;
  const movable = board.has("later-move.v1");
  const [text, setText] = useState(() => {
    const kept = loadLaterEdit(laterEditKey(id));
    return kept?.stored === m.body ? kept.text : m.body;
  });
  const [stored, setStored] = useState(m.body);
  const [saved, setSaved] = useState(false);
  // Why the last save failed; it matters only while the text is not stored.
  const [failed, setFailed] = useState<string | null>(null);
  const [busy, setBusy] = useState<"send" | "delete" | "move" | null>(null);
  const [picked, setPicked] = useState<number | null>(null);
  // The same, as of now, for work that outlasts a render.
  const now = useRef({
    text,
    stored,
    /** The text as last listed. */
    listed: m.body,
    owner: draftOwnerNow(),
    mounted: true,
    editable,
    /** Being sent, discarded or moved: a double click does nothing more. */
    acting: false,
    /** The agent last picked; a pick made during a move is moved to next. */
    picked: agent_id,
    timer: undefined as number | undefined,
    saving: null as Promise<boolean> | null,
    again: false,
  });

  const keep = useCallback(
    (next: { text?: string; stored?: string }) => {
      const s = Object.assign(now.current, next);
      setText(s.text);
      setStored(s.stored);
      const edit: LaterEdit = { agent_id, agent, stored: s.stored, text: s.text };
      saveDraft(laterEditKey(id), s.text === s.stored ? "" : JSON.stringify(edit), s.owner);
    },
    [id, agent_id, agent],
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
    if (!s.editable || !storable(s.text)) return Promise.resolve(false);
    const run = async () => {
      try {
        do {
          s.again = false;
          const body = s.text;
          const change = await rpc<{ message: LaterMessage; revision: number }>("update_later", { id, body });
          if (putLater(change)) keep({ stored: body });
          // Changed elsewhere since: that text is the stored one.
          else keep({ stored: s.listed, text: s.text === body ? s.listed : s.text });
        } while (s.again && s.editable && s.text !== s.stored && storable(s.text));
        setSaved(true);
        setFailed(null);
        return s.text === s.stored;
      } catch (e) {
        setFailed(e instanceof Error ? e.message : String(e));
        // It may have been sent or discarded elsewhere.
        syncLater();
        if (s.mounted && s.editable) s.timer = window.setTimeout(save, LATER_RETRY_MS);
        return false;
      } finally {
        s.saving = null;
      }
    };
    return (s.saving = run());
  }, [id, keep, putLater, syncLater]);

  const edit = (value: string) => {
    keep({ text: value });
    window.clearTimeout(now.current.timer);
    now.current.timer = window.setTimeout(save, LATER_SAVE_MS);
  };

  // An edit kept from before is stored now. Once the agent retires nothing
  // can be, so nothing is tried again.
  useEffect(() => {
    const s = now.current;
    s.editable = editable;
    if (editable) void save();
    else window.clearTimeout(s.timer);
  }, [editable, save]);

  // An edit still waiting is stored on the way out, and kept until it is.
  useEffect(() => {
    const s = now.current;
    s.mounted = true;
    // One kept for older text is not put over the newer: LaterList shows it.
    const kept = loadLaterEdit(laterEditKey(id));
    if (kept && kept.stored !== s.stored && kept.text !== s.stored) {
      saveDraft(laterLostKey(id), JSON.stringify(kept), s.owner);
    }
    keep({});
    return () => {
      s.mounted = false;
      window.clearTimeout(s.timer);
      if (s.acting || s.text === s.stored) return;
      keep({});
      void save();
    };
  }, [id, keep, save]);

  // A change from elsewhere shows unless this text was edited too.
  useEffect(() => {
    const s = now.current;
    s.listed = m.body;
    if (m.body !== s.stored) keep({ stored: m.body, text: s.text === s.stored ? m.body : s.text });
  }, [m.body, keep]);

  /** Move to the agent last picked, whatever became of the picks before it. */
  const move = async () => {
    const s = now.current;
    for (;;) {
      const to = s.picked;
      try {
        putLater(await rpc<{ message: LaterMessage; revision: number }>("move_later", { id, agent_id: to }));
        if (s.picked === to) return;
      } catch (e) {
        if (s.picked === to) throw e;
      }
    }
  };

  const pick = (to: number) => {
    now.current.picked = to;
    setPicked(to);
    void act("move");
  };

  const act = async (what: "send" | "delete" | "move") => {
    const s = now.current;
    if (s.acting) return;
    s.acting = true;
    setBusy(what);
    onError(null);
    try {
      if (what === "send" && editable && !(await save())) return;
      window.clearTimeout(s.timer);
      if (s.saving) await s.saving;
      if (what === "move") {
        await move();
        if (s.text !== s.stored) s.timer = window.setTimeout(save, LATER_SAVE_MS);
        return;
      }
      // Naming the agent shown, so one changed elsewhere is never sent to.
      if (what === "send") await rpc("send_later", { id, agent_id });
      else await rpc("delete_later", { id });
      // Gone, so nothing is left to store.
      s.text = s.stored;
      saveDraft(laterEditKey(id), "", s.owner);
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
      if (s.text !== s.stored) s.timer = window.setTimeout(save, LATER_SAVE_MS);
    } finally {
      // Listed again whether it worked or not: another tab may have sent it.
      syncLater();
      s.acting = false;
      setBusy(null);
      setPicked(null);
    }
  };

  const changed = text !== stored;
  const status = !changed
    ? saved
      ? "changes saved"
      : `saved ${ago(m.created_at)}`
    : m.retired
      ? `not saved: ${agent} retired`
      : !text.trim()
        ? "empty text isn't saved"
        : !storable(text)
          ? `too long to save (${LATER_LIMIT} bytes at most)`
          : failed
            ? `not saved (${failed}); trying again`
            : "saving…";

  return (
    <li className="later-item">
      {showAgent && (
        <div className="later-to">
          <span className="faint">to</span>{" "}
          {movable ? (
            <>
              {/* Still enabled during a move, which would otherwise drop the keyboard focus. */}
              <AgentSelect
                message={m}
                picked={picked}
                disabled={busy === "send" || busy === "delete"}
                onChange={pick}
              />{" "}
              {!m.retired && <NameLink to={paths.agent(m.agent)} className="faint">open</NameLink>}
            </>
          ) : m.retired ? (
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
        <LaterText
          aria-label={`Saved message for ${m.agent}`}
          value={text}
          readOnly={busy !== null}
          onChange={(e) => edit(e.target.value)}
          onBlur={() => void save()}
        />
      ) : (
        <div className="later-body">{text}</div>
      )}
      <div className="later-meta">
        <span className={changed && (failed || m.retired) ? "error-text" : "faint"} title={fullTime(m.created_at)}>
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
