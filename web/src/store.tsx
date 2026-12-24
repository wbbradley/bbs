import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { rpc, useWatch, type WatchState } from "./api";
import {
  BlockerOrder,
  Kind,
  type Agent,
  type AgentNote,
  type AgentSummary,
  type Group,
  type Human,
  type LaterMessage,
  type ListBlockersResponse,
  type Principal,
  type RemoteCorrespondent,
  type ServerInfo,
  type Thread,
} from "./types";
import { same, storage } from "./util";

/** An agent as the list gave it, with the summary stream's newer counts. */
export interface LiveAgent extends Agent {
  unread: number;
  unseen: number;
  oldestUnread: string | null;
}

interface Board {
  me: Principal;
  info: ServerInfo | null;
  agents: LiveAgent[];
  humans: Human[];
  agentsLoaded: boolean;
  /** Senders on other installations; none from a server without remote-mail.v1. */
  remotes: RemoteCorrespondent[];
  summary: WatchState;
  groups: Group[];
  groupsLoaded: boolean;
  blockers: ListBlockersResponse | null;
  blockersError: string | null;
  /** Your threads that wait for an agent's reply; null until listed. */
  threads: Thread[] | null;
  /**
   * Open blockers in your scope by the id of the agent that created them,
   * over every page; the last complete count, null until there is one.
   */
  createdBlockers: Map<number, number> | null;
  /**
   * The newest open blocker in your scope by root id, over every page; 0
   * with none, null until there is a complete count.
   */
  newestBlocker: number | null;
  notes: Map<number, AgentNote>;
  /** Every stored note has arrived once; until then none may be written. */
  notesLoaded: boolean;
  notesError: string | null;
  syncNotes: () => void;
  /** Your saved messages, oldest first; null until listed. */
  later: LaterMessage[] | null;
  laterError: string | null;
  syncLater: () => void;
  /**
   * Show an edited saved message at once, as the server stored it; false when
   * the list shown is already as new.
   */
  putLater: (change: { message: LaterMessage; revision: number }) => boolean;
  has: (capability: string) => boolean;
  agent: (name: string) => LiveAgent | undefined;
  refreshAgents: () => void;
  refreshGroups: () => void;
  refreshBlockers: () => void;
  setNote: (note: AgentNote) => void;
}

const BoardContext = createContext<Board | null>(null);

/** The board, or null where there is none (a component shown on its own). */
export function useBoardIfAny(): Board | null {
  return useContext(BoardContext);
}

export function useBoard(): Board {
  const board = useContext(BoardContext);
  if (!board) throw new Error("useBoard outside BoardProvider");
  return board;
}

const BLOCKER_POLL_MS = 3000;
/** With the summary stream's blockers_revision, a listing is only a backstop. */
const BLOCKER_BACKSTOP_MS = 60000;
const BLOCKER_PAGE = 50;

/** The list_blockers arguments for a sort and, past the first page, its cursor. */
export function blockerOrderArgs(sort: BlockerSort, cursor?: number): Record<string, number> {
  if (sort === "oldest") return cursor === undefined ? {} : { after_root_id: cursor };
  const order = sort === "newest" ? BlockerOrder.Newest : BlockerOrder.Updated;
  return cursor === undefined ? { order } : { order, before_id: cursor };
}

/**
 * Count the open blockers of a listing by creating agent, and find the
 * newest root, reading the pages after `first`, listed in `sort` order, to
 * the end; null if a page fails, the cursor does not move on, or `going`
 * says to stop, so no partial count is ever taken for whole.
 */
