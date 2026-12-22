import { forwardRef, useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { loadDraft, saveDraft } from "../util";
import { LATER_KEY, savesForLater, sendsOnEnter } from "../keys";
import { MicButton } from "./Dictation";
import { CcField, useCc } from "./CcPicker";

/**
 * Empty placeholders do not add rows; non-empty text fits its wrapped height.
 * A scrollbar shows only once max-height caps the box, so measuring never
 * narrows it (the stylesheet also reserves the gutter) and moves the wrap.
 */
export function fit(area: HTMLTextAreaElement) {
  area.style.overflowY = "hidden";
  area.style.height = "auto";
  if (area.value) area.style.height = `${area.scrollHeight}px`;
  // A pixel of slack absorbs fractional line heights.
  if (area.scrollHeight > area.clientHeight + 1) area.style.overflowY = "auto";
}

export interface ComposerHandle {
  focus: () => void;
}

/**
 * A growing text box. Enter sends; Shift-Enter adds a line; with `onLater`,
 * ⌘-Enter or Ctrl-Enter saves the text for later instead. The draft is kept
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
    /** Offer `@` completion to cc people (D138). */
    cc?: boolean;
    hint?: ReactNode;
    above?: ReactNode;
  }
>(function Composer({ draftKey, placeholder, disabled, onSubmit, onLater, cc: withCc, hint, above }, ref) {
  const [text, setText] = useState(() => {
    const draft = loadDraft(draftKey);
    return draft.trim() ? draft : "";
  });
  // What is in flight: a send, or a save for later.
  const [sending, setSending] = useState<"send" | "later" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  const cc = useCc(area, setText);

  useImperativeHandle(ref, () => ({ focus: () => area.current?.focus() }), []);
  useEffect(() => saveDraft(draftKey, text), [draftKey, text]);
  useLayoutEffect(() => {
    if (area.current) fit(area.current);
  }, [text]);
  useEffect(() => {
    const el = area.current;
    if (!el) return;
    let width = el.clientWidth;
    const observer = new ResizeObserver(() => {
      if (el.clientWidth === width) return;
      width = el.clientWidth;
      fit(el);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // later saves the text alone to the Later queue; a send carries the cc.
  const submit = async (later?: (text: string) => Promise<boolean>) => {
    const body = text;
    if (disabled || !body.trim() || sending) return;
    setSending(later ? "later" : "send");
    setError(null);
    try {
      let taken: boolean;
      if (later) {
        taken = await later(body);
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
        <div className="composer-box" style={sending ? { opacity: 0.7 } : undefined}>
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
                submit();
              }
            }}
          />
          <MicButton target={area} value={text} onChange={setText} disabled={disabled} />
          <button className="btn primary small" onClick={() => submit()} disabled={disabled || sending !== null || !text.trim()}>
            {sending === "later" ? "Saving…" : sending ? "Sending…" : "Send"}
          </button>
        </div>
        <div className="composer-hint">
          <span className={error ? "error-text" : undefined}>{error ?? hint}</span>
          <span>Enter sends · {onLater && `${LATER_KEY} saves for later · `}Shift-Enter new line</span>
        </div>
      </div>
    </div>
  );
});
