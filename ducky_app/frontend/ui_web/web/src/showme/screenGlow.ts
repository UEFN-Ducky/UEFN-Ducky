/**
 * The glow around the monitor while Ducky has the screen (a Show me, a tour): everyone sees at
 * once that the computer is taken. The app draws it around the monitor this window is on; where
 * it can't (Mac, Linux, a phone, an older app) the window's own edge glows instead.
 *
 * The app lets the glow go out by itself when it stops hearing from the page, so a page that
 * died never leaves a monitor glowing.
 */
import { getApi, isRemote } from "../hooks/usePanelApi";

/** Well inside the time the app keeps a glow it hears nothing about (`GLOW_MS` in `takeover.rs`). */
const BEAT_MS = 4000;

let holders = 0;
let beat = 0;

function edge(on: boolean): void {
  if (on) document.documentElement.dataset.duckyGlow = "1";
  else delete document.documentElement.dataset.duckyGlow;
}

async function tell(on: boolean): Promise<void> {
  let drawn = false;
  try {
    drawn = !isRemote() && (await getApi()?.screen_glow?.(on))?.drawn === true;
  } catch {
    /* an app without it: the window's edge */
  }
  edge(holders > 0 && !drawn);
}

/** Glow until the returned function is called. Several at once are one glow. */
export function holdScreenGlow(): () => void {
  holders += 1;
  if (holders === 1) {
    void tell(true);
    beat = window.setInterval(() => void tell(true), BEAT_MS);
  }
  let held = true;
  return () => {
    if (!held) return;
    held = false;
    holders -= 1;
    if (holders > 0) return;
    window.clearInterval(beat);
    void tell(false);
  };
}