export async function tallyBlockers(
  first: ListBlockersResponse,
  going: () => boolean = () => true,
  sort: BlockerSort = "oldest",
): Promise<{ counts: Map<number, number>; newest: number } | null> {
  const counts = new Map<number, number>();
  let newest = 0;
  let page = first;
  let cursor: number | null = null;
  for (;;) {
    for (const b of page.blockers) {
      if (b.creator?.kind === Kind.Agent) counts.set(b.creator.id, (counts.get(b.creator.id) ?? 0) + 1);
      // Each reply in a thread is news, as a new blocker is.
      newest = Math.max(newest, b.thread_id ? b.id : b.root_id);
    }
    if (!page.has_more) return { counts, newest };
    const next = sort === "oldest" ? page.next_after_root_id : page.next_before_id;
    if (next === null || next === undefined || !going()) return null;
    // Oldest first pages up through roots; the other orders page down.
    if (cursor !== null && (sort === "oldest" ? next <= cursor : next >= cursor)) return null;
    cursor = next;
    try {
      page = await rpc<ListBlockersResponse>("list_blockers", {
        mine: true, limit: BLOCKER_PAGE, ...blockerOrderArgs(sort, next),
      });
    } catch {
      return null;
    }
    if (!going()) return null;
  }
}
const AGENT_POLL_MS = 30000;

