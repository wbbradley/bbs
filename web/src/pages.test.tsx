import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { Dialog } from "./components/Dialog";
import { MessageView } from "./components/MessageView";
import { Launcher } from "./Launcher";
import { seedFound } from "./useMessages";
import { KEEP } from "./merge";
import { addLeaveGuard, go } from "./router";
import { AgentsPage } from "./pages/Agents";
import { Conversation } from "./pages/Conversation";
import { useBoard } from "./store";
import { Board, ADA, INFO } from "./test/setup";
import { BlockerStatus, GoalStatus, type Agent, type Blocker, type Message, type ServerInfo } from "./types";
import { useState } from "react";

const mail = (id: number, from: string, to: string, extra: Partial<Message> = {}): Message => ({
  id,
  created_at: `2026-10-26T12:${String(Math.floor(id / 60) % 60).padStart(2, "0")}:${String(id % 60).padStart(2, "0")}Z`,
  from_kind: from === "ada" || from === "bob" ? 2 : 1,
  from_name: from,
  to_group: null,
  to_name: to,
  read_at: null,
  body: `body ${id}`,
  from_owner: from === "Mateo" ? "ada" : null,
  reader_owner: null,
  to_owner: to === "Mateo" ? "ada" : null,
  control: null,
  timer_id: null,
  auto_reply: null,
  ...extra,
});

const mateo = { name: "Mateo", owner: "ada", id: 7, groups: [], status: null, effort: null } as unknown as Agent;

function Cover() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button onClick={() => setOpen(true)}>cover</button>
      {open && (
        <Dialog title="t" onClose={() => setOpen(false)}>
          over the page
        </Dialog>
      )}
    </>
  );
}

async function conversation(search = "") {
  go(`/agents/Mateo${search}`);
  api.auto.set("list_agents", () => ({ agents: [mateo], humans: [] }));
  api.auto.set("list_agent_notes", () => ({ notes: [], has_more: false, next_after_revision: 0 }));
  api.auto.set("side_report", () => ({}));
  render(
    <Board>
      <Cover />
      <Conversation agent="Mateo" openNav={() => {}} />
    </Board>,
  );
  await act(async () => {});
}

/** The summary stream's word on Mateo's unread mail to you. */
const unreadIs = (unread_messages: number, oldest: string | null = unread_messages ? "t1" : null) =>
  api.stream("summary").push({ agents: [{ agent: "Mateo", agent_id: 7, unread_messages, oldest_unread_message: oldest, unseen_stream: 0 }] });
const feed = () => api.streams.filter((s) => s.open && s.kind === "feed" && s.req.with === "Mateo").at(-1)!;

beforeEach(() => {
  api.reset();
  localStorage.clear();
});
afterEach(cleanup);

describe("reading", () => {
  it("marks your mail to the agent unread until the agent reads it", async () => {
    await conversation();
    await act(async () => feed().push({ messages: [mail(1, "ada", "Mateo"), mail(2, "Mateo", "ada", { read_at: "x" })] }, true));
    const mine = () => document.getElementById("msg-1")!;
    expect(mine().className).toContain("mine");
    expect(mine().querySelector(".unread")!.textContent).toBe("unread");
    expect(document.getElementById("msg-2")!.querySelector(".unread")).toBeNull();
    await act(async () =>
      feed().push({ messages: [mail(1, "ada", "Mateo", { read_at: "2026-10-26T13:00:00Z" }), mail(2, "Mateo", "ada", { read_at: "x" })] }),
    );
    expect(mine().querySelector(".unread")).toBeNull();
  });

  it("marks mail read when shown, but not beneath an overlay nor before a reconnect has sent what is new", async () => {
    await conversation();
    await act(async () => unreadIs(1));
    expect(api.pending("mark_read")).toHaveLength(0);
    await act(async () => feed().push({ messages: [mail(1, "Mateo", "ada")] }, true));
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
    await act(async () => unreadIs(0));
    fireEvent.click(screen.getByText("cover"));
    await act(async () => {
      feed().push({ messages: [mail(1, "Mateo", "ada"), mail(2, "Mateo", "ada")] });
      unreadIs(1, "t2");
    });
    expect(api.pending("mark_read")).toHaveLength(0);
    fireEvent.keyDown(window, { key: "Escape" });
    await act(async () => {});
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
    // The stream drops; what it held is not read again until it is live.
    await act(async () => feed().setState({ state: "retrying", error: "connection lost" }));
    await act(async () => unreadIs(1, "t3"));
    expect(api.pending("mark_read")).toHaveLength(0);
    await act(async () => feed().push({ messages: [] }, true));
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
  });

  it("marks unread mail older than the messages held, and asks nothing when none is unread", async () => {
    await conversation();
    const newest = Array.from({ length: 300 }, (_, i) => mail(100 + i, "Mateo", "bob", { cc: ["ada"], read_at: null }));
    await act(async () => unreadIs(0));
    await act(async () => feed().push({ messages: newest }, true));
    expect(api.pending("mark_read")).toHaveLength(0);
    await act(async () => unreadIs(1));
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
  });

  it("asks once for mail that stays unread or a call that fails, and again for new mail", async () => {
    await conversation();
    await act(async () => feed().push({ messages: [mail(1, "Mateo", "ada")] }, true));
    await act(async () => unreadIs(3));
    // The call fails: nothing repeats it, however often the page is told the same.
    await act(async () => api.take("mark_read").reject(new Error("no")));
    for (const id of [2, 3]) {
      await act(async () => feed().push({ messages: [mail(id, "bob", "Mateo")] }));
      await act(async () => unreadIs(3));
    }
    expect(api.pending("mark_read")).toHaveLength(0);
    // More mail asks again; what stays unread after it does not.
    await act(async () => unreadIs(4));
    await act(async () => api.take("mark_read").resolve({ count: 2 }));
    await act(async () => unreadIs(2));
    await act(async () => unreadIs(2));
    expect(api.pending("mark_read")).toHaveLength(0);
    await act(async () => unreadIs(3));
    await act(async () => api.take("mark_read").resolve({ count: 3 }));
    // As much unread as before, but other mail: it came as the last was read.
    await act(async () => unreadIs(3, "t9"));
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
    expect(api.pending("mark_read")).toHaveLength(0);
    // Reading again after looking away retries what is still unread, once.
    fireEvent.click(screen.getByText("cover"));
    fireEvent.keyDown(window, { key: "Escape" });
    await act(async () => {});
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
    expect(api.pending("mark_read")).toHaveLength(0);
  });
});

