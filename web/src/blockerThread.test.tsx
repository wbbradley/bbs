import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { BlockerThread, clearBlockerThreads } from "./components/BlockerThread";
import { BlockersPage } from "./pages/Blockers";
import { Board, INFO } from "./test/setup";
import { BlockerChoiceMode, BlockerStatus, type Blocker } from "./types";

const version = (id: number, status: number, replaces: number | null, extra: Partial<Blocker> = {}): Blocker => ({
  id, root_id: 1, creator: { id: 10, kind: 1, name: "Mateo", owner: "ada" },
  body: `Question ${id}?`, created_at: "2026-12-09T12:00:00Z", replaces, replaced_by: null,
  status, can_answer: false, can_cancel: false,
  outcome: status === BlockerStatus.Open ? null : {
    status, actor: status === BlockerStatus.Superseded ? null : { id: 1, kind: 2, name: "ada", owner: null },
    created_at: "2026-12-09T13:00:00Z", answer: status === BlockerStatus.Answered ? `Answer to ${id}` : null,
    message_id: null, selected: [],
  },
  ...extra,
} as Blocker);

/** The blockers page with nothing open and `closed` as the recently closed. */
async function closedQueue(closed: Blocker[]) {
  api.auto.set("list_blockers", (req) => ({
    blockers: req.closed_only ? closed : [], active_count: 0, has_more: false, next_before_closed_id: null,
  }));
  render(<Board info={{ ...INFO, capabilities: [...INFO.capabilities, "blockers-closed-order.v1"] }}><BlockersPage openNav={() => {}} /></Board>);
  await act(async () => {});
}

const history = (versions: Blocker[], next_before_id: number | null = null) => ({
  history: versions, has_more: next_before_id !== null, next_before_id,
});

beforeEach(() => { api.reset(); clearBlockerThreads(); });
afterEach(cleanup);

