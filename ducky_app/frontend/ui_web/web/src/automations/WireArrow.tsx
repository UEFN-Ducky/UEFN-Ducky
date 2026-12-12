/**
 * The pulse that travels a workflow wire from node to node.
 *
 * It is moved with transforms worked out from the wire's path once, so the compositor draws
 * it. As a CSS animation of `offset-distance` along `offset-path` the page thread placed
 * every arrow again at every screen refresh: ten wires in view cost 27% of a core for as
 * long as the Workflows view was open (Dec 2026, traced on the real window).
 */

import { useLayoutEffect, useRef, type CSSProperties } from "react";
import { isAppIdle, subscribeAppIdle } from "../utils/appIdle";

/** Points sampled along a wire. Between two of them the arrow goes straight: on the widest
 *  bend of a 600 px wire that is under half a pixel off the curve. */
const SAMPLES = 48;

type WirePath = Pick<SVGPathElement, "getTotalLength" | "getPointAtLength">;

/** Where the arrow is, and which way it points, at each sample along `path`. */
export function wireKeyframes(path: WirePath, samples = SAMPLES): Keyframe[] {
  const length = path.getTotalLength();
  const frames: Keyframe[] = [];
  let heading = 0;
  for (let i = 0; i <= samples; i++) {
    const at = (length * i) / samples;
    const here = path.getPointAtLength(at);
    // The heading comes from a short stretch around the point; near the end, from behind it.
    const a = path.getPointAtLength(Math.max(0, at - 0.5));
    const b = path.getPointAtLength(Math.min(length, at + 0.5));
    let turn = (Math.atan2(b.y - a.y, b.x - a.x) * 180) / Math.PI;
    // Keep turning the short way round: 179 to -179 degrees is 2 degrees, not 358.
    if (i > 0) turn += Math.round((heading - turn) / 360) * 360;
    heading = turn;
    frames.push({ transform: `translate(${here.x.toFixed(2)}px, ${here.y.toFixed(2)}px) rotate(${turn.toFixed(2)}deg)` });
  }
  return frames;
}

// Animations made in script do not follow the stylesheet's idle rule: hold them here.
const travelling = new Set<Animation>();
let stopIdle: (() => void) | null = null;

function hold(idle: boolean): void {
  for (const animation of travelling) {
    if (idle) animation.pause();
    else animation.play();
  }
}

/** Sends `arrow` along the wire `d`, forever; the returned function stops it. */
export function travel(arrow: SVGPathElement | null, d: string, seconds: number): () => void {
  if (!arrow || typeof arrow.animate !== "function" || typeof arrow.getTotalLength !== "function") return () => {};
  if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) return () => {};
  const wire = document.createElementNS("http://www.w3.org/2000/svg", "path");
  wire.setAttribute("d", d);
  const animation = arrow.animate(wireKeyframes(wire), { duration: seconds * 1000, iterations: Infinity });
  travelling.add(animation);
  stopIdle ??= subscribeAppIdle(hold);
  if (isAppIdle()) animation.pause();
  return () => {
    travelling.delete(animation);
    animation.cancel();
    if (travelling.size === 0) {
      stopIdle?.();
      stopIdle = null;
    }
  };
}

export function WireArrow({ d, seconds = 3.5 }: { d: string; seconds?: number }) {
  const arrow = useRef<SVGPathElement>(null);
  useLayoutEffect(() => travel(arrow.current, d, seconds), [d, seconds]);
  // `--aw-path` stays on the element: it names the wire this arrow belongs to.
  return <path ref={arrow} className="aw-edge-arrow" d="M -4 -3 L 4 0 L -4 3 Z" style={{ "--aw-path": `path("${d}")` } as CSSProperties} />;
}
