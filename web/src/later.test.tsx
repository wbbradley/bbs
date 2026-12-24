import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { LaterDrawer } from "./components/LaterDrawer";
import { LATER_RETRY_MS, LATER_SAVE_MS } from "./components/LaterItem";
import { LaterPage } from "./pages/Later";
import { laterFor } from "./store";
import { Board, INFO } from "./test/setup";
import type { LaterMessage, ServerInfo } from "./types";
import { loadDraft } from "./util";

const WITH_LATER = { ...INFO, capabilities: [...INFO.capabilities, "later-queue.v1"] } as unknown as ServerInfo;

const WITH_EDIT = { ...WITH_LATER, capabilities: [...WITH_LATER.capabilities, "later-edit.v1"] } as unknown as ServerInfo;

const AGENTS: Record<number, string> = { 0: "", 7: "Mateo", 9: "Ana" };

/** A server's queue: list, add, edit, send and delete answered from `saved`. */
function server(saved: LaterMessage[]) {
  let revision = 0;
  let next = 100;
  const sent: string[] = [];
  const edits: string[] = [];
  const drop = (id: unknown) => {
    const i = saved.findIndex((m) => m.id === id);
    if (i < 0) throw new Error(`no saved message ${id}; it was already sent or discarded`);
    return saved.splice(i, 1)[0];
  };
  api.auto.set("list_later", () => ({ messages: [...saved], revision }));
  api.auto.set("add_later", (req) => {
    const m: LaterMessage = {
      id: next++,
      agent_id: req.agent_id as number,
      agent: AGENTS[req.agent_id as number],
      retired: false,
      body: req.body as string,
      created_at: "2026-12-11T12:00:00Z",
    };
    saved.push(m);
    return { message: m, revision: ++revision };
  });
  api.auto.set("update_later", (req) => {
    edits.push(req.body as string);
    const i = saved.findIndex((m) => m.id === req.id);
    if (i < 0) throw new Error(`no saved message ${req.id}; it was already sent or discarded`);
    saved[i] = { ...saved[i], body: req.body as string };
    return { message: saved[i], revision: ++revision };
  });
  api.auto.set("move_later", (req) => {
    const i = saved.findIndex((m) => m.id === req.id);
    if (i < 0) throw new Error(`no saved message ${req.id}; it was already sent or discarded`);
    const agent = AGENTS[req.agent_id as number];
    saved[i] = { ...saved[i], agent_id: req.agent_id as number, agent, retired: false };
    return { message: saved[i], revision: ++revision };
  });
  api.auto.set("send_later", (req) => {
    sent.push(drop(req.id).body);
    return { sent: { to: "Mateo", id: 1 }, revision: ++revision };
  });
  api.auto.set("delete_later", (req) => {
    drop(req.id);
    return { revision: ++revision };
  });
  return { saved, sent, edits };
}

const message = (id: number, body: string, agent_id = 7): LaterMessage => ({
  id,
  agent_id,
  agent: "Mateo",
  retired: false,
  body,
  created_at: "2026-12-11T11:00:00Z",
});

function drawer() {
  render(
    <Board info={WITH_LATER}>
      <LaterDrawer agentId={7} agent="Mateo" onClose={() => {}} />
    </Board>,
  );
}

beforeEach(() => {
  api.reset();
  localStorage.clear();
});
afterEach(cleanup);

/** Let the answered calls, all already settled, land on the page. */
const settle = () => act(async () => {});

