import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { rpc } from "./api";
import { BlockerStatus, Kind, type Blocker, type Message, type SearchHit } from "./types";
import { statusName } from "./components/BlockerBody";
import { navigate, paths } from "./router";
import { useBoard, usePrefs } from "./store";
import { useCover } from "./cover";
import { seedFound } from "./useMessages";
import { findTerm, highlights, matchesText, scoreName, terms } from "./search";
import { ago, isRemoteName, same, senderName } from "./util";
import { MicButton } from "./components/Dictation";
import { Outcome } from "./pages/HubGroups";

interface Result {
  key: string;
  kind: string;
  label: ReactNode;
  detail?: ReactNode;
  /** Shown under the item, such as a found record's context. */
  extra?: ReactNode;
  /** A heading shown before the first item of its section. */
  section?: string;
  go: () => void;
}

/** The most message hits the server sends for one query, newest first. */
const MESSAGE_LIMIT = 30;

/** A record another namespace found (D130), as the server decodes it. */
interface FindParty {
  namespace: string;
  entity_id: string;
  label: string;
}
interface FindRecord {
  type: string;
  recorded_at_unix_micros: number;
  author: FindParty | null;
  recipient: FindParty | null;
  via: FindParty | null;
  native_id: string;
  message_namespace: string;
  message_id: string;
  note: string;
  text: string;
  offset_bytes: number;
  original_bytes: number;
  cursor: string;
}
interface FindNamespace {
  namespace: string;
  outcome: number;
  error_code: string;
  detail: string;
  hits: FindRecord[];
  more: boolean;
}
interface FindAnswer {
  namespaces: FindNamespace[];
  enrolled_unknown: string[];
}
interface ContextAnswer {
  outcome: number;
  error_code: string;
  detail: string;
  records: FindRecord[];
}

/** Find's limit on terms. */
const FIND_TERMS = 16;
/** Past Find's limit of 8 namespaces: not asked. */
const SKIPPED = 8;

/** Why a namespace's answer isn't simply all its matches, or null. */
function findNote(n: { outcome: number; error_code: string; detail: string }): string | null {
  switch (n.outcome) {
    case Outcome.Complete:
      return null;
    case Outcome.More:
      return "more may match; add terms to narrow";
    case Outcome.Offline:
      return "offline";
    case Outcome.Unsupported:
      return "doesn't support search";
    case Outcome.NotExposed:
      return "doesn't share search";
    case Outcome.TimedOut:
      return "didn't answer in time";
    case SKIPPED:
      return "not asked: past the limit of 8 namespaces";
    default:
      return `error: ${n.error_code}${n.detail ? ` (${n.detail})` : ""}`;
  }
}

const who = (p: FindParty | null) => (p ? (p.entity_id ? `${p.entity_id}@${p.namespace}` : p.label) : "");
const isoOf = (micros: number) => new Date(micros / 1000).toISOString();
const utf8 = new TextEncoder();
/** A record's text, marked where Find cut it. */
function excerpt(r: FindRecord): string {
  const cut = r.offset_bytes + utf8.encode(r.text).length < r.original_bytes;
  return `${r.offset_bytes > 0 ? "…" : ""}${r.text}${cut ? "…" : ""}`;
}
const sameRecord = (a: FindRecord, b: FindRecord) =>
  (!!a.message_id && a.message_id === b.message_id && a.message_namespace === b.message_namespace) ||
  (!!a.native_id && a.native_id === b.native_id && a.type === b.type) ||
  (!!a.cursor && a.cursor === b.cursor);

const PAGES = [
  { name: "Agents", path: paths.agents },
  { name: "Groups", path: paths.groups },
  { name: "Blockers", path: paths.blockers },
  { name: "Later", path: paths.later },
  { name: "Timers", path: paths.timers },
  { name: "Feed", path: paths.feed },
  { name: "Settings", path: paths.settings },
];

/** Text with its matching terms marked. */
function Hit({ text, terms: ts }: { text: string; terms: string[] }) {
  const out: ReactNode[] = [];
  let at = 0;
  for (const [start, end] of highlights(text, ts)) {
    out.push(text.slice(at, start), <mark key={start}>{text.slice(start, end)}</mark>);
    at = end;
  }
  out.push(text.slice(at));
  return <>{out}</>;
}

/**
 * Give focus back to what had it, the cursor and selection with it, unless
 * it is gone or something else has taken focus since.
 */
