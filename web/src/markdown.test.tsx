import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BlockerBody } from "./components/BlockerBody";
import { Markdown } from "./Markdown";
import { BlockerStatus, type Blocker } from "./types";

const fenced = "Run this:\n\n```sh\nkubectl -n bbs get pods\n  echo \"$HOME\" <done>\n```\n\nThen `inline` too.";

describe("code block copy", () => {
  let writeText: ReturnType<typeof vi.fn>;
  beforeEach(() => {
    writeText = vi.fn(() => Promise.resolve());
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("copies a fenced block's raw text, without the closing newline", async () => {
    render(<Markdown text={fenced} copyCode />);
    expect(screen.getAllByRole("button", { name: "Copy" })).toHaveLength(1);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    expect(writeText).toHaveBeenCalledWith('kubectl -n bbs get pods\n  echo "$HOME" <done>');
    expect(screen.getByRole("button", { name: "Copied" })).toBeTruthy();
  });

  it("returns to Copy after a moment, and says when the copy fails", async () => {
    vi.useFakeTimers();
    render(<Markdown text={fenced} copyCode />);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    act(() => vi.advanceTimersByTime(1500));
    expect(screen.getByRole("button", { name: "Copy" })).toBeTruthy();
    writeText.mockImplementationOnce(() => Promise.reject(new Error("denied")));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    expect(screen.getByRole("button", { name: "Copy failed" })).toBeTruthy();
  });

  it("reports a failure when the clipboard is unavailable, outside a secure context", async () => {
    Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true });
    render(<Markdown text={fenced} copyCode />);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    expect(screen.getByRole("button", { name: "Copy failed" })).toBeTruthy();
  });

  it("calls onCopied once the text is on the clipboard, and not when the copy fails", async () => {
    const onCopied = vi.fn();
    render(<Markdown text={fenced} copyCode onCopied={onCopied} />);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    expect(onCopied).toHaveBeenCalledTimes(1);
    cleanup();
    writeText.mockImplementationOnce(() => Promise.reject(new Error("denied")));
    render(<Markdown text={fenced} copyCode onCopied={onCopied} />);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Copy" })));
    expect(onCopied).toHaveBeenCalledTimes(1);
  });

  it("adds no button unless asked, as in messages", () => {
    render(<Markdown text={fenced} />);
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("is on in blocker details", () => {
    const b: Blocker = {
      id: 1, root_id: 1, creator: { id: 10, kind: 1, name: "Mateo", owner: "ada" },
      body: fenced, created_at: "2026-10-31T12:00:00Z", replaces: null, replaced_by: null,
      status: BlockerStatus.Open, can_answer: true, can_cancel: true, outcome: null,
    };
    render(<BlockerBody b={b} />);
    expect(screen.getByRole("button", { name: "Copy" })).toBeTruthy();
  });
});
