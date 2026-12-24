import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { HEADLESS_GLYPH, Nav } from "./Nav";
import { paths } from "./router";
import { tallyBlockers, sortAgents, useBoard, type LiveAgent } from "./store";
import { Board } from "./test/setup";
import { GoalStatus, type Agent, type AgentSummary, type Blocker, type GoalReport, type ListBlockersResponse } from "./types";

const NOW = Date.parse("2026-10-27T12:00:00Z");
const before = (secs: number) => new Date(NOW - secs * 1000).toISOString();

const agent = (id: number, name: string, owner: string, extra: Partial<Agent> = {}): Agent => ({
  id,
  name,
  status: null,
  pwd: "/",
  hostname: "h",
  active_at: before(0),
  retired: false,
  groups: ["crew"],
  owner,
  last_sent_at: null,
  effort: null,
  effort_reported_at: null,
  last_human_conversation_at: null,
  // Open blockers the agent created.
  blocker_count: 4,
  ...extra,
});

const summary = (a: Agent, extra: Partial<AgentSummary> = {}): AgentSummary => ({
  agent: a.name,
  unread_messages: 0,
  oldest_unread_message: null,
  unseen_stream: 0,
  oldest_unseen_stream: null,
  last_sent_at: a.last_sent_at,
  effort: null,
  effort_reported_at: null,
  last_human_conversation_at: null,
  blocker_count: a.blocker_count,
  agent_id: a.id,
  ...extra,
});

let root = 0;
const blocker = (creator: { kind: 1 | 2; id: number; name: string }): Blocker => {
  root++;
  return {
    id: root,
    creator: { ...creator, owner: null },
    body: `question ${root}?`,
    created_at: before(60),
    root_id: root,
    replaces: null,
    replaced_by: null,
    status: 1,
    outcome: null,
    can_answer: true,
    can_cancel: true,
  } as unknown as Blocker;
};

const JEFE = agent(1, "Jefe", "ada", { last_sent_at: before(30) });
const FRANK = agent(2, "Frank", "ada", { last_sent_at: before(2 * 3600 + 36 * 60) });
const ZED = agent(3, "Zed", "ada");
const MATEO = agent(7, "Mateo", "bob", { last_sent_at: before(60) });
const by = (a: Agent) => ({ kind: 1 as const, id: a.id!, name: a.name });

/** One answer per listing, by cursor; the same object each time, as a server that has nothing new. */
function listings(pages: Map<number, ListBlockersResponse | Error>) {
  let asked = 0;
  api.auto.set("list_blockers", (req) => {
    asked++;
    const page = pages.get(Number(req.after_root_id ?? 0));
    if (!page || page instanceof Error) throw page ?? new Error("no such page");
    return page;
  });
  return () => asked;
}

const page = (blockers: Blocker[], next: number | null = null): ListBlockersResponse => ({
  blockers,
  active_count: blockers.length,
  has_more: next !== null,
  next_after_root_id: next,
});

function Queue() {
  const board = useBoard();
  return <span data-testid="queue">{board.blockers?.blockers.length ?? "-"}</span>;
}

/** The names and right-hand labels of the sidebar's agent rows, in order. */
const rows = () =>
  [...document.querySelectorAll('div.nav-item:has(.nav-agent), a.nav-item[href^="/agents/"]')]
    // Without the client mark, which comes first.
    .map((a) => a.textContent!.slice(a.querySelector(".nav-glyph")!.textContent!.length).trim());

