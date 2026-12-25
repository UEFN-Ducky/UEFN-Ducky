import { useEffect, useRef } from "react";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { WINDOW_ID } from "../tabs/tabRegistryClient";
import type { EditorTab } from "../types/panel";

/** A drag starts and a menu opens many times a minute; one hidden window serves them all. */
const ASK_EVERY_MS = 5000;
/** The `focus` of a window loaded ahead, which has no tab yet (`port_window/focus.rs`). */
const SPARE_ID = "spare:window";
/** A window that isn't on screen yet may get no frames: its tab counts as drawn after this. */
const NO_FRAMES_MS = 250;

let askedAt = -Infinity;

/** A tab was grabbed, or its menu opened: have a hidden focus window loaded for it, so it is
 *  there when the tab is let go. */
export function prepareFocusWindow(): void {
  if (isRemote()) return;
  const api = getApi();
  const now = Date.now();
  if (!api?.prepare_focus_window || now - askedAt < ASK_EVERY_MS) return;
  askedAt = now;
  void Promise.resolve(api.prepare_focus_window()).catch(() => undefined);
}

function say(stage: "hooks" | "shown"): void {
  void Promise.resolve(getApi()?.focus_window_ready?.(WINDOW_ID, stage)).catch(() => undefined);
}

/** A window loaded ahead got its first tab: its address names that tab from now on, so a
 *  reload after a crash opens it like any other window's. */
function nameWindowAfter(tab: EditorTab): void {
  const params = new URLSearchParams(window.location.search);
  if (params.get("focus") !== SPARE_ID) return;
  params.set("focus", tab.id);
  params.set("title", tab.name);
  window.history.replaceState(window.history.state, "", `?${params}`);
}

/** A focus window tells Ducky when it takes tabs ("hooks") and when its first tab is drawn
 *  ("shown"). Called after the window's tab hooks are in place. */
export function useSpareWindow(openTabs: readonly EditorTab[]): void {
  const first = useRef<EditorTab | undefined>(undefined);
  first.current = openTabs[0];

  useEffect(() => {
    if (WINDOW_ID !== "main") say("hooks");
  }, []);

  const hasTab = openTabs.length > 0;
  useEffect(() => {
    if (WINDOW_ID === "main" || !hasTab || !first.current) return;
    nameWindowAfter(first.current);
    let done = false;
    const drawn = () => {
      if (done) return;
      done = true;
      say("shown");
    };
    // The second frame begins once the first, with the tab in it, was handed to the screen.
    let frame = window.requestAnimationFrame(() => {
      frame = window.requestAnimationFrame(drawn);
    });
    const timer = window.setTimeout(drawn, NO_FRAMES_MS);
    return () => {
      done = true;
      window.cancelAnimationFrame(frame);
      window.clearTimeout(timer);
    };
  }, [hasTab]);
}
