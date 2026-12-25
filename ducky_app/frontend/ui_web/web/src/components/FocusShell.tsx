import { type ReactNode, type RefObject, useEffect, useRef, useState } from "react";
import { WindowDrag } from "./WindowDrag";
import { WindowResize } from "./WindowResize";
import { installZenKeys, useZen } from "../utils/zen";

interface FocusShellProps {
  /** The row of tabs and window buttons. */
  header?: ReactNode;
  children: ReactNode;
}

/** The row stays this long after the mouse left it. */
const HIDE_AFTER_MS = 300;
/** A menu opened from the row keeps it there (a parked dropdown is closed). */
const OPEN_MENU = '[role="menu"], .menu-pop:not(.dropdown-panel--parked)';

/** In zen: is the row slid down? The top edge calls it, the mouse or a dragged tab keeps it. */
function useRowReveal(zen: boolean, row: RefObject<HTMLElement | null>, edge: RefObject<HTMLElement | null>): boolean {
  const [shown, setShown] = useState(false);

  useEffect(() => {
    const parts = [row.current, edge.current].filter((el): el is HTMLElement => !!el);
    if (!zen || !parts.length) return;
    let timer = 0;
    // Zen's own button is in the row: it stays until the mouse leaves.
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
    const onOver = () => {
      over = true;
      window.clearTimeout(timer);
      setShown(true);
    };
    const onLeave = () => {
      over = false;
      hideSoon();
    };
    // A drag sends no pointer events, only dragover again and again while it is here.
    const onDrag = () => {
      over = false;
      setShown(true);
      hideSoon();
    };
    for (const el of parts) {
      el.addEventListener("pointerenter", onOver);
      el.addEventListener("pointermove", onOver);
      el.addEventListener("pointerleave", onLeave);
      el.addEventListener("dragenter", onDrag);
      // Capture: the tabs stop dragover from bubbling.
      el.addEventListener("dragover", onDrag, true);
    }
    return () => {
      window.clearTimeout(timer);
      for (const el of parts) {
        el.removeEventListener("pointerenter", onOver);
        el.removeEventListener("pointermove", onOver);
        el.removeEventListener("pointerleave", onLeave);
        el.removeEventListener("dragenter", onDrag);
        el.removeEventListener("dragover", onDrag, true);
      }
      setShown(false);
    };
  }, [zen, row, edge]);

  return shown;
}

export function FocusShell({ header, children }: FocusShellProps) {
  const zen = useZen();
  const rowRef = useRef<HTMLDivElement>(null);
  const edgeRef = useRef<HTMLDivElement>(null);
  const shown = useRowReveal(zen, rowRef, edgeRef);

  useEffect(() => {
    document.body.classList.add("focus-window");
    return () => document.body.classList.remove("focus-window");
  }, []);

  useEffect(() => {
    document.body.classList.toggle("focus-zen", zen);
    return () => document.body.classList.remove("focus-zen");
  }, [zen]);

  useEffect(() => installZenKeys(), []);

  return (
    <>
      <WindowResize focusMode />
      <WindowDrag />
      <div className="focus-shell">
        <div ref={rowRef} className={`focus-row-slot${zen ? " is-zen" : ""}${zen && shown ? " is-shown" : ""}`}>
          {header}
        </div>
        {zen ? <div ref={edgeRef} className="focus-zen-edge" aria-hidden="true" /> : null}
        <div className="focus-content">{children}</div>
      </div>
    </>
  );
}
