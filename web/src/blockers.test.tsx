import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { Dialog } from "./components/Dialog";
import { BlockerPage, BlockersPage, REPLACED_GUARD_MS, loadKept, nearest } from "./pages/Blockers";
import { go } from "./router";
import { useBoard } from "./store";
import { Board, INFO } from "./test/setup";
import { BlockerChoiceMode, BlockerStatus, GoalStatus, Kind, type Agent, type Blocker, type ServerInfo } from "./types";
import { BLOCKER_CHOICES } from "./blockerChoices";
import { loadDraft, saveDraft, setDraftOwner } from "./util";

const row = (root: number, id = root, body = `question ${root}?`): Blocker => ({
  id,
  creator: { kind: 2, id: 100 + root, name: "Zed", owner: "ada" },
  body,
  created_at: "2026-10-26T12:00:00Z",
  root_id: root,
  replaces: null,
  replaced_by: null,
  status: 1,
  outcome: null,
  can_answer: true,
  can_cancel: true,
});

let listed: Blocker[] = [];
function Refresh() {
  const board = useBoard();
  return <button onClick={board.refreshBlockers}>refresh</button>;
}

async function page(rows: Blocker[], info: ServerInfo | null = INFO) {
  listed = rows;
  api.auto.set("list_blockers", () => ({ blockers: listed, active_count: listed.length, has_more: false }));
  render(
    <Board info={info}>
      <Refresh />
      <BlockersPage openNav={() => {}} />
    </Board>,
  );
  await act(async () => {});
}

async function poll(rows: Blocker[]) {
  listed = rows;
  await act(async () => fireEvent.click(screen.getByText("refresh")));
}

const answerBox = () => screen.getByPlaceholderText("Your answer goes to the agent as mail.") as HTMLTextAreaElement;