describe("later queue", () => {
  it("lists only this agent's saved messages, and saves a new one", async () => {
    const s = server([message(1, "after the release"), message(2, "for someone else", 9)]);
    drawer();
    await settle();
    expect(screen.getByText("after the release")).toBeTruthy();
    expect(screen.queryByText("for someone else")).toBeNull();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "then the docs" } });
    expect(loadDraft("later:7")).toBe("then the docs");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    expect(screen.getByText("then the docs")).toBeTruthy();
    expect(s.saved.map((m) => m.body)).toEqual(["after the release", "for someone else", "then the docs"]);
    expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("");
    expect(loadDraft("later:7")).toBe("");
  });

  it("sends a message as a DM and removes it; delete discards one", async () => {
    const s = server([message(1, "send me"), message(2, "drop me")]);
    drawer();
    await settle();
    expect(screen.getByText("send me")).toBeTruthy();
    fireEvent.click(screen.getAllByText("Send")[0]);
    await settle();
    expect(screen.queryByText("send me")).toBeNull();
    expect(s.sent).toEqual(["send me"]);
    fireEvent.click(screen.getByText("Delete"));
    await settle();
    expect(screen.queryByText("drop me")).toBeNull();
    expect(s.sent).toEqual(["send me"]);
    expect(s.saved).toEqual([]);
  });

  it("shows why a send failed, and lists again so a message sent elsewhere goes", async () => {
    const s = server([message(1, "sent in another tab")]);
    drawer();
    await settle();
    expect(screen.getByText("sent in another tab")).toBeTruthy();
    // Another tab sends it first.
    s.saved.splice(0, 1);
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(screen.getByText(/already sent or discarded/)).toBeTruthy();
    expect(screen.queryByText("sent in another tab")).toBeNull();
  });

  it("sends once on a double click", async () => {
    server([message(1, "only once")]);
    api.auto.delete("send_later");
    drawer();
    await settle();
    expect(screen.getByText("only once")).toBeTruthy();
    const send = screen.getByText("Send");
    fireEvent.click(send);
    fireEvent.click(send);
    expect(api.pending("send_later")).toHaveLength(1);
    await act(async () => api.take("send_later").resolve({ sent: { to: "Mateo", id: 1 }, revision: 1 }));
  });

  it("never offers Send for a retired agent's message", async () => {
    server([{ ...message(1, "too late"), retired: true }]);
    drawer();
    await settle();
    expect(screen.getByText("too late")).toBeTruthy();
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByText("Delete") as HTMLButtonElement).disabled).toBe(false);
  });

  it("lists again when the summary's later revision grows", async () => {
    const s = server([]);
    drawer();
    await settle();
    expect(screen.getByText(/Nothing saved/)).toBeTruthy();
    s.saved.push(message(5, "saved in another browser"));
    api.auto.set("list_later", () => ({ messages: [...s.saved], revision: 3 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 3 }));
    expect(screen.getByText("saved in another browser")).toBeTruthy();
  });

  it("counts an agent's saved messages", () => {
    const later = [message(1, "a"), message(2, "b"), message(3, "c", 9)];
    expect(laterFor(later, 7)).toBe(2);
    expect(laterFor(later, null)).toBe(0);
    expect(laterFor(null, 7)).toBe(0);
  });
});

