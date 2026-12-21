import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { byThread, HubGroupPage, HubGroupsSection, Outcome } from "./pages/HubGroups";

afterEach(() => {
  cleanup();
  api.calls.length = 0;
  api.auto.clear();
  vi.useRealTimers();
});

const flush = () => act(async () => {});

const ops = { namespace: "hub", entity_id: "ops" };
const scout = { entity: { namespace: "bbs", entity_id: "will/scout" }, member: true, write: true, sender: "scout" };

describe("the Hub groups section", () => {
  it("shows each namespace with its outcome, and pages one namespace or the next ones", async () => {
    render(<HubGroupsSection />);
    expect(screen.getByText("Asking Hub…")).toBeTruthy();
    api.take("hub_groups").resolve({
      namespaces: [
        {
          namespace: "hub",
          outcome: Outcome.More,
          error_code: "",
          detail: "",
          groups: [{ group: ops, display_name: "Ops", description: "on call", member_count: 4, bbs_members: [scout] }],
          next_page_token: "ops.dDE",
        },
        { namespace: "thmtz", outcome: Outcome.NotExposed, error_code: "group_not_exposed", detail: "", groups: [], next_page_token: "" },
      ],
      next_after: "thmtz",
      enrolled_unknown: [],
    });
    await flush();
    expect(screen.getByText("Ops")).toBeTruthy();
    expect(screen.getByText("ops@hub")).toBeTruthy();
    expect(screen.getByText("scout")).toBeTruthy();
    expect(screen.getByText("· doesn't share its groups")).toBeTruthy();

    fireEvent.click(screen.getByText("More from hub"));
    const page = api.take("hub_groups");
    expect(page.req).toEqual({ namespace: "hub", page_token: "ops.dDE" });
    page.resolve({
      namespaces: [
        {
          namespace: "hub",
          outcome: Outcome.Complete,
          error_code: "",
          detail: "",
          groups: [{ group: { namespace: "hub", entity_id: "web" }, display_name: "Web", description: "", member_count: 2, bbs_members: [] }],
          next_page_token: "",
        },
      ],
      next_after: "",
      enrolled_unknown: [],
    });
    await flush();
    expect(screen.getByText("Ops")).toBeTruthy();
    expect(screen.getByText("Web")).toBeTruthy();
    expect(screen.queryByText("More from hub")).toBeNull();
    fireEvent.click(screen.getByText("More namespaces"));
    const next = api.take("hub_groups");
    expect(next.req).toEqual({ after: "thmtz" });
  });

  it("says when enrollment is unknown", async () => {
    render(<HubGroupsSection />);
    api.take("hub_groups").resolve({ namespaces: [], next_after: "", enrolled_unknown: ["hub"] });
    await flush();
    expect(screen.getByText(/Enrollment unknown for hub/)).toBeTruthy();
  });
});