describe("a correspondent on another installation", () => {
  const BOT = "id:scott/scottbot@hub";
  const WITH_REMOTE = { ...INFO, capabilities: [...INFO.capabilities, "remote-mail.v1"] } as unknown as ServerInfo;
  const theirs = (id: number, extra: Partial<Message> = {}) => mail(id, BOT, "ada", { from_kind: 3, ...extra });
  const page = async (info: ServerInfo, children = <Conversation agent={BOT} openNav={() => {}} />) => {
    go("/agents/" + encodeURIComponent(BOT));
    render(
      <Board info={info}>
        <Cover />
        {children}
      </Board>,
    );
    await act(async () => {});
  };
  const itsFeed = () => api.streams.filter((s) => s.open && s.kind === "feed").at(-1)!;

  const known = (kind: string, unread_messages = 0) =>
    act(async () =>
      api.stream("summary").push({
        agents: [],
        remotes: [
          { address: BOT, display_name: "Scott's bot", kind, unread_messages, oldest_unread_message: unread_messages ? "x" : null },
        ],
      }),
    );
  const box = () => screen.queryByPlaceholderText("Message scott/scottbot@hub") as HTMLTextAreaElement | null;

  it("shows mail both ways, sends to its address, and marks it read as an agent's", async () => {
    await page(WITH_REMOTE);
    await known("agent", 1);
    expect(screen.getByText("Scott's bot, on another installation")).toBeTruthy();
    expect(itsFeed().req.with).toBe(BOT);
    // It shares no activity here, and has none of an agent's controls.
    expect(api.streams.some((s) => s.kind === "activity")).toBe(false);
    expect(screen.queryByText("Compact")).toBeNull();

    // Not under an overlay; then once shown, whichever run sent it.
    fireEvent.click(screen.getByText("cover"));
    await act(async () => itsFeed().push({ messages: [mail(1, "ada", BOT), theirs(2, { from_name: `${BOT}#r9` })] }, true));
    expect(api.pending("mark_read")).toHaveLength(0);
    fireEvent.keyDown(window, { key: "Escape" });
    await act(async () => {});
    expect(api.take("mark_read").req).toEqual({ from: BOT });
    expect(document.getElementById("msg-1")!.className).toContain("mine");
    // Whether it has read yours is never known.
    expect(document.getElementById("msg-1")!.querySelector(".unread")).toBeNull();
    expect(document.getElementById("msg-2")!.className).toContain("reply");
    // A group's copy names its author.
    await act(async () => itsFeed().push({ messages: [theirs(4, { original_from: "id:carol@hub" })] }));
    expect(document.getElementById("msg-4")!.textContent).toContain(`id:carol@hub via ${BOT}`);

    fireEvent.change(box()!, { target: { value: "hello" } });
    fireEvent.keyDown(box()!, { key: "Enter" });
    await act(async () => {});
    expect(api.take("send").req).toEqual({ to: BOT, body: "hello" });
    expect(api.pending("remote_directory")).toHaveLength(0);
  });

  it("names an author here as this board's, in a group's copy", async () => {
    api.auto.set("list_agents", () => ({ agents: [mateo], humans: [] }));
    const copy = (id: number, original_from: string) => (
      <MessageView m={theirs(id, { original_from })} me="ada" mode={{ kind: "feed" }} />
    );
    await page(WITH_REMOTE, <>{copy(1, "Mateo")}{copy(2, "bob")}</>);
    expect(screen.getByText("Mateo").getAttribute("href")).toBe("/agents/Mateo");
    expect(screen.getByText("bob").className).toBe("human");
    expect(document.getElementById("msg-1")!.textContent).toContain(`Mateo via ${BOT}`);
  });

  it("sends you to a group's own page to write to it", async () => {
    await page(WITH_REMOTE);
    await act(async () => itsFeed().push({ messages: [theirs(1)] }, true));
    await known("group");
    expect(box()).toBeNull();
    expect(screen.getByText(/a post goes to all its members/)).toBeTruthy();
    expect(screen.getByText("Open the group").getAttribute("href")).toBe("/hub-groups/hub/scott%2Fscottbot");
    // Its home still says so, or can't be asked.
    await act(async () => api.take("remote_directory").reject(new Error("home_offline")));
    expect(screen.getByText("Open the group")).toBeTruthy();
  });

  it("lets you write to an address stored as a group that its home says is a person", async () => {
    await page(WITH_REMOTE);
    await act(async () => itsFeed().push({ messages: [theirs(1, { original_from: "id:carol@hub" })] }, true));
    await known("group");
    expect(box()).toBeNull();
    await act(async () => api.take("remote_directory").resolve({ entities: [{ kind: "human" }] }));
    expect(box()!.disabled).toBe(false);
    expect(screen.queryByText("Open the group")).toBeNull();
  });

  it("asks its home what an unknown address is before you can write to it", async () => {
    const open = async () => {
      await page(WITH_REMOTE);
      await act(async () => itsFeed().push({ messages: [theirs(1)] }, true));
      expect(box()!.disabled).toBe(true);
      await known("unknown");
      expect(box()!.disabled).toBe(true);
      expect(screen.getByText(/Checking whether/)).toBeTruthy();
      const call = api.take("remote_directory");
      expect(call.req).toEqual({ namespace: "hub", entity_id: "scott/scottbot" });
      return call;
    };
    let call = await open();
    await act(async () => call.resolve({ entities: [{ kind: "agent" }] }));
    expect(box()!.disabled).toBe(false);
    cleanup();

    call = await open();
    await act(async () => call.resolve({ entities: [{ kind: "group" }] }));
    expect(box()).toBeNull();
    cleanup();

    // It can't say: only your word opens the composer, and it asks once.
    call = await open();
    await act(async () => call.reject(new Error("the relay is down")));
    await known("unknown");
    expect(api.pending("remote_directory")).toHaveLength(0);
    expect(box()!.disabled).toBe(true);
    expect(screen.getByText(/Couldn't check whether .* is a group \(the relay is down\)/)).toBeTruthy();
    fireEvent.click(screen.getByText("Write anyway"));
    expect(box()!.disabled).toBe(false);
    // Found to be a group after all, it is written to on its own page.
    await known("group");
    expect(box()).toBeNull();
  });

  it("says when there is no mail with an address, with nothing to write", async () => {
    await page(WITH_REMOTE);
    const error = `there is no mail with ${BOT} here`;
    await act(async () => itsFeed().setState({ state: "failed", error }));
    expect(document.querySelector(".empty")!.textContent).toBe(error);
    expect(screen.queryByText("Loading…")).toBeNull();
    expect(box()!.disabled).toBe(true);
    expect(api.pending("remote_directory")).toHaveLength(0);
  });

  it("asks an older server for nothing it lacks", async () => {
    await page(INFO);
    expect(api.streams.some((s) => s.kind === "feed")).toBe(false);
    expect((screen.getByPlaceholderText("Message scott/scottbot@hub") as HTMLTextAreaElement).disabled).toBe(true);
    expect(screen.getByText("mail from other installations needs a newer server")).toBeTruthy();
  });

  it("is linked from its name in the feed, where the server can show it", async () => {
    const view = <MessageView m={theirs(1, { from_name: `${BOT}#r9` })} me="ada" mode={{ kind: "feed" }} />;
    const shown = async (info: ServerInfo) => {
      go("/feed");
      render(<Board info={info}>{view}</Board>);
      await act(async () => {});
      const link = screen.getByText(`${BOT}#r9`).closest("a")?.getAttribute("href");
      cleanup();
      return link;
    };
    expect(await shown(WITH_REMOTE)).toBe("/agents/" + encodeURIComponent(BOT));
    expect(await shown(INFO)).toBeUndefined();
  });
});

describe("send-only agents", () => {
  it("can't be messaged from their page", async () => {
    go("/agents/Mateo");
    api.auto.set("list_agents", () => ({ agents: [{ ...mateo, send_only: true }], humans: [] }));
    api.auto.set("list_agent_notes", () => ({ notes: [], has_more: false, next_after_revision: 0 }));
    api.auto.set("side_report", () => ({}));
    render(
      <Board>
        <Conversation agent="Mateo" openNav={() => {}} />
      </Board>,
    );
    await act(async () => {});
    const box = screen.getByPlaceholderText("Mateo is send-only") as HTMLTextAreaElement;
    expect(box.disabled).toBe(true);
    expect(screen.getByText("Mateo is send-only: nothing reads its mail, so it can't be messaged")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Send" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.keyDown(box, { key: "Enter" });
    await act(async () => {});
    expect(api.pending("send")).toHaveLength(0);
  });
});

describe("focus mode", () => {
  it("lets the owner start and end it, refreshing the agent", async () => {
    const info = { capabilities: ["agent-focus.v1"], release: null, require_human_token: true } as never;
    let focused_at: string | null = null;
    go("/agents/Mateo");
    api.auto.set("list_agents", () => ({ agents: [{ ...mateo, focused_at }], humans: [] }));
    api.auto.set("list_agent_notes", () => ({ notes: [], has_more: false, next_after_revision: 0 }));
    api.auto.set("side_report", () => ({}));
    render(
      <Board info={info}>
        <Conversation agent="Mateo" openNav={() => {}} />
      </Board>,
    );
    await act(async () => {});
    const toggle = screen.getByRole("button", { name: "◎ Focus" });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(screen.queryByLabelText("In focus mode")).toBeNull();
    fireEvent.click(toggle);
    focused_at = "2026-10-26T12:00:00Z";
    await act(async () => api.take("set_focus").resolve({ agent: "Mateo", focused_at, changed: true }));
    expect(screen.getByText(/Mateo is in focus mode and was told so: only your direct messages reach it/)).toBeTruthy();
    expect(screen.getByLabelText("In focus mode")).toBeTruthy();
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(toggle);
    expect(api.take("set_focus").req).toEqual({ agent: "Mateo", focused: false });
  });
});

describe("goals", () => {
  const info = { capabilities: ["agent-goal.v1"], release: null, require_human_token: true } as never;
  const goal = {
    objective: "Ship the release",
    status: 3,
    set_by: "ada",
    set_at: "2026-11-05T09:00:00Z",
    iteration: 4,
    budget: 50,
    reason: "which branch?",
    evidence: "",
    wake_at: null,
    changed_by: "agent",
  };
  // A runner that understands goals has reported, with no goal.
  const runner = { ...mateo, goal: null, goal_reported_at: "2026-11-05T08:00:00Z" } as Agent;
  const page = async (agent: Agent, server = info) => {
    go("/agents/Mateo");
    api.auto.set("list_agents", () => ({ agents: [agent], humans: [] }));
    api.auto.set("list_agent_notes", () => ({ notes: [], has_more: false, next_after_revision: 0 }));
    api.auto.set("side_report", () => ({}));
    render(
      <Board info={server}>
        <Conversation agent="Mateo" openNav={() => {}} />
      </Board>,
    );
    await act(async () => {});
  };

  it("are marked on the Agents page while the agent is in goal mode", async () => {
    const row = (name: string, extra: Partial<Agent>) =>
      ({ ...mateo, name, id: name.length, groups: [], hostname: "h", pwd: "/", blocker_count: 0, ...extra }) as Agent;
    go("/agents");
    api.auto.set("list_agents", () => ({
      agents: [
        row("Blocked", { goal }),
        row("Done", { goal: { ...goal, status: 4 } }),
        row("Idle", { goal: null }),
        row("Paused", { goal: { ...goal, status: 5 } }),
      ],
      humans: [],
    }));
    render(
      <Board info={info}>
        <AgentsPage openNav={() => {}} />
      </Board>,
    );
    await act(async () => {});
    const names = [...document.querySelectorAll("td.name.agent")].map((td) => td.textContent);
    expect(names).toEqual(["Blocked ▸", "Done ", "Idle ", "Paused ▸"]);
    expect(screen.getByLabelText("In goal mode, blocked").title).toBe(
      "Goal (blocked, turn 4 of 50, which branch?): Ship the release",
    );
    expect(screen.getByLabelText("In goal mode, paused").className).toBe("badge goal halted");
  });

  it("let the owner set one", async () => {
    await page(runner);
    fireEvent.click(screen.getByRole("button", { name: "Goal" }));
    const set = screen.getByRole("button", { name: "Set goal" }) as HTMLButtonElement;
    expect(set.disabled).toBe(true);
    fireEvent.change(screen.getByPlaceholderText(/integration tests/), { target: { value: "  Ship the release " } });
    fireEvent.click(set);
    expect(api.take("send").req).toEqual({ to: "Mateo", body: "Ship the release", control: 3 });
  });

  it("measure the objective as it will be sent", async () => {
    await page(runner);
    fireEvent.click(screen.getByRole("button", { name: "Goal" }));
    const set = screen.getByRole("button", { name: "Set goal" }) as HTMLButtonElement;
    const box = screen.getByPlaceholderText(/integration tests/);
    fireEvent.change(box, { target: { value: "x".repeat(4096) + "\n" } });
    expect(set.disabled).toBe(false);
    fireEvent.change(box, { target: { value: "x".repeat(4097) } });
    expect(set.disabled).toBe(true);
  });

  it("offer a goal only to the owner of an agent whose runner understands goals", async () => {
    // No goal-capable runner has reported for this agent.
    await page(mateo);
    expect(screen.queryByRole("button", { name: "Goal" })).toBeNull();
    cleanup();
    await page({ ...runner, owner: "bob" } as Agent);
    expect(screen.queryByRole("button", { name: "Goal" })).toBeNull();
    cleanup();
    await page(runner, { ...(info as object), capabilities: [] } as never);
    expect(screen.queryByRole("button", { name: "Goal" })).toBeNull();
  });

  it("follow the goal in live summaries", async () => {
    await page({ ...runner, goal } as Agent);
    expect(document.querySelector(".attention.goal")).toBeTruthy();
    const summary = (extra: object) => ({
      agent: "Mateo",
      unread_messages: 0,
      oldest_unread_message: null,
      unseen_stream: 0,
      oldest_unseen_stream: null,
      last_sent_at: null,
      effort: null,
      effort_reported_at: null,
      last_human_conversation_at: null,
      blocker_count: 0,
      agent_id: 7,
      ...extra,
    });
    // A summary without the field (an older server) keeps the listed goal.
    await act(async () => api.stream("summary").push({ agents: [summary({})] }));
    expect(document.querySelector(".attention.goal")).toBeTruthy();
    // A null goal clears it, and the owner can set another.
    await act(async () => api.stream("summary").push({ agents: [summary({ goal: null })] }));
    expect(document.querySelector(".attention.goal")).toBeNull();
    expect(screen.getByRole("button", { name: "Goal" })).toBeTruthy();
  });

  it("show the goal with the owner's controls", async () => {
    await page({ ...mateo, goal } as Agent);
    expect(screen.queryByRole("button", { name: "Goal" })).toBeNull();
    const strip = document.querySelector(".attention.goal")!;
    expect(strip.textContent).toContain("goal · blocked");
    expect(strip.textContent).toContain("turn 4 of 50");
    expect(strip.textContent).toContain("Ship the release");
    expect(strip.textContent).toContain("which branch?");
    fireEvent.click(screen.getByRole("button", { name: "Pause" }));
    const pause = api.take("send");
    expect(pause.req).toMatchObject({ to: "Mateo", control: 4 });
    await act(async () => pause.resolve({ to: "Mateo", id: 9 }));
    expect(screen.getByText("Asked Mateo's runner to pause its goal.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(api.take("send").req).toMatchObject({ to: "Mateo", control: 6 });
    // Blocked on a blocker: answering it resumes the goal, so no Resume.
    expect(screen.queryByRole("button", { name: "Resume" })).toBeNull();
  });

  it("offer resume while waiting, which ends the wait now", async () => {
    const wake = new Date(Date.now() + 3_600_000).toISOString();
    await page({ ...mateo, goal: { ...goal, status: GoalStatus.Waiting, wake_at: wake, reason: "CI runs at 0800Z" } } as Agent);
    expect(document.querySelector(".attention.goal")!.textContent).toContain("goal · waiting");
    expect(screen.getByRole("button", { name: "Pause" })).toBeTruthy();
    const resume = screen.getByRole("button", { name: "Resume" });
    expect(resume.getAttribute("title")).toBe("End the wait and continue the goal now");
    fireEvent.click(resume);
    expect(api.take("send").req).toMatchObject({ to: "Mateo", control: 5 });
  });

  it("offer resume once stopped, and no controls to others", async () => {
    await page({ ...mateo, goal: { ...goal, status: 6, reason: "used its budget of 50 turns" } } as Agent);
    fireEvent.click(screen.getByRole("button", { name: "Resume" }));
    expect(api.take("send").req).toMatchObject({ control: 5 });
    cleanup();
    // A status this page does not know offers only New and Clear.
    await page({ ...mateo, goal: { ...goal, status: 99 } } as Agent);
    expect(screen.queryByRole("button", { name: "Resume" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Pause" })).toBeNull();
    expect(screen.getByRole("button", { name: "New" })).toBeTruthy();
    cleanup();
    await page({ ...mateo, owner: "bob", goal } as Agent);
    expect(document.querySelector(".attention.goal")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Pause" })).toBeNull();
  });
});

describe("an overlay opening with new mail", () => {
  it("keeps that mail unread when both come in one update", async () => {
    await conversation();
    await act(async () => feed().push({ messages: [mail(1, "Mateo", "ada", { read_at: "x" })] }, true));
    await act(async () => {
      fireEvent.click(screen.getByText("cover"));
      feed().push({ messages: [mail(1, "Mateo", "ada", { read_at: "x" }), mail(2, "Mateo", "ada")] });
      unreadIs(1);
    });
    expect(api.pending("mark_read")).toHaveLength(0);
    fireEvent.keyDown(window, { key: "Escape" });
    await act(async () => {});
    expect(api.take("mark_read").req).toEqual({ from: "Mateo" });
  });
});

describe("reconnects", () => {
  it("keep the activity already shown and mark where records may be missing", async () => {
    await conversation();
    const rec = (id: number, text: string) => ({
      id,
      created_at: `2026-10-26T12:00:${String(id % 60).padStart(2, "0")}Z`,
      record: JSON.stringify({ event: "text", text }),
    });
    const activity = () => api.streams.filter((s) => s.open && s.kind === "activity").at(-1)!;
    await act(async () => activity().push({ events: [rec(1, "early thought")] }, true));
    // A new connection's first window, full and starting well past what is held.
    const window = Array.from({ length: 200 }, (_, i) => rec(1000 + i, `later ${i}`));
    await act(async () => activity().push({ events: window }, true));
    expect(screen.getByText("early thought")).toBeTruthy();
    expect(screen.getByText(/activity may be missing here/)).toBeTruthy();
  });
});

describe("mail placement", () => {
  it("shows mail where it was delivered, with or without activity shown", async () => {
    await conversation();
    const rec = (id: number, sec: number, record: object) => ({
      id,
      created_at: `2026-10-26T12:10:${String(sec).padStart(2, "0")}Z`,
      record: JSON.stringify(record),
    });
    const activity = () => api.streams.filter((s) => s.open && s.kind === "activity").at(-1)!;
    // Mail 1 (sent 12:00:01) reaches the agent in a later prompt; mail 70 (sent 12:01:10) was sent after it.
    await act(async () => feed().push({ messages: [mail(1, "ada", "Mateo", { read_at: "x" }), mail(70, "Mateo", "ada")] }, true));
    await act(async () => activity().push({ events: [rec(1, 30, { event: "prompt", text: "mail", mail_ids: [1] })] }, true));
    const ids = () => [...document.querySelectorAll(".msg")].map((e) => e.id);
    expect(ids()).toEqual(["msg-70", "msg-1"]);
    fireEvent.click(screen.getByText("Mail"));
    expect(ids()).toEqual(["msg-70", "msg-1"]);
  });
});

describe("a message found by search", () => {
  it("reads its context when the live window does not hold it, then lets go at the newest", async () => {
    await conversation("?m=50");
    const live = Array.from({ length: 300 }, (_, i) => mail(400 + i, "Mateo", "ada", { read_at: "x" }));
    await act(async () => feed().push({ messages: live }, true));
    // Held: nothing is read while a found message holds the view.
    expect(api.pending("mark_read")).toHaveLength(0);
    const after = api.take("watch:feed");
    expect(after.req).toMatchObject({ with: "Mateo", after_id: 49, backlog: 50 });
    const context = Array.from({ length: 50 }, (_, i) => mail(50 + i, "Mateo", "ada"));
    await act(async () => after.resolve({ messages: context }));
    const before = api.take("watch:feed");
    expect(before.req).toMatchObject({ with: "Mateo", until: context[0].created_at, backlog: 50 });
    await act(async () => before.resolve({ messages: [mail(49, "Mateo", "ada")] }));
    expect(screen.getByText("body 50")).toBeTruthy();
    expect(document.getElementById("msg-50")!.className).toContain("highlight");
    expect(screen.getByText(/messages may be missing here/)).toBeTruthy();
    // Back at the newest, the view is the reader's again.
    await act(async () => fireEvent.scroll(document.querySelector(".timeline")!));
    expect(location.search).toBe("");
  });

  it("shows a message the launcher found at once, and reads both sides of it together", async () => {
    const found = mail(50, "Mateo", "ada", { body: "the found one" });
    seedFound(found);
    await conversation("?m=50");
    await act(async () => feed().push({ messages: [mail(400, "Mateo", "ada", { read_at: "x" })] }, true));
    expect(screen.getByText("the found one")).toBeTruthy();
    const reads = api.pending("watch:feed").map((c) => c.req);
    expect(reads).toHaveLength(2);
    expect(reads).toContainEqual(expect.objectContaining({ until: found.created_at, backlog: 50 }));
    expect(reads).toContainEqual(expect.objectContaining({ after_id: 49, backlog: 50 }));
  });

  it("replaces a found message's cut-short search body with the full message", async () => {
    seedFound(mail(50, "Mateo", "ada", { body: "the beginning of a long" }));
    await conversation("?m=50");
    await act(async () => feed().push({ messages: [mail(400, "Mateo", "ada", { read_at: "x" })] }, true));
    expect(screen.getByText("the beginning of a long")).toBeTruthy();
    const after = api.pending("watch:feed").find((c) => c.req.after_id === 49)!;
    await act(async () =>
      after.resolve({ messages: [mail(50, "Mateo", "ada", { body: "the beginning of a long message, in full" })] }),
    );
    await act(async () => api.take("watch:feed").resolve({ messages: [] }));
    expect(screen.getByText("the beginning of a long message, in full")).toBeTruthy();
    expect(screen.queryByText("the beginning of a long")).toBeNull();
  });

  it("opens an old found message even after a long session holds the most rows a page keeps", async () => {
    await conversation("?m=1");
    await act(async () => {
      for (let w = 0; w < 10; w++) {
        const window = Array.from({ length: 300 }, (_, i) => mail(1000 + w * 300 + i, "Mateo", "ada", { read_at: "x" }));
        feed().push({ messages: window });
      }
    });
    expect(document.querySelectorAll('[id^="msg-"]')).toHaveLength(KEEP);
    const after = api.take("watch:feed");
    await act(async () =>
      after.resolve({ messages: Array.from({ length: 50 }, (_, i) => mail(1 + i, "Mateo", "ada", { read_at: "x" })) }),
    );
    await act(async () => api.take("watch:feed").resolve({ messages: [] }));
    expect(document.getElementById("msg-1")).toBeTruthy();
    expect(document.getElementById("msg-1")!.className).toContain("highlight");
    expect(screen.queryByText("that message is not in this view")).toBeNull();
    expect(screen.getAllByText(/messages may be missing here/).length).toBeGreaterThan(0);
  });

  it("drops a found message that turns out not to belong to this page", async () => {
    seedFound(mail(50, "Zed", "bob", { body: "someone else's" }));
    await conversation("?m=50");
    await act(async () => feed().push({ messages: [mail(400, "Mateo", "ada", { read_at: "x" })] }, true));
    expect(screen.getByText("someone else's")).toBeTruthy();
    const after = api.pending("watch:feed").find((c) => c.req.after_id === 49)!;
    await act(async () => after.resolve({ messages: [mail(60, "Mateo", "ada")] }));
    await act(async () => api.pending("watch:feed").find((c) => "until" in c.req)!.resolve({ messages: [] }));
    expect(screen.queryByText("someone else's")).toBeNull();
    expect(screen.getByText("that message is not in this view")).toBeTruthy();
  });

  it("says when the found message is not in this view", async () => {
    await conversation("?m=50");
    await act(async () => feed().push({ messages: [mail(400, "Mateo", "ada")] }, true));
    await act(async () => api.take("watch:feed").resolve({ messages: [mail(60, "Mateo", "ada")] }));
    expect(screen.getByText("that message is not in this view")).toBeTruthy();
  });
});

describe("the launcher", () => {
  it("finds pages without server search and keeps a same-name agent distinct", async () => {
    api.auto.set("list_agents", () => ({ agents: [{ ...mateo, name: "Feed" }], humans: [] }));
    go("/agents/Mateo");
    const close = vi.fn();
    render(<Board info={null}><Launcher onClose={close} /></Board>);
    await act(async () => {});
    const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
    expect([...document.querySelectorAll(".launcher-item .kind")].slice(0, 5).map((e) => e.textContent))
      .toEqual(["page", "page", "page", "page", "page"]);
    fireEvent.change(input, { target: { value: "Feed" } });
    expect([...document.querySelectorAll(".launcher-item .kind")].map((e) => e.textContent)).toEqual(["page", "agent"]);
    await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
    expect(location.pathname).toBe("/feed");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
    expect(location.pathname).toBe("/agents/Feed");
    expect(close).toHaveBeenCalledTimes(2);
    expect(api.pending("search")).toHaveLength(0);
  });

  it("drops an older search's hit at once when an added term doesn't match it", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      render(
        <Board>
          <Launcher onClose={() => {}} />
        </Board>,
      );
      await act(async () => {});
      const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
      fireEvent.change(input, { target: { value: "adding terms" } });
      await act(async () => vi.advanceTimersByTime(250));
      const body = "adding terms for swapper2";
      await act(async () => api.take("search").resolve({ hits: [{ message: mail(1, "Mateo", "ada", { body }) }] }));
      expect(screen.getByText(/for/)).toBeTruthy();
      // Still matching: kept while the next search runs.
      fireEvent.change(input, { target: { value: "adding terms swapper2" } });
      expect(screen.getByText(/for/)).toBeTruthy();
      // Not matching: gone before the server answers.
      fireEvent.change(input, { target: { value: "adding terms swapper2 jungle" } });
      expect(screen.queryByText(/for/)).toBeNull();
      await act(async () => vi.advanceTimersByTime(250));
      await act(async () => api.take("search").resolve({ hits: [] }));
      expect(screen.queryByText(/for/)).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps to your agents and your and their mail when asked, and says when hits are cut short", async () => {
    api.auto.set("list_agents", () => ({ agents: [mateo, { ...mateo, name: "Zara", owner: "bob" }], humans: [] }));
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      render(
        <Board>
          <Launcher onClose={() => {}} />
        </Board>,
      );
      await act(async () => {});
      const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
      const agents = () => [...document.querySelectorAll(".launcher-item .agent")].map((e) => e.textContent);
      fireEvent.change(input, { target: { value: "a" } });
      expect(agents()).toEqual(["Mateo@ada", "Zara@bob"]);
      const toggle = screen.getByRole("button", { name: "My agents" });
      fireEvent.click(toggle);
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
      expect(agents()).toEqual(["Mateo@ada"]);
      fireEvent.change(input, { target: { value: "needle" } });
      await act(async () => vi.advanceTimersByTime(250));
      const call = api.take("search");
      expect(call.req).toEqual({ query: "needle", limit: 30, mine: true });
      await act(async () => call.resolve({ hits: [{ message: mail(1, "Mateo", "ada", { body: "needle" }) }], next_before_id: 1 }));
      expect(screen.getByText(/the 30 newest matching messages; add terms to narrow/)).toBeTruthy();
      // Alt-M from the box turns it off again.
      fireEvent.keyDown(input, { key: "µ", code: "KeyM", altKey: true });
      expect(toggle.getAttribute("aria-pressed")).toBe("false");
      await act(async () => vi.advanceTimersByTime(250));
      expect(api.take("search").req).toEqual({ query: "needle", limit: 30 });
    } finally {
      vi.useRealTimers();
    }
  });

  it("page navigation respects a refused leave guard", async () => {
    go("/agents/Mateo");
    render(<Board info={null}><Launcher onClose={() => {}} /></Board>);
    await act(async () => {});
    const guard = vi.fn(async () => false);
    const remove = addLeaveGuard(guard);
    try {
      const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
      fireEvent.change(input, { target: { value: "lock" } });
      expect(document.querySelector(".launcher-item")?.textContent).toContain("Blockers");
      await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
      expect(guard).toHaveBeenCalledTimes(1);
      expect(location.pathname).toBe("/agents/Mateo");
    } finally {
      remove();
    }
  });

  it("requires every term, by name or status", async () => {
    const agent = (name: string, status: string | null = null) => ({ ...mateo, name, id: name.length, status });
    api.auto.set("list_agents", () => ({
      agents: [agent("kernel_factory"), agent("Setter", "deploying the gateway"), agent("Tim")],
      humans: [],
    }));
    render(<Board info={null}><Launcher onClose={() => {}} /></Board>);
    await act(async () => {});
    const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
    // Each result's label: its text without the kind and the detail.
    const shown = () =>
      [...document.querySelectorAll(".launcher-item")].map((e) => {
        const c = e.cloneNode(true) as Element;
        c.querySelectorAll(".kind, .text").forEach((x) => x.remove());
        return c.textContent;
      });
    // One term by name, the other by status.
    fireEvent.change(input, { target: { value: "set gate" } });
    expect(shown()).toEqual(["Setter@ada"]);
    fireEvent.change(input, { target: { value: "set nothing" } });
    expect(shown()).toEqual([]);
    // Substrings anywhere, pages first; scattered letters don't match.
    fireEvent.change(input, { target: { value: "ti" } });
    expect(shown()).toEqual(["Timers", "Settings", "Tim@ada"]);
    fireEvent.change(input, { target: { value: "fact kern" } });
    expect(shown()).toEqual(["kernel_factory@ada"]);
    fireEvent.change(input, { target: { value: "kf" } });
    expect(shown()).toEqual([]);
  });

  function Launch() {
    const board = useBoard();
    return (
      <>
        <button onClick={board.refreshBlockers}>poll</button>
        <Launcher onClose={() => {}} />
      </>
    );
  }

  it("runs one search at a time, then only the newest query, and does not search again for other reasons", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      render(
        <Board>
          <Launch />
        </Board>,
      );
      await act(async () => {});
      const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
      fireEvent.change(input, { target: { value: "ab" } });
      await act(async () => vi.advanceTimersByTime(250));
      // Typed while "ab" runs: held back, and only the newest of them goes.
      fireEvent.change(input, { target: { value: "abc" } });
      await act(async () => vi.advanceTimersByTime(250));
      fireEvent.change(input, { target: { value: "abcd" } });
      await act(async () => vi.advanceTimersByTime(250));
      expect(api.pending("search").map((c) => c.req.query)).toEqual(["ab"]);
      await act(async () => api.take("search").resolve({ hits: [{ message: mail(1, "Mateo", "ada", { body: "ab older" }) }] }));
      expect(screen.queryByText(/older/)).toBeNull();
      const newest = api.take("search");
      expect(newest.req.query).toBe("abcd");
      await act(async () => newest.resolve({ hits: [{ message: mail(2, "Mateo", "ada", { body: "abcd newer" }) }] }));
      expect(screen.getByText(/newer/)).toBeTruthy();
      // The board changing underneath sends nothing.
      fireEvent.click(screen.getByText("poll"));
      await act(async () => vi.advanceTimersByTime(1000));
      expect(api.pending("search")).toHaveLength(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("asks for blockers where the server can search them, and opens the one chosen", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      render(
        <Board info={{ ...INFO, capabilities: [...INFO.capabilities, "blocker-search.v1"] } as ServerInfo}>
          <Launcher onClose={() => {}} />
        </Board>,
      );
      await act(async () => {});
      const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
      fireEvent.change(input, { target: { value: "jungle" } });
      await act(async () => vi.advanceTimersByTime(250));
      const call = api.take("search");
      expect(call.req).toMatchObject({ query: "jungle", blockers: true });
      const blocker = {
        id: 12, root_id: 9, creator: { kind: 1, name: "Mateo" }, body: "Deploy?\nThe jungle build", created_at: "2026-10-26T12:00:00Z",
        replaces: 9, replaced_by: null, status: BlockerStatus.Answered, can_answer: false, can_cancel: false,
        outcome: { answer: "yes", created_at: "2026-10-26T12:05:00Z" },
      } as unknown as Blocker;
      await act(async () => call.resolve({ hits: [], blockers: [blocker] }));
      const item = [...document.querySelectorAll(".launcher-item")].find((e) => e.textContent!.includes("#12"))!;
      expect(item.querySelector(".kind")!.textContent).toBe("answered");
      expect(item.textContent).toContain("The jungle build");
      fireEvent.click(item);
      await act(async () => {});
      expect(location.pathname).toBe("/blockers/12");
    } finally {
      vi.useRealTimers();
    }
  });

  it("leaves Ctrl-J and Ctrl-K to the browser, with arrow keys for selection", async () => {
    render(
      <Board>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    const input = screen.getByPlaceholderText("Pages, agents, groups, notes, messages…");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    const selected = document.querySelector(".launcher-item.sel")!.textContent;
    const outside = vi.fn();
    window.addEventListener("keydown", outside);
    for (const key of ["j", "k"]) {
      const control = new KeyboardEvent("keydown", { key, ctrlKey: true, bubbles: true, cancelable: true });
      fireEvent(input, control);
      expect(control.defaultPrevented).toBe(false);
      expect(document.querySelector(".launcher-item.sel")!.textContent).toBe(selected);
    }
    window.removeEventListener("keydown", outside);
    expect(outside).toHaveBeenCalledTimes(2);
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(document.querySelector(".launcher-item.sel")!.textContent).not.toBe(selected);
  });
});

describe("feed cards", () => {
  it("name senders bare, keep your own on your surface and mark unread direct mail", () => {
    render(
      <>
        <MessageView m={mail(1, "ada", "Mateo")} me={ADA.name} mode={{ kind: "feed" }} />
        <MessageView m={mail(2, "Mateo", "bob", { read_at: "2026-10-26T13:00:00Z" })} me={ADA.name} mode={{ kind: "feed" }} />
        <MessageView m={mail(3, "Mateo", "", { to_name: null, to_group: "crew" })} me={ADA.name} mode={{ kind: "feed" }} />
      </>,
    );
    const own = document.getElementById("msg-1")!;
    expect(own.className).toContain("own");
    expect(own.textContent).toContain("unread");
    expect(document.body.textContent).not.toContain("@ada");
    expect(document.getElementById("msg-2")!.textContent).not.toContain("unread");
    expect(document.getElementById("msg-3")!.className).toContain("groupmail");
    expect(document.getElementById("msg-3")!.textContent).not.toContain("unread");
  });

  it("show a reply mailbox's mail as cards naming it, even in its agent's conversation", () => {
    render(
      <>
        <MessageView m={mail(1, "ada", "Mateo", { from_mailbox: "mb-4Kq8abcd" })} me={ADA.name} mode={{ kind: "agent", agent: "Mateo" }} />
        <MessageView m={mail(2, "Mateo", "ada", { to_mailbox: "mb-4Kq8abcd" })} me={ADA.name} mode={{ kind: "agent", agent: "Mateo" }} />
      </>,
    );
    const head = (id: string) => document.querySelector(`#${id} .msg-head`)!.textContent;
    expect(head("msg-1")).toContain("ada#mb-4Kq8abcd");
    expect(head("msg-2")).toContain("ada#mb-4Kq8abcd");
    expect(document.querySelector(".msg.mine")).toBeNull();
    expect(document.querySelector(".msg.reply")).toBeNull();
  });

  it("link agents and groups, but not humans or the page shown", () => {
    go("/agents/mateo", true);
    render(
      <>
        <MessageView m={mail(1, "Mateo", "Jefe", { to_owner: "ada" })} me={ADA.name} mode={{ kind: "feed" }} />
        <MessageView m={mail(2, "bob", "", { to_name: null, to_group: "crew" })} me={ADA.name} mode={{ kind: "feed" }} />
      </>,
    );
    const links = (id: string) => [...document.querySelectorAll(`#${id} .msg-head a`)].map((a) => a.getAttribute("href"));
    expect(links("msg-1")).toEqual(["/agents/Jefe"]);
    expect(links("msg-2")).toEqual(["/groups/crew"]);
  });

  it("show another installation's entities as remote, never as a human or a linked agent", () => {
    go("/agents", true);
    render(
      <>
        <MessageView
          m={mail(1, "id:bob@hub", "Mateo", { from_kind: 3, to_owner: "ada" })}
          me={ADA.name}
          mode={{ kind: "feed" }}
        />
        <MessageView m={mail(2, "Mateo", "id:will/scout@hub")} me={ADA.name} mode={{ kind: "feed" }} />
      </>,
    );
    const head = (id: string) => document.querySelector(`#${id} .msg-head`)!;
    const from = [...head("msg-1").querySelectorAll(".remote")].map((e) => e.textContent);
    expect(from).toEqual(["id:bob@hub"]);
    expect(head("msg-1").querySelector(".human")).toBeNull();
    expect([...head("msg-1").querySelectorAll("a")].map((a) => a.getAttribute("href"))).toEqual(["/agents/Mateo"]);
    expect([...head("msg-2").querySelectorAll(".remote")].map((e) => e.textContent)).toEqual(["id:will/scout@hub"]);
    expect([...head("msg-2").querySelectorAll("a")].map((a) => a.getAttribute("href"))).toEqual(["/agents/Mateo"]);
  });
});
