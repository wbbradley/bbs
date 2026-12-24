import { forwardRef, useEffect, useImperativeHandle, useRef, useState, type ReactNode } from "react";
import { loadDraft, saveDraft } from "../util";
import { LATER_KEY, savesForLater, sendsOnEnter } from "../keys";
import { MicButton } from "./Dictation";
import { CcField, useCc } from "./CcPicker";
import { useFit } from "./useFit";

export interface ComposerHandle {
  focus: () => void;
}

/**
 * A growing text box. Enter sends, or with `onThread` starts a thread, which
 * leaves the plain send a button without a key; Shift-Enter adds a line; with
 * `onLater`, ⌘-Enter or Ctrl-Enter saves the text for later instead. The draft is kept
 * in this browser per discussion until it is sent or saved.
 */
export const Composer = forwardRef<
  ComposerHandle,
  {
    draftKey: string;
    placeholder: string;
    disabled?: boolean;
    /** Resolves true when the text was taken and the draft should clear. */
    onSubmit: (text: string, cc: string[]) => Promise<boolean>;
    /** Saves the text to send later; resolves true when it was taken. */
    onLater?: (text: string) => Promise<boolean>;
    /** Opens a thread with the text instead; resolves true when it was taken. */
    onThread?: (text: string) => Promise<boolean>;
    /** Offer `@` completion to cc people (D138). */
    cc?: boolean;
    hint?: ReactNode;
    above?: ReactNode;
  }
>(function Composer({ draftKey, placeholder, disabled, onSubmit, onLater, onThread, cc: withCc, hint, above }, ref) {
  const [text, setText] = useState(() => {
    const draft = loadDraft(draftKey);
    return draft.trim() ? draft : "";
  });
  // What is in flight: a send, or a save for later.
  const [sending, setSending] = useState<"send" | "later" | "thread" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  const cc = useCc(area, setText);

  useImperativeHandle(ref, () => ({ focus: () => area.current?.focus() }), []);
  useEffect(() => saveDraft(draftKey, text), [draftKey, text]);
  useFit(area, text);

  // Another way out (Later, a thread) takes the text alone; a send carries the cc.
  // A thread is what Enter does, so it must not drop a cc unasked.
  const submit = async (other?: (text: string) => Promise<boolean>) => {
    const body = text;
    if (disabled || !body.trim() || sending) return;
    if (other && other === onThread && cc.chips.length > 0) {
      setError("A thread can't cc anyone. Use Chat, or remove the cc.");
      return;
    }
    setSending(!other ? "send" : other === onThread ? "thread" : "later");
    setError(null);
    try {
      let taken: boolean;
      if (other) {
        taken = await other(body);
      } else {
        // A cc that could not be checked holds the send; its chip says why.
        const list = withCc ? await cc.settle() : [];
        if (list === null) return;
        taken = await onSubmit(body, list);
      }
      if (taken) {
        // Only clear what was sent; typing during the send stays.
        setText((now) => (now === body ? "" : now));
        cc.clear();
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSending(null);
      area.current?.focus();
    }
  };

  return (
    <div className="composer">
      <div className="composer-inner">
        {above}
        {withCc && <CcField cc={cc} disabled={sending !== null} />}
        <div className={onThread ? "composer-box two-sends" : "composer-box"} style={sending ? { opacity: 0.7 } : undefined}>
          <textarea
            ref={area}
            rows={1}
            value={text}
            placeholder={placeholder}
            disabled={disabled}
            autoFocus
            onChange={(e) => {
              setText(e.target.value);
              if (withCc) cc.edit(e.target.value, e.target.selectionStart);
            }}
            onBlur={() => cc.close()}
            onKeyDown={(e) => {
              if (withCc && cc.key(e)) return;
              if (onLater && savesForLater(e.nativeEvent)) {
                e.preventDefault();
                submit(onLater);
              } else if (sendsOnEnter(e.nativeEvent)) {
                e.preventDefault();
                submit(onThread);
              }
            }}
          />
          <MicButton target={area} value={text} onChange={setText} disabled={disabled} />
          {onThread && (
            <button
              className="btn small"
              title="Send this here: the reply comes in this conversation"
              onClick={() => submit()}
              disabled={disabled || sending !== null || !text.trim()}
            >
              Chat
            </button>
          )}
          <button
            className="btn primary small"
            title={onThread && "Send this in a thread: the reply comes there, not here"}
            onClick={() => submit(onThread)}
            disabled={disabled || sending !== null || !text.trim()}
          >
            {sending === "later" ? "Saving…" : sending ? "Sending…" : onThread ? "Start thread" : "Send"}
          </button>
        </div>
        <div className="composer-hint">
          <span className={error ? "error-text" : undefined}>{error ?? hint}</span>
          <span className="spacer" />
          <span className="keys">Enter {onThread ? "starts a thread" : "sends"} · {onLater && `${LATER_KEY} saves for later · `}Shift-Enter new line</span>
        </div>
      </div>
    </div>
  );
});
