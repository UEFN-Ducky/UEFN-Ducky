/**
 * One shared beat for endless indicators.
 *
 * Running indicators move in steps (the theme's ticking rules): a spinner hops 10 times a
 * second, fades step 20 times. Each one starts whenever its agent does, so their steps land
 * on different screen refreshes and the window is still redrawn on nearly all of them:
 * 10 of each drew 100 frames a second without a beat and 20 with it (Dec 2026). Moving
 * every endless animation's start back onto one 50 ms grid makes the steps land together.
 * Each keeps its place in its cycle to within one step.
 */

import { subscribeAppIdle } from "./appIdle";

export const BEAT_MS = 50;

/** The last beat at or before `time`. Half a millisecond of slack keeps a start that is
 *  already on the beat there when it reads back as 1199.9999. */
export function snapToBeat(time: number, beat = BEAT_MS): number {
  return Math.floor((time + 0.5) / beat) * beat;
}

type Beatable = Pick<Animation, "playState" | "startTime" | "currentTime" | "timeline" | "effect">;

/** Moves one running endless animation onto the beat; true when it moved. Entrance and
 *  exit animations keep their own start, and a paused one stays with its stylesheet. */
export function snapAnimation(animation: Beatable): boolean {
  if (animation.playState !== "running") return false;
  if (animation.effect?.getComputedTiming().iterations !== Infinity) return false;
  const now = animation.timeline?.currentTime;
  const at = animation.currentTime;
  // One that is still waiting to play has no start yet: work it out from where it stands.
  const start =
    typeof animation.startTime === "number"
      ? animation.startTime
      : typeof now === "number" && typeof at === "number"
        ? now - at
        : null;
  if (start === null) return false;
  const beat = snapToBeat(start);
  if (beat === start) return false;
  animation.startTime = beat;
  return true;
}

function snapAll(): void {
  for (const animation of document.getAnimations()) snapAnimation(animation);
}

let uninstall: (() => void) | null = null;

/** Starts keeping the beat (once); the returned function stops it. */
export function installAnimationBeat(): () => void {
  if (uninstall || typeof document === "undefined" || typeof document.getAnimations !== "function") {
    return uninstall ?? (() => {});
  }
  // Every animation, not only the one that started: a start is also when a held neighbour
  // resumes (the model flame, as its chat starts running), and resuming fires no event.
  document.addEventListener("animationstart", snapAll, true);
  // Back from idle or hidden, each animation carries on from where it held: off the beat.
  const stopIdle = subscribeAppIdle((idle) => {
    if (!idle) snapAll();
  });
  uninstall = () => {
    document.removeEventListener("animationstart", snapAll, true);
    stopIdle();
    uninstall = null;
  };
  return uninstall;
}
