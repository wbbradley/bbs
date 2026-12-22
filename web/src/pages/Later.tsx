import { useState } from "react";
import type { PageProps } from "../App";
import { LaterItem } from "../components/LaterItem";
import { PageHeader } from "../components/PageHeader";
import { useBoard } from "../store";

/** Every message you have saved to send later, whichever agent it is for. */
export function LaterPage({ openNav }: PageProps) {
  const board = useBoard();
  const [error, setError] = useState<string | null>(null);
  const { later } = board;
  return (
    <>
      <PageHeader title="Later" sub={later ? `${later.length} saved` : undefined} openNav={openNav} />
      <div className="page">
        {error && <div className="notice error">{error}</div>}
        {board.info && !board.has("later-queue.v1") ? (
          <div className="empty">This server does not keep messages for later.</div>
        ) : later === null ? (
          <div className="empty">{board.laterError ? `Unavailable: ${board.laterError}` : "Loading…"}</div>
        ) : later.length === 0 ? (
          <div className="empty">
            Nothing saved. Use <b>Later</b> on an agent's page to save a message for when it's free.
          </div>
        ) : (
          <ol className="later-list">
            {later.map((m) => (
              <LaterItem key={m.id} message={m} showAgent onError={setError} />
            ))}
          </ol>
        )}
      </div>
    </>
  );
}
