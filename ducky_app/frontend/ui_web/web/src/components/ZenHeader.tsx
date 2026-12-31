import { type ReactNode, useEffect, useRef, useState } from "react";
import { installZenKeys, useZen } from "../utils/zen";

/** The bars stay this long after the mouse left them. */
const HIDE_AFTER_MS = 300;
/** What calls the bars and keeps them: the top edge, the header and each group's row of tabs. */
const BARS = ".focus-zen-edge, .focus-row-slot, .editor-group-tab-bar";
/** A menu opened from a bar keeps them there (a parked dropdown is closed). */
const OPEN_MENU = '[role="menu"], .menu-pop:not(.dropdown-panel--parked)';

/** In zen: are the bars slid in? */
function useBarsShown(zen: boolean, row: { current: HTMLElement | null }): boolean {
  const [shown, setShown] = useState(false);
  useEffect(() => {
    if (!zen) return;
    let timer = 0;
    // Zen's own button is in the header: it stays until the mouse leaves.
    let over = !!row.current?.matches(":hover");
    setShown(over);
    const hideSoon = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        if (over) return;
        if (document.querySelector(OPEN_MENU)) hideSoon();
        else setShown(false);
      }, HIDE_AFTER_MS);
    };
    // `pointerover` also tells when the mouse goes into a frame, which sends nothing after that.
    const onOver = (e: Event) => {
      over = e.target instanceof Element && !!e.target.closest(BARS);
      if (over) {
        window.clearTimeout(timer);
        setShown(true);
      } else hideSoon();
    };
    const onOut = () => {
      over = false;
      hideSoon();
    };
    // Capture: the tabs stop a drag's events from bubbling.
    document.addEventListener("pointerover", onOver, true);
    document.addEventListener("dragenter", onOver, true);
    document.addEventListener("dragend", onOut, true);
    document.documentElement.addEventListener("pointerleave", onOut);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener("pointerover", onOver, true);
      document.removeEventListener("dragenter", onOver, true);
      document.removeEventListener("dragend", onOut, true);
      document.documentElement.removeEventListener("pointerleave", onOut);
      setShown(false);
    };
  }, [zen, row]);
  return shown;
}

/** The main window's header. In zen the window covers its monitor and only the open tabs are
 *  left: header, rows of tabs and sidebars are away, and the first two slide in at the top edge. */
export function ZenHeader({ children }: { children: ReactNode }) {
  const zen = useZen();
  const rowRef = useRef<HTMLDivElement>(null);
  const shown = useBarsShown(zen, rowRef);

  useEffect(() => installZenKeys(), []);
  useEffect(() => {
    document.body.classList.toggle("app-zen", zen);
    return () => document.body.classList.remove("app-zen");
  }, [zen]);
  useEffect(() => {
    document.body.classList.toggle("app-zen-bars", shown);
    return () => document.body.classList.remove("app-zen-bars");
  }, [shown]);

  return (
    <>
      <div ref={rowRef} className={`focus-row-slot${zen ? " is-zen" : ""}${zen && shown ? " is-shown" : ""}`}>
        {children}
      </div>
      {zen ? <div className="focus-zen-edge" aria-hidden="true" /> : null}
    </>
  );
}
