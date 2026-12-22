import { useEffect, useLayoutEffect, type RefObject } from "react";

/**
 * Empty placeholders do not add rows; non-empty text fits its wrapped height.
 * A scrollbar shows only once max-height caps the box, so measuring never
 * narrows it (the stylesheet also reserves the gutter) and moves the wrap.
 */
function fit(area: HTMLTextAreaElement) {
  area.style.overflowY = "hidden";
  area.style.height = "auto";
  // The height includes the borders; scrollHeight does not.
  const borders = area.offsetHeight - area.clientHeight;
  if (area.value) area.style.height = `${area.scrollHeight + borders}px`;
  // A pixel of slack absorbs fractional line heights.
  if (area.scrollHeight > area.clientHeight + 1) area.style.overflowY = "auto";
}

/** Keep a text box as tall as its text, as the text or the box's width changes. */
export function useFit(area: RefObject<HTMLTextAreaElement | null>, text: string) {
  useLayoutEffect(() => {
    if (area.current) fit(area.current);
  }, [area, text]);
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
  }, [area]);
}
