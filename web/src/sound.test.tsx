import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { playPop, useBlockerSound } from "./sound";
import { PrefsProvider } from "./store";
import { Board } from "./test/setup";
import type { Blocker } from "./types";
import { storage } from "./util";

const row = (root: number, id = root): Blocker => ({
  id,
  creator: { kind: 2, id: 7, name: "Zed", owner: "ada" },
  body: `question ${root}?`,
  created_at: "2026-12-03T12:00:00Z",
  root_id: root,
  replaces: id === root ? null : id - 1,
  replaced_by: null,
  status: 1,
  outcome: null,
  can_answer: true,
  can_cancel: true,
});

// Each listing's pages, first to last.
let pages: Blocker[][] = [[]];
let revision = 0;
const play = vi.fn();

function Probe() {
  useBlockerSound(play);
  return null;
}

async function show() {
  render(
    <PrefsProvider>
      <Board>
        <Probe />
      </Board>
    </PrefsProvider>,
  );
  await act(async () => {});
}

/** The queue becomes `next`, and the summary stream says a blocker changed. */
async function become(...next: Blocker[][]) {
  pages = next;
  revision += 1;
  act(() => api.stream("summary").push({ agents: [], notes_revision: 0, blockers_revision: revision }));
  await act(async () => {});
}

beforeEach(() => {
  api.reset();
  play.mockClear();
  pages = [[]];
  api.auto.set("list_blockers", (req) => {
    const at = req.after_root_id ? pages.findIndex((p) => p[0]?.root_id > (req.after_root_id as number)) : 0;
    const blockers = pages[at] ?? [];
    const has_more = at < pages.length - 1;
    return {
      blockers,
      active_count: pages.flat().length,
      has_more,
      next_after_root_id: has_more ? blockers[blockers.length - 1].root_id : null,
    };
  });
});

afterEach(() => {
  cleanup();
  storage.remove("bbs-prefs");
});

describe("new blocker sound", () => {
  it("pops for a newer blocker, not for those open at load, replaced or closed", async () => {
    pages = [[row(1), row(2)]];
    await show();
    expect(play).not.toHaveBeenCalled();
    await become([row(1), row(2), row(3)]);
    expect(play).toHaveBeenCalledTimes(1);
    // A new version of an open blocker keeps its root.
    await become([row(1), row(2), row(3, 4)]);
    await become([row(1), row(2)]);
    expect(play).toHaveBeenCalledTimes(1);
    // A blocker opened after the newest one closed is still new.
    await become([row(1), row(2), row(5)]);
    expect(play).toHaveBeenCalledTimes(2);
  });

  it("pops for a newer blocker beyond the first page", async () => {
    pages = [[row(1)], [row(2)]];
    await show();
    await become([row(1)], [row(2), row(3)]);
    expect(play).toHaveBeenCalledTimes(1);
  });

  it("pops for the first blocker in an empty queue", async () => {
    await show();
    await become([row(1)]);
    expect(play).toHaveBeenCalledTimes(1);
  });

  it("stays quiet when turned off in Settings", async () => {
    storage.set("bbs-prefs", JSON.stringify({ blockerSound: false }));
    await show();
    await become([row(1)]);
    expect(play).not.toHaveBeenCalled();
  });

  it("is silent where the browser has no Web Audio", () => {
    expect(() => playPop()).not.toThrow();
  });
});
