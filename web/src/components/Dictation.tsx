import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";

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
  onresult: ((e: RecognitionResultEvent) => void) | null;
  onerror: ((e: RecognitionErrorEvent) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}
type RecognitionConstructor = new () => Recognition;

/** The browser's speech recognition, or null where it has none (Firefox). */
export function recognitionConstructor(): RecognitionConstructor | null {
  const w = globalThis as unknown as {
    SpeechRecognition?: RecognitionConstructor;
    webkitSpeechRecognition?: RecognitionConstructor;
  };
  return w.SpeechRecognition ?? w.webkitSpeechRecognition ?? null;
}

const ERRORS: Record<string, string> = {
  "not-allowed": "Microphone access is blocked for this site.",
  "service-not-allowed": "Speech recognition is blocked in this browser.",
  "audio-capture": "No microphone was found.",
  network: "Speech recognition needs a network connection.",
  "no-speech": "No speech was heard.",
  "language-not-supported": "Speech recognition does not support this language.",
};

const TITLE =
  "Dictate. Speech goes to the browser's recognition service: in Chrome or Edge that is usually " +
  "Google's or Microsoft's servers; Safari uses Apple's. Click again or press Esc to stop.";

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
 * typing in the field also stops it. Hidden where the browser has no speech
 * recognition.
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
  const [listening, setListening] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const rec = useRef<Recognition | null>(null);
  // The text around the dictation, fixed when it starts.
  const around = useRef({ before: "", after: "" });
  const heard = useRef({ final: "", interim: "" });
  // The value this button last set; any other value means the field was edited.
  const ours = useRef<string | null>(null);
  const caret = useRef<number | null>(null);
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
    const head = join(before, words);
    const text = words && after && !/^\s/.test(after) ? `${head} ${after}` : head + after;
    caret.current = head.length;
    ours.current = text;
    latest.current.onChange(text);
  };

  const start = () => {
    const Ctor = recognitionConstructor();
    const field = target.current;
    if (!Ctor || !field || disabled) return;
    const { value: now } = latest.current;
    const from = field.selectionStart ?? now.length;
    const to = field.selectionEnd ?? from;
    around.current = { before: now.slice(0, from), after: now.slice(to) };
    heard.current = { final: "", interim: "" };
    ours.current = now;
    const r = new Ctor();
    r.continuous = true;
    r.interimResults = true;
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
      if (e.error !== "aborted") setError(ERRORS[e.error] ?? `Speech recognition failed (${e.error}).`);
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

  if (!recognitionConstructor()) return null;
  return (
    <span className="mic">
      <button
        type="button"
        className={`btn small mic-button${listening ? " on" : ""}`}
        aria-pressed={listening}
        aria-label={listening ? "Stop dictation" : "Dictate"}
        title={listening ? "Listening. Click or press Esc to stop." : TITLE}
        disabled={disabled && !listening}
        // Keep focus, and the cursor, in the field.
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => (rec.current ? rec.current.stop() : start())}
      >
        {listening ? "● Listening" : "🎙"}
      </button>
      {error && (
        <span className="mic-error" role="alert">
          {error}
        </span>
      )}
    </span>
  );
}
