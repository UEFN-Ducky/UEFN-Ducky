import { useLayoutEffect, useRef, type RefObject } from "react";
import { post } from "./askHost";

export const MAX_WIDTH = 480;

/** Tells the launcher how big the window must be, after each layout that changed it. */
export function useReportSize(ref: RefObject<HTMLElement | null>): void {
  const last = useRef("");
  const report = useRef(() => {
    const el = ref.current;
    if (!el) return;
    // offset sizes: the opening zoom scales the drawn box, never the laid-out one.
    const size = [Math.min(MAX_WIDTH, el.offsetWidth), el.offsetHeight];
    if (last.current === size.join()) return;
    last.current = size.join();
    post({ size });
  });
  useLayoutEffect(() => report.current());
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const watch = new ResizeObserver(() => report.current());
    watch.observe(el);
    return () => watch.disconnect();
  }, [ref]);
}
