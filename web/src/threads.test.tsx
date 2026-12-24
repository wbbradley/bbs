import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { clearBlockerThreads } from "./components/BlockerThread";
import { Composer } from "./components/Composer";
import { MessageView } from "./components/MessageView";
import { Nav } from "./Nav";
import { BlockersPage } from "./pages/Blockers";
import { Conversation } from "./pages/Conversation";
import { go } from "./router";
import { useBoard } from "./store";
import { Board, INFO } from "./test/setup";
import { BlockerStatus, type Blocker, type Message, type Thread, type ThreadMessage } from "./types";
import { loadDraft } from "./util";

const CAPS = { ...INFO, capabilities: [...INFO.capabilities, "threads.v1", "blockers-closed-order.v1"] };
const ZED = { id: 7, kind: 1, name: "Zed", owner: "ada" };

const wrote = (id: number, body: string): ThreadMessage => ({
  message_id: id, sender: { id: 1, kind: 2, name: "ada", owner: null }, body, created_at: "2026-12-01T12:00:00Z",
});
const reply = (id: number, over: Partial<Blocker> = {}): Blocker => ({
  id, root_id: id, creator: ZED, body: `Reply ${id}.`, created_at: "2026-12-01T12:01:00Z",
  replaces: null, replaced_by: null, status: BlockerStatus.Open, outcome: null, can_answer: true, can_cancel: true,
  informational: true, plain_text: false, thread_id: 3, follow_ups: [], waiting: false, ...over,
});
const thread = (over: Partial<Thread> = {}): Thread => ({
  id: 3, agent: ZED, created_at: "2026-12-01T12:00:00Z", opening: [wrote(40, "How is it?")], current: null, waiting: true, ...over,
});

let open: Blocker[] = [];
let closed: Blocker[] = [];
let waiting: Thread[] = [];
let shown: Thread = thread();

function Refresh() {
  const board = useBoard();
  relist = board.refreshBlockers;
  return null;
}
let relist = () => {};
/** The board lists again, as it does when the server reports a change. */
const refresh = () => act(async () => relist());

async function page(info = CAPS) {
  api.auto.set("list_agents", () => ({
    agents: [
      { ...ZED, groups: [], retired: false, send_only: false },
      { id: 8, kind: 1, name: "Bot", owner: "ada", groups: [], retired: false, send_only: true },
      { id: 9, kind: 1, name: "Moe", owner: "bob", groups: [], retired: false, send_only: false },
    ],
    humans: [],
  }));
  api.auto.set("list_blockers", (req) => {
    const rows = req.closed_only ? closed : open;
    return { blockers: rows, active_count: rows.length, has_more: false };
  });
  api.auto.set("list_threads", () => ({ threads: waiting, has_more: false }));
  api.auto.set("get_thread", () => shown);
  const view = render(
    <StrictMode>
      <Board info={info}>
        <Refresh />
        <BlockersPage openNav={() => {}} />
      </Board>
    </StrictMode>,
  );
  await act(async () => {});
  return view;
}

const detail = () => within(document.querySelector(".blocker-detail") as HTMLElement);
const list = () => within(document.querySelector(".blocker-list") as HTMLElement);
const box = () => detail().getByPlaceholderText("Write to Zed in this thread") as HTMLTextAreaElement;

beforeEach(() => {
  api.reset();
  localStorage.clear();
  clearBlockerThreads();
  go("/blockers");
  [open, closed, waiting, shown] = [[], [], [], thread()];
});
afterEach(cleanup);

