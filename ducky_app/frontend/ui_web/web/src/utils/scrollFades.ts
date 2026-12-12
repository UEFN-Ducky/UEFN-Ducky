/** Edge fades for a scroller: `data-fade-top` while text is hidden above, `data-fade-bottom`
 *  while text is hidden below, set on `host` (CSS draws them). Attributes only: no React
 *  render per scroll. Returns the stop. */
const SLACK_PX = 2;

export function fadeState(top: number, scrollHeight: number, clientHeight: number): { above: boolean; below: boolean } {
  return { above: top > SLACK_PX, below: scrollHeight - clientHeight - top > SLACK_PX };
}

export function watchScrollFades(scroller: HTMLElement, host: HTMLElement, content?: HTMLElement | null): () => void {
  let frame = 0;
  const apply = () => {
    frame = 0;
    const { above, below } = fadeState(scroller.scrollTop, scroller.scrollHeight, scroller.clientHeight);
    host.toggleAttribute("data-fade-top", above);
    host.toggleAttribute("data-fade-bottom", below);
  };
  const schedule = () => {
    if (!frame) frame = window.requestAnimationFrame(apply);
  };
  apply();
  scroller.addEventListener("scroll", schedule, { passive: true });
  const ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(schedule) : null;
  ro?.observe(scroller);
  if (content) ro?.observe(content);
  return () => {
    scroller.removeEventListener("scroll", schedule);
    ro?.disconnect();
    if (frame) window.cancelAnimationFrame(frame);
    host.removeAttribute("data-fade-top");
    host.removeAttribute("data-fade-bottom");
  };
}
