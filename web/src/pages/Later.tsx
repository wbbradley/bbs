import { useEffect, useRef, useState } from "react";
import type { PageProps } from "../App";
import { LATER_NEW_DRAFT, LaterAdd } from "../components/LaterAdd";
import { LaterList } from "../components/LaterList";
import { PageHeader } from "../components/PageHeader";
import { useBoard } from "../store";
import { loadDraft } from "../util";

/** Every message you have saved to send later, whichever agent it is for, if any. */
export function LaterPage({ openNav }: PageProps) {
  const board = useBoard();
  const [error, setError] = useState<string | null>(null);
  // Text left unsaved last time is shown again.
  const [writing, setWriting] = useState(() => !!loadDraft(LATER_NEW_DRAFT));
  const [addError, setAddError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const button = useRef<HTMLButtonElement>(null);
  const saved = useRef(false);
  // The form closes once saved; the focus goes to New, to write another.
  useEffect(() => {
    if (!writing && saved.current) button.current?.focus();
    saved.current = false;
  }, [writing]);
  const { later } = board;
  const canAdd = board.has("later-unassigned.v1");
  const close = () => {
    setWriting(false);
    setAddError(null);
  };
  return (
    <>
      <PageHeader title="Later" sub={later ? `${later.length} saved` : undefined} openNav={openNav}>
        {canAdd && (
          <button
            ref={button}
            className="btn primary small"
            aria-expanded={writing}
            disabled={saving}
            onClick={() => (writing ? close() : setWriting(true))}
          >
            {writing ? "Close" : "New"}
          </button>
        )}
      </PageHeader>
      <div className="page">
        {error && <div className="notice error">{error}</div>}
        {canAdd && writing && (
          <div className="later-item later-new">
            <LaterAdd
              status=""
              error={addError}
              onError={setAddError}
              onBusy={setSaving}
              onSaved={() => {
                saved.current = true;
                close();
              }}
            />
          </div>
        )}
        {board.info && !board.has("later-queue.v1") ? (
          <div className="empty">This server does not keep messages for later.</div>
        ) : later === null ? (
          <div className="empty">{board.laterError ? `Unavailable: ${board.laterError}` : "Loading…"}</div>
        ) : (
          later.length === 0 &&
          !writing && (
            <div className="empty">
              Nothing saved. Use {canAdd && <><b>New</b> here, or </>}
              <b>Later</b> on an agent's page{canAdd && ","} to save a message for when it's free.
            </div>
          )
        )}
        <LaterList onError={setError} />
      </div>
    </>
  );
}