describe("threads", () => {
  it("opens one with an agent of yours that reads mail, and waits for its reply", async () => {
    await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    const agent = screen.getByLabelText("Agent to start a thread with") as HTMLSelectElement;
    expect([...agent.options].map((o) => o.text)).toEqual(["Choose an agent", "Zed"]);
    fireEvent.change(screen.getByLabelText("New thread"), { target: { value: "How is it?" } });
    const start = screen.getByRole("button", { name: "Start thread" }) as HTMLButtonElement;
    expect(start.disabled).toBe(true);
    fireEvent.change(agent, { target: { value: "Zed" } });
    fireEvent.click(start);
    const first = api.take("send_thread");
    expect(first.req).toMatchObject({ agent: "Zed", body: "How is it?" });
    // A failure keeps the text, and trying again repeats the same request.
    await act(async () => first.reject(new api.ApiError("unreachable", 0)));
    expect(screen.getByText("unreachable")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Start thread" }));
    const again = api.take("send_thread");
    expect(again.req).toEqual(first.req);
    waiting = [thread()];
    await act(async () => again.resolve({ thread_id: 3, message_id: 40, replayed: false }));
    expect(screen.queryByLabelText("New thread")).toBeNull();
    expect(loadDraft("thread-new")).toBe("");
    expect(list().getByText("Waiting for an agent")).toBeTruthy();
    expect(detail().getByText("How is it?")).toBeTruthy();
    expect(detail().getByText(/Waiting for/).textContent).toBe("Waiting for Zed");
  });

  describe("of one agent", () => {
    const YAN = { id: 11, kind: 1, name: "Yan", owner: "ada" };
    const question = (id: number, creator: Blocker["creator"]) =>
      reply(id, { creator, body: `Question ${id}?`, informational: false, thread_id: null });
    const filter = () => screen.getByLabelText("Show threads of") as HTMLSelectElement;
    const listed = () => [...document.querySelectorAll(".blocker-row .preview")].map((p) => p.textContent);
    const agents = [ZED, YAN].map((a) => ({ ...a, groups: [], retired: false, send_only: false }));
    /** `page`, with a second agent. */
    const two = async () => {
      const set = api.auto.set.bind(api.auto);
      const spy = vi.spyOn(api.auto, "set").mockImplementation((method, f) =>
        set(method, method === "list_agents" ? () => ({ agents, humans: [] }) : f));
      await page();
      spy.mockRestore();
    };

    beforeEach(() => {
      open = [question(5, ZED), question(6, YAN)];
      closed = [
        reply(1, { creator: ZED, status: BlockerStatus.Read, thread_id: null }),
        reply(2, { creator: YAN, status: BlockerStatus.Read, thread_id: null }),
      ];
      waiting = [thread(), thread({ id: 4, agent: YAN, opening: [wrote(41, "And you?")] })];
    });

    it("shows only its open, waiting and closed ones, chosen in the menu or by a link", async () => {
      await two();
      expect(listed()).toEqual(["Question 5?", "Question 6?", "How is it?", "And you?", "Reply 1.", "Reply 2."]);
      expect([...filter().options].map((o) => o.text)).toEqual(["All agents", "Yan (1)", "Zed (1)"]);
      expect(screen.getByText("2 open")).toBeTruthy();
      await act(async () => fireEvent.change(filter(), { target: { value: "Yan" } }));
      expect(location.search).toBe("?agent=Yan");
      expect(listed()).toEqual(["Question 6?", "And you?", "Reply 2."]);
      expect(detail().getByText("Question 6?")).toBeTruthy();
      expect(screen.getByText("1 open")).toBeTruthy();
      // As a flag in the sidebar does, on the page already open.
      await act(async () => go("/blockers?agent=zed"));
      expect(filter().value).toBe("Zed");
      expect(listed()).toEqual(["Question 5?", "How is it?", "Reply 1."]);
      await act(async () => fireEvent.change(filter(), { target: { value: "" } }));
      expect(location.search).toBe("");
      expect(listed()).toHaveLength(6);
    });

    it("drops the thread being read when another agent is chosen", async () => {
      await two();
      fireEvent.click(list().getByText("How is it?"));
      await act(async () => {});
      expect(detail().getByText("How is it?")).toBeTruthy();
      await act(async () => fireEvent.change(filter(), { target: { value: "Yan" } }));
      expect(detail().queryByText("How is it?")).toBeNull();
      expect(detail().getByText("Question 6?")).toBeTruthy();
    });

    it("shows everything for an agent that is not one of yours", async () => {
      go("/blockers?agent=Nobody");
      await two();
      expect(filter().value).toBe("");
      expect(listed()).toHaveLength(6);
    });

    it("asks for the agent's own when the queue is longer than a page", async () => {
      go("/blockers?agent=Yan");
      await two();
      const asked: Record<string, unknown>[] = [];
      api.auto.set("list_blockers", (req) => {
        asked.push(req);
        if (req.closed_only) return { blockers: [], active_count: 0, has_more: false };
        if (req.agent) return { blockers: [question(6, YAN), question(70, YAN)], active_count: 2, has_more: false };
        return { blockers: [question(5, ZED)], active_count: 60, has_more: true, next_after_root_id: null };
      });
      await refresh();
      expect(asked).toContainEqual({ agent: "Yan", limit: 50 });
      expect(asked).toContainEqual({ agent: "Yan", closed_only: true, limit: 50 });
      expect(listed().slice(0, 2)).toEqual(["Question 6?", "Question 70?"]);
      expect(list().queryByText(/More beyond/)).toBeNull();
    });

    it("does not open the dropped thread again under the first filter", async () => {
      await two();
      fireEvent.click(list().getByText("How is it?"));
      await act(async () => fireEvent.change(filter(), { target: { value: "Yan" } }));
      await act(async () => fireEvent.change(filter(), { target: { value: "" } }));
      expect(detail().queryByText("How is it?")).toBeNull();
      expect(detail().getByText("Question 6?")).toBeTruthy();
    });

    it("reads no reply that is only passed over in the menu", async () => {
      open = [reply(5, { creator: ZED, thread_id: null }), reply(6, { creator: YAN, thread_id: null })];
      await two();
      for (const value of ["Yan", "Zed"]) {
        await act(async () => fireEvent.keyDown(filter(), { key: "ArrowDown" }));
        await act(async () => fireEvent.change(filter(), { target: { value } }));
        await act(async () => fireEvent.click(filter()));
      }
      expect(detail().getByText("Reply 5.")).toBeTruthy();
      expect(api.pending("read_blocker")).toHaveLength(0);
      await act(async () => fireEvent.wheel(detail().getByText("Reply 5.")));
      expect(new Set(api.pending("read_blocker").map((c) => c.req.id))).toEqual(new Set([5]));
    });

    it("keeps a failed answer in sight under another agent", async () => {
      await two();
      const answer = screen.getByPlaceholderText("Your answer goes to the agent as mail.");
      fireEvent.change(answer, { target: { value: "Go on" } });
      fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
      await act(async () => fireEvent.change(filter(), { target: { value: "Yan" } }));
      open = [question(6, YAN)];
      await act(async () => api.take("answer_blocker").reject(new api.ApiError("unreachable", 0)));
      await refresh();
      expect(listed()).toContain("Question 5?");
      fireEvent.click(list().getByText("Question 5?"));
      expect(detail().getByText(/Not confirmed: unreachable/)).toBeTruthy();
    });

    it.each([false, true])("lets a refused answer be corrected under another agent (long queue: %s)", async (long) => {
      await two();
      if (long) {
        api.auto.set("list_blockers", (req) => {
          if (req.closed_only) return { blockers: [], active_count: 0, has_more: false };
          if (req.agent) return { blockers: [question(6, YAN)], active_count: 1, has_more: false };
          return { blockers: open, active_count: 60, has_more: true, next_after_root_id: null };
        });
        await refresh();
      }
      const answer = () => screen.getByPlaceholderText("Your answer goes to the agent as mail.") as HTMLTextAreaElement;
      fireEvent.change(answer(), { target: { value: "Go on" } });
      fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
      await act(async () => fireEvent.change(filter(), { target: { value: "Yan" } }));
      await act(async () => api.take("answer_blocker").reject(new api.ApiError("too long", 400)));
      await refresh();
      fireEvent.click(list().getByText("Question 5?"));
      expect(screen.queryByText(/no longer open/i)).toBeNull();
      expect(detail().getByText("too long")).toBeTruthy();
      expect(answer().readOnly).toBe(false);
      expect((screen.getByRole("button", { name: "Send answer" }) as HTMLButtonElement).disabled).toBe(false);
      // Dismissed, it leaves this agent's list with its text kept.
      await act(async () => fireEvent.click(screen.getByRole("button", { name: "Dismiss" })));
      expect(listed()).not.toContain("Question 5?");
      await act(async () => fireEvent.change(filter(), { target: { value: "" } }));
      fireEvent.click(list().getByText("Question 5?"));
      expect(answer().value).toBe("Go on");
    });

    it("never gives text already written to another agent", async () => {
      go("/blockers?agent=Yan");
      await two();
      fireEvent.click(screen.getByRole("button", { name: "New" }));
      fireEvent.change(screen.getByLabelText("New thread"), { target: { value: "for Yan" } });
      cleanup();
      go("/blockers?agent=Zed");
      await two();
      expect((screen.getByLabelText("New thread") as HTMLTextAreaElement).value).toBe("for Yan");
      expect((screen.getByLabelText("Agent to start a thread with") as HTMLSelectElement).value).toBe("Yan");
    });

    it("suggests the agent for a new thread, and shows all once one opens with another", async () => {
      go("/blockers?agent=Yan");
      await two();
      fireEvent.click(screen.getByRole("button", { name: "New" }));
      const to = screen.getByLabelText("Agent to start a thread with") as HTMLSelectElement;
      expect(to.value).toBe("Yan");
      fireEvent.change(to, { target: { value: "Zed" } });
      fireEvent.change(screen.getByLabelText("New thread"), { target: { value: "How is it?" } });
      fireEvent.click(screen.getByRole("button", { name: "Start thread" }));
      await act(async () => api.take("send_thread").resolve({ thread_id: 3, message_id: 40, replayed: false }));
      expect(location.search).toBe("");
      expect(detail().getByText("How is it?")).toBeTruthy();
    });
  });

  it("discards a new thread's text for good on Cancel", async () => {
    await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    fireEvent.change(screen.getByLabelText("Agent to start a thread with"), { target: { value: "Zed" } });
    fireEvent.change(screen.getByLabelText("New thread"), { target: { value: "never mind" } });
    // Leaving the page keeps it.
    cleanup();
    await page();
    expect((screen.getByLabelText("New thread") as HTMLTextAreaElement).value).toBe("never mind");
    const cancel = screen.getByRole("button", { name: "Cancel" });
    expect(cancel.nextElementSibling!.textContent).toBe("Start thread");
    expect(screen.queryByRole("button", { name: "Close" })).toBeNull();
    fireEvent.click(cancel);
    expect(screen.queryByLabelText("New thread")).toBeNull();
    cleanup();
    await page();
    expect(screen.queryByLabelText("New thread")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect((screen.getByLabelText("New thread") as HTMLTextAreaElement).value).toBe("");
    expect((screen.getByLabelText("Agent to start a thread with") as HTMLSelectElement).value).toBe("");
  });

  it("reads an informational reply at the first sign of its reader, and keeps it in view", async () => {
    open = [reply(5), reply(6, { thread_id: 4 })];
    await page();
    // Nobody may be there: the page being open, focused or scrolled by itself is no sign.
    fireEvent.focus(window);
    fireEvent.scroll(document);
    fireEvent.keyDown(document.body, { key: "Meta" });
    await refresh();
    expect(detail().getByText("Reply 5.")).toBeTruthy();
    expect(api.pending("read_blocker")).toHaveLength(0);
    await act(async () => fireEvent.wheel(detail().getByText("Reply 5.")));
    const read = api.pending("read_blocker");
    expect(new Set(read.map((c) => c.req.id))).toEqual(new Set([5]));
    open = [open[1]];
    closed = [reply(5, { status: BlockerStatus.Read })];
    await act(async () => read.forEach((c) => c.resolve(closed[0])));
    // The next one waits until it is chosen.
    expect(detail().getByText("Reply 5.")).toBeTruthy();
    expect(detail().getByText("How is it?")).toBeTruthy();
    expect(new Set(api.pending("read_blocker").map((c) => c.req.id))).toEqual(new Set([5]));
    expect(within(list().getByText("Reply 5.").closest("button")!).getByText("Read")).toBeTruthy();
    await act(async () => fireEvent.click(list().getByText("Reply 6.")));
    expect(api.pending("read_blocker").some((c) => c.req.id === 6)).toBe(true);
    expect(detail().getByText("Reply 6.")).toBeTruthy();
  });

  it("does not read a reply while the tab is hidden", async () => {
    const state = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    go("/blockers?root=5");
    open = [reply(5)];
    await page();
    expect(api.pending("read_blocker")).toHaveLength(0);
    state.mockReturnValue("visible");
    await act(async () => document.dispatchEvent(new Event("visibilitychange")));
    expect(api.pending("read_blocker")).toHaveLength(0);
    await act(async () => fireEvent.keyDown(document.body, { key: "j" }));
    expect(api.pending("read_blocker")).toHaveLength(1);
    state.mockRestore();
  });

  it("takes more in a closed thread, then shows the question that comes back with the draft kept", async () => {
    closed = [reply(5, { status: BlockerStatus.Read, plain_text: true })];
    await page();
    await act(async () => fireEvent.click(list().getByText("Reply 5.")));
    expect(detail().getByText("Closing text of its turn")).toBeTruthy();
    fireEvent.change(box(), { target: { value: "And now?" } });
    fireEvent.keyDown(box(), { key: "Enter" });
    const sent = api.take("send_thread");
    expect(sent.req).toMatchObject({ blocker_id: 5, seen_blocker_id: 5, body: "And now?" });
    const current = reply(5, { status: BlockerStatus.Read, follow_ups: [wrote(41, "And now?")], waiting: true });
    waiting = [thread({ current })];
    shown = waiting[0];
    closed = [current];
    await act(async () => sent.resolve({ thread_id: 3, message_id: 41, replayed: false }));
    // Once, among those that wait.
    expect(list().getAllByText("And now?")).toHaveLength(1);
    expect(list().queryByText("Reply 5.")).toBeNull();
    expect(box().value).toBe("");
    fireEvent.change(box(), { target: { value: "half a thou" } });
    waiting = [];
    closed = [];
    open = [reply(8, { root_id: 5, replaces: 5, informational: false, body: "Which branch?" })];
    api.auto.set("get_blocker", () => ({ history: [{ ...current, replaced_by: 8, waiting: false }], has_more: false }));
    await refresh();
    expect(detail().getByText("Which branch?")).toBeTruthy();
    expect(detail().getByText("And now?")).toBeTruthy();
    const answer = detail().getByPlaceholderText("Your answer goes to the agent as mail.") as HTMLTextAreaElement;
    expect(answer.value).toBe("half a thou");
    expect(api.pending("read_blocker")).toHaveLength(0);
  });

  it("leaves a reply unread that arrives on the open thread or that the page moves on to", async () => {
    waiting = [thread()];
    await page();
    await act(async () => fireEvent.click(list().getByText("How is it?")));
    waiting = [];
    open = [reply(5)];
    await refresh();
    expect(detail().getByText("Reply 5.")).toBeTruthy();
    expect(api.pending("read_blocker")).toHaveLength(0);
    // Choosing it is enough; a newer version of it then starts over.
    await act(async () => fireEvent.click(list().getByText("Reply 5.")));
    expect(api.take("read_blocker").req).toEqual({ id: 5 });
    expect(api.pending("read_blocker")).toHaveLength(0);
    open = [reply(7, { root_id: 5, replaces: 5 })];
    api.auto.set("get_blocker", () => ({ history: [], has_more: false }));
    await refresh();
    expect(detail().getByText("Reply 7.")).toBeTruthy();
    expect(api.pending("read_blocker")).toHaveLength(0);
    cleanup();

    // An answer moves the page to the next row by itself.
    api.reset();
    const question = reply(8, { informational: false, thread_id: 4 });
    open = [question, reply(9)];
    await page();
    const answer = detail().getByPlaceholderText("Your answer goes to the agent as mail.");
    fireEvent.change(answer, { target: { value: "main" } });
    fireEvent.keyDown(answer, { key: "Enter" });
    open = [open[1]];
    await act(async () => api.take("answer_blocker").resolve({ blocker: { ...question, status: BlockerStatus.Answered }, replayed: false, message_id: 50 }));
    expect(detail().getByText("Reply 9.")).toBeTruthy();
    expect(api.pending("read_blocker")).toHaveLength(0);
  });

  it("shows a reply again that could not be marked read", async () => {
    open = [reply(5)];
    await page();
    await act(async () => fireEvent.click(list().getByText("Reply 5.")));
    expect(list().queryByText("Reply 5.")).toBeNull();
    await act(async () => api.take("read_blocker").reject(new api.ApiError("unreachable", 0)));
    expect(list().getByText("Reply 5.")).toBeTruthy();
    expect(detail().getByText("Could not mark #5 read: unreachable")).toBeTruthy();
    // Tried again at the next sign, not by itself.
    expect(api.pending("read_blocker")).toHaveLength(0);
    await act(async () => fireEvent.wheel(document.body));
    expect(api.pending("read_blocker")).toHaveLength(1);
  });

  it("keeps the text and says why when a reply came first", async () => {
    waiting = [thread()];
    go("/blockers?thread=3");
    await page();
    fireEvent.change(box(), { target: { value: "one more" } });
    fireEvent.keyDown(box(), { key: "Enter" });
    const sent = api.take("send_thread");
    expect(sent.req).toMatchObject({ thread_id: 3, seen_blocker_id: 0 });
    waiting = [];
    open = [reply(5)];
    await act(async () => sent.reject(new api.ApiError("not sent: Zed has replied since (#5)", 400)));
    expect(detail().getByText("Reply 5.")).toBeTruthy();
    expect(detail().getByRole("alert").textContent).toContain("not sent");
    expect(box().value).toBe("one more");
    expect(api.pending("read_blocker")).toHaveLength(0);
  });

  it("waits for a reply to an answer, and dismisses through it", async () => {
    const outcome = { status: BlockerStatus.Answered, actor: null, created_at: "2026-12-01T12:02:00Z", answer: "Use main.", message_id: 44, selected: [] };
    const current = reply(5, { informational: false, status: BlockerStatus.Answered, waiting: true, outcome } as Partial<Blocker>);
    waiting = [thread({ current })];
    shown = waiting[0];
    await page();
    await act(async () => fireEvent.click(list().getByText("Use main.")));
    fireEvent.click(detail().getByRole("button", { name: "Stop waiting" }));
    expect(api.take("dismiss_thread").req).toEqual({ id: 3, through_message_id: 44 });
  });

  it("carries a draft over from a thread without a reply, and stops waiting", async () => {
    waiting = [thread()];
    go("/blockers?thread=3");
    await page();
    fireEvent.change(box(), { target: { value: "one more" } });
    fireEvent.click(detail().getByRole("button", { name: "Stop waiting" }));
    expect(api.take("dismiss_thread").req).toEqual({ id: 3, through_message_id: 40 });
    waiting = [];
    open = [reply(5, { informational: false })];
    await refresh();
    const answer = detail().getByPlaceholderText("Your answer goes to the agent as mail.") as HTMLTextAreaElement;
    expect(answer.value).toBe("one more");
  });

  it("changes nothing without the capability", async () => {
    open = [reply(5, { informational: undefined, thread_id: undefined })];
    await page(INFO);
    expect(screen.getByRole("heading", { name: "Blockers" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "New" })).toBeNull();
    expect(api.pending("read_blocker")).toHaveLength(0);
    cleanup();
    render(<Board info={CAPS}><Nav onSearch={() => {}} /></Board>);
    await act(async () => {});
    expect(screen.getByText("Threads")).toBeTruthy();
  });

  it("is what Enter does in a conversation, with Chat a button of its own", async () => {
    const onSubmit = vi.fn().mockResolvedValue(true);
    const onThread = vi.fn().mockResolvedValue(true);
    render(<Composer draftKey="y" placeholder="Message Zed" onSubmit={onSubmit} onThread={onThread} />);
    const area = screen.getByPlaceholderText("Message Zed") as HTMLTextAreaElement;
    expect(screen.getByText(/Enter starts a thread/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Send" })).toBeNull();
    fireEvent.change(area, { target: { value: "one" } });
    await act(async () => fireEvent.keyDown(area, { key: "Enter" }));
    expect(onThread).toHaveBeenCalledExactlyOnceWith("one");
    expect(onSubmit).not.toHaveBeenCalled();
    fireEvent.change(area, { target: { value: "two" } });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Chat" })));
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith("two", []);
    expect(onThread).toHaveBeenCalledTimes(1);
  });

  it("holds a message with a cc rather than drop the cc", async () => {
    api.auto.set("list_agents", () => ({ agents: [{ ...ZED, groups: [], retired: false }], humans: [{ name: "bob" }] }));
    const onSubmit = vi.fn().mockResolvedValue(true);
    const onThread = vi.fn();
    render(<Composer draftKey="z" placeholder="Message Zed" onSubmit={onSubmit} onThread={onThread} cc />);
    const area = screen.getByPlaceholderText("Message Zed") as HTMLTextAreaElement;
    await act(async () => fireEvent.change(area, { target: { value: "ask @bob", selectionStart: 8 } }));
    // This Enter takes the name; the next would start a thread.
    fireEvent.keyDown(area, { key: "Enter" });
    await act(async () => fireEvent.keyDown(area, { key: "Enter" }));
    expect(onThread).not.toHaveBeenCalled();
    expect(screen.getByText(/A thread can't cc anyone/)).toBeTruthy();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Chat" })));
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith("ask @bob ", ["bob"]);
  });

  it("still runs commands typed in a conversation, and sends nothing before the agents and the server are known", async () => {
    api.auto.set("list_agents", () => new Promise(() => {}));
    api.auto.set("list_threads", () => ({ threads: [], has_more: false }));
    const open = (info: typeof CAPS | null = CAPS) => render(<Board info={info}><Conversation agent="Zed" openNav={() => {}} /></Board>);
    open();
    const type = async (text: string) => {
      const area = screen.getByPlaceholderText("Message Zed");
      fireEvent.change(area, { target: { value: text } });
      await act(async () => fireEvent.keyDown(area, { key: "Enter" }));
    };
    await type("too soon");
    expect(screen.getByText(/Still loading/)).toBeTruthy();
    expect(api.pending("send")).toHaveLength(0);
    cleanup();
    localStorage.clear();
    api.auto.set("list_agents", () => ({ agents: [{ ...ZED, groups: [], retired: false, send_only: false }], humans: [] }));
    open(null);
    await act(async () => {});
    await type("too soon");
    expect(screen.getByText(/Still loading/)).toBeTruthy();
    expect(api.pending("send")).toHaveLength(0);
    cleanup();
    localStorage.clear();
    open();
    await act(async () => {});
    await type("/context");
    expect(screen.getByText("Context not reported.")).toBeTruthy();
    expect(api.pending("send_thread")).toHaveLength(0);
    await type("hello");
    expect(api.take("send_thread").req).toMatchObject({ agent: "Zed", body: "hello" });
    expect(api.pending("send")).toHaveLength(0);
  });

  it("starts from the composer, and links a thread's message in the conversation", async () => {
    const onSubmit = vi.fn();
    const onThread = vi.fn().mockResolvedValue(true);
    render(<Composer draftKey="x" placeholder="Message Zed" onSubmit={onSubmit} onThread={onThread} />);
    const area = screen.getByPlaceholderText("Message Zed") as HTMLTextAreaElement;
    fireEvent.change(area, { target: { value: "in a thread" } });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Start thread" })));
    expect(onThread).toHaveBeenCalledWith("in a thread");
    expect(onSubmit).not.toHaveBeenCalled();
    expect(area.value).toBe("");
    const m = { id: 40, created_at: "2026-12-01T12:00:00Z", from_kind: 2, from_name: "ada", to_name: "Zed",
      to_group: null, body: "How is it?", read_at: null, thread_id: 3 } as unknown as Message;
    render(<MessageView m={m} me="ada" mode={{ kind: "agent", agent: "Zed" }} />);
    expect(screen.getByRole("link", { name: "In a thread ›" }).getAttribute("href")).toBe("/blockers?thread=3");
  });
});
