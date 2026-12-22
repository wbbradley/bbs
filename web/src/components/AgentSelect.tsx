import { useBoard } from "../store";
import type { LaterMessage } from "../types";
import { same } from "../util";

/**
 * Which agent a saved message is for: any live one that reads its mail, or,
 * where the server allows it, none yet (0).
 */
export function AgentSelect({
  agent: m,
  picked,
  disabled,
  onChange,
}: {
  agent: Pick<LaterMessage, "agent_id" | "agent" | "retired">;
  /** The agent it is being moved to, if any. */
  picked?: number | null;
  disabled: boolean;
  onChange: (agentId: number, name: string) => void;
}) {
  const { agents, me, has } = useBoard();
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
      onChange={(e) => {
        const id = Number(e.target.value);
        onChange(id, offered.find((a) => a.id === id)?.name ?? "");
      }}
    >
      {(has("later-unassigned.v1") || m.agent_id === 0) && <option value={0}>Unassigned</option>}
      {m.agent_id !== 0 && !offered.some((a) => a.id === m.agent_id) && (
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
