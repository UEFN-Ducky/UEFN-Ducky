// @vitest-environment jsdom
import { expect, it } from "vitest";
import { MODE_FRAMES, resolvePreset } from "thinking-orbs";

import { applyVoiceToOrbFrame } from "./voiceReactiveOrb";

it("expands and brightens orb dots when voice level rises", () => {
  const { mode, opts } = resolvePreset("listening", 64);
  const base = MODE_FRAMES[mode](64, 0.5, opts);
  const quiet = applyVoiceToOrbFrame(base, 64, 0.5, 0);
  const loud = applyVoiceToOrbFrame(base, 64, 0.5, 0.9);

  const avgRadius = (dots: typeof base.dots) =>
    dots.reduce((sum, d) => sum + Math.hypot(d.x - 32, d.y - 32), 0) / dots.length;
  const avgDotSize = (dots: typeof base.dots) =>
    dots.reduce((sum, d) => sum + d.r, 0) / dots.length;

  expect(avgRadius(loud.dots)).toBeGreaterThan(avgRadius(quiet.dots) * 1.2);
  expect(avgDotSize(loud.dots)).toBeGreaterThan(avgDotSize(quiet.dots) * 1.2);
});