export function BoardProvider({
  me,
  info,
  children,
}: {
  me: Principal;
  info: ServerInfo | null;
  children: ReactNode;
}) {
  const [listed, setListed] = useState<Agent[]>([]);
  const [humans, setHumans] = useState<Human[]>([]);
  const [agentsLoaded, setAgentsLoaded] = useState(false);
  const [summaries, setSummaries] = useState<Map<string, AgentSummary>>(new Map());
  const [remotes, setRemotes] = useState<RemoteCorrespondent[]>([]);
  const [groups, setGroups] = useState<Group[]>([]);
  const [groupsLoaded, setGroupsLoaded] = useState(false);
  const [blockers, setBlockers] = useState<ListBlockersResponse | null>(null);
  const [blockersError, setBlockersError] = useState<string | null>(null);
  const [threads, setThreads] = useState<Thread[] | null>(null);
  const threadsAsked = useRef(0);
  const [createdBlockers, setCreatedBlockers] = useState<Map<number, number> | null>(null);
  const [newestBlocker, setNewestBlocker] = useState<number | null>(null);
  // Answers that arrive after the board is gone (signed out) are dropped.
  const live = useRef(true);
  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
    };
  }, []);
  const [notes, setNotes] = useState<Map<number, AgentNote>>(new Map());
  const [notesLoaded, setNotesLoaded] = useState(false);
  const [notesError, setNotesError] = useState<string | null>(null);
  const [later, setLater] = useState<LaterMessage[] | null>(null);
  const [laterError, setLaterError] = useState<string | null>(null);
  const knownNames = useRef("");

  // Until the server says what it offers, nothing that needs a capability is.
  const has = useCallback((c: string) => info?.capabilities.includes(c) ?? false, [info]);

  const refreshAgents = useCallback(() => {
    rpc<{ agents: Agent[]; humans: Human[] }>("list_agents", { all: false })
      .then((r) => {
        setListed(r.agents);
        setHumans(r.humans);
        setAgentsLoaded(true);
      })
      .catch(() => {});
  }, []);

  const refreshGroups = useCallback(() => {
    rpc<{ groups: Group[] }>("group_list")
      .then((r) => {
        setGroups(r.groups.sort((a, b) => a.name.localeCompare(b.name)));
        setGroupsLoaded(true);
      })
      .catch(() => {});
  }, []);

  // One listing at a time; one asked for meanwhile (after a write, say)
  // runs once that one is done, so it sees the write.
  const blockersBusy = useRef(false);
  const blockersAgain = useRef(false);
  const blockersListedAt = useRef(0);
  // The summary stream's blockers_revision; null until a server sends one.
  const blockersRevision = useRef<number | null>(null);
  const [prefs] = usePrefs();
  // An older server lists only in queue order.
  const blockerSort: BlockerSort = has("blockers-order.v1") ? prefs.blockerSort : "oldest";
  const blockerSortNow = useRef(blockerSort);
  blockerSortNow.current = blockerSort;
  const refreshBlockers = useCallback(() => {
    if (!live.current || !has("blockers-mine.v1")) return;
    if (blockersBusy.current) {
      blockersAgain.current = true;
      return;
    }
    blockersBusy.current = true;
    blockersAgain.current = false;
    blockersListedAt.current = Date.now();
    const sort = blockerSortNow.current;
    // Listed with the blockers: a reply leaves one list for the other.
    if (has("threads.v1")) {
      const asked = ++threadsAsked.current;
      rpc<{ threads: Thread[] }>("list_threads", {})
        .then((r) => live.current && asked === threadsAsked.current && setThreads(r.threads))
        .catch(() => {});
    }
    rpc<ListBlockersResponse>("list_blockers", { mine: true, limit: BLOCKER_PAGE, ...blockerOrderArgs(sort) })
      .then(async (r) => {
        if (!live.current) return;
        // The first page is the queue's, shown at once; any later pages
        // only complete the creators' counts.
        setBlockers(r);
        setBlockersError(null);
        const tally = await tallyBlockers(r, () => live.current, sort);
        if (!tally || !live.current) return;
        const { counts, newest } = tally;
        setCreatedBlockers((old) => (sameCounts(old, counts) ? old : counts));
        setNewestBlocker(newest);
      })
      .catch((e) => live.current && setBlockersError(String(e.message ?? e)))
      .finally(() => {
        blockersBusy.current = false;
        // A listing asked for before signing out is not this board's to run.
        if (live.current && blockersAgain.current) refreshBlockers();
      });
  }, [has]);

  // Notes arrive in revision order from a cursor; one listing runs at a
  // time, and a newer revision announced meanwhile lists again after it.
  const notesCursor = useRef(0);
  const notesBusy = useRef(false);
  const notesAgain = useRef(false);
  const syncNotes = useCallback(async () => {
    if (notesBusy.current) {
      notesAgain.current = true;
      return;
    }
    notesBusy.current = true;
    try {
      do {
        notesAgain.current = false;
        let cursor = notesCursor.current;
        const found: AgentNote[] = [];
        for (;;) {
          const page = await rpc<{ notes: AgentNote[]; has_more: boolean; next_after_revision: number }>(
            "list_agent_notes",
            { after_revision: cursor, limit: 64 },
          );
          found.push(...page.notes);
          if (page.notes.length > 0) cursor = Math.max(cursor, page.next_after_revision);
          if (!page.has_more) break;
        }
        notesCursor.current = cursor;
        setNotes((old) => mergeNotes(old, found));
        setNotesLoaded(true);
        setNotesError(null);
      } while (notesAgain.current);
    } catch (e) {
      setNotesError(e instanceof Error ? e.message : String(e));
    } finally {
      notesBusy.current = false;
    }
  }, []);

  // The queue is listed whole; one listing runs at a time, and one asked
  // for meanwhile (a newer revision, a change here) runs after it.
  const laterRevision = useRef(-1);
  // The revision of the list shown; replies to edits here may be past it.
  const laterListed = useRef(-1);
  const laterBusy = useRef(false);
  const laterAgain = useRef(false);
  const syncLater = useCallback(async () => {
    if (laterBusy.current) {
      laterAgain.current = true;
      return;
    }
    laterBusy.current = true;
    try {
      do {
        laterAgain.current = false;
        const before = laterRevision.current;
        const r = await rpc<{ messages: LaterMessage[]; revision: number }>("list_later", {});
        if (!live.current) return;
        // An edit stored meanwhile is newer than this list: list again, so the
        // old text never comes back. A lower count alone is a restored server.
        if (laterRevision.current > before && r.revision < laterRevision.current) {
          laterAgain.current = true;
          continue;
        }
        laterRevision.current = laterListed.current = r.revision;
        setLater(r.messages);
        setLaterError(null);
      } while (laterAgain.current);
    } catch (e) {
      if (live.current) setLaterError(e instanceof Error ? e.message : String(e));
    } finally {
      laterBusy.current = false;
    }
  }, []);

  const putLater = useCallback(
    ({ message, revision }: { message: LaterMessage; revision: number }) => {
      // The list shown already has this edit, or newer text. Replies for
      // different messages can cross, so only a list says so.
      if (revision <= laterListed.current) return false;
      setLater((old) => old && old.map((m) => (m.id === message.id ? message : m)));
      // Past the next revision, something else changed too.
      const skipped = revision > laterRevision.current + 1;
      laterRevision.current = Math.max(laterRevision.current, revision);
      if (skipped) syncLater();
      return true;
    },
    [syncLater],
  );

  const laterSupported = has("later-queue.v1");
  useEffect(() => {
    if (laterSupported) syncLater();
  }, [laterSupported, syncLater]);

  const setNote = useCallback((note: AgentNote) => {
    setNotes((old) => mergeNotes(old, [note]));
  }, []);

  const notesSupported = has("agent-notes.v1");
  useEffect(() => {
    if (notesSupported) syncNotes();
  }, [notesSupported, syncNotes]);

  const summary = useWatch<{
    agents: AgentSummary[];
    remotes?: RemoteCorrespondent[];
    notes_revision: number | null;
    blockers_revision?: number | null;
    later_revision?: number | null;
  }>(
    "summary",
    {},
    (snap) => {
      const map = new Map<string, AgentSummary>();
      for (const s of snap.agents) map.set(s.agent.toLowerCase(), s);
      setSummaries(map);
      setRemotes(snap.remotes ?? []);
      // A new or retired agent changes the set; list again for its details.
      const names = [...map.keys()].sort().join("\n");
      if (names !== knownNames.current) {
        knownNames.current = names;
        refreshAgents();
        // A retired agent's saved messages can no longer be sent.
        if (has("later-queue.v1")) syncLater();
      }
      const revision = snap.notes_revision ?? 0;
      if (has("agent-notes.v1") && revision > notesCursor.current) syncNotes();
      const laterRev = snap.later_revision ?? 0;
      if (has("later-queue.v1") && laterRev > laterRevision.current) syncLater();
      // A blocker changed: list them now rather than on the next poll.
      const blockers = snap.blockers_revision ?? null;
      if (blockers !== null && blockers !== blockersRevision.current) {
        blockersRevision.current = blockers;
        refreshBlockers();
      }
    },
  );

  useEffect(() => {
    refreshAgents();
    refreshGroups();
    refreshBlockers();
    const agentsTimer = window.setInterval(refreshAgents, AGENT_POLL_MS);
    const groupsTimer = window.setInterval(refreshGroups, AGENT_POLL_MS);
    const blockersTimer = window.setInterval(() => {
      if (document.visibilityState !== "visible") return;
      // A server that sends blockers_revision only needs the occasional
      // listing, for changes it does not count, such as group membership.
      const every = blockersRevision.current === null ? BLOCKER_POLL_MS : BLOCKER_BACKSTOP_MS;
      if (Date.now() - blockersListedAt.current >= every) refreshBlockers();
    }, BLOCKER_POLL_MS);
    return () => {
      window.clearInterval(agentsTimer);
      window.clearInterval(groupsTimer);
      window.clearInterval(blockersTimer);
    };
  }, [refreshAgents, refreshGroups, refreshBlockers]);

  // A new sort lists again in that order; the first listing is the mount's.
  const listedSort = useRef(blockerSort);
  useEffect(() => {
    if (listedSort.current === blockerSort) return;
    listedSort.current = blockerSort;
    refreshBlockers();
  }, [blockerSort, refreshBlockers]);

  const agents = useMemo<LiveAgent[]>(
    () =>
      listed.map((a) => {
        const s = summaries.get(a.name.toLowerCase());
        if (!s) return { ...a, unread: 0, unseen: 0, oldestUnread: null };
        return {
          ...a,
          unread: s.unread_messages,
          unseen: s.unseen_stream,
          oldestUnread: s.oldest_unread_message,
          last_sent_at: s.last_sent_at ?? a.last_sent_at,
          effort: s.effort ?? a.effort,
          effort_reported_at: s.effort_reported_at ?? a.effort_reported_at,
          blocker_count: s.blocker_count ?? a.blocker_count,
          // Null ends focus, so only a missing field (an older server) falls back.
          focused_at: s.focused_at !== undefined ? s.focused_at : a.focused_at,
          // As focus: null clears the goal. The report time says a runner
          // that understands goals drives the agent.
          goal: s.goal !== undefined ? s.goal : a.goal,
          goal_reported_at: s.goal_reported_at !== undefined ? s.goal_reported_at : a.goal_reported_at,
          turn_event: s.turn_event !== undefined ? s.turn_event : a.turn_event,
          client: s.client !== undefined ? s.client : a.client,
        };
      }),
    [listed, summaries],
  );

  const agent = useCallback((name: string) => agents.find((a) => same(a.name, name)), [agents]);

  const board: Board = {
    me,
    info,
    agents,
    humans,
    agentsLoaded,
    remotes,
    summary,
    groups,
    groupsLoaded,
    blockers,
    blockersError,
    threads,
    createdBlockers,
    newestBlocker,
    notes,
    notesLoaded,
    notesError,
    syncNotes,
    later,
    laterError,
    syncLater,
    putLater,
    has,
    agent,
    refreshAgents,
    refreshGroups,
    refreshBlockers,
    setNote,
  };
  return <BoardContext.Provider value={board}>{children}</BoardContext.Provider>;
}

