import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Composer } from "./Composer";
import { setDraftOwner } from "../util";

beforeEach(() => { localStorage.clear(); setDraftOwner("ada"); });
afterEach(cleanup);

it("keeps modified/IME Enter as text and sends the exact draft once until settled", async () => {
  let finish!: (accepted: boolean) => void;
  const submit = vi.fn(() => new Promise<boolean>((resolve) => { finish = resolve; }));
  render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={submit} />);
  const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
  fireEvent.change(box, { target: { value: "\nfirst\nsecond" } });
  for (const modifier of [{ shiftKey: true }, { altKey: true }, { isComposing: true }, { keyCode: 229 }]) {
    expect(fireEvent.keyDown(box, { key: "Enter", ...modifier })).toBe(true);
    expect(submit).not.toHaveBeenCalled();
  }
  expect(fireEvent.keyDown(box, { key: "Enter" })).toBe(false);
  expect(submit).toHaveBeenCalledExactlyOnceWith("\nfirst\nsecond", []);
  fireEvent.keyDown(box, { key: "Enter" });
  expect(submit).toHaveBeenCalledTimes(1);
  await act(async () => finish(false));
  expect(box.value).toBe("\nfirst\nsecond");
});

it("refits a wrapped draft when its width changes and keeps an empty placeholder to one row", () => {
  let width = 600;
  let notify!: () => void;
  vi.spyOn(HTMLTextAreaElement.prototype, "clientWidth", "get").mockImplementation(() => width);
  vi.spyOn(HTMLTextAreaElement.prototype, "scrollHeight", "get").mockImplementation(function (this: HTMLTextAreaElement) {
    // Browser layout is absent in jsdom; model wrapping and a tall placeholder.
    return this.value ? Math.ceil(this.value.length / (width / 10)) * 20 + 4 : 204;
  });
  vi.stubGlobal("ResizeObserver", class {
    constructor(callback: () => void) { notify = callback; }
    observe() {}
    disconnect() {}
  });
  try {
    render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={vi.fn(async () => true)} />);
    const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
    expect(box.style.height).toBe("auto");
    fireEvent.change(box, { target: { value: "x".repeat(120) } });
    expect(box.style.height).toBe("44px");
    width = 300;
    act(() => notify());
    expect(box.style.height).toBe("84px");
    width = 600;
    act(() => notify());
    expect(box.style.height).toBe("44px");
    fireEvent.change(box, { target: { value: "" } });
    expect(box.style.height).toBe("auto");
  } finally {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  }
});

it("hides the scrollbar until max-height caps the box", () => {
  const cap = 84;
  vi.spyOn(HTMLTextAreaElement.prototype, "scrollHeight", "get").mockImplementation(function (this: HTMLTextAreaElement) {
    return Math.ceil(this.value.length / 60) * 20 + 4;
  });
  // max-height, which jsdom does not apply. The border box is 2px taller than the client box.
  const outer = (area: HTMLTextAreaElement) => Math.min(parseFloat(area.style.height) || 26, cap);
  vi.spyOn(HTMLTextAreaElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLTextAreaElement) {
    return outer(this);
  });
  vi.spyOn(HTMLTextAreaElement.prototype, "clientHeight", "get").mockImplementation(function (this: HTMLTextAreaElement) {
    return outer(this) - 2;
  });
  try {
    render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={vi.fn(async () => true)} />);
    const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
    fireEvent.change(box, { target: { value: "x".repeat(120) } });
    expect(box.style.overflowY).toBe("hidden");
    fireEvent.change(box, { target: { value: "x".repeat(600) } });
    expect(box.style.overflowY).toBe("auto");
    fireEvent.change(box, { target: { value: "x".repeat(61) } });
    expect(box.style.overflowY).toBe("hidden");
  } finally {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  }
});

it("saves for later on ⌘- or Ctrl-Enter when offered, and sends on them otherwise", async () => {
  const submit = vi.fn(async () => true);
  const later = vi.fn(async () => true);
  render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={submit} onLater={later} />);
  const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
  expect(screen.getByText(/(⌘|Ctrl)-Enter saves for later/)).toBeTruthy();
  for (const modifier of [{ metaKey: true }, { ctrlKey: true }]) {
    fireEvent.change(box, { target: { value: "after lunch" } });
    await act(async () => { expect(fireEvent.keyDown(box, { key: "Enter", ...modifier })).toBe(false); });
    expect(box.value).toBe("");
  }
  expect(later).toHaveBeenCalledTimes(2);
  expect(later).toHaveBeenCalledWith("after lunch");
  expect(submit).not.toHaveBeenCalled();
  // IME entry and Shift stay text.
  fireEvent.change(box, { target: { value: "x" } });
  expect(fireEvent.keyDown(box, { key: "Enter", ctrlKey: true, isComposing: true })).toBe(true);
  expect(fireEvent.keyDown(box, { key: "Enter", metaKey: true, shiftKey: true })).toBe(true);
  expect(later).toHaveBeenCalledTimes(2);
  cleanup();

  // Without onLater nothing changes: ⌘-Enter sends, and the hint says nothing of it.
  render(<Composer draftKey="agent:Ada" placeholder="plain" onSubmit={submit} />);
  const plain = screen.getByPlaceholderText("plain") as HTMLTextAreaElement;
  expect(screen.queryByText(/saves for later/)).toBeNull();
  fireEvent.change(plain, { target: { value: "now" } });
  await act(async () => { fireEvent.keyDown(plain, { key: "Enter", metaKey: true }); });
  expect(submit).toHaveBeenCalledExactlyOnceWith("now", []);
});
