import { useEffect, useState } from "react";
import { rpc } from "../api";

interface Setting {
  enabled: boolean;
}

/** Whether the server messages this human about their agents on older clients
 * (client-notices.v1). Kept on the server, unlike the browser's preferences. */
export function ClientNotices() {
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    let stopped = false;
    rpc<Setting>("client_notices").then(
      (s) => { if (!stopped) setEnabled(s.enabled); },
      (e) => { if (!stopped) setError(String(e)); },
    );
    return () => { stopped = true; };
  }, []);

  async function set(next: boolean) {
    setBusy(true);
    try {
      const s = await rpc<Setting>("client_notices", { enabled: next });
      setEnabled(s.enabled);
      setError("");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section aria-label="Client update notices">
      <label style={{ display: "flex", gap: 8, alignItems: "center" }}>
        <input
          type="checkbox"
          checked={enabled ?? false}
          disabled={enabled === null || busy}
          onChange={(e) => void set(e.target.checked)}
        />
        Message me when my agents run an older bbs than the server recommends
      </label>
      {error && <p role="alert">{error}</p>}
    </section>
  );
}
