import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { HubGroupPage, HubGroupsSection, Outcome } from "./pages/HubGroups";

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
    expect(senders.req).toEqual({ group: ops, senders: true });
    senders.resolve({ outcome: Outcome.Complete, senders: ["scout"], senders_complete: true, parties: [] });
    await flush();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "on it" } });
    fireEvent.click(screen.getByRole("button", { name: "Post" }));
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
