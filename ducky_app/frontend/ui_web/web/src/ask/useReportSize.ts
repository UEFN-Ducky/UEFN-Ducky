import { useLayoutEffect, useRef, type RefObject } from "react";
import { post } from "./askHost";

export const MAX_WIDTH = 480;

/** Tells the launcher how big the window must be, after each layout that changed it. The page
 *  scrolls only in a window that couldn't grow so far (`is-cut`): scrollbars from the moment before
 *  it grew take room themselves, and so would stay. */
export function useReportSize(ref: RefObject<HTMLElement | null>): void {
  const last = useRef("");
  const report = useRef(() => {
    const el = ref.current;
    if (!el) return;
    // offset sizes: the opening zoom scales the drawn box, never the laid-out one.
    const [width, height] = [Math.min(MAX_WIDTH, el.offsetWidth), el.offsetHeight];
    document.body.classList.toggle("is-cut", width > window.innerWidth || height > window.innerHeight);
    if (last.current === `${width},${height}`) return;
    last.current = `${width},${height}`;
    post({ size: [width, height] });
  });
  useLayoutEffect(() => report.current());
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const again = () => report.current();
    window.addEventListener("resize", again);
    const watch = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(again);
    watch?.observe(el);
    return () => {
      window.removeEventListener("resize", again);
      watch?.disconnect();
    };
  }, [ref]);
}
