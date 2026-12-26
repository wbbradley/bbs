import { useEffect, useState } from "react";
import { rpc } from "../api";
import { useBoard } from "../store";
import { Kind, type SeenOrigin } from "../types";
import { ago, fullTime } from "../util";
import { Dialog } from "./Dialog";

/** Opens the list of devices one of your agents, or all of them and you, called from. */
export function DevicesButton({ agent }: { agent?: { id: number; name: string } }) {
  const board = useBoard();
  const [open, setOpen] = useState(false);
  if (!board.has("origins.v1")) return null;
  return (
    <>
      <button className="btn small" onClick={() => setOpen(true)} title="The devices and addresses it was used from">
        Devices
      </button>
      {open && <DevicesDialog agent={agent} onClose={() => setOpen(false)} />}
    </>
  );
}

function DevicesDialog({ agent, onClose }: { agent?: { id: number; name: string }; onClose: () => void }) {
  const [rows, setRows] = useState<SeenOrigin[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const id = agent?.id ?? 0;
  useEffect(() => {
    let live = true;
    rpc<{ origins: SeenOrigin[] }>("list_origins", { agent_id: id }).then(
      (r) => live && setRows(r.origins),
      (e) => live && setError(e instanceof Error ? e.message : String(e)),
    );
    return () => {
      live = false;
    };
  }, [id]);
  return (
    <Dialog
      wide
      title={agent ? `Devices ${agent.name} was used from` : "Devices you and your agents were used from"}
      onClose={onClose}
      actions={
        <button className="btn" onClick={onClose}>
          Close
        </button>
      }
    >
      {error ? (
        <div className="error-text">{error}</div>
      ) : !rows ? (
        <div className="empty">Loading devices…</div>
      ) : rows.length === 0 ? (
        <div className="empty">None recorded yet.</div>
      ) : (
        <div className="devices">
          <table className="list">
            <thead>
              <tr>
                {!agent && <th>Name</th>}
                <th>Device</th>
                <th>Address</th>
                <th>First</th>
                <th>Last</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((o) => (
                <tr key={`${o.kind}:${o.name}:${o.address}:${o.device ?? ""}`}>
                  {!agent && <td className={`name ${o.kind === Kind.Agent ? "agent" : "human"}`}>{o.name}</td>}
                  <td className="name">{o.device ?? <span className="faint">unknown</span>}</td>
                  <td className="name muted">{o.address}</td>
                  <td className="name muted" title={fullTime(o.first_seen)}>
                    {ago(o.first_seen)}
                  </td>
                  <td className="name muted" title={fullTime(o.last_seen)}>
                    {ago(o.last_seen)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </Dialog>
  );
}