function giveBack(el: Element | null) {
  if (!(el instanceof HTMLElement) || el === document.body || !el.isConnected) return;
  const now = document.activeElement;
  if (now && now !== document.body) return;
  el.focus({ preventScroll: true });
}

/** Where a found message belongs: its group, the agent side, or the Feed. */
function messagePath(m: Message): string {
  const q = `?m=${m.id}`;
  if (m.to_group) return paths.group(m.to_group) + q;
  if (m.from_kind === Kind.Agent) return paths.agent(m.from_name) + q;
  if (m.to_name && m.to_owner) return paths.agent(m.to_name) + q;
  // Mail between humans lives on the Feed; it opens there at the message.
  return paths.feed + q;
}

/**
 * Jump anywhere: pages, agents (by name or status), groups and your notes match as
 * you type; messages come from the server's search of the whole board, and
 * other namespaces' records from Find (D130).
 */
export function Launcher({ onClose }: { onClose: () => void }) {
  const board = useBoard();
  const [query, setQuery] = useState("");
  const box = useRef<HTMLInputElement>(null);
  const [sel, setSel] = useState(0);
  // The server's hits, and the search (toggle and query) they answer.
  const [hits, setHits] = useState<SearchHit[]>([]);
  const [blockerHits, setBlockerHits] = useState<Blocker[]>([]);
  const [hitsFor, setHitsFor] = useState("");
  const [more, setMore] = useState(false);
  const [searching, setSearching] = useState(false);
  const [prefs, setPrefs] = usePrefs();
  // Only your agents (and your and their mail), remembered in this browser.
  const [mine, setMine] = useState(prefs.launcherMine);
  const toggleMine = () => {
    setMine(!mine);
    setPrefs({ launcherMine: !mine });
  };
  const list = useRef<HTMLDivElement>(null);
  useCover();

  // What had focus before this took it. However the launcher is dismissed
  // (Esc, a click outside, ⌘K again), focus goes back there; choosing a
  // result leaves focus to the page it opens, unless it stays on this one.
  const [before] = useState(() => document.activeElement);
  const chosen = useRef(false);
  useEffect(
    () => () => {
      if (!chosen.current) giveBack(before);
    },
    [before],
  );

  // The server searches once per query typed; only the newest query's
  // answer is shown, however the answers arrive. One search runs at a time:
  // typed meanwhile, only the newest query waits, and goes when it ends.
  const searchable = board.has("message-search.v1");
  const blockerSearch = board.has("blocker-search.v1");
  const latest = useRef(0);
  const busy = useRef(false);
  const waiting = useRef<(() => void) | null>(null);
  useEffect(() => {
    const q = query.trim();
    const current = ++latest.current;
    waiting.current = null;
    if (q.length < 2 || !searchable) {
      setHits([]);
      setBlockerHits([]);
      setMore(false);
      setSearching(false);
      return;
    }
    setSearching(true);
    const run = () => {
      busy.current = true;
      const req = {
        query: q,
        limit: MESSAGE_LIMIT,
        ...(mine ? { mine: true } : {}),
        ...(blockerSearch ? { blockers: true } : {}),
      };
      rpc<{ hits: SearchHit[]; next_before_id?: number | null; blockers?: Blocker[] }>("search", req)
        .then((r) => {
          if (current !== latest.current) return;
          setHits(r.hits);
          setBlockerHits(r.blockers ?? []);
          setHitsFor(`${mine}|${q}`);
          setMore(r.next_before_id != null);
        })
        .catch(() => current === latest.current && (setHits([]), setBlockerHits([]), setMore(false)))
        .finally(() => {
          busy.current = false;
          if (current === latest.current) setSearching(false);
          const next = waiting.current;
          waiting.current = null;
          next?.();
        });
    };
    const t = window.setTimeout(() => {
      if (busy.current) waiting.current = run;
      else run();
    }, 200);
    return () => {
      window.clearTimeout(t);
      // Closed or retyped: a held-back search for this query never goes.
      waiting.current = null;
    };
  }, [query, searchable, blockerSearch, mine]);

  // Other namespaces, through Find: a little after typing stops, one search
  // at a time, as for this board's. Not with "My agents", which is this
  // board's scope.
  const findable = board.has("find.v1");
  const [remote, setRemote] = useState<{ q: string; answer: FindAnswer } | null>(null);
  const [finding, setFinding] = useState(false);
  // Why the newest Find failed outright, when it did.
  const [findFailed, setFindFailed] = useState<string | null>(null);
  const findLatest = useRef(0);
  const findBusy = useRef(false);
  const findWaiting = useRef<(() => void) | null>(null);
  useEffect(() => {
    const q = query.trim();
    const current = ++findLatest.current;
    findWaiting.current = null;
    setFindFailed(null);
    if (q.length < 3 || mine || !findable) {
      setRemote(null);
      setFinding(false);
      return;
    }
    setFinding(true);
    const run = () => {
      findBusy.current = true;
      rpc<FindAnswer>("find", { terms: terms(q).slice(0, FIND_TERMS) })
        .then((answer) => current === findLatest.current && setRemote({ q, answer }))
        .catch((e) => {
          if (current !== findLatest.current) return;
          setRemote(null);
          setFindFailed(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          findBusy.current = false;
          if (current === findLatest.current) setFinding(false);
          const next = findWaiting.current;
          findWaiting.current = null;
          next?.();
        });
    };
    const t = window.setTimeout(() => {
      if (findBusy.current) findWaiting.current = run;
      else run();
    }, 500);
    return () => {
      window.clearTimeout(t);
      findWaiting.current = null;
    };
  }, [query, mine, findable]);

  // The found record opened in place, with the records around it.
  const [open, setOpen] = useState<{ key: string; records: FindRecord[] | null; note: string | null } | null>(null);
  useEffect(() => setOpen(null), [query, mine]);

  const results = useMemo<Result[]>(() => {
    const q = query.trim();
    const go = (to: string) => () => {
      chosen.current = true;
      const from = location.pathname + location.search;
      onClose();
      // Refused by a leave guard, or already here: back where you were.
      navigate(to).then(() => location.pathname + location.search === from && giveBack(before));
    };
    const ts = terms(q);
    const myAgents = new Set(
      board.agents.filter((a) => same(a.owner, board.me.name)).map((a) => a.name.toLowerCase()),
    );
    const out: { r: Result; s: number; section: number }[] = [];
    for (const page of PAGES) {
      const threads = page.path === paths.blockers && board.has("threads.v1");
      const name = threads ? "Threads" : page.name;
      const s = q ? (scoreName(name, ts) ?? (threads ? scoreName(page.name, ts) : null)) : 0;
      if (s === null) continue;
      out.push({
        s,
        section: -1,
        r: { key: `p:${page.path}`, kind: "page", label: <Hit text={name} terms={ts} />, go: go(page.path) },
      });
    }
    for (const a of board.agents) {
      if (mine && !myAgents.has(a.name.toLowerCase())) continue;
      // Each term matches the name, or failing that the status.
      let s: number | null = q ? 0 : 1;
      for (const t of ts) {
        const byName = scoreName(a.name, [t]);
        const byStatus = byName === null && a.status && findTerm(a.status, t) >= 0 ? 2.5 : null;
        const one = byName ?? byStatus;
        s = one === null || s === null ? null : Math.max(s, one);
      }
      if (s === null) continue;
      const byName = !q || scoreName(a.name, ts) !== null;
      out.push({
        s,
        section: 0,
        r: {
          key: `a:${a.name}`,
          kind: "agent",
          label: (
            <span className="agent">
              <Hit text={a.name} terms={ts} />
              {a.owner && <span className="faint">@{a.owner}</span>}
            </span>
          ),
          detail: a.status ? <Hit text={a.status} terms={byName ? [] : ts} /> : undefined,
          go: go(paths.agent(a.name)),
        },
      });
    }
    for (const g of board.groups) {
      if (mine && !g.members.some((m) => myAgents.has(m.toLowerCase()) || same(m, board.me.name))) continue;
      const s = q ? scoreName(g.name, ts) : 1;
      if (s === null) continue;
      out.push({
        s,
        section: 1,
        r: {
          key: `g:${g.name}`,
          kind: "group",
          label: (
            <span className="group">
              @<Hit text={g.name} terms={ts} />
            </span>
          ),
          detail: g.description ?? undefined,
          go: go(paths.group(g.name)),
        },
      });
    }
    if (q) {
      for (const n of board.notes.values()) {
        if (n.retired || !n.body) continue;
        if (mine && !myAgents.has(n.agent.toLowerCase())) continue;
        if (!matchesText(n.body, ts)) continue;
        const line = n.body.split("\n").find((l) => ts.some((t) => findTerm(l, t) >= 0)) ?? n.body;
        out.push({
          s: 2,
          section: 2,
          r: {
            key: `n:${n.agent_id}`,
            kind: "note",
            label: <span className="agent">{n.agent}</span>,
            detail: <Hit text={line.trim()} terms={ts} />,
            go: go(paths.agent(n.agent)),
          },
        });
      }
    }
    out.sort((a, b) => a.section - b.section || a.s - b.s);
    const found = out.slice(0, 30).map((o) => o.r);
    // Until the newest search answers, an older one's hits show only where
    // they still match every term, so adding a term never leaves a stale hit.
    const current = hitsFor === `${mine}|${q}`;
    const sameScope = hitsFor.split("|")[0] === String(mine);
    for (const b of blockerHits) {
      const text = b.outcome?.answer ? `${b.body}\n${b.outcome.answer}` : b.body;
      if (!current && (!sameScope || !matchesText(text, ts))) continue;
      const line = text.split("\n").find((l) => ts.some((t) => findTerm(l, t) >= 0)) ?? b.body;
      found.push({
        key: `b:${b.root_id}`,
        kind: b.status === BlockerStatus.Open ? "blocker" : statusName(b.status).toLowerCase(),
        label: (
          <span>
            #{b.id} <span className="agent">{b.creator?.name ?? "unknown"}</span>
          </span>
        ),
        detail: <Hit text={line.trim().slice(0, 200)} terms={ts} />,
        go: go(paths.blocker(b.id)),
      });
    }
    for (const h of hits) {
      const m = h.message;
      if (!current && (!sameScope || h.truncated || !matchesText(m.body, ts))) continue;
      const line = m.body.split("\n").find((l) => ts.some((t) => findTerm(l, t) >= 0)) ?? m.body;
      found.push({
        key: `m:${m.id}`,
        kind: ago(m.created_at).replace(" ago", ""),
        label: (
          <span>
            <span className={m.from_kind === Kind.Agent ? "agent" : m.from_kind === Kind.Remote ? "remote" : "human"}>
              {senderName(m)}
            </span>
            <span className="faint"> → </span>
            <span className={m.to_group ? "group" : isRemoteName(m.to_name) ? "remote" : "agent"}>
              {m.to_group ? `@${m.to_group}` : m.to_name}
            </span>
          </span>
        ),
        detail: <Hit text={line.trim().slice(0, 200)} terms={ts} />,
        go: () => {
          seedFound(m);
          go(messagePath(m))();
        },
      });
    }
    // Until the newest Find answers, an older one's hits show only where
    // they still match every term.
    const currentFind = remote?.q === q;
    for (const n of remote?.answer.namespaces ?? []) {
      n.hits.forEach((h, i) => {
        if (!currentFind && !matchesText(h.text, ts)) return;
        const key = `f:${n.namespace}:${h.cursor || h.message_id || i}`;
        const line = h.text.split("\n").find((l) => ts.some((t) => findTerm(l, t) >= 0)) ?? h.text;
        const shown = open?.key === key ? open : null;
        // Around this record, or just itself when it has no context.
        const toggle = () => {
          if (open?.key === key) return setOpen(null);
          if (!h.cursor) return setOpen({ key, records: [h], note: null });
          setOpen({ key, records: null, note: null });
          rpc<ContextAnswer>("find_context", { namespace: n.namespace, cursor: h.cursor, page_size: 5 })
            .then((a) =>
              setOpen((o) =>
                o?.key === key ? { key, records: a.records.length ? a.records : [h], note: findNote(a) } : o,
              ),
            )
            .catch((e) =>
              setOpen((o) => (o?.key === key ? { key, records: [h], note: e instanceof Error ? e.message : String(e) } : o)),
            );
        };
        // A message to a Hub group opens the group's page; anything else,
        // or a group this board can't read, opens in place.
        const choose = () => {
          const g = h.recipient;
          if (!h.type.endsWith(".message") || !g?.entity_id || open?.key === key) return toggle();
          rpc<{ outcome: number; group: unknown }>("hub_group", { group: { namespace: g.namespace, entity_id: g.entity_id } })
            .then((r) =>
              r.group && (r.outcome === Outcome.Complete || r.outcome === Outcome.More)
                ? go(paths.hubGroup(g.namespace, g.entity_id))()
                : toggle(),
            )
            .catch(toggle);
        };
        found.push({
          key,
          kind: ago(isoOf(h.recorded_at_unix_micros)).replace(" ago", ""),
          section: "other namespaces",
          label: (
            <span>
              <span className="remote">{who(h.author)}</span>
              {h.recipient && (
                <>
                  <span className="faint"> → </span>
                  <span className="remote">{who(h.recipient)}</span>
                </>
              )}
              {h.note && <span className="faint"> {h.note}</span>}
            </span>
          ),
          detail: <Hit text={line.trim().slice(0, 200)} terms={ts} />,
          extra: shown && (
            <div className="launcher-context">
              {shown.records === null && <div className="faint">Reading around it…</div>}
              {shown.note && <div className="faint">{shown.note}</div>}
              {shown.records?.map((r, j) => (
                <div key={j} className={sameRecord(r, h) ? "record hit" : "record"}>
                  <div className="faint">
                    {who(r.author)}
                    {r.recipient && ` → ${who(r.recipient)}`} · {ago(isoOf(r.recorded_at_unix_micros))}
                  </div>
                  <div className="body">
                    <Hit text={excerpt(r)} terms={ts} />
                  </div>
                </div>
              ))}
            </div>
          ),
          go: choose,
        });
      });
    }
    return found;
  }, [query, board, hits, blockerHits, hitsFor, onClose, before, mine, remote, open]);

  useEffect(() => setSel(0), [query, mine]);
  useEffect(() => {
    list.current?.querySelector(".sel")?.scrollIntoView({ block: "nearest" });
  }, [sel]);

  return (
    <div
      className="overlay"
      onMouseDown={(e) => {
        if (e.target !== e.currentTarget) return;
        // The click would otherwise move focus to the page after it is given back.
        e.preventDefault();
        onClose();
      }}
    >
      <div className="dialog launcher">
        <div className="launcher-bar">
        <input
          ref={box}
          autoFocus
          placeholder="Pages, agents, groups, notes, messages…"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            // Leave Ctrl-J/K to the browser; ⌘K still closes the launcher.
            if (e.key === "Escape") {
              e.stopPropagation();
              onClose();
            } else if (e.key === "ArrowDown") {
              e.stopPropagation();
              e.preventDefault();
              setSel((s) => Math.min(s + 1, results.length - 1));
            } else if (e.key === "ArrowUp") {
              e.preventDefault();
              setSel((s) => Math.max(s - 1, 0));
            } else if (e.key === "Enter") results[sel]?.go();
            // By key position: macOS Option-M types "µ".
            else if (e.code === "KeyM" && e.altKey) {
              e.preventDefault();
              toggleMine();
            }
          }}
        />
          <MicButton target={box} value={query} onChange={setQuery} />
          <button
            type="button"
            className={`launcher-mine${mine ? " on" : ""}`}
            aria-pressed={mine}
            title="Only your agents, and your and their mail (Alt-M)"
            // Keep focus in the box, so typing goes on.
            onMouseDown={(e) => e.preventDefault()}
            onClick={toggleMine}
          >
            My agents
          </button>
        </div>
        <div className="launcher-results" ref={list}>
          {results.length === 0 && (
            <div className="empty" style={{ padding: 20 }}>
              {searching || finding ? "Searching…" : "No matches."}
            </div>
          )}
          {results.map((r, i) => (
            <Fragment key={r.key}>
              {r.section && r.section !== results[i - 1]?.section && (
                <div className="launcher-section">{r.section}</div>
              )}
              <div
                className={`launcher-item${i === sel ? " sel" : ""}`}
                onMouseEnter={() => setSel(i)}
                onClick={r.go}
              >
                <span className="kind">{r.kind}</span>
                {r.label}
                {r.detail && <span className="text">{r.detail}</span>}
              </div>
              {r.extra}
            </Fragment>
          ))}
          {searching && results.length > 0 && <div className="launcher-section">searching messages…</div>}
          {!searching && more && hitsFor === `${mine}|${query.trim()}` && (
            <div className="launcher-section">
              the {MESSAGE_LIMIT} newest matching messages; add terms to narrow
            </div>
          )}
          {finding && results.length > 0 && <div className="launcher-section">searching other namespaces…</div>}
          {!finding &&
            remote?.q === query.trim() &&
            remote.answer.namespaces.map((n) => {
              const note = findNote(n);
              return (
                note && (
                  <div key={n.namespace} className="launcher-section">
                    {n.namespace}: {note}
                  </div>
                )
              );
            })}
          {!finding && findFailed && <div className="launcher-section">other namespaces: search failed ({findFailed})</div>}
          {!finding && remote?.q === query.trim() && remote.answer.enrolled_unknown.length > 0 && (
            <div className="launcher-section">
              namespaces enrolled through {remote.answer.enrolled_unknown.join(", ")} are unknown; some may be missing
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
