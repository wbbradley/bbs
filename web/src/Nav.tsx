import { useEffect, useState, type ReactNode } from "react";
import { logout } from "./api";
import { Link, navigate, paths, usePath } from "./router";
import { laterFor, sortAgents, useBoard, type LiveAgent } from "./store";
import { betweenTurns, FocusMark } from "./components/Focus";
import { GoalMark } from "./components/Goal";
import { ago, cap99, remoteLabel, same } from "./util";
import type { AgentClient, RemoteCorrespondent } from "./types";
import { threadsName } from "./components/Threads";

/** How often the agents' ages are drawn again; nothing is asked of the server. */
const AGE_TICK_MS = 30000;

/** No activity for longer than this makes an agent inactive: the 7 days after
 * which BBS used to retire it. */
const INACTIVE_AFTER_MS = 7 * 24 * 60 * 60 * 1000;

/**
 * Whether an agent has done nothing for longer than `INACTIVE_AFTER_MS`, by its
 * newest activity or message. One in focus mode or mid-turn is never inactive.
 */
function isInactive(a: LiveAgent, now: number = Date.now()): boolean {
  if (a.focused_at || (a.turn_event && !betweenTurns(a.turn_event))) return false;
  const last = Math.max(Date.parse(a.active_at), a.last_sent_at ? Date.parse(a.last_sent_at) : -Infinity);
  return now - last > INACTIVE_AFTER_MS;
}

/**
 * The left navigation replaces `bbs connect`'s main menu: the board's pages,
 * then the human's own agents and the groups as direct links, each with the
 * counts that ask for attention.
 */
