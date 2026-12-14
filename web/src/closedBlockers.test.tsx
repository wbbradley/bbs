import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { BlockersPage } from "./pages/Blockers";
import { useBoard } from "./store";
import { Board, INFO } from "./test/setup";
import { BLOCKER_CHOICES } from "./blockerChoices";
import { BlockerChoiceMode, BlockerStatus, type Blocker } from "./types";

const row = (id: number, status: number = BlockerStatus.Open): Blocker => ({
  id, root_id: id, creator: { id: 10, kind: 1, name: "Mateo", owner: "ada" },
  body: `Question ${id}?`, created_at: "2026-10-31T12:00:00Z", replaces: null, replaced_by: null,
  status, can_answer: true, can_cancel: true,
  outcome: status === BlockerStatus.Open ? null : {
    status, actor: { id: 1, kind: 2, name: "ada", owner: null },
    created_at: "2026-11-01T12:00:00Z", answer: status === BlockerStatus.Answered ? "Saved answer" : null,
    message_id: null, selected: [],
  },
});
const listing = (blockers: Blocker[]) => ({
  blockers, active_count: 2, has_more: false, next_before_closed_id: null, next_after_root_id: null,
});

function RefreshOpen() {
  const board = useBoard();
  return <button onClick={board.refreshBlockers}>Refresh open queue</button>;
}

/** The page, with `open` as the open queue; each closed listing waits for the test. */
async function page(open: Blocker[] = [row(1), row(2)], { strict = false, closedOrder = true } = {}) {
  let rows = open;
  let count: number | null = null;
  api.auto.set("list_blockers", (req) => {
    if (!req.closed_only) return { ...listing(rows), active_count: count ?? rows.length };
    return new Promise((resolve, reject) => api.calls.push({ method: "list_blockers", req, resolve, reject }));
  });
  const caps = [...INFO.capabilities, BLOCKER_CHOICES, ...(closedOrder ? ["blockers-closed-order.v1"] : [])];
  const content = <Board info={{ ...INFO, capabilities: caps }}><RefreshOpen /><BlockersPage openNav={() => {}} /></Board>;
  const view = render(strict ? <StrictMode>{content}</StrictMode> : content);
  await act(async () => {});
  const refresh = () => act(async () => fireEvent.click(screen.getByText("Refresh open queue")));
  return { view, refresh, setOpen: (next: Blocker[], total: number | null = null) => { rows = next; count = total; } };
}

const list = () => within(document.querySelector(".blocker-list") as HTMLElement);
const detail = () => within(document.querySelector(".blocker-detail") as HTMLElement);
const answer = () => screen.getByRole("textbox") as HTMLTextAreaElement;
const closedRow = (id: number) => list().getByRole("button", { name: new RegExp(`#${id} ·`) });

beforeEach(() => { api.reset(); localStorage.clear(); });
afterEach(cleanup);