describe("editing saved messages", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  const page = async () => {
    const view = render(
      <Board info={WITH_EDIT}>
        <LaterPage openNav={() => {}} />
      </Board>,
    );
    await settle();
    return view;
  };
  const box = (text: string) => screen.getByDisplayValue(text) as HTMLTextAreaElement;
  const type = (from: string, to: string) => fireEvent.change(box(from), { target: { value: to } });
  const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

  it("lists every agent's messages, each naming its agent", async () => {
    server([message(1, "for Mateo"), { ...message(2, "for Ana", 9), agent: "Ana" }]);
    await page();
    expect(box("for Mateo").closest("li")!.textContent).toContain("to Mateo");
    expect(box("for Ana").closest("li")!.textContent).toContain("to Ana");
    expect((screen.getByText("Ana") as HTMLAnchorElement).getAttribute("href")).toBe("/agents/Ana");
    expect(screen.getAllByText("Send")).toHaveLength(2);
    expect(screen.getAllByText("Delete")).toHaveLength(2);
  });

  it("stores an edit once, when typing pauses", async () => {
    const s = server([message(1, "a")]);
    await page();
    type("a", "ab");
    await pass(LATER_SAVE_MS - 1);
    type("ab", "abc");
    await pass(LATER_SAVE_MS - 1);
    expect(s.saved[0].body).toBe("a");
    expect(screen.getByText("saving…")).toBeTruthy();
    await pass(1);
    expect(s.saved[0].body).toBe("abc");
    expect(s.edits).toEqual(["abc"]);
    expect(screen.getByText("changes saved")).toBeTruthy();
    expect(loadDraft("later-edit:1")).toBe("");
  });

  it("sends the text as shown, storing it first", async () => {
    const s = server([message(1, "old")]);
    await page();
    type("old", "new");
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(s.sent).toEqual(["new"]);
    expect(s.saved).toEqual([]);
  });

  it("does not send when the edit could not be stored, and tries again", async () => {
    const s = server([message(1, "old")]);
    const update = api.auto.get("update_later")!;
    api.auto.set("update_later", () => {
      throw new Error("unreachable");
    });
    await page();
    type("old", "new");
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(s.sent).toEqual([]);
    expect(box("new")).toBeTruthy();
    expect(screen.getByText(/not saved \(unreachable\)/)).toBeTruthy();
    api.auto.set("update_later", update);
    await pass(LATER_RETRY_MS);
    expect(s.saved[0].body).toBe("new");
    expect(screen.getByText("changes saved")).toBeTruthy();
  });

  it("never stores or sends empty text", async () => {
    const s = server([message(1, "old")]);
    await page();
    type("old", "");
    await pass(LATER_SAVE_MS);
    expect(s.saved[0].body).toBe("old");
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByText("Delete") as HTMLButtonElement).disabled).toBe(false);
  });

  it("deletes an item with an unsaved edit without storing it", async () => {
    const s = server([message(1, "old")]);
    await page();
    type("old", "new");
    fireEvent.click(screen.getByText("Delete"));
    await settle();
    await pass(LATER_RETRY_MS);
    expect(s.saved).toEqual([]);
    expect(s.edits).toEqual([]);
  });

  it("stores a waiting edit on the way out, and keeps one that fails for next time", async () => {
    const s = server([message(1, "old")]);
    const first = await page();
    type("old", "newer");
    first.unmount();
    await settle();
    expect(s.saved[0].body).toBe("newer");
    const update = api.auto.get("update_later")!;
    api.auto.set("update_later", () => {
      throw new Error("unreachable");
    });
    const second = await page();
    type("newer", "newest");
    second.unmount();
    await settle();
    expect(s.saved[0].body).toBe("newer");
    api.auto.set("update_later", update);
    await page();
    expect(box("newest")).toBeTruthy();
    expect(s.saved[0].body).toBe("newest");
  });

  it("follows a change from elsewhere, but not over an edit here", async () => {
    const s = server([message(1, "one"), message(2, "two")]);
    await page();
    type("two", "two, edited here");
    s.saved[0] = { ...s.saved[0], body: "one, from elsewhere" };
    s.saved[1] = { ...s.saved[1], body: "two, from elsewhere" };
    api.auto.set("list_later", () => ({ messages: [...s.saved], revision: 5 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 5 }));
    expect(box("one, from elsewhere")).toBeTruthy();
    expect(box("two, edited here")).toBeTruthy();
    await pass(LATER_SAVE_MS);
    expect(s.saved[1].body).toBe("two, edited here");
  });

  it("does not bring back old text from a list read before the edit", async () => {
    const s = server([message(1, "old")]);
    await page();
    const list = api.auto.get("list_later")!;
    api.auto.delete("list_later");
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 1 }));
    const stale = api.take("list_later");
    api.auto.set("list_later", list);
    type("old", "new");
    await pass(LATER_SAVE_MS);
    await act(async () => stale.resolve({ messages: [message(1, "old")], revision: 0 }));
    expect(box("new")).toBeTruthy();
    expect(s.saved[0].body).toBe("new");
  });

  it("shows a retired agent's message as plain text", async () => {
    server([{ ...message(1, "too late"), retired: true }]);
    await page();
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.getByText("(retired)")).toBeTruthy();
  });

  it("stops saving when the agent retires, and keeps the edit in view", async () => {
    const s = server([message(1, "old")]);
    await page();
    let tries = 0;
    api.auto.set("update_later", () => {
      tries++;
      s.saved[0] = { ...s.saved[0], retired: true };
      throw new Error("Mateo retired; discard the message instead");
    });
    type("old", "new");
    await pass(LATER_SAVE_MS);
    await pass(12 * LATER_RETRY_MS);
    expect(tries).toBe(1);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.getByText("new")).toBeTruthy();
    expect(screen.getByText("not saved: Mateo retired")).toBeTruthy();
  });

  it("keeps each message's own save error, until its text is stored", async () => {
    const s = server([message(1, "one"), message(2, "two")]);
    const update = api.auto.get("update_later")!;
    api.auto.set("update_later", (req) => {
      if (req.id === 1) throw new Error("unreachable");
      return update(req);
    });
    await page();
    type("one", "one!");
    await pass(LATER_SAVE_MS);
    type("two", "two!");
    await pass(LATER_SAVE_MS);
    expect(s.saved[1].body).toBe("two!");
    expect(screen.getAllByText(/unreachable/)).toHaveLength(1);
    type("one!", "one");
    expect(screen.queryByText(/unreachable/)).toBeNull();
  });

  it("lists again for as long as edits are stored during the listing", async () => {
    const s = server([message(1, "one")]);
    await page();
    const list = api.auto.get("list_later")!;
    api.auto.delete("list_later");
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 1 }));
    let text = "one";
    for (const next of ["two", "three"]) {
      const slow = api.take("list_later");
      const answer = list({});
      type(text, next);
      await pass(LATER_SAVE_MS);
      await act(async () => slow.resolve(answer));
      expect(box(next)).toBeTruthy();
      text = next;
    }
    await act(async () => api.take("list_later").resolve(list({})));
    expect(box("three")).toBeTruthy();
    expect(s.saved[0].body).toBe("three");
    expect(api.pending("list_later")).toHaveLength(0);
  });

  it("takes another browser's newer text over the reply to an older save", async () => {
    const s = server([message(1, "old")]);
    await page();
    api.auto.delete("update_later");
    type("old", "mine");
    await pass(LATER_SAVE_MS);
    const reply = api.take("update_later");
    s.saved[0] = { ...s.saved[0], body: "theirs" };
    api.auto.set("list_later", () => ({ messages: [...s.saved], revision: 2 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 2 }));
    await act(async () => reply.resolve({ message: message(1, "mine"), revision: 1 }));
    expect(box("theirs")).toBeTruthy();
  });

  it("shows an edit whose message was sent elsewhere, until dismissed", async () => {
    const s = server([message(1, "old")]);
    await page();
    type("old", "my edit");
    s.saved.splice(0, 1);
    api.auto.set("list_later", () => ({ messages: [], revision: 1 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 1 }));
    expect(screen.getByText("my edit")).toBeTruthy();
    expect(screen.getByText(/sent or deleted elsewhere/)).toBeTruthy();
    fireEvent.click(screen.getByText("Dismiss"));
    expect(screen.queryByText("my edit")).toBeNull();
    expect(loadDraft("later-edit:1")).toBe("");
  });

  it("keeps both edits when the replies to two saves cross", async () => {
    server([message(1, "a"), message(2, "b")]);
    await page();
    api.auto.delete("update_later");
    api.auto.delete("list_later");
    type("a", "a2");
    type("b", "b2");
    await pass(LATER_SAVE_MS);
    const [a, b] = [api.take("update_later"), api.take("update_later")];
    await act(async () => b.resolve({ message: message(2, "b2"), revision: 2 }));
    await act(async () => a.resolve({ message: message(1, "a2"), revision: 1 }));
    expect(box("a2")).toBeTruthy();
    expect(box("b2")).toBeTruthy();
    expect(screen.getAllByText("changes saved")).toHaveLength(2);
  });

  it("takes another browser's text even when it is the old text again", async () => {
    server([message(1, "old")]);
    await page();
    api.auto.delete("update_later");
    type("old", "mine");
    await pass(LATER_SAVE_MS);
    const reply = api.take("update_later");
    api.auto.set("list_later", () => ({ messages: [message(1, "old")], revision: 2 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 2 }));
    await act(async () => reply.resolve({ message: message(1, "mine"), revision: 1 }));
    expect(box("old")).toBeTruthy();
  });

  it("shows a kept edit whose message changed elsewhere, beside the newer text", async () => {
    const s = server([message(1, "old")]);
    const update = api.auto.get("update_later")!;
    api.auto.set("update_later", () => {
      throw new Error("unreachable");
    });
    const first = await page();
    type("old", "my edit");
    first.unmount();
    await settle();
    s.saved[0] = { ...s.saved[0], body: "theirs" };
    api.auto.set("update_later", update);
    await page();
    expect(box("theirs")).toBeTruthy();
    expect(screen.getByText("my edit")).toBeTruthy();
    expect(screen.getByText(/was changed elsewhere/)).toBeTruthy();
    // It stays while the message is edited, until dismissed.
    type("theirs", "theirs, and mine");
    await pass(LATER_SAVE_MS);
    expect(s.saved[0].body).toBe("theirs, and mine");
    expect(screen.getByText("my edit")).toBeTruthy();
    fireEvent.click(screen.getByText("Dismiss"));
    expect(screen.queryByText("my edit")).toBeNull();
    expect(loadDraft("later-lost:1")).toBe("");
  });
});

