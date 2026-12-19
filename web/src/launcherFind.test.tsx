import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { Launcher } from "./Launcher";
import { go } from "./router";
import { Board, INFO } from "./test/setup";

const FIND = { ...INFO, capabilities: [...INFO.capabilities, "find.v1"] };
const party = (entity_id: string, namespace = "hub") => ({ namespace, entity_id, label: "" });
const at = Date.parse("2026-12-19T17:05:41Z") * 1000;

function record(over: Record<string, unknown>) {
  return {
    type: "hub.message",
    recorded_at_unix_micros: at,
    author: party("neuralwatt-alerts"),
    recipient: party("production-alerts"),
    via: null,
    native_id: "",
    message_namespace: "hub",
    message_id: "RrYPy9KD",
    note: "thread reply",
    text: "*Verdict* — benign-recurring (high confidence)",
    offset_bytes: 0,
    original_bytes: 2603,
    cursor: "AZh4",
    ...over,
  };
}

const status = record({
  type: "qso.status.manual",
  author: party("thmtz/valiant-chestnut", "thmtz"),
  recipient: null,
  message_namespace: "",
  message_id: "",
  native_id: "s1",
  note: "",
  text: "benign-recurring status",
  original_bytes: 23,
  cursor: "c3Q",
});

const answer = {
  namespaces: [
    { namespace: "hub", outcome: 2, error_code: "", detail: "", hits: [record({})], more: true },
    { namespace: "thmtz", outcome: 1, error_code: "", detail: "", hits: [status], more: false },
    { namespace: "far", outcome: 3, error_code: "home_offline", detail: "", hits: [], more: false },
  ],
  enrolled_unknown: [],
};

const input = () => screen.getByPlaceholderText("Pages, agents, groups, notes, messages…") as HTMLInputElement;

/** Type `query`, let this board's search answer with nothing, and wait for Find. */
async function typeAndFind(query: string) {
  fireEvent.change(input(), { target: { value: query } });
  await act(async () => vi.advanceTimersByTime(250));
  await act(async () => api.take("search").resolve({ hits: [] }));
  await act(async () => vi.advanceTimersByTime(300));
}

beforeEach(() => {
  api.reset();
  localStorage.clear();
  go("/agents");
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
});
afterEach(() => {
  vi.useRealTimers();
  cleanup();
});

describe("the launcher's search of other namespaces", () => {
  it("shows their records under their own heading and says which didn't fully answer", async () => {
    render(
      <Board info={FIND}>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    await typeAndFind("benign-recurring");
    const call = api.take("find");
    expect(call.req).toEqual({ terms: ["benign-recurring"] });
    await act(async () => call.resolve(answer));
    expect(screen.getByText("other namespaces")).toBeTruthy();
    const items = [...document.querySelectorAll(".launcher-item")].map((e) => e.textContent);
    expect(items.some((t) => t?.includes("neuralwatt-alerts@hub → production-alerts@hub thread reply"))).toBe(true);
    expect(items.some((t) => t?.includes("thmtz/valiant-chestnut@thmtz"))).toBe(true);
    expect(screen.getByText("hub: more may match; add terms to narrow")).toBeTruthy();
    expect(screen.getByText("far: offline")).toBeTruthy();
    expect(screen.queryByText(/thmtz:/)).toBeNull();
  });

  it("opens a Hub group's message on the group's page, and anything else in place with the records around it", async () => {
    const close = vi.fn();
    render(
      <Board info={FIND}>
        <Launcher onClose={close} />
      </Board>,
    );
    await act(async () => {});
    await typeAndFind("benign-recurring");
    await act(async () => api.take("find").resolve(answer));

    // The status has no recipient: it opens in place, around its cursor.
    const statusItem = [...document.querySelectorAll(".launcher-item")].find((e) =>
      e.textContent?.includes("valiant-chestnut"),
    )!;
    fireEvent.click(statusItem);
    const around = api.take("find_context");
    expect(around.req).toEqual({ namespace: "thmtz", cursor: "c3Q", page_size: 5 });
    expect(screen.getByText("Reading around it…")).toBeTruthy();
    const older = record({ ...status, native_id: "s0", text: "an older status", cursor: "b2xk" });
    await act(async () =>
      around.resolve({ outcome: 1, error_code: "", detail: "", records: [older, status] }),
    );
    const records = [...document.querySelectorAll(".launcher-context .record")];
    expect(records.map((r) => r.className)).toEqual(["record", "record hit"]);
    expect(records[0].textContent).toContain("an older status");
    // Choosing it again closes it.
    fireEvent.click(statusItem);
    expect(document.querySelector(".launcher-context")).toBeNull();

    // A message to a group this board can read opens that group's page.
    const hubItem = [...document.querySelectorAll(".launcher-item")].find((e) =>
      e.textContent?.includes("production-alerts@hub"),
    )!;
    fireEvent.click(hubItem);
    const group = api.take("hub_group");
    expect(group.req).toEqual({ group: { namespace: "hub", entity_id: "production-alerts" } });
    await act(async () => group.resolve({ outcome: 1, group: { group: party("production-alerts") } }));
    expect(location.pathname).toBe("/hub-groups/hub/production-alerts");
    expect(close).toHaveBeenCalledTimes(1);
  });

  it("opens in place a message to something that isn't a group this board can read", async () => {
    render(
      <Board info={FIND}>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    await typeAndFind("benign-recurring");
    await act(async () => api.take("find").resolve(answer));
    const hubItem = [...document.querySelectorAll(".launcher-item")].find((e) =>
      e.textContent?.includes("production-alerts@hub"),
    )!;
    fireEvent.click(hubItem);
    await act(async () => api.take("hub_group").resolve({ outcome: 7, error_code: "not_found", detail: "", group: null }));
    expect(api.take("find_context").req).toEqual({ namespace: "hub", cursor: "AZh4", page_size: 5 });
    expect(location.pathname).toBe("/agents");
  });

  it("says when the search of other namespaces fails outright", async () => {
    render(
      <Board info={FIND}>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    await typeAndFind("benign-recurring");
    await act(async () => api.take("find").reject(new Error("too many queries waiting")));
    expect(screen.getByText("other namespaces: search failed (too many queries waiting)")).toBeTruthy();
    // A new query clears it.
    fireEvent.change(input(), { target: { value: "benign-recurring latch" } });
    expect(screen.queryByText(/search failed/)).toBeNull();
  });

  it("asks nothing of other namespaces with My agents on, for short queries, or without find.v1", async () => {
    const { unmount } = render(
      <Board info={FIND}>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    fireEvent.change(input(), { target: { value: "ab" } });
    await act(async () => vi.advanceTimersByTime(600));
    await act(async () => api.take("search").resolve({ hits: [] }));
    expect(api.pending("find")).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "My agents" }));
    await typeAndFind("benign-recurring");
    expect(api.pending("find")).toHaveLength(0);
    unmount();

    localStorage.clear();
    render(
      <Board>
        <Launcher onClose={() => {}} />
      </Board>,
    );
    await act(async () => {});
    await typeAndFind("benign-recurring");
    expect(api.pending("find")).toHaveLength(0);
  });
});