function sameCounts(a: Map<number, number> | null, b: Map<number, number>): boolean {
  return a !== null && a.size === b.size && [...b].every(([k, n]) => a.get(k) === n);
}

/** How many messages you have saved for later for the agent `agentId`. */
export function laterFor(later: { agent_id: number }[] | null, agentId: number | null): number {
  return later && agentId !== null ? later.filter((m) => m.agent_id === agentId).length : 0;
}

/** Notes by agent, keeping whichever copy of each is the newer revision. */
export function mergeNotes(old: Map<number, AgentNote>, found: AgentNote[]): Map<number, AgentNote> {
  if (found.length === 0) return old;
  const next = new Map(old);
  for (const n of found) {
    const held = next.get(n.agent_id);
    if (!held || n.revision >= held.revision) next.set(n.agent_id, n);
  }
  return next;
}

/**
 * Agents by open blockers, then most recently active, then name. `blockers`
 * says what counts for an agent: by default those in its groups.
 */
export function sortAgents(
  agents: LiveAgent[],
  blockers: (a: LiveAgent) => number = (a) => a.blocker_count ?? 0,
): LiveAgent[] {
  const time = (a: LiveAgent) => (a.last_sent_at ? Date.parse(a.last_sent_at) : -Infinity);
  return [...agents].sort(
    (a, b) =>
      blockers(b) - blockers(a) ||
      time(b) - time(a) ||
      a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
  );
}