describe("recently closed blockers", () => {
  it("lists nothing closed on a server without the descending-list capability", async () => {
    await page([row(1)], { closedOrder: false });
    expect(api.pending("list_blockers")).toHaveLength(0);
    expect(list().queryByText("Recently closed")).toBeNull();
    expect(screen.queryByRole("button", { name: "Closed" })).toBeNull();
  });

  it("lists the 50 most recently closed under the open ones, marked by status, and reads one as a thread", async () => {
    await page();
    const request = api.take("list_blockers");
    expect(request.req).toEqual({ mine: true, closed_only: true, limit: 50 });
    await act(async () => request.resolve(listing([row(9, BlockerStatus.Answered), row(10, BlockerStatus.Cancelled)])));
    const titles = [...document.querySelectorAll(".blocker-list-title")].map((t) => t.textContent);
    expect(titles).toEqual(["Open", "Recently closed"]);
    expect(list().getByText("Question 1?").closest(".blocker-row")!.className).toContain("open");
    expect(closedRow(9).className).toContain("closed");
    // Hidden on narrow screens, where the list scrolls with the detail.
    expect(closedRow(9).closest(".blocker-closed")).toBeTruthy();
    expect(within(closedRow(9)).getByText("Answered").className).toContain("blocker-status answered");
    expect(within(closedRow(10)).getByText("Cancelled").className).toContain("blocker-status cancelled");
    fireEvent.click(closedRow(9));
    const reply = detail().getByRole("region", { name: "Blocker outcome" });
    expect(reply.textContent).toContain("ada answered");
    expect(within(reply).getByText("Saved answer")).toBeTruthy();
    expect(detail().queryByRole("button", { name: "Send answer" })).toBeNull();
    fireEvent.click(closedRow(10));
    expect(detail().getByRole("region", { name: "Blocker outcome" }).textContent).toContain("ada cancelled");
    expect(detail().queryByText("Saved answer")).toBeNull();
    expect(screen.getByText("2 open")).toBeTruthy();
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(api.pending("cancel_blocker")).toHaveLength(0);
  });

  it("keeps the open draft, selection and cursor while a closed thread is read", async () => {
    const choice = { ...row(2), choices: { mode: BlockerChoiceMode.SelectMany, options: [{ id: "go", label: "Proceed", detail: null }, { id: "wait", label: "Wait", detail: null }], min: 1, max: 2 } };
    await page([row(1), choice]);
    await act(async () => api.take("list_blockers").resolve(listing([row(9, BlockerStatus.Answered)])));
    fireEvent.click(list().getByText("Question 2?"));
    const input = answer();
    fireEvent.change(input, { target: { value: "Keep my draft" } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Proceed" }));
    input.setSelectionRange(2, 6);
    fireEvent.click(closedRow(9));
    expect(detail().getByText("Saved answer")).toBeTruthy();
    expect(input.closest("[hidden]")).toBeTruthy();
    fireEvent.click(list().getByText("Question 2?"));
    expect(answer()).toBe(input);
    expect(input.closest("[hidden]")).toBeNull();
    expect(input.value).toBe("Keep my draft");
    expect(input.selectionStart).toBe(2);
    expect(input.selectionEnd).toBe(6);
    expect((screen.getByRole("checkbox", { name: "Proceed" }) as HTMLInputElement).checked).toBe(true);
    expect(document.activeElement).toBe(input);
  });

  it("lists an answered blocker as closed once it leaves the open queue", async () => {
    const { setOpen } = await page([row(1), row(2)]);
    await act(async () => api.take("list_blockers").resolve(listing([])));
    expect(list().queryByText("Recently closed")).toBeNull();
    fireEvent.change(answer(), { target: { value: "Done" } });
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
    setOpen([row(2)]);
    await act(async () => api.take("answer_blocker").resolve({ blocker: row(1, BlockerStatus.Answered) }));
    const reload = api.take("list_blockers");
    expect(reload.req).toEqual({ mine: true, closed_only: true, limit: 50 });
    await act(async () => reload.resolve(listing([row(1, BlockerStatus.Answered)])));
    expect(within(closedRow(1)).getByText("Answered")).toBeTruthy();
    expect(list().getAllByText("Question 1?")).toHaveLength(1);
  });

  it("lists a thread once, as open, when the closed listing still has it", async () => {
    await page([row(1)]);
    await act(async () => api.take("list_blockers").resolve(listing([row(1, BlockerStatus.Answered), row(9, BlockerStatus.Answered)])));
    expect(list().getAllByText("Question 1?")).toHaveLength(1);
    expect(list().getByText("Question 1?").closest(".blocker-row")!.className).toContain("open");
    expect(closedRow(9)).toBeTruthy();
  });

  it("keeps an unconfirmed answer and its exact retry while a closed thread is read", async () => {
    await page([row(1)]);
    await act(async () => api.take("list_blockers").resolve(listing([row(9, BlockerStatus.Answered)])));
    fireEvent.change(answer(), { target: { value: "Exact draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
    const pending = api.take("answer_blocker");
    fireEvent.click(closedRow(9));
    await act(async () => pending.reject(new api.ApiError("uncertain", 503)));
    fireEvent.click(list().getByText("Question 1?"));
    expect(answer().readOnly).toBe(true);
    expect(answer().value).toBe("Exact draft");
    fireEvent.click(screen.getByRole("button", { name: "Retry the same answer" }));
    expect(api.take("answer_blocker").req).toEqual(pending.req);
  });

  it("reports a load error in the list, leaves the open queue working, and retries", async () => {
    await page([row(1)]);
    await act(async () => api.take("list_blockers").reject(new Error("unavailable")));
    expect(list().getByRole("alert").textContent).toContain("unavailable");
    expect(answer()).toBeTruthy();
    fireEvent.click(within(list().getByRole("alert")).getByRole("button", { name: "Retry" }));
    await act(async () => api.take("list_blockers").resolve(listing([row(9, BlockerStatus.Answered)])));
    expect(list().queryByRole("alert")).toBeNull();
    expect(closedRow(9)).toBeTruthy();
  });

  it("reloads when the open count drops, even for a blocker beyond the listed page", async () => {
    const { setOpen, refresh } = await page([row(1)]);
    setOpen([row(1)], 60);
    await refresh();
    await act(async () => api.take("list_blockers").resolve(listing([])));
    setOpen([row(1)], 59);
    await refresh();
    const reload = api.take("list_blockers");
    expect(reload.req).toEqual({ mine: true, closed_only: true, limit: 50 });
  });

  it("opens a closed thread being read in the queue when it gets a new open version", async () => {
    const { setOpen, refresh } = await page([row(1)]);
    await act(async () => api.take("list_blockers").resolve(listing([row(9, BlockerStatus.Answered)])));
    fireEvent.click(closedRow(9));
    expect(detail().getByText("Saved answer")).toBeTruthy();
    setOpen([row(1), { ...row(10), root_id: 9, replaces: 9, body: "Question 10, again?" }]);
    await refresh();
    await act(async () => api.take("list_blockers").resolve(listing([])));
    expect(list().getByText("Question 10, again?").closest(".blocker-row")!.className).toContain("sel");
    expect(detail().getByRole("button", { name: "Send answer" })).toBeTruthy();
    expect(detail().getAllByText("Question 10, again?").length).toBeGreaterThan(0);
  });

  it("asks once under StrictMode, and drops a listing that a newer one replaced", async () => {
    const { setOpen } = await page([row(1), row(2)], { strict: true });
    const first = api.take("list_blockers");
    expect(api.pending("list_blockers")).toHaveLength(0);
    fireEvent.change(answer(), { target: { value: "Done" } });
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
    setOpen([row(2)]);
    await act(async () => api.take("answer_blocker").resolve({ blocker: row(1, BlockerStatus.Answered) }));
    const second = api.take("list_blockers");
    await act(async () => second.resolve(listing([row(22, BlockerStatus.Answered)])));
    await act(async () => first.resolve(listing([row(11, BlockerStatus.Cancelled)])));
    expect(closedRow(22)).toBeTruthy();
    expect(list().queryByText("Question 11?")).toBeNull();
  });
});
