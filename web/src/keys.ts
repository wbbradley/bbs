/** Enter sends in reply boxes; Shift/Alt-Enter and IME entry keep their browser behavior. */
export function sendsOnEnter(event: KeyboardEvent): boolean {
  return event.key === "Enter" && !event.shiftKey && !event.altKey && !event.isComposing && event.keyCode !== 229;
}

/** ⌘-Enter or Ctrl-Enter: save the reply for later where the box offers it. */
export function savesForLater(event: KeyboardEvent): boolean {
  return (
    event.key === "Enter" &&
    (event.metaKey || event.ctrlKey) &&
    !event.shiftKey &&
    !event.altKey &&
    !event.isComposing &&
    event.keyCode !== 229
  );
}

/** The later key as this platform names it. */
export const LATER_KEY =
  typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent)
    ? "⌘-Enter"
    : "Ctrl-Enter";