describe("a Hub group page", () => {
  it("shows members, grants and history, and posts as a granted sender", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({
      outcome: Outcome.Complete,
      error_code: "",
      detail: "",
      group: { group: ops, display_name: "Ops", description: "on call", member_count: 0, bbs_members: [] },
      parties: [scout, { entity: { namespace: "hub", entity_id: "ada" }, member: true, write: false, sender: "" }],
      next_page_token: "",
      senders: [],
      senders_complete: false,
    });
    api.take("hub_group_history").resolve({
      outcome: Outcome.Complete,
      error_code: "",
      detail: "",
      records: [
        {
          id_namespace: "hub",
          message_id: "m2",
          authored_at_unix_micros: 1_800_000_000_000_000,
          sender: { namespace: "thmtz", entity_id: "joey" },
          reported: true,
          content_type: "text/plain",
          body: "hello from thmtz",
          in_reply_to_namespace: "",
          in_reply_to_id: "",
        },
      ],
      next_page_token: "",
    });
    await flush();
    expect(screen.getByText("Ops")).toBeTruthy();
    expect(screen.getByText(/will\/scout@bbs/)).toBeTruthy();
    expect(screen.getByText("hello from thmtz")).toBeTruthy();
    expect(screen.getByText("(reported)")).toBeTruthy();

    fireEvent.click(screen.getByText("Write a post"));
    const senders = api.take("hub_group");
    expect(senders.req).toEqual({ group: ops, senders: true, thread_reply: false });
    senders.resolve({ outcome: Outcome.Complete, senders: ["scout"], senders_complete: true, parties: [] });
    await flush();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "on it" } });
    fireEvent.click(screen.getByRole("button", { name: "Post" }));
    await flush();
    const post = api.take("hub_group_post");
    expect(post.req).toEqual({ group: ops, sender: "scout", body: "on it" });
    post.resolve({ message_id: 41, state: "pending" });
    await flush();
    expect(screen.getByText("scout · pending")).toBeTruthy();

    await act(async () => vi.advanceTimersByTime(2000));
    const states = api.take("hub_post_states");
    expect(states.req).toEqual({ message_ids: [41] });
    states.resolve({ states: [{ message_id: 41, state: "sent" }] });
    await flush();
    expect(screen.getByText("scout · sent")).toBeTruthy();

    // A sent post is read again: the home can still reject it.
    await act(async () => vi.advanceTimersByTime(2000));
    api.take("hub_post_states").resolve({ states: [{ message_id: 41, state: "rejected" }] });
    await flush();
    expect(screen.getByText("scout · rejected")).toBeTruthy();
    await act(async () => vi.advanceTimersByTime(4000));
    expect(api.pending("hub_post_states")).toEqual([]);
  });

  it("offers every sender when the grants couldn't all be read, and says when the home is away", async () => {
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, error_code: "", detail: "", group: null, parties: [], next_page_token: "" });
    api.take("hub_group_history").resolve({ outcome: Outcome.Offline, error_code: "home_offline", detail: "", records: [], next_page_token: "" });
    await flush();
    expect(screen.getByText("History: offline.")).toBeTruthy();
    fireEvent.click(screen.getByText("Write a post"));
    api.take("hub_group").resolve({ outcome: Outcome.Complete, senders: ["will", "scout"], senders_complete: false, parties: [] });
    await flush();
    expect(screen.getByText(/Couldn't read every write grant/)).toBeTruthy();
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["will", "scout"]);
  });
});

const rec = (id: string, extra: object = {}) => ({
  id_namespace: "hub",
  message_id: id,
  authored_at_unix_micros: 1_800_000_000_000_000,
  sender: { namespace: "hub", entity_id: "ada" },
  reported: false,
  content_type: "text/plain",
  body: `body ${id}`,
  in_reply_to_namespace: "",
  in_reply_to_id: "",
  ...extra,
});
const inThread = (root: string) => ({ thread_root_namespace: "hub", thread_root_id: root });

