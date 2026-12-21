// D138: `@` completion fills cc explicitly, remote names are checked in
// their installation's directory before anything is sent, cc shows where
// recipients show, and reply-all goes through the server's plan.
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { Composer } from "./components/Composer";
import { options, people } from "./components/CcPicker";
import { MessageView } from "./components/MessageView";
import { BlockersPage } from "./pages/Blockers";
import { Board, INFO } from "./test/setup";
import type { Agent, Blocker, Message, ServerInfo } from "./types";
import { setDraftOwner } from "./util";

const CC: ServerInfo = { ...INFO, capabilities: [...INFO.capabilities, "cc.v1"] } as ServerInfo;
const flush = () => act(async () => {});

const agent = (name: string, owner: string, extra = {}) => ({ name, owner, retired: false, ...extra }) as unknown as Agent;
const LISTED = {
  agents: [agent("Sherlock", "will"), agent("Gone", "will", { retired: true })],
  humans: [{ name: "shirin", active_at: "" }],
};

beforeEach(() => {
  api.reset();
  localStorage.clear();
  setDraftOwner("ada");
});
afterEach(cleanup);

function composer() {
  const submit = vi.fn(async (_text: string, _cc: string[]) => true);
  render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={submit} cc />);
  return { submit, box: screen.getByPlaceholderText("reply") as HTMLTextAreaElement };
}

const type = (box: HTMLTextAreaElement, value: string) => fireEvent.change(box, { target: { value, selectionStart: value.length } });
const offered = () => within(screen.getByRole("listbox", { name: "Cc someone" }));

describe("the cc picker", () => {
  it("offers this BBS's humans and live agents, never groups, and a name elsewhere to look up", () => {
    const all = people(LISTED.humans, LISTED.agents);
    expect(all.map((p) => p.address)).toEqual(["shirin", "Sherlock@will"]);
    expect(options(all, "sh").map((o) => ("person" in o ? o.person.address : "remote"))).toEqual(["shirin", "Sherlock@will"]);
    expect(options(all, "bob@work")).toEqual([{ remote: { alias: "bob", namespace: "work" } }]);
    // A local agent written with its owner is not looked up elsewhere.
    expect(options(all, "sherlock@will").map((o) => "person" in o)).toEqual([true]);
  });

  it("fills cc from a pick after @", async () => {
    api.auto.set("list_agents", () => LISTED);
    const { submit, box } = composer();
    type(box, "see @sher");
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "Sherlock" }));
    expect(box.value).toBe("see @Sherlock ");
    expect(screen.getByLabelText("Cc").textContent).toContain("Sherlock@will");
    fireEvent.keyDown(box, { key: "Enter" });
    await flush();
    expect(submit).toHaveBeenCalledExactlyOnceWith("see @Sherlock ", ["Sherlock@will"]);
    expect(screen.queryByLabelText("Cc")).toBeNull();
  });

  it("checks a remote name in its directory before sending", async () => {
    api.auto.set("list_agents", () => LISTED);
    const { submit, box } = composer();
    type(box, "hi @bob@work");
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "bob@work" }));
    const ask = api.take("remote_directory");
    expect(ask.req).toEqual({ namespace: "work", alias: "bob" });
    // Sending waits for the check under way, without asking again.
    fireEvent.keyDown(box, { key: "Enter" });
    await flush();
    expect(submit).not.toHaveBeenCalled();
    expect(api.pending("remote_directory")).toHaveLength(0);
    await act(async () => ask.resolve({ entities: [{ namespace: "work", entity_id: "b-17", kind: "human", lifecycle: "active" }] }));
    await flush();
    expect(submit).toHaveBeenCalledExactlyOnceWith("hi @bob@work ", ["id:b-17@work"]);
  });

  it("refuses a group, and holds the send when a name could not be checked until retried or removed", async () => {
    api.auto.set("list_agents", () => LISTED);
    const { submit, box } = composer();
    type(box, "hi @ops@hub");
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "ops@hub" }));
    type(box, "hi @ops@hub and @bob@work");
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "bob@work" }));
    fireEvent.keyDown(box, { key: "Enter" });
    await flush();
    const asks = [api.take("remote_directory"), api.take("remote_directory")];
    expect(asks.map((c) => c.req)).toEqual([
      { namespace: "hub", alias: "ops" },
      { namespace: "work", alias: "bob" },
    ]);
    await act(async () => {
      asks[0].resolve({ entities: [{ namespace: "hub", entity_id: "ops", kind: "group", lifecycle: "active" }] });
      asks[1].reject(new api.ApiError("the relay is unavailable", 503));
    });
    await flush();
    expect(submit).not.toHaveBeenCalled();
    expect(screen.getByText(/cc_group: ops@hub is a group/)).toBeTruthy();
    expect(screen.getByText(/Could not check that name, bob@work: the relay is unavailable\. Nothing was sent/)).toBeTruthy();
    expect(box.value).toBe("hi @ops@hub and @bob@work ");

    fireEvent.click(screen.getByRole("button", { name: "Remove ops@hub" }));
    fireEvent.click(screen.getByRole("button", { name: "Retry bob@work" }));
    await act(async () =>
      api.take("remote_directory").resolve({ entities: [{ namespace: "work", entity_id: "b-17", kind: "agent", lifecycle: "active" }] }),
    );
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await flush();
    expect(api.pending("remote_directory")).toHaveLength(0);
    expect(submit).toHaveBeenCalledExactlyOnceWith("hi @ops@hub and @bob@work ", ["id:b-17@work"]);
  });

  it("never reads names out of the text: only a pick is a cc", async () => {
    api.auto.set("list_agents", () => LISTED);
    const { submit, box } = composer();
    type(box, "I talked to @bob@acme about @types/node@18");
    box.selectionStart = 0;
    fireEvent.keyDown(box, { key: "Escape" });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await flush();
    expect(api.pending("remote_directory")).toHaveLength(0);
    expect(submit).toHaveBeenCalledExactlyOnceWith("I talked to @bob@acme about @types/node@18", []);
  });

  it("takes the list's entry on Enter rather than sending, and closes it on Escape", async () => {
    api.auto.set("list_agents", () => LISTED);
    const { submit, box } = composer();
    type(box, "see @sh");
    await flush();
    fireEvent.keyDown(box, { key: "ArrowDown" });
    fireEvent.keyDown(box, { key: "Enter" });
    expect(submit).not.toHaveBeenCalled();
    expect(box.value).toBe("see @Sherlock ");
    type(box, "see @Sherlock @sh");
    await flush();
    fireEvent.keyDown(box, { key: "Escape" });
    expect(screen.queryByRole("listbox")).toBeNull();
    fireEvent.keyDown(box, { key: "Enter" });
    await flush();
    expect(submit).toHaveBeenCalledExactlyOnceWith("see @Sherlock @sh", ["Sherlock@will"]);
  });
});