beforeEach(() => {
  api.reset();
  localStorage.clear();
  root = 0;
  vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
  vi.setSystemTime(NOW);
  const agents = { agents: [JEFE, FRANK, ZED, MATEO], humans: [] };
  api.auto.set("list_agents", () => agents);
  // Unchanged answers, so only the clock can draw the sidebar again.
  const groups = { groups: [] };
  api.auto.set("group_list", () => groups);
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

async function show(withNav = true) {
  render(
    <Board>
      {withNav && <Nav onSearch={() => {}} />}
      <Queue />
    </Board>,
  );
  await act(async () => {});
}

describe("the sidebar's agents", () => {
  it("mark each agent by its last known client, and follow changes from the summary stream", async () => {
    listings(new Map([[0, page([])]]));
    await show();
    const glyphs = () =>
      [...document.querySelectorAll(".nav-item .nav-glyph.agent")].map((g) => [g.textContent, g.getAttribute("title")]);
    // None reported yet: the plain diamond.
    expect(glyphs().map(([g]) => g)).toEqual(["◆", "◆", "◆"]);
    const since = "2026-10-27T11:00:00Z";
    act(() =>
      api.stream("summary").push({
        agents: [
          summary(FRANK, { client: { kind: "headless", version: "0.41.0", since } }),
          summary(JEFE, { client: { kind: "cli", version: "0.41.0", since } }),
          summary(ZED),
        ],
      }),
    );
    const [frank, jefe, zed] = glyphs();
    expect(frank[0]).toBe(HEADLESS_GLYPH);
    expect(frank[1]).toContain("headless, bbs 0.41.0, since ");
    expect(jefe).toEqual(["$", expect.stringContaining("CLI, bbs 0.41.0")]);
    expect(zed).toEqual(["◆", null]);
  });

  it("flag only the blockers each agent opened, by its id, in alphabetical order", async () => {
    listings(
      new Map([
        [
          0,
          page([
            blocker(by(FRANK)),
            blocker(by(JEFE)),
            blocker(by(JEFE)),
            blocker(by(MATEO)),
            // A human's, and one from a retired agent once also named Zed.
            blocker({ kind: 2, id: 3, name: "ada" }),
            blocker({ kind: 1, id: 99, name: "Zed" }),
          ]),
        ],
      ]),
    );
    await show();
    expect(rows()).toEqual(["Frank⚑12h36m ago", "Jefe⚑2now", "Zed"]);
    // Others' agents keep their mail counts; their flags are their own too.
    act(() => api.stream("summary").push({ agents: [summary(MATEO, { unread_messages: 3 }), summary(ZED, { unread_messages: 4 })] }));
    expect(rows()).toEqual(["Frank⚑12h36m ago", "Jefe⚑2now", "Zed", "Mateo@bob⚑1✉3"]);
  });

  it("link each flag to that agent's threads, and the rest of the row to the agent", async () => {
    listings(new Map([[0, page([blocker(by(JEFE))])]]));
    await show();
    const flag = screen.getByRole("link", { name: "⚑1" });
    expect(flag.getAttribute("href")).toBe("/blockers?agent=Jefe");
    // A link inside another is not valid HTML, and would open both.
    expect(flag.parentElement!.closest("a")).toBeNull();
    await act(async () => fireEvent.click(flag));
    expect(location.pathname + location.search).toBe("/blockers?agent=Jefe");
    await act(async () => fireEvent.click(screen.getByText("now")));
    expect(location.pathname + location.search).toBe(paths.agent("Jefe"));
    const opened = vi.spyOn(window, "open").mockReturnValue(null);
    fireEvent.click(screen.getByText("now"), { metaKey: true });
    expect(opened).toHaveBeenCalledWith(paths.agent("Jefe"), "_blank");
    opened.mockRestore();
    history.pushState(null, "", "/");
  });

  it("show how long ago each last sent or posted, keeping time with no requests of their own", async () => {
    const listed = listings(new Map([[0, page([])]]));
    let agentLists = 0;
    const agents = { agents: [JEFE, FRANK, ZED, MATEO], humans: [] };
    api.auto.set("list_agents", () => (agentLists++, agents));
    // The same minute on a board without the sidebar asks exactly as much.
    const asked = async (withNav: boolean) => {
      const from = [listed(), agentLists];
      await show(withNav);
      await act(async () => vi.advanceTimersByTime(60000));
      cleanup();
      return [listed() - from[0], agentLists - from[1]];
    };
    const without = await asked(false);
    expect(without[0]).toBeGreaterThan(0);
    vi.setSystemTime(NOW);
    expect(await asked(true)).toEqual(without);

    vi.setSystemTime(NOW);
    await show();
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed"]);
    // The clock alone moves them on.
    await act(async () => vi.advanceTimersByTime(30000));
    expect(rows()).toEqual(["Frank2h36m ago", "Jefe1m ago", "Zed"]);
    // And the live summary brings news at once.
    act(() => api.stream("summary").push({ agents: [summary({ ...ZED, last_sent_at: new Date().toISOString() })] }));
    expect(rows()).toEqual(["Frank2h36m ago", "Jefe1m ago", "Zednow"]);
    await act(async () => vi.advanceTimersByTime(60000));
    expect(rows()).toEqual(["Frank2h37m ago", "Jefe2m ago", "Zed1m ago"]);
  });

  it("mark agents in focus mode, following the live summary", async () => {
    listings(new Map([[0, page([])]]));
    const focused = { ...FRANK, focused_at: before(60) };
    api.auto.set("list_agents", () => ({ agents: [JEFE, focused, ZED, MATEO], humans: [] }));
    await show();
    expect(rows()).toEqual(["Frank◎2h36m ago", "Jefenow", "Zed"]);
    expect(screen.getByLabelText("In focus mode").title).toMatch(/^Focused 1m ago: only ada's direct messages/);
    // A summary without the field (an older server) keeps the listed state.
    act(() => api.stream("summary").push({ agents: [summary(focused)] }));
    expect(rows()).toEqual(["Frank◎2h36m ago", "Jefenow", "Zed"]);
    // Focus ends and begins as the summary says.
    act(() =>
      api.stream("summary").push({
        agents: [summary(focused, { focused_at: null }), summary(ZED, { focused_at: before(0) })],
      }),
    );
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed◎"]);
    // Between turns, a focused agent waits for its owner; a new turn ends that.
    act(() =>
      api.stream("summary").push({
        agents: [summary(focused, { focused_at: null }), summary(ZED, { focused_at: before(0), turn_event: "turn_end" })],
      }),
    );
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed⧖"]);
    expect(screen.getByLabelText("In focus mode, waiting for ada").title).toMatch(/Idle: waiting for ada\.$/);
    act(() =>
      api.stream("summary").push({
        agents: [summary(focused, { focused_at: null }), summary(ZED, { focused_at: before(0), turn_event: "prompt" })],
      }),
    );
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed◎"]);
  });

  it("hide your agents inactive for over 7 days until asked, unless focused or mid-turn", async () => {
    listings(new Map([[0, page([])]]));
    const DAY = 24 * 3600;
    const old = before(8 * DAY);
    const stale = agent(20, "Stale", "ada", { active_at: old, last_sent_at: old });
    const recent = agent(21, "Recent", "ada", { active_at: before(6 * DAY) });
    const focused = agent(22, "Focused", "ada", { active_at: old, focused_at: old });
    const busy = agent(23, "Busy", "ada", { active_at: old, turn_event: "tool_call" });
    const done = agent(24, "Done", "ada", { active_at: old, turn_event: "turn_end" });
    // Others' agents are never hidden for inactivity.
    const theirs = agent(25, "Theirs", "bob", { active_at: old });
    api.auto.set("list_agents", () => ({ agents: [stale, recent, focused, busy, done, theirs], humans: [] }));
    await show();
    expect(rows()).toEqual(["Busy", "Focused◎", "Recent"]);

    fireEvent.click(screen.getByText("show 2 inactive"));
    expect(rows()).toEqual(["Busy", "Done", "Focused◎", "Recent", "Stale8d ago"]);
    fireEvent.click(screen.getByText("hide inactive"));
    expect(rows()).toEqual(["Busy", "Focused◎", "Recent"]);

    // A message from an inactive agent shows it again at once.
    act(() => api.stream("summary").push({ agents: [summary({ ...stale, last_sent_at: before(0) })] }));
    expect(rows()).toEqual(["Busy", "Focused◎", "Recent", "Stalenow"]);
    expect(screen.getByText("show 1 inactive")).toBeTruthy();
    fireEvent.click(screen.getByText("show 1 inactive"));
    expect(rows()).toEqual(["Busy", "Done", "Focused◎", "Recent", "Stalenow"]);
    fireEvent.click(screen.getByText("show 1"));
    expect(rows()).toContain("Theirs@bob");
  });

  it("keep an inactive agent with unread mail, open blockers or an open page", async () => {
    const old = before(8 * 24 * 3600);
    const mail = agent(20, "Mail", "ada", { active_at: old });
    const asking = agent(21, "Asking", "ada", { active_at: old });
    const viewed = agent(22, "Viewed", "ada", { active_at: old });
    const quiet = agent(23, "Quiet", "ada", { active_at: old });
    listings(new Map([[0, page([blocker(by(asking))])]]));
    api.auto.set("list_agents", () => ({ agents: [mail, asking, viewed, quiet], humans: [] }));
    history.pushState(null, "", paths.agent("Viewed"));
    await show();
    act(() => api.stream("summary").push({ agents: [summary(mail, { unread_messages: 1 })] }));
    expect(rows().map((r) => r.replace(/[^A-Za-z].*$/, ""))).toEqual(["Asking", "Mail", "Viewed"]);
    expect(screen.getByText("show 1 inactive")).toBeTruthy();
    history.pushState(null, "", "/");
  });

  it("always show others' agents and remote senders with unread mail, though collapsed", async () => {
    listings(new Map([[0, page([])]]));
    const quiet = agent(40, "Quiet", "bob");
    api.auto.set("list_agents", () => ({ agents: [JEFE, MATEO, quiet], humans: [] }));
    const remote = (address: string, unread: number, oldest: string | null = null) => ({
      address,
      display_name: "Scott's bot",
      kind: "unknown",
      unread_messages: unread,
      oldest_unread_message: oldest,
    });
    const bot = "id:scott/scottbot@hub";
    const heading = () => screen.getByText(/^Others' agents/).textContent!.trim();
    const push = (mateo: number, remotes?: unknown[]) =>
      act(() =>
        api.stream("summary").push({
          agents: [summary(MATEO, { unread_messages: mateo, oldest_unread_message: mateo ? before(60) : null })],
          remotes,
        }),
      );
    await show();
    // A server that reports no remote senders: local agents alone.
    push(0);
    expect(rows()).toEqual(["Jefenow"]);
    expect(heading()).toBe("Others' agents");
    expect(screen.getByText("show 2")).toBeTruthy();

    push(3, [remote(bot, 2, before(120)), remote("id:team@hub", 0)]);
    expect(rows()).toEqual(["Jefenow", "Mateo@bob✉3", "scott/scottbot@hub✉2"]);
    expect(heading()).toBe("Others' agents ✉5");
    expect(document.querySelector('a[href="/agents"]')!.textContent).toContain("✉ 5");
    fireEvent.click(screen.getByText("show 2"));
    expect(rows()).toEqual(["Jefenow", "Mateo@bob✉3", "Quiet@bob", "scott/scottbot@hub✉2", "team@hub"]);
    fireEvent.click(screen.getByText("hide"));

    // The oldest unread is the remote sender's; its page stays listed once read.
    await act(async () => fireEvent.click(screen.getByText("Next unread: scott/scottbot@hub")));
    expect(location.pathname).toBe(paths.agent(bot));
    push(0, [remote(bot, 0), remote("id:team@hub", 0)]);
    expect(rows()).toEqual(["Jefenow", "scott/scottbot@hub"]);
    expect(heading()).toBe("Others' agents");
    expect(screen.queryByText(/Next unread/)).toBeNull();
    history.pushState(null, "", "/");
  });

  it("list your send-only agents last, in italics", async () => {
    listings(new Map([[0, page([])]]));
    const bot = agent(30, "Announcer", "ada", { send_only: true, status: "posts digests" });
    const quiet = agent(31, "Bulletin", "ada", { send_only: true });
    const theirs = agent(32, "Broadcast", "bob", { send_only: true });
    api.auto.set("list_agents", () => ({ agents: [bot, JEFE, quiet, ZED, theirs], humans: [] }));
    await show();
    expect(rows()).toEqual(["Jefenow", "Zed", "Announcer", "Bulletin"]);
    const link = (name: string) => document.querySelector(`.nav-item a[href="${paths.agent(name)}"]`)!;
    expect(link("Announcer").closest(".nav-item")!.className).toContain("send-only");
    expect(link("Announcer").getAttribute("title")).toBe("send-only · posts digests");
    expect(link("Bulletin").getAttribute("title")).toBe("send-only");
    expect(link("Jefe").closest(".nav-item")!.className).not.toContain("send-only");
    // Others' send-only agents are italic too.
    fireEvent.click(screen.getByText("show 1"));
    expect(link("Broadcast").closest(".nav-item")!.className).toContain("send-only");
  });

  it("say so when every one of your agents is inactive", async () => {
    listings(new Map([[0, page([])]]));
    api.auto.set("list_agents", () => ({ agents: [agent(20, "Stale", "ada", { active_at: before(8 * 24 * 3600) })], humans: [] }));
    await show();
    expect(rows()).toEqual([]);
    expect(screen.getByText("none active")).toBeTruthy();
    fireEvent.click(screen.getByText("show 1 inactive"));
    expect(rows()).toEqual(["Stale"]);
  });

  it("mark agents in goal mode, halted ones apart, following the live summary", async () => {
    listings(new Map([[0, page([])]]));
    const goal = (status: number): GoalReport => ({
      objective: "Ship the release",
      status,
      set_by: "ada",
      set_at: before(600),
      iteration: 3,
      budget: 50,
      reason: "",
      evidence: "",
      wake_at: null,
      changed_by: "owner",
    });
    const working = { ...FRANK, goal: goal(GoalStatus.Active) };
    api.auto.set("list_agents", () => ({ agents: [JEFE, working, ZED, MATEO], humans: [] }));
    await show();
    expect(rows()).toEqual(["Frank▸2h36m ago", "Jefenow", "Zed"]);
    const mark = screen.getByLabelText("In goal mode, active");
    expect(mark.title).toBe("Goal (active, turn 3 of 50): Ship the release");
    expect(mark.className).toBe("badge goal");
    // A summary without the field (an older server) keeps the listed goal.
    act(() => api.stream("summary").push({ agents: [summary(working)] }));
    expect(rows()).toEqual(["Frank▸2h36m ago", "Jefenow", "Zed"]);
    // Halted until its owner resumes it: still in goal mode, marked apart.
    act(() => api.stream("summary").push({ agents: [summary(working, { goal: goal(GoalStatus.Stalled) })] }));
    expect(rows()).toEqual(["Frank▸2h36m ago", "Jefenow", "Zed"]);
    expect(screen.getByLabelText("In goal mode, stalled").className).toBe("badge goal halted");
    // Beside the focus mark when both apply.
    act(() =>
      api.stream("summary").push({
        agents: [summary(ZED, { focused_at: before(0), goal: goal(GoalStatus.Waiting) })],
      }),
    );
    expect(rows()).toEqual(["Frank▸2h36m ago", "Jefenow", "Zed◎▸"]);
    // A finished goal, or none, ends goal mode.
    act(() =>
      api.stream("summary").push({
        agents: [summary(working, { goal: goal(GoalStatus.Complete) }), summary(ZED, { focused_at: null, goal: null })],
      }),
    );
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed"]);
    act(() => api.stream("summary").push({ agents: [summary(working, { goal: goal(GoalStatus.Expired) })] }));
    expect(rows()).toEqual(["Frank2h36m ago", "Jefenow", "Zed"]);
  });

  it("keeps mixed-case names alphabetical when blockers, activity and listed order change", async () => {
    const alpha = agent(10, "alpha", "ada");
    const beta = agent(11, "Beta", "ada");
    let agents = [ZED, beta, JEFE, alpha, FRANK, MATEO];
    api.auto.set("list_agents", () => ({ agents, humans: [] }));
    const pages = new Map([[0, page([blocker(by(ZED)), blocker(by(ZED)), blocker(by(JEFE))])]]);
    listings(pages);
    await show();
    const names = () => [...document.querySelectorAll(".nav-item .label .agent")].map((a) => a.textContent);
    const alphabetical = ["alpha", "Beta", "Frank", "Jefe", "Zed"];
    expect(names()).toEqual(alphabetical);

    // The newest activity and the largest flag both move to different agents.
    pages.set(0, page([blocker(by(beta)), blocker(by(beta)), blocker(by(beta))]));
    act(() => api.stream("summary").push({ agents: [summary({ ...ZED, last_sent_at: new Date().toISOString() })] }));
    await act(async () => vi.advanceTimersByTime(3000));
    expect(names()).toEqual(alphabetical);
    expect(rows()).toContain("Beta⚑3");
    expect(rows()).toContain("Zednow");

    // A later list response reverses its order, and the age clock advances.
    agents = [...agents].reverse();
    await act(async () => vi.advanceTimersByTime(30000));
    expect(names()).toEqual(alphabetical);
    expect(rows()).toContain("Zednow");
  });

  it("count past the first page, keeping the last whole count when a later page fails or stalls", async () => {
    const first = Array.from({ length: 50 }, () => blocker(by(JEFE)));
    const rest = [...Array.from({ length: 5 }, () => blocker(by(JEFE))), blocker(by(FRANK))];
    const pages = new Map<number, ListBlockersResponse | Error>([
      [0, page(first, 50)],
      [50, page(rest)],
    ]);
    const asked = listings(pages);
    await show();
    expect(rows().slice(0, 2)).toEqual(["Frank⚑12h36m ago", "Jefe⚑55now"]);
    // The queue shows the first page as before.
    expect(screen.getByTestId("queue").textContent).toBe("50");
    expect(asked()).toBe(2);

    // A later page fails: the queue moves on, the counts stay whole.
    pages.set(0, page(first.slice(0, 40), 50));
    pages.set(50, new Error("The server could not be reached."));
    await act(async () => vi.advanceTimersByTime(3000));
    expect(screen.getByTestId("queue").textContent).toBe("40");
    expect(rows().slice(0, 2)).toEqual(["Frank⚑12h36m ago", "Jefe⚑55now"]);

    // A cursor that does not move on is not followed.
    pages.set(50, page(rest, 50));
    const before = asked();
    await act(async () => vi.advanceTimersByTime(3000));
    expect(asked() - before).toBe(2);
    expect(rows().slice(0, 2)).toEqual(["Frank⚑12h36m ago", "Jefe⚑55now"]);

    // Whole again: the new count.
    pages.set(50, page(rest));
    await act(async () => vi.advanceTimersByTime(3000));
    expect(rows().slice(0, 2)).toEqual(["Frank⚑12h36m ago", "Jefe⚑45now"]);
  });
});

describe("the board", () => {
  it("asks nothing more for blockers once signed out, though a listing was queued", async () => {
    const held: ((r: ListBlockersResponse) => void)[] = [];
    api.auto.set("list_blockers", () => new Promise((resolve) => held.push(resolve)));
    function Refresh() {
      const board = useBoard();
      return <button onClick={board.refreshBlockers}>refresh</button>;
    }
    render(
      <Board>
        <Refresh />
      </Board>,
    );
    await act(async () => {});
    expect(held).toHaveLength(1);
    // Asked for again while the first is out: it waits its turn.
    fireEvent.click(screen.getByText("refresh"));
    expect(held).toHaveLength(1);
    // Signed out, and in again: the new board lists for itself.
    cleanup();
    render(
      <Board>
        <Queue />
      </Board>,
    );
    await act(async () => {});
    expect(held).toHaveLength(2);
    // The old board's answer arrives: nothing shown, and nothing more asked.
    await act(async () => held[0](page([blocker(by(JEFE))], 1)));
    expect(held).toHaveLength(2);
    expect(screen.getByTestId("queue").textContent).toBe("-");
  });
});

describe("blocker tallies", () => {
  it("are given up when the board is gone before the last page arrives", async () => {
    const first = page([blocker(by(JEFE))], 1);
    let going = true;
    const counting = tallyBlockers(first, () => going);
    const later = api.take("list_blockers");
    expect(later.req).toEqual({ mine: true, limit: 50, after_root_id: 1 });
    going = false;
    later.resolve(page([blocker(by(JEFE))]));
    expect(await counting).toBeNull();
  });

  it("leave the Agents page's order to the agents' blockers", () => {
    const live = (a: Agent, blocker_count: number): LiveAgent => ({ ...a, blocker_count, unread: 0, unseen: 0, oldestUnread: null });
    expect(sortAgents([live(JEFE, 1), live(ZED, 3)]).map((a) => a.name)).toEqual(["Zed", "Jefe"]);
    expect(sortAgents([live(JEFE, 1), live(ZED, 3)], (a) => (a.name === "Jefe" ? 2 : 0)).map((a) => a.name)).toEqual([
      "Jefe",
      "Zed",
    ]);
  });
});