describe("Hub group threads (D133)", () => {
  it("groups loaded records by thread, one level, and leaves notices and unknown threads flat", () => {
    // Newest first, as history pages come.
    const items = byThread(
      [
        rec("f2", inThread("r1")),
        rec("n1", { sender: ops }),
        rec("f1", inThread("r1")),
        rec("u1", { thread_unknown: true }),
        rec("r1"),
        rec("f9", inThread("old")),
      ],
      ops,
    );
    expect(
      items.map((i) =>
        i.kind === "flat" ? `flat ${i.record.message_id}` : `${i.root} ${i.record ? "loaded" : "placeholder"} ${i.followUps.map((f) => f.message_id).join(",")}`,
      ),
    ).toEqual(["hub:r1 loaded f1,f2", "flat n1", "flat u1", "hub:old placeholder f9"]);
  });

  it("replies in a thread with its root and the record answered", async () => {
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, group: null, parties: [], next_page_token: "", senders: [] });
    api.take("hub_group_history").resolve({
      outcome: Outcome.Complete,
      records: [rec("f1", inThread("r1")), rec("n1", { sender: ops }), rec("r1")],
      next_page_token: "",
    });
    await flush();
    // The notice has no reply action; the root and its follow-up do.
    expect(screen.getAllByRole("button", { name: "Reply" })).toHaveLength(2);
    fireEvent.click(screen.getAllByRole("button", { name: "Reply" })[1]);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, senders: ["scout"], senders_complete: true, parties: [] });
    await flush();
    expect(screen.getByText(/Replying in thread hub:r1, to hub:f1/)).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "agreed" } });
    fireEvent.click(screen.getByRole("button", { name: "Post" }));
    await flush();
    const post = api.take("hub_group_post");
    expect(post.req).toEqual({ group: ops, sender: "scout", body: "agreed", thread_root: "hub:r1", in_reply_to: "hub:f1" });
    post.resolve({ message_id: 42, state: "pending" });
    await flush();
    expect(screen.queryByText(/Replying in thread/)).toBeNull();
  });

  it("asks for thread-reply senders, and says when the group takes replies from anyone (D137)", async () => {
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, group: null, parties: [], next_page_token: "", senders: [] });
    api.take("hub_group_history").resolve({ outcome: Outcome.Complete, records: [rec("r1")], next_page_token: "" });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Reply" }));
    const senders = api.take("hub_group");
    expect(senders.req).toEqual({ group: ops, senders: true, thread_reply: true });
    senders.resolve({
      outcome: Outcome.Complete,
      senders: ["will", "scout", "sherlock"],
      senders_complete: true,
      open_thread_replies: true,
      parties: [],
    });
    await flush();
    expect(screen.getByText("This group accepts thread replies from anyone.")).toBeTruthy();
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["will", "scout", "sherlock"]);

    // Leaving the thread asks again, for a new post.
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    const again = api.take("hub_group");
    expect(again.req).toEqual({ group: ops, senders: true, thread_reply: false });
    again.resolve({ outcome: Outcome.Complete, senders: [], senders_complete: true, open_thread_replies: true, parties: [] });
    await flush();
    expect(screen.queryByText("This group accepts thread replies from anyone.")).toBeNull();
  });

  it("cc's someone picked after @ in a thread reply (D138)", async () => {
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, group: null, parties: [], next_page_token: "", senders: [] });
    api.take("hub_group_history").resolve({ outcome: Outcome.Complete, records: [rec("r1")], next_page_token: "" });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Reply" }));
    api.take("hub_group").resolve({ outcome: Outcome.Complete, senders: ["will"], senders_complete: true, parties: [] });
    await flush();
    const agent = (name: string, owner: string, extra = {}) => ({ name, owner, last_sent_at: null, retired: false, ...extra });
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "please look, @sh" } });
    api.take("list_agents").resolve({
      agents: [agent("Sherlock", "will"), agent("Shadow", "ada"), agent("Gone", "will", { retired: true }), agent("Scout", "will")],
      humans: [{ name: "shirin", active_at: "" }],
    });
    await flush();
    const list = within(screen.getByRole("listbox", { name: "Cc someone" }));
    expect(list.getAllByRole("option").map((o) => o.textContent)).toEqual(["shirin", "Sherlock", "Shadow"]);
    fireEvent.click(list.getByRole("option", { name: "Sherlock" }));
    expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("please look, @Sherlock ");
    expect(screen.queryByRole("listbox", { name: "Cc someone" })).toBeNull();
    expect(screen.getByLabelText("Cc").textContent).toContain("Sherlock@will");
    fireEvent.click(screen.getByRole("button", { name: "Post" }));
    await flush();
    const post = api.take("hub_group_post");
    expect(post.req).toEqual({
      group: ops,
      sender: "will",
      body: "please look, @Sherlock ",
      thread_root: "hub:r1",
      in_reply_to: "hub:r1",
      cc: ["Sherlock@will"],
    });
  });

  it("shows a record's cc", async () => {
    render(<HubGroupPage namespace="hub" entity="ops" openNav={() => {}} />);
    api.take("hub_group").resolve({ outcome: Outcome.Complete, group: null, parties: [], next_page_token: "", senders: [] });
    api.take("hub_group_history").resolve({
      outcome: Outcome.Complete,
      records: [rec("r1", { cc: ["id:bob@work", "id:will/Sherlock@bbs"] })],
      next_page_token: "",
    });
    await flush();
    expect(screen.getByText("cc id:bob@work, id:will/Sherlock@bbs")).toBeTruthy();
  });
});