describe("a blocker answer", () => {
  it("carries the cc picked in it", async () => {
    api.auto.set("list_agents", () => LISTED);
    const b: Blocker = {
      id: 1,
      creator: { kind: 2, id: 101, name: "Zed", owner: "ada" },
      body: "deploy?",
      created_at: "2026-10-26T12:00:00Z",
      root_id: 1,
      replaces: null,
      replaced_by: null,
      status: 1,
      outcome: null,
      can_answer: true,
      can_cancel: true,
    } as unknown as Blocker;
    api.auto.set("list_blockers", () => ({ blockers: [b], active_count: 1, has_more: false }));
    render(
      <Board info={CC}>
        <BlockersPage openNav={() => {}} />
      </Board>,
    );
    await flush();
    const box = screen.getByPlaceholderText("Your answer goes to the agent as mail.") as HTMLTextAreaElement;
    type(box, "yes, @shi");
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "shirin" }));
    fireEvent.click(screen.getByText("Send answer"));
    await flush();
    const answer = api.take("answer_blocker");
    expect(answer.req).toMatchObject({ id: 1, answer: "yes, @shirin ", cc: ["shirin"] });
  });
});

const mail = (extra: Partial<Message>): Message => ({
  id: 5,
  created_at: "2026-10-26T12:00:00Z",
  from_kind: 3,
  from_name: "id:bob@work",
  to_group: null,
  to_name: "ada",
  read_at: null,
  body: "the plan",
  from_owner: null,
  reader_owner: null,
  to_owner: null,
  control: null,
  timer_id: null,
  auto_reply: null,
  ...extra,
});

