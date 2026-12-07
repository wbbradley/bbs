import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Composer } from "./components/Composer";
import { Dialog } from "./components/Dialog";
import {
  ERROR_MS,
  MicButton,
  resetDictationModes,
  type RecognitionErrorEvent,
  type RecognitionResultEvent,
} from "./components/Dictation";
import { setDraftOwner } from "./util";

/** A stand-in for the browser's SpeechRecognition, driven by the test. */
class FakeRecognition {
  static all: FakeRecognition[] = [];
  static failStart: Error | null = null;
  continuous = false;
  interimResults = false;
  lang = "";
  processLocally?: boolean;
  onresult: ((e: RecognitionResultEvent) => void) | null = null;
  onerror: ((e: RecognitionErrorEvent) => void) | null = null;
  onend: (() => void) | null = null;
  started = false;
  stopped = false;
  aborted = false;
  private results: { transcript: string; isFinal: boolean }[] = [];
  constructor() {
    FakeRecognition.all.push(this);
  }
  start() {
    if (FakeRecognition.failStart) throw FakeRecognition.failStart;
    this.started = true;
  }
  stop() {
    this.stopped = true;
  }
  abort() {
    this.aborted = true;
  }
  /** The service's latest guess: earlier finals stay, the rest is replaced. */
  hear(transcript: string, isFinal: boolean) {
    const first = this.results.findIndex((r) => !r.isFinal);
    const index = first === -1 ? this.results.length : first;
    this.results = [...this.results.slice(0, index), { transcript, isFinal }];
    const results = this.results.map((r) => Object.assign([{ transcript: r.transcript }], { isFinal: r.isFinal }));
    act(() => this.onresult?.({ resultIndex: index, results }));
  }
  fail(error: string) {
    act(() => {
      this.onerror?.({ error });
      this.onend?.();
    });
  }
  end() {
    act(() => this.onend?.());
  }
}

function last(): FakeRecognition {
  return FakeRecognition.all[FakeRecognition.all.length - 1];
}

/** A controlled field with the button, as each page wires it. */
function Field({
  initial = "",
  onChange,
  maxLength,
}: {
  initial?: string;
  onChange?: (v: string) => void;
  maxLength?: number;
}) {
  const [value, setValue] = useState(initial);
  const area = useRef<HTMLTextAreaElement>(null);
  const set = (v: string) => {
    setValue(v);
    onChange?.(v);
  };
  return (
    <div className="dictate">
      <textarea aria-label="field" ref={area} maxLength={maxLength} value={value} onChange={(e) => set(e.target.value)} />
      <MicButton target={area} value={value} onChange={set} />
    </div>
  );
}

const field = () => screen.getByLabelText("field") as HTMLTextAreaElement;
const mic = () => screen.getByRole("button", { name: /dictat/i });

