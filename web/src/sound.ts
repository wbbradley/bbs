import { useEffect, useRef } from "react";
import { useBoard, usePrefs } from "./store";

let context: AudioContext | null = null;

/**
 * A short bubble pop, made by the browser: a sine sweeping up from 400 Hz to
 * 1200 Hz over 90 ms. Browsers refuse sound until the page has been clicked
 * or typed in; until then, and wherever Web Audio is missing, it is silent.
 */
export function playPop() {
  if (navigator.userActivation && !navigator.userActivation.hasBeenActive) return;
  try {
    context ??= new AudioContext();
  } catch {
    return;
  }
  const ctx = context;
  ctx
    .resume()
    .then(() => {
      const t = ctx.currentTime;
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.frequency.setValueAtTime(400, t);
      osc.frequency.exponentialRampToValueAtTime(1200, t + 0.09);
      gain.gain.setValueAtTime(0.0001, t);
      gain.gain.exponentialRampToValueAtTime(0.3, t + 0.01);
      gain.gain.exponentialRampToValueAtTime(0.0001, t + 0.09);
      osc.connect(gain).connect(ctx.destination);
      osc.start(t);
      osc.stop(t + 0.15);
    })
    .catch(() => {});
}

/**
 * Pop when a blocker newer than any seen in this tab opens, unless the
 * human turned it off. Those already open when the page loads are seen.
 */
export function useBlockerSound(play: () => void = playPop) {
  const { newestBlocker } = useBoard();
  const [prefs] = usePrefs();
  const seen = useRef<number | null>(null);
  useEffect(() => {
    if (newestBlocker === null) return;
    if (seen.current !== null && newestBlocker > seen.current && prefs.blockerSound) play();
    seen.current = Math.max(seen.current ?? 0, newestBlocker);
    // Only a newer blocker is news: turning the sound on plays nothing.
  }, [newestBlocker]);
}
