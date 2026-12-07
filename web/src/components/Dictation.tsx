import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore, type RefObject } from "react";

/** The parts of the Web Speech API this uses; TypeScript's DOM library lacks it. */
interface Alternative {
  transcript: string;
}
interface Result {
  readonly isFinal: boolean;
  readonly length: number;
  [index: number]: Alternative;
}
export interface RecognitionResultEvent {
  readonly resultIndex: number;
  readonly results: { readonly length: number; [index: number]: Result };
}
export interface RecognitionErrorEvent {
  readonly error: string;
}
export interface Recognition {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  processLocally?: boolean;
  onresult: ((e: RecognitionResultEvent) => void) | null;
  onerror: ((e: RecognitionErrorEvent) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}
/** "available", "downloadable", "downloading" or "unavailable". */
type Availability = string;
interface LanguageOptions {
  langs: string[];
  processLocally?: boolean;
}
interface RecognitionConstructor {
  new (): Recognition;
  // On-device recognition (Chrome 139 and later).
  available?: (options: LanguageOptions) => Promise<Availability>;
  install?: (options: LanguageOptions) => Promise<boolean>;
}

/** The browser's speech recognition, or null where it has none (Firefox). */
export function recognitionConstructor(): RecognitionConstructor | null {
  const w = globalThis as unknown as {
    SpeechRecognition?: RecognitionConstructor;
    webkitSpeechRecognition?: RecognitionConstructor;
  };
  return w.SpeechRecognition ?? w.webkitSpeechRecognition ?? null;
}

/**
 * Where speech goes for a language. On this device is preferred; the browser's
 * service is used only where on-device recognition is not offered, and the
 * button says so.
 */
export type Mode = "checking" | "local" | "install" | "installing" | "cloud";

// One availability check per language, shared by every button on the page.
const modes = new Map<string, Mode>();
const listeners = new Set<() => void>();
function setMode(lang: string, mode: Mode) {
  modes.set(lang, mode);
  for (const f of listeners) f();
}
function subscribe(f: () => void) {
  listeners.add(f);
  return () => listeners.delete(f);
}

/** Forgets every language's mode; for tests. */
export function resetDictationModes() {
  modes.clear();
}

function check(Ctor: RecognitionConstructor, lang: string) {
  if (!Ctor.available || !Ctor.install) return setMode(lang, "cloud");
  setMode(lang, "checking");
  Ctor.available({ langs: [lang], processLocally: true }).then(
    (a) => setMode(lang, a === "available" ? "local" : a === "unavailable" ? "cloud" : "install"),
    () => setMode(lang, "cloud"),
  );
}

function useMode(Ctor: RecognitionConstructor | null, lang: string): Mode {
  const mode = useSyncExternalStore(subscribe, () => modes.get(lang));
  useEffect(() => {
    if (Ctor && !modes.has(lang)) check(Ctor, lang);
  }, [Ctor, lang]);
  if (mode) return mode;
  // Without the on-device methods there is nothing to check.
  return Ctor && (!Ctor.available || !Ctor.install) ? "cloud" : "checking";
}

const ERRORS: Record<string, string> = {
  "not-allowed": "Microphone access is blocked for this site.",
  "service-not-allowed": "Speech recognition is blocked in this browser.",
  "audio-capture": "No microphone was found.",
  network: "Speech recognition needs a network connection.",
  "no-speech": "No speech was heard.",
  "language-not-supported": "Speech recognition does not support this language.",
};

const STOP = "Click again or press Esc to stop.";
const CLOUD =
  "Speech goes to the browser's recognition service: in Chrome or Edge that is usually Google's or " +
  "Microsoft's servers; Safari uses Apple's. On-device recognition is not available here.";

function title(mode: Mode, listening: boolean, lang: string): string {
  if (listening) return mode === "cloud" ? `Listening. ${CLOUD} ${STOP}` : `Listening on this device. ${STOP}`;
  switch (mode) {
    case "local":
      return `Dictate. Speech is recognized on this device and stays in this browser. ${STOP}`;
    case "install":
      return `Set up dictation on this device: downloads the speech pack for ${lang} once. Speech then stays in this browser.`;
    case "installing":
      return `Downloading the speech pack for ${lang}…`;
    case "checking":
      return "Checking for on-device speech recognition…";
    case "cloud":
      return `Dictate. ${CLOUD} ${STOP}`;
  }
}

function label(mode: Mode, listening: boolean): string {
  if (listening) return mode === "cloud" ? "● Listening ☁" : "● Listening";
  switch (mode) {
    case "install":
      return "🎙 Set up";
    case "installing":
      return "Downloading…";
    case "cloud":
      return "🎙☁";
    default:
      return "🎙";
  }
}

/** How long an error stays beside the button. */
export const ERROR_MS = 8000;

/** Joins two pieces of text with one space, unless either side already has one. */
function join(a: string, b: string): string {
  if (!a || !b) return a + b;
  return /\s$/.test(a) || /^\s/.test(b) ? a + b : `${a} ${b}`;
}

type Field = HTMLTextAreaElement | HTMLInputElement;

/**
 * A microphone button for a text field. Speech is inserted at the cursor, or
 * in place of the selection: interim words show as they are heard and the
 * final words replace them. It never sends. Click again or press Esc to stop;
 * typing in the field also stops it. Recognition runs on this device where the
 * browser offers it, after a one-time download from the button; elsewhere the
 * browser's service is used and the button shows ☁. Hidden where the browser
 * has no speech recognition.
 */
export function MicButton({
  target,
  value,
  onChange,
  disabled,
}: {
  target: RefObject<Field | null>;
  value: string;
  onChange: (value: string) => void;
  disabled?: boolean;
}) {
  const Ctor = recognitionConstructor();
  const lang = navigator.language || "en-US";
  const mode = useMode(Ctor, lang);
  const [listening, setListening] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const rec = useRef<Recognition | null>(null);
  // The text around the dictation, fixed when it starts.
  const around = useRef({ before: "", after: "" });
  const heard = useRef({ final: "", interim: "" });
  // The value this button last set; any other value means the field was edited.
  const ours = useRef<string | null>(null);
  const caret = useRef<number | null>(null);
  // Set when the field's maxLength cut the dictation short.
  const full = useRef(false);
  const latest = useRef({ value, onChange });
  latest.current = { value, onChange };

  /** Stops listening without touching the text again. */
  const detach = () => {
    const r = rec.current;
    rec.current = null;
    ours.current = null;
    if (r) {
      r.onresult = r.onerror = r.onend = null;
      r.abort();
    }
    setListening(false);
  };

  const show = () => {
    const { before, after } = around.current;
    const words = join(heard.current.final, heard.current.interim);
    let head = join(before, words);
    let tail = words && after && !/^\s/.test(after) ? ` ${after}` : after;
    // A field's maxLength holds for dictation too: keep what fits, and stop.
    const max = target.current?.maxLength ?? -1;
    if (max >= 0 && head.length + tail.length > max) {
      head = head.slice(0, Math.max(before.length, max - tail.length));
      tail = tail.slice(0, Math.max(0, max - head.length));
      full.current = true;
    }
    const text = head + tail;
    caret.current = head.length;
    ours.current = text;
    latest.current.onChange(text);
    if (full.current) {
      setError(`This box is full (${max} characters).`);
      detach();
    }
  };

  /** The one-time language pack download, from the click that asked for it. */
  const install = async () => {
    if (!Ctor?.install) return;
    setError(null);
    setMode(lang, "installing");
    try {
      if (await Ctor.install({ langs: [lang], processLocally: true })) return setMode(lang, "local");
      setError(`The speech pack for ${lang} could not be downloaded.`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
    // Downloading failed: check again, so the button says what is left.
    check(Ctor, lang);
  };

  const start = () => {
    const field = target.current;
    if (!Ctor || !field || disabled || (mode !== "local" && mode !== "cloud")) return;
    const { value: now } = latest.current;
    const from = field.selectionStart ?? now.length;
    const to = field.selectionEnd ?? from;
    around.current = { before: now.slice(0, from), after: now.slice(to) };
    heard.current = { final: "", interim: "" };
    full.current = false;
    ours.current = now;
    const local = mode === "local";
    const r = new Ctor();
    r.continuous = true;
    r.interimResults = true;
    r.lang = lang;
    if (local) r.processLocally = true;
    r.onresult = (e) => {
      let interim = "";
      for (let i = e.resultIndex; i < e.results.length; i++) {
        const said = e.results[i][0]?.transcript.trim() ?? "";
        if (e.results[i].isFinal) heard.current.final = join(heard.current.final, said);
        else interim = join(interim, said);
      }
      heard.current.interim = interim;
      show();
    };
    r.onerror = (e) => {
      if (local && e.error === "service-not-allowed") {
        // The speech pack is gone or not ready; never fall back to the
        // browser's service unasked. Check again and say what is needed.
        setError("On-device speech recognition is not ready. Click to set it up.");
        check(Ctor, lang);
      } else if (e.error !== "aborted") setError(ERRORS[e.error] ?? `Speech recognition failed (${e.error}).`);
    };
    r.onend = () => {
      // Keep words still shown as interim; they were heard.
      if (heard.current.interim) {
        heard.current.final = join(heard.current.final, heard.current.interim);
        heard.current.interim = "";
        show();
      }
      rec.current = null;
      ours.current = null;
      setListening(false);
    };
    try {
      r.start();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      return;
    }
    rec.current = r;
    setError(null);
    setListening(true);
    if (document.activeElement !== field) {
      field.focus();
      field.setSelectionRange(from, to);
    }
  };

  // Put the cursor after the dictated words once the field shows them.
  useLayoutEffect(() => {
    const field = target.current;
    if (caret.current === null || !field || field.value !== value) return;
    field.setSelectionRange(caret.current, caret.current);
    caret.current = null;
  }, [value, target]);

  // Editing the field, or disabling it, ends the dictation where it is.
  useEffect(() => {
    if (rec.current && (disabled || (ours.current !== null && value !== ours.current))) detach();
  }, [value, disabled]);

  // Esc stops dictation before a dialog or the launcher can take it as "close".
  useEffect(() => {
    if (!listening) return;
    const key = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopImmediatePropagation();
      rec.current?.stop();
    };
    window.addEventListener("keydown", key, true);
    return () => window.removeEventListener("keydown", key, true);
  }, [listening]);

  useEffect(() => {
    if (!error) return;
    const t = setTimeout(() => setError(null), ERROR_MS);
    return () => clearTimeout(t);
  }, [error]);

  useEffect(() => () => detach(), []);

  if (!Ctor) return null;
  const busy = mode === "checking" || mode === "installing";
  return (
    <span className="mic">
      <button
        type="button"
        className={`btn small mic-button${listening ? " on" : ""}${mode === "cloud" ? " cloud" : ""}`}
        aria-pressed={listening}
        aria-label={
          listening ? "Stop dictation" : mode === "install" ? "Set up dictation on this device" : "Dictate"
        }
        title={title(mode, listening, lang)}
        disabled={!listening && (disabled || busy)}
        // Keep focus, and the cursor, in the field.
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => (rec.current ? rec.current.stop() : mode === "install" ? install() : start())}
      >
        {label(mode, listening)}
      </button>
      {error && (
        <span className="mic-error" role="alert">
          {error}
        </span>
      )}
    </span>
  );
}