describe("changing the agent", () => {
  const WITH_MOVE = { ...WITH_EDIT, capabilities: [...WITH_EDIT.capabilities, "later-move.v1"] } as unknown as ServerInfo;
  const live = (id: number, name: string, owner: string, more = {}) => ({ id, name, owner, retired: false, groups: [], ...more });

  const page = async (capabilities = WITH_MOVE.capabilities) => {
    api.auto.set("list_agents", () => ({
      agents: [
        live(9, "Ana", "bob"),
        live(7, "Mateo", "ada"),
        live(8, "Bot", "ada", { send_only: true }),
      ],
      humans: [],
    }));
    render(
      <Board info={{ ...WITH_MOVE, capabilities }}>
        <LaterPage openNav={() => {}} />
      </Board>,
    );
    await settle();
  };
  const menu = () => screen.getByLabelText("Agent this message is for") as HTMLSelectElement;
  const pick = (id: number) => fireEvent.change(menu(), { target: { value: String(id) } });
  const names = () => [...menu().options].map((o) => o.text);

  it("moves a message to the agent picked, storing a waiting edit, and sends it there", async () => {
    const s = server([message(1, "hello")]);
    const requests: unknown[] = [];
    const send = api.auto.get("send_later")!;
    api.auto.set("send_later", (req) => {
      requests.push(req);
      return send(req);
    });
    await page();
    // Your own agents first, and none that never reads its mail.
    expect(names()).toEqual(["Mateo", "Ana"]);
    expect(menu().value).toBe("7");
    fireEvent.change(screen.getByDisplayValue("hello"), { target: { value: "hello Ana" } });
    pick(9);
    await settle();
    expect(menu().value).toBe("9");
    expect(s.saved[0]).toMatchObject({ agent_id: 9, body: "hello Ana" });
    expect(screen.getByText("open").getAttribute("href")).toBe("/agents/Ana");
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(requests).toEqual([{ id: 1, agent_id: 9 }]);
  });

  it("starts a thread with your own agent, storing a waiting edit first", async () => {
    const s = server([message(1, "hello"), { ...message(2, "hi", 9), agent: "Ana" }]);
    const requests: unknown[] = [];
    const send = api.auto.get("send_later")!;
    api.auto.set("send_later", (req) => {
      requests.push(req);
      return send(req);
    });
    await page([...WITH_MOVE.capabilities, "threads.v1", "later-thread.v1"]);
    // Ana is bob's: only its owner has threads with an agent.
    const start = screen.getByRole("button", { name: "Start thread" });
    expect(start.closest(".later-item")!.querySelector("textarea")!.value).toBe("hello");
    fireEvent.change(screen.getByDisplayValue("hello"), { target: { value: "hello there" } });
    fireEvent.click(start);
    await settle();
    expect(requests).toEqual([{ id: 1, agent_id: 7, thread: true }]);
    expect(s.sent).toEqual(["hello there"]);
    expect(screen.queryByDisplayValue("hello there")).toBeNull();
  });

  it("makes a thread the main way to send, except to others' agents", async () => {
    server([message(1, "mine"), { ...message(2, "theirs", 9), agent: "Ana" }, { ...message(3, "nobody's", 0), agent: "" }]);
    await page([...WITH_MOVE.capabilities, "threads.v1", "later-thread.v1", "later-unassigned.v1"]);
    const buttons = (text: string) =>
      [...screen.getByDisplayValue(text).closest(".later-item")!.querySelectorAll<HTMLButtonElement>(".later-meta button")]
        .map((b) => `${b.textContent}${b.className.includes("primary") ? "*" : ""}${b.disabled ? " off" : ""}`);
    expect(buttons("mine")).toEqual(["Chat", "Start thread*", "Delete"]);
    expect(buttons("theirs")).toEqual(["Send*", "Delete"]);
    expect(buttons("nobody's")).toEqual(["Chat off", "Start thread* off", "Delete"]);
  });

  it("offers no thread where the server would send to the chat instead", async () => {
    server([message(1, "hello")]);
    await page([...WITH_MOVE.capabilities, "threads.v1"]);
    expect(screen.getByRole("button", { name: "Send" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start thread" })).toBeNull();
  });

  it("can't be sent while the change is on its way, and keeps the agent if it fails", async () => {
    const s = server([message(1, "hello")]);
    await page();
    api.auto.delete("move_later");
    pick(9);
    await settle();
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(s.sent).toEqual([]);
    await act(async () => api.take("move_later").reject(new Error("you already have 50 messages")));
    expect(menu().value).toBe("7");
    expect(menu().disabled).toBe(false);
    expect(screen.getByText(/already have 50/)).toBeTruthy();
  });

  it("moves to the last agent picked, keeping the focus, when picks outrun the server", async () => {
    const s = server([message(1, "hello")]);
    const answer = api.auto.get("move_later")!;
    await page();
    api.auto.delete("move_later");
    menu().focus();
    pick(9);
    await settle();
    expect(menu().value).toBe("9");
    expect(document.activeElement).toBe(menu());
    pick(7);
    pick(9);
    pick(7);
    await settle();
    expect(menu().value).toBe("7");
    api.auto.set("move_later", answer);
    // The first pick fails, but it is no longer the one wanted.
    await act(async () => api.take("move_later").reject(new Error("you already have 50 messages")));
    expect(menu().value).toBe("7");
    expect(s.saved[0].agent_id).toBe(7);
    expect(screen.queryByText(/already have 50/)).toBeNull();
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(false);
    expect(document.activeElement).toBe(menu());
  });

  it("moves a retired agent's message, which can then be edited and sent", async () => {
    server([{ ...message(1, "orphan", 5), agent: "Old", retired: true }]);
    await page();
    expect(names()).toEqual(["Old (retired)", "Mateo", "Ana"]);
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(true);
    pick(7);
    await settle();
    expect(names()).toEqual(["Mateo", "Ana"]);
    // Fitted to its text, though the row was plain text before.
    expect(screen.getByDisplayValue("orphan").style.height).not.toBe("");
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(false);
  });
});

describe("new messages on the Later page", () => {
  const WITH_NEW = {
    ...WITH_EDIT,
    capabilities: [...WITH_EDIT.capabilities, "later-move.v1", "later-unassigned.v1"],
  } as unknown as ServerInfo;
  const page = async () => {
    api.auto.set("list_agents", () => ({
      agents: [{ id: 7, name: "Mateo", owner: "ada", retired: false, groups: [] }],
      humans: [],
    }));
    const view = render(
      <Board info={WITH_NEW}>
        <LaterPage openNav={() => {}} />
      </Board>,
    );
    await settle();
    return view;
  };
  const menus = () => screen.getAllByLabelText("Agent this message is for") as HTMLSelectElement[];
  const write = (text: string) => fireEvent.change(screen.getByLabelText("New message"), { target: { value: text } });
  const sendButton = () => screen.getByText("Send") as HTMLButtonElement;

  it("saves an unassigned message, which can be sent once it has an agent", async () => {
    const s = server([]);
    await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect([...menus()[0].options].map((o) => o.text)).toEqual(["Unassigned", "Mateo"]);
    expect(menus()[0].value).toBe("0");
    write("for whom?");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    expect(s.saved).toMatchObject([{ agent_id: 0, body: "for whom?" }]);
    // The form closes, and nothing is left to save again.
    expect(screen.queryByLabelText("New message")).toBeNull();
    expect(loadDraft("later-new")).toBe("");
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "New" }));
    expect(sendButton().disabled).toBe(true);
    expect(screen.queryByText("open")).toBeNull();
    fireEvent.change(menus()[0], { target: { value: "7" } });
    await settle();
    expect(sendButton().disabled).toBe(false);
    fireEvent.change(menus()[0], { target: { value: "0" } });
    await settle();
    expect(s.saved[0].agent_id).toBe(0);
    expect(sendButton().disabled).toBe(true);
  });

  it("saves for the agent picked, and keeps the text when that fails", async () => {
    const s = server([]);
    const add = api.auto.get("add_later")!;
    api.auto.set("add_later", () => {
      throw new Error("unreachable");
    });
    await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    fireEvent.change(menus()[0], { target: { value: "7" } });
    write("hello");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    expect(screen.getByText("unreachable")).toBeTruthy();
    expect((screen.getByLabelText("New message") as HTMLTextAreaElement).value).toBe("hello");
    expect(menus()[0].value).toBe("7");
    api.auto.set("add_later", add);
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    expect(s.saved).toMatchObject([{ agent_id: 7, body: "hello" }]);
  });

  it("can't be closed during a save, and keeps text written on the page opened anew", async () => {
    server([]);
    const first = await page();
    api.auto.delete("add_later");
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    write("one");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    const close = screen.getByText("Close") as HTMLButtonElement;
    expect(close.disabled).toBe(true);
    const reply = api.take("add_later");
    first.unmount();
    await page();
    write("one, and two");
    await act(async () => reply.resolve({ message: message(1, "one", 0), revision: 1 }));
    expect((screen.getByLabelText("New message") as HTMLTextAreaElement).value).toBe("one, and two");
    expect(loadDraft("later-new")).toBe("one, and two");
  });

  it("shows the agent picked before any text was written, then and later", async () => {
    server([]);
    const first = await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    fireEvent.change(menus()[0], { target: { value: "7" } });
    fireEvent.click(screen.getByText("Close"));
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect(menus()[0].value).toBe("7");
    write("hi");
    first.unmount();
    await page();
    expect(menus()[0].value).toBe("7");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    // The next message starts unassigned.
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect(menus()[0].value).toBe("0");
  });

  it("shows text left unsaved when the page is opened again", async () => {
    server([]);
    const first = await page();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    fireEvent.change(menus()[0], { target: { value: "7" } });
    write("half a thought");
    first.unmount();
    await page();
    expect(menus()[0].value).toBe("7");
    expect((screen.getByLabelText("New message") as HTMLTextAreaElement).value).toBe("half a thought");
    fireEvent.click(screen.getByText("Close"));
    expect(screen.queryByLabelText("New message")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect((screen.getByLabelText("New message") as HTMLTextAreaElement).value).toBe("half a thought");
  });
});