// ---- Preferences: kept in this browser ----

/** How the blockers queue lists open blockers. */
export type BlockerSort = "oldest" | "newest" | "updated";

/** The color schemes, as `data-theme` in styles.css names them. */
export const THEMES = {
  dark: "Gruvbox dark",
  light: "Gruvbox light",
  "neuralwatt-dark": "Neuralwatt dark",
  "neuralwatt-light": "Neuralwatt light",
};
export type Theme = keyof typeof THEMES;

export interface Prefs {
  theme: Theme;
  compact: boolean;
  compactHidesThoughts: boolean;
  blockerSound: boolean;
  /** The launcher shows only your agents, their notes and groups, and your and their mail. */
  launcherMine: boolean;
  blockerSort: BlockerSort;
  /** The blockers queue lists the most recently closed below the open ones. */
  showClosedBlockers: boolean;
}

const PREFS_KEY = "bbs-prefs";
const defaults: Prefs = {
  theme: "dark",
  compact: false,
  compactHidesThoughts: false,
  blockerSound: true,
  launcherMine: false,
  blockerSort: "oldest",
  showClosedBlockers: true,
};

function loadPrefs(): Prefs {
  try {
    return { ...defaults, ...JSON.parse(storage.get(PREFS_KEY) ?? "{}") };
  } catch {
    return defaults;
  }
}

const PrefsContext = createContext<[Prefs, (p: Partial<Prefs>) => void]>([defaults, () => {}]);

export function PrefsProvider({ children }: { children: ReactNode }) {
  const [prefs, setPrefs] = useState(loadPrefs);
  useEffect(() => {
    document.documentElement.dataset.theme = prefs.theme;
    storage.set(PREFS_KEY, JSON.stringify(prefs));
  }, [prefs]);
  const update = useCallback((p: Partial<Prefs>) => setPrefs((old) => ({ ...old, ...p })), []);
  return <PrefsContext.Provider value={[prefs, update]}>{children}</PrefsContext.Provider>;
}

export function usePrefs() {
  return useContext(PrefsContext);
}
