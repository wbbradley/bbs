import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef, useState, type ReactNode } from "react";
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
  // On-device recognition: what `available()` answers, and how `install()` goes.
  static available = vi.fn(async (_: { langs: string[]; processLocally?: boolean }): Promise<string> => "available");
  static install = vi.fn(async (_: { langs: string[]; processLocally?: boolean }): Promise<boolean> => true);
  continuous = false;
  interimResults = false;
  lang = "";
  // An accessor on the prototype, as the browser defines it.
  private local = false;
  get processLocally() {
    return this.local;
  }
  set processLocally(on: boolean) {
    this.local = on;
  }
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
  /** The recognizer's latest guess: earlier finals stay, the rest is replaced. */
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
function Field({ initial = "", maxLength }: { initial?: string; maxLength?: number }) {
  const [value, setValue] = useState(initial);
  const area = useRef<HTMLTextAreaElement>(null);
  return (
    <div className="dictate">
      <textarea aria-label="field" ref={area} maxLength={maxLength} value={value} onChange={(e) => setValue(e.target.value)} />
      <MicButton target={area} value={value} onChange={setValue} />
    </div>
  );
}

const field = () => screen.getByLabelText("field") as HTMLTextAreaElement;
const mic = () => screen.getByRole("button", { name: /dictat/i });
const noMic = () => screen.queryByRole("button", { name: /dictat/i });

/** Lets the availability check and React settle. */
const settle = () => act(async () => {});

/** Renders, then waits for the on-device check. */
async function show(ui: ReactNode) {
  render(ui);
  await settle();
}