describe("blocker thread", () => {
  it("asks for nothing on a chain of one", async () => {
    const { container } = render(<BlockerThread b={version(1, BlockerStatus.Open, null)} />);
    await act(async () => {});
    expect(api.pending("get_blocker")).toHaveLength(0);
    expect(container.innerHTML).toBe("");
  });

  it("shows earlier versions oldest first, answers as replies and rewrites as edits", async () => {
    const asked = version(1, BlockerStatus.Answered, null, {
      choices: { mode: BlockerChoiceMode.SelectOne, options: [{ id: "ship", label: "Ship it", detail: null }], min: null, max: null },
    });
    asked.outcome = { ...asked.outcome!, selected: ["ship"], answer: "Selected: Ship it [ship]\n\nGo." };
    render(<BlockerThread b={version(3, BlockerStatus.Open, 2)} />);
    const call = api.take("get_blocker");
    expect(call.req).toEqual({ id: 3, before_id: 3, limit: 20 });
    // The server pages newest first.
    await act(async () => call.resolve(history([version(2, BlockerStatus.Superseded, 1), asked])));
    const text = screen.getByRole("region", { name: "Earlier in this blocker" }).textContent!;
    expect(text.indexOf("Question 1?")).toBeLessThan(text.indexOf("#2 · edited"));
    // The stored answer already names the selection: shown once.
    expect(screen.getAllByText(/Selected: Ship it/)).toHaveLength(1);
    expect(screen.getByText(/#2 · edited/).closest("details")).toBeTruthy();
  });

  it("keeps a loaded thread for the next view of the same version", async () => {
    const b = version(2, BlockerStatus.Open, 1);
    const first = render(<BlockerThread b={b} />);
    await act(async () => api.take("get_blocker").resolve(history([version(1, BlockerStatus.Answered, null)])));
    first.unmount();
    render(<BlockerThread b={b} />);
    await act(async () => {});
    expect(api.pending("get_blocker")).toHaveLength(0);
    expect(screen.getByText("Answer to 1")).toBeTruthy();
  });

  it("loads older pages before the ones shown", async () => {
    render(<BlockerThread b={version(3, BlockerStatus.Open, 2)} />);
    await act(async () => api.take("get_blocker").resolve(history([version(2, BlockerStatus.Answered, 1)], 2)));
    fireEvent.click(screen.getByRole("button", { name: "Show earlier" }));
    const call = api.take("get_blocker");
    expect(call.req).toEqual({ id: 3, before_id: 2, limit: 20 });
    await act(async () => call.resolve(history([version(1, BlockerStatus.Answered, null)])));
    const text = screen.getByRole("region", { name: "Earlier in this blocker" }).textContent!;
    expect(text.indexOf("Answer to 1")).toBeLessThan(text.indexOf("Answer to 2"));
    expect(screen.queryByRole("button", { name: "Show earlier" })).toBeNull();
  });

  it("says when earlier versions cannot be loaded", async () => {
    render(<BlockerThread b={version(2, BlockerStatus.Open, 1)} />);
    await act(async () => api.take("get_blocker").reject(new Error("offline")));
    expect(screen.getByRole("alert").textContent).toContain("offline");
  });

  it("drops an earlier page that arrives after the closed list moved to another blocker", async () => {
    const a = { ...version(3, BlockerStatus.Answered, 2), root_id: 1 };
    const b = { ...version(9, BlockerStatus.Answered, 8), root_id: 7 };
    await closedQueue([a, b]);
    fireEvent.click(screen.getByText("Question 3?", { selector: ".preview" }));
    await act(async () => api.take("get_blocker").resolve(history([version(2, BlockerStatus.Answered, 1)], 2)));
    fireEvent.click(screen.getByRole("button", { name: "Show earlier" }));
    const late = api.take("get_blocker");
    fireEvent.click(screen.getByText("Question 9?", { selector: ".preview" }));
    await act(async () => api.take("get_blocker").resolve(history([{ ...version(8, BlockerStatus.Answered, null), root_id: 7 }])));
    await act(async () => late.resolve(history([version(1, BlockerStatus.Answered, null)])));
    expect(screen.getByText("Answer to 8")).toBeTruthy();
    expect(screen.queryByText("Answer to 1")).toBeNull();
  });

  it("scrolls to the latest version once the thread first appears, not again for older pages", async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    try {
      render(<BlockerThread b={version(3, BlockerStatus.Open, 2)} />);
      await act(async () => api.take("get_blocker").resolve(history([version(2, BlockerStatus.Answered, 1)], 2)));
      expect(scroll).toHaveBeenCalledTimes(1);
      expect((scroll.mock.contexts[0] as Element).textContent).toBe("Latest");
      fireEvent.click(screen.getByRole("button", { name: "Show earlier" }));
      await act(async () => api.take("get_blocker").resolve(history([version(1, BlockerStatus.Answered, null)])));
      expect(scroll).toHaveBeenCalledTimes(1);
    } finally {
      delete (Element.prototype as { scrollIntoView?: unknown }).scrollIntoView;
    }
  });

  it("brings the detail up after a pick only on a narrow screen", async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    const narrow = (matches: boolean) => { window.matchMedia = (() => ({ matches })) as unknown as typeof window.matchMedia; };
    try {
      await closedQueue([version(1, BlockerStatus.Answered, null), { ...version(5, BlockerStatus.Answered, null), root_id: 5 }]);
      narrow(false);
      fireEvent.click(screen.getByText("Question 5?", { selector: ".preview" }));
      expect(scroll).not.toHaveBeenCalled();
      narrow(true);
      fireEvent.click(screen.getByText("Question 1?", { selector: ".preview" }));
      expect(scroll).toHaveBeenCalledTimes(1);
      expect((scroll.mock.contexts[0] as Element).className).toBe("blocker-detail");
    } finally {
      delete (Element.prototype as { scrollIntoView?: unknown }).scrollIntoView;
      delete (window as { matchMedia?: unknown }).matchMedia;
    }
  });
});
