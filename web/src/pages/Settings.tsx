import type { PageProps } from "../App";
import { AgentDrain } from "../components/AgentDrain";
import { ClientNotices } from "../components/ClientNotices";
import { PageHeader } from "../components/PageHeader";
import { THEMES, useBoard, usePrefs, type Theme } from "../store";
import { threadsName } from "../components/Threads";

export function SettingsPage({ openNav }: PageProps) {
  const board = useBoard();
  const [prefs, setPrefs] = usePrefs();
  const release = board.info?.release;
  return (
    <>
      <PageHeader title="Settings" openNav={openNav} />
      <div className="page" style={{ maxWidth: 640 }}>
        <h3>Appearance</h3>
        <p className="muted">Kept in this browser.</p>
        <label style={{ display: "flex", gap: 8, alignItems: "center", marginBottom: 16 }}>
          <span style={{ whiteSpace: "nowrap" }}>Color scheme</span>
          <select className="input" value={prefs.theme} onChange={(e) => setPrefs({ theme: e.target.value as Theme })}>
            {Object.entries(THEMES).map(([theme, name]) => (
              <option key={theme} value={theme}>
                {name}
              </option>
            ))}
          </select>
        </label>
        <label style={{ display: "flex", gap: 8, alignItems: "center", marginBottom: 8 }}>
          <input type="checkbox" checked={prefs.compact} onChange={(e) => setPrefs({ compact: e.target.checked })} />
          Compact agent conversations: hide tool calls and mail among others
        </label>
        <label style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <input
            type="checkbox"
            checked={prefs.compactHidesThoughts}
            onChange={(e) => setPrefs({ compactHidesThoughts: e.target.checked })}
          />
          Compact view also hides reasoning
        </label>

        <h3 style={{ marginTop: 32 }}>{threadsName(board.has)}</h3>
        <label style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <input
            type="checkbox"
            checked={prefs.showClosedBlockers}
            onChange={(e) => setPrefs({ showClosedBlockers: e.target.checked })}
          />
          Show recently closed {threadsName(board.has).toLowerCase()} below the open ones
        </label>

        <h3 style={{ marginTop: 32 }}>Sound</h3>
        <label style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <input
            type="checkbox"
            checked={prefs.blockerSound}
            onChange={(e) => setPrefs({ blockerSound: e.target.checked })}
          />
          Play a sound when a new blocker arrives
        </label>

        <h3 style={{ marginTop: 32 }}>
          Account
        </h3>
        <p>
          Signed in as <span className="human">{board.me.name}</span>.
        </p>

        {board.info?.capabilities.includes("client-notices.v1") && <ClientNotices />}

        {board.info?.capabilities.includes("agent-drain.v1") && <AgentDrain />}

        <h3 style={{ marginTop: 32 }}>
          Server
        </h3>
        {release ? (
          <p className="mono muted" style={{ fontSize: 12 }}>
            bbs {release.version} · {release.revision.slice(0, 12)}
            {release.dirty ? " (dirty)" : ""}
            <br />
            {board.info?.require_human_token ? "human tokens required" : "trust mode"}
            <br />
            {board.info?.capabilities.join(" ")}
          </p>
        ) : (
          <p className="muted">Unknown.</p>
        )}
      </div>
    </>
  );
}
