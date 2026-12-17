import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { BlockersPage } from "./pages/Blockers";
import { SettingsPage } from "./pages/Settings";
import { PrefsProvider, tallyBlockers } from "./store";
import { Board, INFO } from "./test/setup";
import { BlockerOrder, BlockerStatus, type Blocker, type ListBlockersResponse } from "./types";

const row = (id: number, status: number = BlockerStatus.Open): Blocker => ({
  id, root_id: id, creator: { id: 10, kind: 1, name: "Mateo", owner: "ada" },
  body: `Question ${id}?`, created_at: "2026-10-31T12:00:00Z", replaces: null, replaced_by: null,
  status, can_answer: true, can_cancel: true,
  outcome: status === BlockerStatus.Open ? null : {
    status, actor: { id: 1, kind: 2, name: "ada", owner: null },
    created_at: "2026-11-01T12:00:00Z", answer: "Saved answer", message_id: null, selected: [],
  },
});
const listing = (blockers: Blocker[]): ListBlockersResponse => ({
  blockers, active_count: blockers.length, has_more: false, next_after_root_id: null,
});

let closedAsked = 0;
const CAPS = [...INFO.capabilities, "blockers-closed-order.v1", "blockers-order.v1"];

/** The blockers page, listing open blockers in the order asked for and recording each request. */
async function page(caps = CAPS) {
  const asked: Record<string, unknown>[] = [];
  closedAsked = 0;
  api.auto.set("list_blockers", (req) => {
    if (req.closed_only) {
      closedAsked++;
      return listing([row(9, BlockerStatus.Answered)]);
    }
    asked.push(req);
    return listing(req.order === BlockerOrder.Newest ? [row(2), row(1)] : [row(1), row(2)]);
  });
  render(
    <PrefsProvider>
      <Board info={{ ...INFO, capabilities: caps }}><BlockersPage openNav={() => {}} /></Board>
    </PrefsProvider>,
  );
  await act(async () => {});
  return asked;
}

const openIds = () =>
  [...document.querySelectorAll(".blocker-row.open .meta")].map((m) => m.textContent!.split(" ")[0]);

beforeEach(() => { api.reset(); localStorage.clear(); });
afterEach(cleanup);

describe("blocker sort", () => {
  it("lists in queue order until another sort is chosen, then lists again and remembers it", async () => {
    const asked = await page();
    expect(asked).toEqual([{ mine: true, limit: 50 }]);
    expect(screen.getByRole("button", { name: "Oldest" }).getAttribute("aria-pressed")).toBe("true");
    expect(openIds()).toEqual(["#1", "#2"]);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Newest" })));
    expect(asked.at(-1)).toEqual({ mine: true, limit: 50, order: BlockerOrder.Newest });
    expect(openIds()).toEqual(["#2", "#1"]);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Updated" })));
    expect(asked.at(-1)).toEqual({ mine: true, limit: 50, order: BlockerOrder.Updated });
    expect(JSON.parse(localStorage.getItem("bbs-prefs")!).blockerSort).toBe("updated");
  });

  it("offers no sort on a server without blockers-order.v1 and lists in queue order", async () => {
    localStorage.setItem("bbs-prefs", JSON.stringify({ blockerSort: "newest" }));
    const asked = await page(CAPS.filter((c) => c !== "blockers-order.v1"));
    expect(screen.queryByRole("group", { name: "Sort open blockers" })).toBeNull();
    expect(asked).toEqual([{ mine: true, limit: 50 }]);
  });

  it("tallies later pages with the sort's own cursor", async () => {
    const first = { ...listing([row(5)]), has_more: true, next_before_id: 5 };
    api.auto.set("list_blockers", () => listing([row(3)]));
    const tally = await tallyBlockers(first, () => true, "newest");
    expect(tally?.newest).toBe(5);
    expect(tally?.counts.get(10)).toBe(2);
    const stuck = { ...listing([row(5)]), has_more: true, next_before_id: 5 };
    api.auto.set("list_blockers", () => stuck);
    expect(await tallyBlockers(first, () => true, "newest")).toBeNull();
  });
});

describe("show recently closed blockers", () => {
  it("is on by default and, turned off in Settings, lists no closed blockers", async () => {
    await page();
    expect(screen.getByText("Recently closed")).toBeTruthy();
    cleanup();
    localStorage.setItem("bbs-prefs", JSON.stringify({ showClosedBlockers: false }));
    await page();
    expect(screen.queryByText("Recently closed")).toBeNull();
    expect(closedAsked).toBe(0);
  });

  it("is a checkbox in Settings kept in this browser", async () => {
    render(<PrefsProvider><Board><SettingsPage openNav={() => {}} /></Board></PrefsProvider>);
    await act(async () => {});
    const box = screen.getByRole("checkbox", { name: /Show recently closed blockers/ }) as HTMLInputElement;
    expect(box.checked).toBe(true);
    await act(async () => fireEvent.click(box));
    expect(JSON.parse(localStorage.getItem("bbs-prefs")!).showClosedBlockers).toBe(false);
  });
});