export function Nav({ onSearch }: { onSearch: () => void }) {
  const board = useBoard();
  const path = usePath();
  const [showOthers, setShowOthers] = useState(false);
  const [showInactive, setShowInactive] = useState(false);
  const [, tick] = useState(0);
  useEffect(() => {
    const t = window.setInterval(() => tick((n) => n + 1), AGE_TICK_MS);
    return () => window.clearInterval(t);
  }, []);
  // An agent's flag is the blockers it opened itself, by its stable id, never
  // those of the groups it shares.
  const created = (a: LiveAgent) => (a.id === null ? 0 : (board.createdBlockers?.get(a.id) ?? 0));
  // Send-only agents go last: nothing reads their mail.
  const mine = board.agents
    .filter((a) => same(a.owner, board.me.name))
    .sort(
      (a, b) =>
        Number(!!a.send_only) - Number(!!b.send_only) ||
        a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
    );
  // Inactive agents are hidden until asked for, so an owner can still find one to
  // retire. One with unread mail or open blockers, or whose page is open, stays.
  const hidden = (a: LiveAgent) =>
    isInactive(a) && a.unread === 0 && created(a) === 0 && !same(path, paths.agent(a.name));
  const inactive = mine.filter(hidden).length;
  const shown = showInactive ? mine : mine.filter((a) => !hidden(a));
  const others = sortAgents(
    board.agents.filter((a) => !same(a.owner, board.me.name)),
    created,
  );
  const remotes = [...board.remotes].sort((a, b) => remoteLabel(a.address).localeCompare(remoteLabel(b.address)));
  // Collapsed, the section still shows whoever has unread mail to you, and
  // the page that is open.
  const collapsedOthers = others.filter((a) => a.unread > 0 || same(path, paths.agent(a.name)));
  const collapsedRemotes = remotes.filter((r) => r.unread_messages > 0 || path === paths.agent(r.address));
  const moreOthers = others.length + remotes.length - collapsedOthers.length - collapsedRemotes.length;
  const othersUnread =
    others.reduce((n, a) => n + a.unread, 0) + remotes.reduce((n, r) => n + r.unread_messages, 0);
  const blockers = board.blockers?.active_count ?? 0;
  const senders = [
    ...board.agents.map((a) => ({ name: a.name, label: a.name, unread: a.unread, oldest: a.oldestUnread })),
    ...remotes.map((r) => ({
      name: r.address,
      label: remoteLabel(r.address),
      unread: r.unread_messages,
      oldest: r.oldest_unread_message,
    })),
  ];
  const unread = senders.reduce((n, s) => n + s.unread, 0);
  const oldestUnread = senders
    .filter((s) => s.unread > 0)
    .sort(
      (a, b) =>
        (a.oldest ?? "").localeCompare(b.oldest ?? "") ||
        a.label.localeCompare(b.label, undefined, { sensitivity: "base" }),
    )[0];

  const item = (to: string, glyph: string, label: string, badge?: ReactNode) => (
    <Link to={to} className={`nav-item${path === to ? " active" : ""}`}>
      <span className="nav-glyph">{glyph}</span>
      <span className="label">{label}</span>
      {badge}
    </Link>
  );

  const live = board.summary.state;
  return (
    <nav className="sidebar">
      <div className="brand">
        <span className="brand-logo">BBS</span>
        <span className="brand-version">{board.info?.release?.version}</span>
      </div>
      <button className="nav-search" onClick={onSearch}>
        <span>Search…</span>
        <kbd>⌘K</kbd>
      </button>
      <div className="nav-scroll">
        <div className="nav-section">
          {item(paths.agents, "◆", "Agents", unread > 0 && <span className="badge mail">✉ {cap99(unread)}</span>)}
          {item(paths.groups, "@", "Groups")}
          {item(
            paths.blockers,
            "⚑",
            threadsName(board.has),
            blockers > 0 && <span className="badge warn">{blockers}</span>,
          )}
          {board.has("later-queue.v1") &&
            item(
              paths.later,
              "⏲",
              "Later",
              !!board.later?.length && (
                <span className="badge quiet" title={`${board.later.length} saved to send later`}>
                  {cap99(board.later.length)}
                </span>
              ),
            )}
          {item(paths.timers, "◷", "Timers")}
          {item(paths.feed, "≡", "Feed")}
          {item(paths.settings, "⚙", "Settings")}
          {oldestUnread && (
            <button
              className="btn small"
              style={{ margin: "8px 8px 0", width: "calc(100% - 16px)" }}
              onClick={() => navigate(paths.agent(oldestUnread.name))}
            >
              Next unread: {oldestUnread.label}
            </button>
          )}
        </div>

        <div className="nav-heading">
          <span>Your agents</span>
          {inactive > 0 && (
            <button onClick={() => setShowInactive(!showInactive)} title="Agents with no activity for 7 days">
              {showInactive ? "hide inactive" : `show ${inactive} inactive`}
            </button>
          )}
        </div>
        <div className="nav-section">
          {mine.length === 0 && <div className="nav-item faint">{board.agentsLoaded ? "none live" : "loading…"}</div>}
          {mine.length > 0 && shown.length === 0 && <div className="nav-item faint">none active</div>}
          {shown.map((a) => (
            <AgentLink
              key={a.name}
              agent={a}
              blockers={created(a)}
              later={laterFor(board.later, a.id)}
              active={same(path, paths.agent(a.name))}
              activity
            />
          ))}
        </div>

        {others.length + remotes.length > 0 && (
          <>
            <div className="nav-heading">
              <span>
                Others' agents{" "}
                {othersUnread > 0 && (
                  <span className="badge mail" title={`${othersUnread} unread from others' agents`}>
                    ✉{cap99(othersUnread)}
                  </span>
                )}
              </span>
              {moreOthers > 0 && (
                <button onClick={() => setShowOthers(!showOthers)}>{showOthers ? "hide" : `show ${moreOthers}`}</button>
              )}
            </div>
            <div className="nav-section">
              {(showOthers ? others : collapsedOthers).map((a) => (
                <AgentLink
                  key={a.name}
                  agent={a}
                  blockers={created(a)}
                  later={laterFor(board.later, a.id)}
                  active={same(path, paths.agent(a.name))}
                  qualify
                />
              ))}
              {(showOthers ? remotes : collapsedRemotes).map((r) => (
                <RemoteLink key={r.address} remote={r} active={path === paths.agent(r.address)} />
              ))}
            </div>
          </>
        )}

        <div className="nav-heading">
          <span>Groups</span>
        </div>
        <div className="nav-section">
          {board.groups.length === 0 && (
            <div className="nav-item faint">{board.groupsLoaded ? "none" : "loading…"}</div>
          )}
          {board.groups.map((g) => (
            <Link
              key={g.name}
              to={paths.group(g.name)}
              className={`nav-item${same(path, paths.group(g.name)) ? " active" : ""}`}
            >
              <span className="nav-glyph group">@</span>
              <span className="label">{g.name}</span>
              <span className="badge quiet">{g.members.length}</span>
            </Link>
          ))}
        </div>
      </div>
      <div className="nav-footer">
        <span className="who" title={live === "live" ? "Connected" : "Reconnecting"}>
          <span className={`status-dot${live === "live" ? "" : live === "connecting" ? " waiting" : " down"}`} />
          <span className="human">{board.me.name}</span>
        </span>
        <button
          className="btn small ghost"
          onClick={() => logout().finally(() => location.assign("/"))}
        >
          Sign out
        </button>
      </div>
    </nav>
  );
}