beforeEach(() => {
  resetDictationModes();
  FakeRecognition.all = [];
  FakeRecognition.failStart = null;
  FakeRecognition.available.mockReset().mockResolvedValue("available");
  FakeRecognition.install.mockReset().mockResolvedValue(true);
  localStorage.clear();
  setDraftOwner("ada");
  vi.stubGlobal("webkitSpeechRecognition", FakeRecognition);
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it("is hidden where the browser has no speech recognition", async () => {
  vi.unstubAllGlobals();
  await show(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={async () => true} />);
  expect(screen.getByPlaceholderText("reply")).toBeTruthy();
  expect(noMic()).toBeNull();
});

it("is hidden where speech recognition is not on-device (Safari, older Chrome)", async () => {
  class Remote {}
  vi.stubGlobal("webkitSpeechRecognition", Remote);
  await show(<Field />);
  expect(noMic()).toBeNull();
});

it("is hidden where the browser lacks processLocally, so audio could leave the device", async () => {
  class NoLocal {
    static available = FakeRecognition.available;
    static install = FakeRecognition.install;
  }
  vi.stubGlobal("webkitSpeechRecognition", NoLocal);
  await show(<Field />);
  expect(noMic()).toBeNull();
  expect(FakeRecognition.available).not.toHaveBeenCalled();
});

it("is hidden where the language cannot be recognized on this device, or the check fails", async () => {
  FakeRecognition.available.mockResolvedValue("unavailable");
  await show(<Field />);
  expect(noMic()).toBeNull();
  cleanup();
  resetDictationModes();
  FakeRecognition.available.mockRejectedValue(new Error("blocked"));
  await show(<Field />);
  expect(noMic()).toBeNull();
});

it("is hidden while the check runs, so no button appears and then vanishes", async () => {
  FakeRecognition.available.mockReturnValue(new Promise(() => {}));
  await show(<Field />);
  expect(noMic()).toBeNull();
});

it("listens on this device, continuously, with interim results", async () => {
  class Standard extends FakeRecognition {}
  vi.stubGlobal("SpeechRecognition", Standard);
  await show(<Field />);
  expect(FakeRecognition.available).toHaveBeenCalledWith({ langs: [navigator.language], processLocally: true });
  expect(mic().title).toMatch(/recognized on this device and stays in this browser/);
  fireEvent.click(mic());
  expect(last()).toBeInstanceOf(Standard);
  expect(last()).toMatchObject({
    continuous: true,
    interimResults: true,
    processLocally: true,
    lang: navigator.language,
    started: true,
  });
  expect(mic().getAttribute("aria-pressed")).toBe("true");
  expect(mic().getAttribute("aria-label")).toBe("Stop dictation");
  expect(mic().textContent).toBe("● Listening");
});

it("offers the one-time speech pack download from the button, then listens on this device", async () => {
  let finish!: (ok: boolean) => void;
  FakeRecognition.available.mockResolvedValue("downloadable");
  FakeRecognition.install.mockReturnValue(new Promise((resolve) => (finish = resolve)));
  await show(<Field />);
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  expect(mic().textContent).toBe("🎙 Set up");
  fireEvent.click(mic());
  expect(FakeRecognition.install).toHaveBeenCalledWith({ langs: [navigator.language], processLocally: true });
  expect(FakeRecognition.all).toHaveLength(0);
  expect(mic().textContent).toBe("Downloading…");
  expect((mic() as HTMLButtonElement).disabled).toBe(true);
  await act(async () => finish(true));
  expect(mic().textContent).toBe("🎙");
  fireEvent.click(mic());
  expect(last()).toMatchObject({ processLocally: true, started: true });
});

it("says when the download fails and offers it again", async () => {
  FakeRecognition.available.mockResolvedValue("downloadable");
  FakeRecognition.install.mockResolvedValue(false);
  await show(<Field />);
  fireEvent.click(mic());
  await settle();
  expect(screen.getByRole("alert").textContent).toBe(`The speech pack for ${navigator.language} could not be downloaded.`);
  expect(FakeRecognition.available).toHaveBeenCalledTimes(2);
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  expect(FakeRecognition.all).toHaveLength(0);
});

it("asks to set up again when the speech pack is missing at start", async () => {
  await show(<Field />);
  FakeRecognition.available.mockResolvedValue("downloadable");
  fireEvent.click(mic());
  last().fail("service-not-allowed");
  await settle();
  expect(screen.getByRole("alert").textContent).toBe("On-device speech recognition is not ready. Click to set it up.");
  expect(mic().getAttribute("aria-label")).toBe("Set up dictation on this device");
  expect(FakeRecognition.all).toHaveLength(1);
});

it("checks each language once for every button on the page", async () => {
  await show(
    <>
      <Field />
      <Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={async () => true} />
    </>,
  );
  expect(FakeRecognition.available).toHaveBeenCalledTimes(1);
  expect(screen.getAllByRole("button", { name: "Dictate" })).toHaveLength(2);
});

it("inserts interim words at the cursor live, then the final words in their place", async () => {
  await show(<Field initial="hello world" />);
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

it("replaces a selection, and keeps words still shown when it ends", async () => {
  await show(<Field initial="say THIS please" />);
  field().focus();
  field().setSelectionRange(4, 8);
  fireEvent.click(mic());
  last().hear("that", false);
  expect(field().value).toBe("say that please");
  last().end();
  expect(field().value).toBe("say that please");
  expect(mic().getAttribute("aria-pressed")).toBe("false");
});

it("stops on a second click and on Esc, and Esc does not close the dialog", async () => {
  const close = vi.fn();
  await show(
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
  await show(<Composer draftKey="agent:Mateo" placeholder="reply" onSubmit={submit} />);
  const box = screen.getByPlaceholderText("reply") as HTMLTextAreaElement;
  fireEvent.click(mic());
  last().hear("ship it", true);
  last().end();
  expect(box.value).toBe("ship it");
  expect(submit).not.toHaveBeenCalled();
});

it("stops where it is when the field is edited by hand", async () => {
  await show(<Field />);
  fireEvent.click(mic());
  const r = last();
  r.hear("one", true);
  fireEvent.change(field(), { target: { value: "one, typed" } });
  expect(r.aborted).toBe(true);
  expect(mic().getAttribute("aria-pressed")).toBe("false");
  r.hear("two", true);
  expect(field().value).toBe("one, typed");
});

it("keeps to the field's maxLength, then stops and says the box is full", async () => {
  await show(<Field initial="note: !" maxLength={20} />);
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

it("shows a permission error, clears it, and listens again on the next click", async () => {
  await show(<Field />);
  vi.useFakeTimers();
  fireEvent.click(mic());
  last().fail("not-allowed");
  expect(screen.getByRole("alert").textContent).toBe("Microphone access is blocked for this site.");
  expect(mic().getAttribute("aria-pressed")).toBe("false");

  fireEvent.click(mic());
  expect(screen.queryByRole("alert")).toBeNull();
  expect(last().started).toBe(true);
  last().hear("back again", true);
  expect(field().value).toBe("back again");

  last().fail("audio-capture");
  expect(screen.getByRole("alert").textContent).toBe("No microphone was found.");
  act(() => vi.advanceTimersByTime(ERROR_MS));
  expect(screen.queryByRole("alert")).toBeNull();
});

it("shows a recognition that cannot start, and an unknown error by its code", async () => {
  await show(<Field />);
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
