// @vitest-environment jsdom
import { afterEach, expect, it } from "vitest";
import { installAnimationBeat, snapAnimation, snapToBeat } from "./animationBeat";
import { installAppIdle } from "./appIdle";

type Fake = { playState?: string; startTime?: number | null; currentTime?: number | null; now?: number; iterations?: number };

function fake({ playState = "running", startTime = 1234.5, currentTime = 0, now = 5000, iterations = Infinity }: Fake = {}): Animation {
  return {
    playState,
    startTime,
    currentTime,
    timeline: { currentTime: now },
    effect: { getComputedTiming: () => ({ iterations }) },
  } as unknown as Animation;
}

let hidden = false;

function animationsAre(list: Animation[]): void {
  Object.defineProperty(document, "getAnimations", { configurable: true, value: () => list });
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
}

afterEach(() => {
  installAnimationBeat()();
  installAppIdle()();
  hidden = false;
  delete (document as { getAnimations?: unknown }).getAnimations;
  delete (document as { hidden?: boolean }).hidden;
});

it("snaps a time to the beat before it", () => {
  expect(snapToBeat(1234.5, 50)).toBe(1200);
  expect(snapToBeat(1200, 50)).toBe(1200);
  expect(snapToBeat(1249.4, 50)).toBe(1200);
  expect(snapToBeat(1199.9999, 50)).toBe(1200); // on the beat already, read back rounded
});

it("moves a running endless animation onto the beat, once", () => {
  const spinner = fake();
  expect(snapAnimation(spinner)).toBe(true);
  expect(spinner.startTime).toBe(1200);
  expect(snapAnimation(spinner)).toBe(false);
});

it("leaves entrance animations and paused ones alone", () => {
  const entrance = fake({ iterations: 2 });
  const held = fake({ playState: "paused" });
  expect(snapAnimation(entrance)).toBe(false);
  expect(snapAnimation(held)).toBe(false);
  expect(entrance.startTime).toBe(1234.5);
  expect(held.startTime).toBe(1234.5);
});

it("works out the start of one that is still waiting to play", () => {
  const resumed = fake({ startTime: null, currentTime: 380, now: 5017 }); // it started at 4637
  expect(snapAnimation(resumed)).toBe(true);
  expect(resumed.startTime).toBe(4600);
});

it("snaps every endless animation when any animation starts", () => {
  const spinner = fake({ startTime: 777 });
  const flame = fake({ startTime: 1011 }); // resumed in the same moment, with no event of its own
  animationsAre([spinner, flame]);
  installAnimationBeat();
  document.body.dispatchEvent(new Event("animationstart", { bubbles: true }));
  expect([spinner.startTime, flame.startTime]).toEqual([750, 1000]);
});

it("snaps again when the window comes back from hidden", () => {
  const spinner = fake({ startTime: 800 });
  animationsAre([spinner]);
  installAnimationBeat();
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  spinner.startTime = 2313; // the browser resumes it from where it held
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  expect(spinner.startTime).toBe(2300);
});

it("stops when uninstalled", () => {
  const spinner = fake({ startTime: 777 });
  animationsAre([spinner]);
  installAnimationBeat()();
  document.body.dispatchEvent(new Event("animationstart", { bubbles: true }));
  expect(spinner.startTime).toBe(777);
});