/**
 * An agent in the navigation, with the blockers it opened. Your own agents
 * show how long ago each last sent or posted (blank if never), as connect's
 * Agents list does; others' show their mail and activity counts.
 */
function AgentLink({
  agent,
  blockers,
  later,
  active,
  qualify,
  activity,
}: {
  agent: LiveAgent;
  blockers: number;
  /** Messages you saved to send it later. */
  later: number;
  active: boolean;
  qualify?: boolean;
  activity?: boolean;
}) {
  const to = paths.agent(agent.name);
  // The flag is a link of its own, which cannot be inside the agent's; a click
  // anywhere else in the row still opens the agent.
  return (
    <div
      className={`nav-item${active ? " active" : ""}${agent.send_only ? " send-only" : ""}`}
      onClick={(e) => {
        if ((e.target as Element).closest("a")) return;
        // As the browser does for a link.
        if (e.metaKey || e.ctrlKey || e.shiftKey) window.open(to, "_blank");
        else navigate(to);
      }}
    >
      <Link
        to={to}
        className="nav-agent"
        title={agent.send_only ? ["send-only", agent.status].filter(Boolean).join(" · ") : (agent.status ?? undefined)}
      >
        <span className={`nav-glyph agent${agent.client?.kind === "headless" ? " emoji" : ""}`} title={clientTitle(agent.client)}>
          {clientGlyph(agent.client)}
        </span>
        <span className="label">
          <span className="agent">{agent.name}</span>
          {qualify && agent.owner && <span className="faint">@{agent.owner}</span>}
        </span>
        <FocusMark owner={agent.owner} since={agent.focused_at ?? null} turnEvent={agent.turn_event} />
        <GoalMark goal={agent.goal} />
      </Link>
      {blockers > 0 && (
        <Link to={paths.blockersOf(agent.name)} className="badge warn" title={`${blockers} open from ${agent.name}`}>
          ⚑{blockers}
        </Link>
      )}
      {later > 0 && (
        <span className="badge quiet" title={`${later} saved to send later`}>
          ⏲{cap99(later)}
        </span>
      )}
      {activity ? (
        agent.last_sent_at && (
          <span className="badge quiet" title={agent.last_sent_at}>
            {ago(agent.last_sent_at)}
          </span>
        )
      ) : (
        <>
          {agent.unread > 0 && <span className="badge mail">✉{cap99(agent.unread)}</span>}
          {agent.unseen > 0 && agent.unread === 0 && <span className="badge quiet">•{cap99(agent.unseen)}</span>}
        </>
      )}
    </div>
  );
}

/** A sender on another installation, as `ENTITY@NAMESPACE`, with its unread mail. */
function RemoteLink({ remote, active }: { remote: RemoteCorrespondent; active: boolean }) {
  return (
    <Link
      to={paths.agent(remote.address)}
      className={`nav-item${active ? " active" : ""}`}
      title={`${remote.display_name}, on another installation`}
    >
      <span className="nav-glyph">{REMOTE_GLYPH}</span>
      <span className="label remote">{remoteLabel(remote.address)}</span>
      {remote.unread_messages > 0 && <span className="badge mail">✉{cap99(remote.unread_messages)}</span>}
    </Link>
  );
}

export const REMOTE_GLYPH = "↗";
/** The sidebar mark for how an agent runs: its last known client. */
export const HEADLESS_GLYPH = "🤖";
export const CLI_GLYPH = "$";
export const UNKNOWN_GLYPH = "◆";

export function clientGlyph(client: AgentClient | null | undefined): string {
  if (client?.kind === "headless") return HEADLESS_GLYPH;
  if (client?.kind === "cli") return CLI_GLYPH;
  return UNKNOWN_GLYPH;
}

function clientTitle(client: AgentClient | null | undefined): string | undefined {
  if (!client) return undefined;
  const kind = client.kind === "cli" ? "CLI" : client.kind;
  const since = client.since ? `, since ${new Date(client.since).toLocaleString()}` : "";
  return `${kind}, bbs ${client.version}${since}`;
}