beforeEach(() => {
  api.reset();
  localStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("a blocker found by search", () => {
  it("opens the queue at its chain when it is open and yours to answer", async () => {
    go("/blockers?root=3");
    await page([row(2), row(3), row(4)]);
    expect(answerBox().closest(".blocker-detail")!.textContent).toContain("question 3?");
  });

  it("shows its current version, the answer when closed, and the way to answer when open", async () => {
    const answered = { ...row(5, 8, "deploy the jungle?"), status: BlockerStatus.Answered, can_answer: false, can_cancel: false,
      outcome: { status: BlockerStatus.Answered, selected: [], actor: { kind: 2, name: "ada" }, created_at: "2026-10-26T13:00:00Z", answer: "Yes, go." } } as unknown as Blocker;
    api.auto.set("get_blocker", (req) => ({ current: req.id === 8 ? answered : row(6) }));
    const { unmount } = render(<Board><BlockerPage id={8} openNav={() => {}} /></Board>);
    await act(async () => {});
    expect(screen.getByText("Yes, go.")).toBeTruthy();
    expect(screen.queryByText("Answer in the queue")).toBeNull();
    unmount();
    render(<Board><BlockerPage id={6} openNav={() => {}} /></Board>);
    await act(async () => {});
    expect(screen.getByText("question 6?")).toBeTruthy();
    expect(screen.getByText("Answer in the queue").getAttribute("href")).toBe("/blockers?root=6");
  });
});

describe("blockers", () => {
  it.each(["answer", "cancel"] as const)("advances on a confirmed %s before the list refresh finishes", async (kind) => {
    setDraftOwner("ada");
    saveDraft("blocker:2", "next draft");
    await page([row(1), row(2)]);
    api.auto.delete("list_blockers");
    if (kind === "answer") {
      fireEvent.change(answerBox(), { target: { value: "yes" } });
      fireEvent.click(screen.getByText("Send answer"));
    } else {
      fireEvent.click(screen.getByText("Cancel blocker"));
    }
    const out = api.take(`${kind}_blocker`);
    expect(screen.getByText("question 1?", { selector: ".md p" })).toBeTruthy();
    await act(async () => out.resolve({ blocker: { ...row(1), status: kind === "answer" ? BlockerStatus.Answered : BlockerStatus.Cancelled } }));
    expect(api.pending("list_blockers")).toHaveLength(1);
    expect(screen.queryByText("question 1?", { selector: ".preview" })).toBeNull();
    expect(screen.getByText("question 2?", { selector: ".md p" })).toBeTruthy();
    expect(answerBox().value).toBe("next draft");
    expect(document.activeElement).toBe(answerBox());
    await act(async () => api.take("list_blockers").reject(new api.ApiError("refresh unavailable", 503)));
    expect(screen.getByText("question 2?", { selector: ".md p" })).toBeTruthy();
    expect(loadKept()).toEqual({});
  });

  it("ignores a stale poll of the answered version but shows a new question in the same chain", async () => {
    await page([row(1), row(2)]);
    api.auto.delete("list_blockers");
    fireEvent.click(screen.getByText("refresh"));
    const stale = api.take("list_blockers");
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    await act(async () => api.take("answer_blocker").resolve({ blocker: { ...row(1), status: BlockerStatus.Answered } }));
    expect(screen.getByText("question 2?", { selector: ".md p" })).toBeTruthy();
    await act(async () => stale.resolve({ blockers: [row(1), row(2)], active_count: 2, has_more: false }));
    expect(screen.queryByText("question 1?", { selector: ".preview" })).toBeNull();
    await act(async () => api.take("list_blockers").resolve({ blockers: [row(1, 9, "new question?"), row(2)], active_count: 2, has_more: false }));
    fireEvent.click(screen.getByText("new question?", { selector: ".preview" }));
    expect(screen.getByText("new question?", { selector: ".md p" })).toBeTruthy();
    expect(answerBox().readOnly).toBe(false);
  });

  it("keeps the send and cancel controls mounted but disabled while sending", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    const send = screen.getByRole("button", { name: "Send answer" }) as HTMLButtonElement;
    const cancel = screen.getByRole("button", { name: "Cancel blocker" }) as HTMLButtonElement;
    fireEvent.click(send);
    expect(screen.getByRole("button", { name: "Send answer" })).toBe(send);
    expect(screen.getByRole("button", { name: "Cancel blocker" })).toBe(cancel);
    expect(send.disabled).toBe(true);
    expect(cancel.disabled).toBe(true);
    fireEvent.click(send);
    fireEvent.click(cancel);
    expect(api.pending("answer_blocker")).toHaveLength(1);
    expect(api.pending("cancel_blocker")).toHaveLength(0);
  });

  it("focuses the answer after a code block is copied, for pasting the command's output", async () => {
    Object.defineProperty(navigator, "clipboard", { value: { writeText: () => Promise.resolve() }, configurable: true });
    await page([row(1, 1, "Run this:\n\n```sh\nbbs version\n```")]);
    const copy = screen.getByRole("button", { name: "Copy" });
    copy.focus();
    await act(async () => fireEvent.click(copy));
    expect(document.activeElement).toBe(answerBox());
  });

  it("focuses each selected answer, including a second click on the same row", async () => {
    await page([row(1), row(2)]);
    expect(document.activeElement).toBe(answerBox());
    fireEvent.change(answerBox(), { target: { value: "first draft" } });

    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    expect(document.activeElement).toBe(answerBox());
    fireEvent.change(answerBox(), { target: { value: "second draft" } });
    answerBox().setSelectionRange(2, 6);
    screen.getByText("refresh").focus();
    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    expect(document.activeElement).toBe(answerBox());
    expect(answerBox().selectionStart).toBe(2);
    expect(answerBox().selectionEnd).toBe(6);

    fireEvent.click(screen.getByText("question 1?", { selector: ".preview" }));
    expect(document.activeElement).toBe(answerBox());
    expect(answerBox().value).toBe("first draft");
    expect(api.pending("answer_blocker")).toHaveLength(0);
  });

  it("does not take focus back on a refresh or a replacement of the selected root", async () => {
    await page([row(1), row(2)]);
    const refresh = screen.getByText("refresh");
    refresh.focus();
    await poll([row(1), row(2)]);
    expect(document.activeElement).toBe(refresh);
    await poll([row(1, 9, "replacement question?"), row(2)]);
    expect(document.activeElement).toBe(refresh);
    expect(screen.getByText("Blocker updated.")).toBeTruthy();
  });

  it("focuses the next answer when the selected blocker leaves the queue", async () => {
    await page([row(1), row(2), row(3)]);
    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    screen.getByText("refresh").focus();
    await poll([row(1), row(3)]);
    expect(screen.getByText("question 3?", { selector: ".md p" })).toBeTruthy();
    expect(document.activeElement).toBe(answerBox());
  });

  it("does not focus a selected read-only answer", async () => {
    setDraftOwner("ada");
    saveDraft("blocker:2", "saved answer");
    await page([row(1), { ...row(2), can_answer: false }]);
    const refresh = screen.getByText("refresh");
    refresh.focus();
    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    expect(answerBox().readOnly).toBe(true);
    expect(document.activeElement).toBe(refresh);
    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    expect(document.activeElement).toBe(refresh);
  });

  it("keeps a dialog's focus when the selected blocker changes beneath it", async () => {
    await page([row(1), row(2)]);
    render(
      <Dialog title="Another action" onClose={() => {}}>
        <input autoFocus placeholder="Dialog input" />
      </Dialog>,
    );
    const input = screen.getByPlaceholderText("Dialog input");
    expect(document.activeElement).toBe(input);
    await poll([row(2)]);
    expect(document.activeElement).toBe(input);
  });

  it("sends with Enter, preserves multiline text, and holds keys while a write is unsettled", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "\nfirst\nsecond" } });
    for (const modifier of [{ shiftKey: true }, { altKey: true }, { isComposing: true }, { keyCode: 229 }]) {
      expect(fireEvent.keyDown(answerBox(), { key: "Enter", ...modifier })).toBe(true);
      expect(api.pending("answer_blocker")).toHaveLength(0);
    }
    expect(fireEvent.keyDown(answerBox(), { key: "Enter" })).toBe(false);
    const first = api.take("answer_blocker");
    expect(first.req.answer).toBe("\nfirst\nsecond");
    expect(answerBox().readOnly).toBe(true);
    fireEvent.keyDown(answerBox(), { key: "Enter" });
    expect(api.pending("answer_blocker")).toHaveLength(0);
    await act(async () => first.reject(new api.ApiError("unconfirmed", 503)));
    fireEvent.keyDown(answerBox(), { key: "Enter" });
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(answerBox().value).toBe("\nfirst\nsecond");
  });

  it("repeats an unconfirmed answer exactly, and its answer cannot be edited meanwhile", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    const first = api.take("answer_blocker");
    await act(async () => first.reject(new api.ApiError("The server could not be reached.", 0)));
    expect(screen.getByText(/Not confirmed/)).toBeTruthy();
    expect(answerBox().readOnly).toBe(true);
    fireEvent.change(answerBox(), { target: { value: "edited" } });
    expect(answerBox().value).toBe("yes");
    fireEvent.click(screen.getByText("Retry the same answer"));
    const again = api.take("answer_blocker");
    expect(again.req).toEqual(first.req);
    await act(async () => again.resolve({ blocker: row(1), replayed: true, message_id: 5 }));
    expect(screen.getByText("Answered #1.")).toBeTruthy();
    expect(loadDraft("blocker:1")).toBe("");
  });

  it("keeps an unconfirmed write across leaving the page", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    const first = api.take("answer_blocker");
    // The page goes before any answer: only a repeat can tell.
    cleanup();
    expect(Object.values(loadKept())[0].state).toBe("unconfirmed");
    await act(async () => first.reject(new api.ApiError("late", 0)));
    await page([row(1)]);
    fireEvent.click(screen.getByText("Retry the same answer"));
    expect(api.take("answer_blocker").req).toEqual(first.req);
  });

  it("lets a refused answer be edited and sent under a new key", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    const first = api.take("answer_blocker");
    await act(async () => first.reject(new api.ApiError("someone answered first", 409)));
    expect(screen.getByText("someone answered first")).toBeTruthy();
    expect(answerBox().readOnly).toBe(false);
    fireEvent.change(answerBox(), { target: { value: "yes, really" } });
    fireEvent.click(screen.getByText("Send answer"));
    const second = api.take("answer_blocker");
    expect(second.req.answer).toBe("yes, really");
    expect(second.req.request_key).not.toBe(first.req.request_key);
  });

  it("keeps a row the server stops listing while its write is unsettled, until dismissed", async () => {
    await page([row(1), row(2)]);
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    await act(async () => api.take("answer_blocker").reject(new api.ApiError("timeout", 503)));
    await poll([row(2)]);
    expect(screen.getAllByText(/no longer open/i).length).toBeGreaterThan(0);
    expect(answerBox().value).toBe("yes");
    expect(screen.getByText(/Not confirmed/)).toBeTruthy();
    fireEvent.click(screen.getByText("Dismiss"));
    expect(screen.queryByText(/question 1\?/)).toBeNull();
    expect(loadKept()).toEqual({});
  });

  it("ends a write as its own human's, though another has signed in meanwhile", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "ada's answer" } });
    fireEvent.click(screen.getByText("Send answer"));
    const out = api.take("answer_blocker");
    // Ada is signed out, and Bob signs in and starts his own answer.
    cleanup();
    setDraftOwner("bob");
    saveDraft("blocker:1", "bob's answer");
    await act(async () => out.resolve({ blocker: row(1), replayed: false, message_id: 5 }));
    expect(loadDraft("blocker:1")).toBe("bob's answer");
    expect(loadKept("bob")).toEqual({});
    expect(loadKept("ada")).toEqual({});
    expect(loadDraft("blocker:1", "ada")).toBe("");
  });

  it("shows a write's outcome under StrictMode, which mounts the page twice", async () => {
    listed = [row(1)];
    api.auto.set("list_blockers", () => ({ blockers: listed, active_count: listed.length, has_more: false }));
    render(
      <StrictMode>
        <Board>
          <BlockersPage openNav={() => {}} />
        </Board>
      </StrictMode>,
    );
    await act(async () => {});
    fireEvent.change(answerBox(), { target: { value: "yes" } });
    fireEvent.click(screen.getByText("Send answer"));
    expect(screen.getByText("Sending…")).toBeTruthy();
    await act(async () => api.take("answer_blocker").reject(new api.ApiError("someone answered first", 409)));
    expect(screen.getByText("someone answered first")).toBeTruthy();
  });

  it("moves the selection to the row now at its place when its row goes", async () => {
    expect(nearest(2, [1, 2, 3], [1, 3])).toBe(3);
    expect(nearest(3, [1, 2, 3], [1, 2])).toBe(2);
    await page([row(1), row(2), row(3)]);
    fireEvent.click(screen.getByText("question 2?"));
    await poll([row(1), row(3)]);
    expect(screen.getByText("question 3?", { selector: ".md p" })).toBeTruthy();
  });

  it("holds the actions for a moment when the selected blocker is replaced", async () => {
    await page([row(1)]);
    fireEvent.change(answerBox(), { target: { value: "for the old text" } });
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"] });
    await poll([row(1, 9, "an entirely new question?")]);
    expect(screen.getByText("Blocker updated.")).toBeTruthy();
    expect((screen.getByText("Send answer") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.keyDown(answerBox(), { key: "Enter" });
    expect(api.pending("answer_blocker")).toHaveLength(0);
    await act(async () => vi.advanceTimersByTime(REPLACED_GUARD_MS + 1));
    expect((screen.getByText("Send answer") as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(screen.getByText("Send answer"));
    expect(api.take("answer_blocker").req.id).toBe(9);
  });

  it("lists again after a write even when a listing was already out", async () => {
    let calls = 0;
    await page([row(1)]);
    api.auto.delete("list_blockers");
    fireEvent.click(screen.getByText("refresh"));
    fireEvent.click(screen.getByText("refresh"));
    const out = api.take("list_blockers");
    await act(async () => out.resolve({ blockers: [row(1)], active_count: 1, has_more: false }));
    calls = api.pending("list_blockers").length;
    expect(calls).toBe(1);
  });
});

const choiceInfo: ServerInfo = { ...INFO, capabilities: [...INFO.capabilities, BLOCKER_CHOICES] };
const choiceRow = (mode: number = BlockerChoiceMode.SelectOne, id = 1): Blocker => ({
  ...row(1, id),
  choices: {
    mode,
    options: [
      { id: "approve", label: "Approve", detail: "Continue the plan" },
      { id: "wait", label: "Wait", detail: null },
      { id: "decline", label: "Decline", detail: null },
    ],
    min: mode === BlockerChoiceMode.SelectMany ? 2 : null,
    max: mode === BlockerChoiceMode.SelectMany ? 2 : null,
  },
});
async function choicePage(rows: Blocker[] = [choiceRow()]) {
  api.auto.set("server_info", () => choiceInfo);
  await page(rows, choiceInfo);
}
const sendButton = () => screen.getByRole("button", { name: "Send answer" }) as HTMLButtonElement;
const checkbox = (name: string) => screen.getByRole("checkbox", { name }) as HTMLInputElement;

describe("structured blocker answers", () => {
  it("advances a confirmed option answer without repainting the old choices during refresh", async () => {
    await choicePage([choiceRow(), row(2)]);
    api.auto.delete("list_blockers");
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Approve" })));
    expect((screen.getByRole("button", { name: "Approve" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByRole("button", { name: "Approve" }).classList.contains("selected")).toBe(true);
    await act(async () => api.take("answer_blocker").resolve({ blocker: { ...choiceRow(), status: BlockerStatus.Answered } }));
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(screen.getByText("question 2?", { selector: ".md p" })).toBeTruthy();
    expect(api.pending("list_blockers")).toHaveLength(1);
  });

  it("sends a single pick immediately with its note frozen before the fresh capability check", async () => {
    await choicePage();
    api.auto.delete("server_info");
    fireEvent.change(answerBox(), { target: { value: "\n  keep this note\n" } });
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    const info = api.take("server_info");
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect((screen.getByRole("button", { name: "Wait" }) as HTMLButtonElement).disabled).toBe(true);
    expect(answerBox().readOnly).toBe(true);
    fireEvent.change(answerBox(), { target: { value: "changed" } });
    fireEvent.click(screen.getByRole("button", { name: "Wait" }));
    expect(api.pending("server_info")).toHaveLength(0);
    await act(async () => info.resolve(choiceInfo));
    const out = api.take("answer_blocker");
    expect(out.req.selected).toEqual(["approve"]);
    expect(out.req.answer).toBe("\n  keep this note\n");
    expect(loadKept()[1].selected).toEqual(["approve"]);
  });

  it("accepts a single pick without text, and still sends a note alone through Send", async () => {
    await choicePage();
    expect(sendButton().disabled).toBe(true);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Wait" })));
    const out = api.take("answer_blocker");
    expect(out.req.selected).toEqual(["wait"]);
    expect(out.req.answer).toBe("");
    await act(async () => out.reject(new api.ApiError("refused", 409)));
    fireEvent.change(answerBox(), { target: { value: "Another approach" } });
    fireEvent.click(sendButton());
    const note = api.take("answer_blocker");
    expect(note.req.answer).toBe("Another approach");
    expect(note.req.selected).toBeUndefined();
  });

  it("requires a valid checkbox count even with a note, and sends IDs in declared order", async () => {
    await choicePage([choiceRow(BlockerChoiceMode.SelectMany)]);
    fireEvent.change(answerBox(), { target: { value: "note" } });
    fireEvent.click(checkbox("Wait"));
    expect(sendButton().disabled).toBe(true);
    fireEvent.keyDown(answerBox(), { key: "Enter" });
    expect(api.pending("answer_blocker")).toHaveLength(0);
    fireEvent.click(checkbox("Approve"));
    expect(sendButton().disabled).toBe(false);
    expect(api.pending("answer_blocker")).toHaveLength(0);
    fireEvent.click(checkbox("Decline"));
    expect(sendButton().disabled).toBe(true);
    fireEvent.click(checkbox("Decline"));
    await act(async () => fireEvent.click(sendButton()));
    expect(api.take("answer_blocker").req.selected).toEqual(["approve", "wait"]);
  });

  it("can clear an incomplete selection and answer with only free text", async () => {
    await choicePage([choiceRow(BlockerChoiceMode.SelectMany)]);
    fireEvent.click(checkbox("Wait"));
    fireEvent.change(answerBox(), { target: { value: "None of these" } });
    expect(sendButton().disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Clear selection" }));
    expect(checkbox("Wait").checked).toBe(false);
    fireEvent.click(sendButton());
    expect(api.take("answer_blocker").req.selected).toBeUndefined();
  });

  it("keeps drafts on navigation and polls, but resets option IDs on replacement without stealing focus", async () => {
    const many = choiceRow(BlockerChoiceMode.SelectMany);
    await choicePage([many, row(2)]);
    fireEvent.click(checkbox("Wait"));
    fireEvent.change(answerBox(), { target: { value: "saved note" } });
    fireEvent.click(screen.getByText("question 2?", { selector: ".preview" }));
    fireEvent.click(screen.getByText("question 1?", { selector: ".preview" }));
    expect(checkbox("Wait").checked).toBe(true);
    const refresh = screen.getByText("refresh");
    refresh.focus();
    await poll([{ ...many }, row(2)]);
    expect(checkbox("Wait").checked).toBe(true);
    expect(document.activeElement).toBe(refresh);
    await poll([choiceRow(BlockerChoiceMode.SelectMany, 9), row(2)]);
    expect(checkbox("Wait").checked).toBe(false);
    expect(answerBox().value).toBe("saved note");
    expect(document.activeElement).toBe(refresh);
    expect(checkbox("Wait").disabled).toBe(true);
  });

  it("retries the exact frozen selection, note, version and key after replacement and remount", async () => {
    await choicePage([choiceRow(BlockerChoiceMode.SelectMany)]);
    fireEvent.click(checkbox("Wait"));
    fireEvent.click(checkbox("Approve"));
    fireEvent.change(answerBox(), { target: { value: "exact note" } });
    await act(async () => fireEvent.click(sendButton()));
    const first = api.take("answer_blocker");
    await act(async () => first.reject(new api.ApiError("timeout", 503)));
    vi.useFakeTimers();
    cleanup();
    await choicePage([choiceRow(BlockerChoiceMode.SelectMany, 9)]);
    expect(checkbox("Wait").disabled).toBe(true);
    expect(checkbox("Wait").checked).toBe(true);
    expect(answerBox().value).toBe("exact note");
    await act(async () => vi.advanceTimersByTime(REPLACED_GUARD_MS + 1));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry the same answer" })));
    expect(api.take("answer_blocker").req).toEqual(first.req);
  });

  it("refuses a selected write when fresh server info lacks the capability despite cached support", async () => {
    await choicePage();
    api.auto.set("server_info", () => INFO);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Approve" })));
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(screen.getByText(/cannot accept option selections/)).toBeTruthy();
    expect(loadKept()[1].state).toBe("refused");
  });

  it("keeps an earlier unconfirmed answer frozen when a retry's capability check fails", async () => {
    await choicePage();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Approve" })));
    const first = api.take("answer_blocker");
    await act(async () => first.reject(new api.ApiError("network", 0)));
    api.auto.set("server_info", () => INFO);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry the same answer" })));
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(loadKept()[1].state).toBe("unconfirmed");
    expect(loadKept()[1].key).toBe(first.req.request_key);
    expect(answerBox().readOnly).toBe(true);
  });

  it("does not POST under another sign-in after the capability check finishes", async () => {
    await choicePage();
    api.auto.delete("server_info");
    fireEvent.change(answerBox(), { target: { value: "ada note" } });
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    const info = api.take("server_info");
    cleanup();
    setDraftOwner("bob");
    saveDraft("blocker:1", "bob note");
    await act(async () => info.resolve(choiceInfo));
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(loadDraft("blocker:1", "bob")).toBe("bob note");
    expect(loadKept("bob")).toEqual({});
    expect(loadKept("ada")[1].state).toBe("refused");
  });

  it("keeps choice controls read-only when the blocker cannot be answered", async () => {
    await choicePage([{ ...choiceRow(), can_answer: false }]);
    expect((screen.getByRole("button", { name: "Approve" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    expect(api.pending("answer_blocker")).toHaveLength(0);
    expect(api.pending("server_info")).toHaveLength(0);
  });
});

describe("blockers and goals", () => {
  const goalInfo: ServerInfo = { ...INFO, capabilities: [...INFO.capabilities, "agent-goal.v1"] };
  const zed = (goal: Agent["goal"]) =>
    ({ name: "Zed", owner: "ada", id: 101, groups: ["crew"], status: null, effort: null, goal, goal_reported_at: "2026-11-05T08:00:00Z" }) as unknown as Agent;
  const blocked = (blocker_id: number) => ({
    objective: "Ship the release\nthen tag it",
    status: GoalStatus.Blocked,
    set_by: "ada",
    set_at: "2026-11-05T09:00:00Z",
    iteration: 4,
    budget: 50,
    reason: "which branch?",
    evidence: "",
    wake_at: null,
    changed_by: "agent",
    blocker_id,
  });
  const show = async (agent: Agent, info: ServerInfo = goalInfo) => {
    api.auto.set("list_agents", () => ({ agents: [agent], humans: [] }));
    // A later version of the chain that starts at #1, from the agent.
    const asked = row(1, 5);
    await page([{ ...asked, creator: { ...asked.creator!, kind: Kind.Agent } }], info);
  };

  it("says when the asking agent's goal waits on the blocker's chain", async () => {
    await show(zed(blocked(1)));
    const notice = document.querySelector(".notice.warning")!;
    expect(notice.textContent).toContain("Blocking Zed's goal: answering it lets the goal continue.");
    expect(notice.querySelector(".blocker-blocked-goal")?.textContent).toBe("Ship the release\nthen tag it");
    expect(screen.queryByText("Not blocking a goal.")).toBeNull();
  });

  it.each([
    ["another blocker", blocked(9)],
    ["a goal that is not blocked", { ...blocked(1), status: GoalStatus.Active }],
    ["no goal", null],
  ])("says it blocks no goal for %s", async (_, goal) => {
    await show(zed(goal));
    expect(screen.getByText("Not blocking a goal.")).toBeTruthy();
    expect(document.querySelector(".notice.warning")).toBeNull();
  });

  it("says nothing when a blocked goal does not name its blocker", async () => {
    await show(zed({ ...blocked(1), blocker_id: null }));
    expect(document.querySelector(".notice.warning")).toBeNull();
    expect(screen.queryByText("Not blocking a goal.")).toBeNull();
  });

  it("says nothing about goals to a server without them", async () => {
    await show(zed(blocked(1)), INFO);
    expect(document.querySelector(".notice.warning")).toBeNull();
    expect(screen.queryByText("Not blocking a goal.")).toBeNull();
  });
});

describe("blockers revision", () => {
  it("lists when the summary stream's revision changes, and polls only as a backstop", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    await page([row(1)]);
    let listings = 0;
    api.auto.set("list_blockers", () => {
      listings += 1;
      return { blockers: listed, active_count: listed.length, has_more: false };
    });
    const summary = async (blockers_revision: number) => {
      act(() => api.stream("summary").push({ agents: [], notes_revision: 0, blockers_revision }));
      await act(async () => {});
    };
    await summary(5);
    expect(listings).toBe(1);
    await summary(5);
    expect(listings).toBe(1);
    // The 3 s poll stays quiet while the stream reports changes.
    await act(async () => vi.advanceTimersByTimeAsync(30_000));
    expect(listings).toBe(1);
    await summary(6);
    expect(listings).toBe(2);
    // A listing still runs once a minute, for changes the revision misses.
    await act(async () => vi.advanceTimersByTimeAsync(61_000));
    expect(listings).toBe(3);
  });

  it("keeps polling every 3 s for a server without the revision", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    await page([row(1)]);
    let listings = 0;
    api.auto.set("list_blockers", () => {
      listings += 1;
      return { blockers: listed, active_count: listed.length, has_more: false };
    });
    act(() => api.stream("summary").push({ agents: [], notes_revision: 0 }));
    await act(async () => vi.advanceTimersByTimeAsync(9_100));
    expect(listings).toBe(3);
  });
});