describe("a message with cc", () => {
  it("shows its cc, and a thread it only claims as unverified", () => {
    render(
      <>
        <MessageView m={mail({ cc: ["Sherlock", "id:carol@work"], thread_group: "id:ops@hub", thread_root: "hub:r1" })} me="ada" mode={{ kind: "feed" }} />
        <MessageView
          m={mail({ id: 6, from_name: "id:ops@hub", original_from: "id:bob@work", thread_group: "id:ops@hub", thread_root: "hub:r1" })}
          me="ada"
          mode={{ kind: "feed" }}
        />
      </>,
    );
    const head = document.querySelector("#msg-5 .msg-head")!.textContent;
    expect(head).toContain("ada cc Sherlock, id:carol@work");
    expect(document.querySelector("#msg-5")!.textContent).toContain("Claims thread hub:r1 of ops@hub (unverified)");
    expect(document.querySelector("#msg-6")!.textContent).toContain("In thread hub:r1 of ops@hub");
    expect(document.querySelector("#msg-6")!.textContent).not.toContain("unverified");
    // Without a board there is no reply-all.
    expect(screen.queryByText("Reply all")).toBeNull();
  });

  it("replies to all as a thread follow-up, as the server plans it", async () => {
    render(
      <Board info={CC}>
        <MessageView m={mail({ cc: ["ada", "id:carol@work"] , to_name: "id:ops@hub" })} me="ada" mode={{ kind: "feed" }} />
      </Board>,
    );
    fireEvent.click(screen.getByText("Reply all"));
    const plan = api.take("plan_reply");
    expect(plan.req).toEqual({ message_id: 5, all: true });
    await act(async () =>
      plan.resolve({
        to: "ops@hub",
        cc: ["id:bob@work", "id:carol@work"],
        quote: "",
        group: { namespace: "hub", entity_id: "ops" },
        thread_root: "hub:r1",
        in_reply_to: "work:m5",
        offer: "",
      }),
    );
    expect(screen.getByText("In thread hub:r1 of ops@hub")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Remove id:carol@work" }));
    // A name picked that is a cc listed already goes once.
    api.auto.set("list_agents", () => LISTED);
    fireEvent.change(screen.getByRole("textbox", { name: "Reply" }), { target: { value: "@bob@work", selectionStart: 9 } });
    await flush();
    fireEvent.click(offered().getByRole("option", { name: "bob@work" }));
    await act(async () =>
      api.take("remote_directory").resolve({ entities: [{ namespace: "work", entity_id: "bob", kind: "human", lifecycle: "active" }] }),
    );
    expect(screen.queryByRole("button", { name: "Remove bob@work" })).toBeNull();
    fireEvent.change(screen.getByRole("textbox", { name: "Reply" }), { target: { value: "agreed" } });
    fireEvent.click(screen.getByText("Send to all"));
    await flush();
    const post = api.take("hub_group_post");
    expect(post.req).toEqual({
      group: { namespace: "hub", entity_id: "ops" },
      sender: "",
      body: "agreed",
      thread_root: "hub:r1",
      in_reply_to: "work:m5",
      cc: ["id:bob@work"],
    });
    await act(async () => post.resolve({ message_id: 9, state: "pending" }));
    expect(screen.getByText(/Replied to all in thread hub:r1 cc id:bob@work/)).toBeTruthy();
  });

  it("says why reply-all is not offered and sends the plain reply with its quote", async () => {
    render(
      <Board info={CC}>
        <MessageView m={mail({})} me="ada" mode={{ kind: "feed" }} />
      </Board>,
    );
    fireEvent.click(screen.getByText("Reply all"));
    await act(async () =>
      api.take("plan_reply").resolve({
        to: "id:bob@work",
        cc: [],
        quote: "> id:bob@work wrote (work:m5):\n> the plan\n\n",
        group: null,
        thread_root: "",
        in_reply_to: "",
        offer: "reply-all is not offered: could not tell whether id:bob@work is a group (relay down)",
      }),
    );
    expect(screen.getByText(/could not tell whether id:bob@work is a group/)).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox", { name: "Reply" }), { target: { value: "ok" } });
    fireEvent.click(screen.getByText("Send plain reply"));
    await flush();
    // Planned again for the cc as sent, whose quote goes.
    const again = api.take("plan_reply");
    expect(again.req).toEqual({ message_id: 5 });
    await act(async () =>
      again.resolve({ to: "id:bob@work", cc: [], quote: "> again\n\n", group: null, thread_root: "", in_reply_to: "", offer: "" }),
    );
    await flush();
    expect(api.take("send").req).toEqual({ reply_to: 5, body: "> again\n\nok" });
  });
});