beforeEach(() => {
  resetDictationModes();
  FakeRecognition.all = [];
  FakeRecognition.failStart = null;
  localStorage.clear();
  setDraftOwner("ada");
  vi.stubGlobal("webkitSpeechRecognition", FakeRecognition);
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it("is hidden where the browser has no speech recognition", () => {
  vi.unstubAllGlobals();
  render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={async () => true} />);
  expect(screen.getByPlaceholderText("reply")).toBeTruthy();
  expect(screen.queryByRole("button", { name: /dictat/i })).toBeNull();
});

it("prefers the standard constructor and listens continuously with interim results", () => {
  class Standard extends FakeRecognition {}
  vi.stubGlobal("SpeechRecognition", Standard);
  render(<Field />);
  fireEvent.click(mic());
  expect(last()).toBeInstanceOf(Standard);
  expect(last()).toMatchObject({ continuous: true, interimResults: true, started: true });
  expect(mic().getAttribute("aria-pressed")).toBe("true");
  expect(mic().getAttribute("aria-label")).toBe("Stop dictation");
});

it("inserts interim words at the cursor live, then the final words in their place", () => {
  render(<Field initial="hello world" />);
  field().focus();
  field().setSelectionRange(5, 5);
  fireEvent.click(mic());
  expect(document.activeElement).toBe(field());

  last().hear("big", false);
  expect(field().value).toBe("hello big world");
  last().hear("bright", false);
  expect(field().value).toBe("hello bright world");
  last().hear("bright red", true);
  expect(field().value).toBe("hello bright red world");
  expect(field().selectionStart).toBe("hello bright red".length);
  last().hear("dog", false);
  expect(field().value).toBe("hello bright red dog world");
  last().hear("dog", true);
  expect(field().value).toBe("hello bright red dog world");
  expect(field().selectionStart).toBe("hello bright red dog".length);
});

it("replaces a selection, and keeps words still shown when it ends", () => {
  render(<Field initial="say THIS please" />);
  field().focus();
  field().setSelectionRange(4, 8);
  fireEvent.click(mic());
  last().hear("that", false);
  expect(field().value).toBe("say that please");
  last().end();
  expect(field().value).toBe("say that please");
  expect(mic().getAttribute("aria-pressed")).toBe("false");
});

it("stops on a second click and on Esc, and Esc does not close the dialog", () => {
  const close = vi.fn();
  render(
    <Dialog title="t" onClose={close}>
      <Field />
    </Dialog>,
  );
  fireEvent.click(mic());
  fireEvent.click(mic());
  expect(last().stopped).toBe(true);
  last().end();

  fireEvent.click(mic());
  const second = last();
  fireEvent.keyDown(field(), { key: "Escape" });
  expect(second.stopped).toBe(true);
  expect(close).not.toHaveBeenCalled();
  second.end();
  expect(mic().getAttribute("aria-pressed")).toBe("false");

  // Not listening: Esc closes the dialog as before.
  fireEvent.keyDown(field(), { key: "Escape" });
  expect(close).toHaveBeenCalledOnce();
});

it("never sends: the composer's draft holds the words until Enter", async () => {
  const submit = vi.fn(async () => true);
  render(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={submit} />);
  const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
  fireEvent.click(mic());
  last().hear("ship it", true);
  last().end();
  expect(box.value).toBe("ship it");
  expect(submit).not.toHaveBeenCalled();
});

it("stops where it is when the field is edited by hand", () => {
  render(<Field />);
  fireEvent.click(mic());
  const r = last();
  r.hear("one", true);
  fireEvent.change(field(), { target: { value: "one, typed" } });
  expect(r.aborted).toBe(true);
  expect(mic().getAttribute("aria-pressed")).toBe("false");
  r.hear("two", true);
  expect(field().value).toBe("one, typed");
});

it("shows a permission error, clears it, and listens again on the next click", () => {
  vi.useFakeTimers();
  render(<Field />);
  fireEvent.click(mic());
  last().fail("not-allowed");
  expect(screen.getByRole("alert").textContent).toBe("Microphone access is blocked for this site.");
  expect(mic().getAttribute("aria-pressed")).toBe("false");

  fireEvent.click(mic());
  expect(screen.queryByRole("alert")).toBeNull();
  expect(last().started).toBe(true);
  last().hear("back again", true);
  expect(field().value).toBe("back again");

  last().fail("network");
  expect(screen.getByRole("alert").textContent).toBe("Speech recognition needs a network connection.");
  act(() => vi.advanceTimersByTime(ERROR_MS));
  expect(screen.queryByRole("alert")).toBeNull();
});

it("shows a recognition that cannot start, and an unknown error by its code", () => {
  render(<Field />);
  FakeRecognition.failStart = new Error("recognition has already started");
  fireEvent.click(mic());
  expect(screen.getByRole("alert").textContent).toBe("recognition has already started");
  expect(mic().getAttribute("aria-pressed")).toBe("false");

  FakeRecognition.failStart = null;
  fireEvent.click(mic());
  last().fail("bad-grammar");
  expect(screen.getByRole("alert").textContent).toBe("Speech recognition failed (bad-grammar).");
  // An abort is ours; it is not reported.
  fireEvent.click(mic());
  last().fail("aborted");
  expect(screen.queryByRole("alert")).toBeNull();
});

/** A browser with on-device recognition: `available()` answers `answer`. */
function onDevice(answer: string | Promise<string>, installs: () => Promise<boolean> = async () => true) {
  const available = vi.fn(() => Promise.resolve(answer));
  const install = vi.fn(installs);
  class Local extends FakeRecognition {
    static available = available;
    static install = install;
  }
  vi.stubGlobal("SpeechRecognition", Local);
  return { available, install };
}

/** Lets the availability check and React settle. */
const settle = () => act(async () => {});

it("recognizes on this device where the browser offers it", async () => {
  const { available } = onDevice("available");
  render(<Field />);
  await settle();
  expect(available).toHaveBeenCalledWith({ langs: [navigator.language], processLocally: true });
  expect(mic().textContent).toBe("🎙");
  expect(mic().title).toMatch(/on this device/);
  fireEvent.click(mic());
  expect(last()).toMatchObject({ processLocally: true, lang: navigator.language, started: true });
  expect(mic().textContent).toBe("● Listening");
});

it("offers the one-time speech pack download from the button, then listens on this device", async () => {
  let finish!: (ok: boolean) => void;
  const { install } = onDevice("downloadable", () => new Promise((resolve) => (finish = resolve)));
  render(<Field />);
  await settle();
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  fireEvent.click(mic());
  expect(install).toHaveBeenCalledWith({ langs: [navigator.language], processLocally: true });
  expect(FakeRecognition.all).toHaveLength(0);
  expect(mic().textContent).toBe("Downloading…");
  expect((mic() as HTMLButtonElement).disabled).toBe(true);
  await act(async () => finish(true));
  expect(mic().textContent).toBe("🎙");
  fireEvent.click(mic());
  expect(last()).toMatchObject({ processLocally: true, started: true });
});

it("says when the download fails and does not switch to the browser's service", async () => {
  const { available } = onDevice("downloadable", async () => false);
  render(<Field />);
  await settle();
  fireEvent.click(mic());
  await settle();
  expect(screen.getByRole("alert").textContent).toBe(`The speech pack for ${navigator.language} could not be downloaded.`);
  expect(available).toHaveBeenCalledTimes(2);
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  expect(FakeRecognition.all).toHaveLength(0);
});

it("falls back to the browser's service where on-device is unavailable, and says so", async () => {
  onDevice("unavailable");
  render(<Field />);
  await settle();
  expect(mic().textContent).toBe("🎙☁");
  expect(mic().className).toContain("cloud");
  expect(mic().title).toMatch(/Google's or Microsoft's servers; Safari uses Apple's/);
  fireEvent.click(mic());
  expect(last().processLocally).toBeUndefined();
  expect(mic().textContent).toBe("● Listening ☁");
});

it("uses the browser's service, marked, where there is no on-device API (Safari, older Chrome)", () => {
  render(<Field />);
  expect(mic().textContent).toBe("🎙☁");
  expect(mic().title).toMatch(/browser's recognition service/);
});

it("treats a failed availability check as no on-device recognition", async () => {
  onDevice(Promise.reject(new Error("blocked")));
  render(<Field />);
  await settle();
  expect(mic().textContent).toBe("🎙☁");
});

it("asks to set up again when the speech pack is missing at start, never using the cloud unasked", async () => {
  const { available } = onDevice("available");
  render(<Field />);
  await settle();
  available.mockResolvedValue("downloadable");
  fireEvent.click(mic());
  last().fail("service-not-allowed");
  await settle();
  expect(screen.getByRole("alert").textContent).toBe("On-device speech recognition is not ready. Click to set it up.");
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  expect(FakeRecognition.all).toHaveLength(1);
});

it("checks each language once for every button on the page", async () => {
  const { available } = onDevice("available");
  render(
    <>
      <Field />
      <Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={async () => true} />
    </>,
  );
  await settle();
  expect(available).toHaveBeenCalledTimes(1);
  expect(screen.getAllByRole("button", { name: "Dictate" })).toHaveLength(2);
});

it("keeps to the field's maxLength, then stops and says the box is full", () => {
  render(<Field initial="note: !" maxLength={20} />);
  field().focus();
  field().setSelectionRange(6, 6);
  fireEvent.click(mic());
  const r = last();
  r.hear("short", false);
  expect(field().value).toBe("note: short !");
  r.hear("a much longer sentence", false);
  expect(field().value).toBe("note: a much longe !");
  expect(field().value.length).toBe(20);
  expect(r.aborted).toBe(true);
  expect(mic().getAttribute("aria-pressed")).toBe("false");
  expect(screen.getByRole("alert").textContent).toBe("This box is full (20 characters).");
});
