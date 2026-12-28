import { useCallback, useRef } from "react";
import {
  MODE_FRAMES,
  resolvePreset,
  type ModeFrame,
  type OrbFrame,
  type OrbSize,
  type OrbState,
} from "thinking-orbs";

function clamp01(value: number): number {
  return Math.max(0, Math.min(1, value));
}

/**
 * Pure frame modulator: takes a base `thinking-orbs` frame and displaces/brightens
 * its dots radially with a voice-driven acoustic wave (`level` in 0..1).
 */
export function applyVoiceToOrbFrame(frame: OrbFrame, size: number, phase: number, level: number): OrbFrame {
  const v = clamp01(level);
  const cx = size / 2;
  const cy = size / 2;
  // Compact & calm in silence (~0.84), expands and ripples organically on speech (~1.18).
  const baseScale = 0.84 + v * 0.3;
  const radiusBoost = 0.9 + v * 0.35;
  const alphaBoost = 0.72 + v * 0.42;

  const dots = frame.dots.map((dot) => {
    const dx = dot.x - cx;
    const dy = dot.y - cy;
    const theta = Math.atan2(dy, dx);
    const ripple = Math.sin(theta * 3 + phase * 5.2) * v * 0.13;
    const scale = baseScale + ripple;
    return {
      ...dot,
      x: cx + dx * scale,
      y: cy + dy * scale,
      r: dot.r * radiusBoost,
      a: Math.min(1, (dot.a ?? 1) * alphaBoost),
    };
  });

  const lines = frame.lines.map((line) => ({
    ...line,
    x1: cx + (line.x1 - cx) * baseScale,
    y1: cy + (line.y1 - cy) * baseScale,
    x2: cx + (line.x2 - cx) * baseScale,
    y2: cy + (line.y2 - cy) * baseScale,
    a: Math.min(1, (line.a ?? 1) * alphaBoost),
  }));

  return { dots, lines };
}

/**
 * Returns a stable `ThinkingOrb` `frame` callback that integrates animation phase smoothly
 * (no phase jumps) and scales speed, radius, ripple and brightness from `getLevel()` (0..1)
 * with zero React re-renders per frame.
 */
export function useVoiceReactiveOrbFrame(
  state: OrbState,
  size: OrbSize,
  getLevel: () => number,
  reactive: boolean,
): ModeFrame {
  const getLevelRef = useRef(getLevel);
  getLevelRef.current = getLevel;
  const reactiveRef = useRef(reactive);
  reactiveRef.current = reactive;

  const motionRef = useRef({
    lastNow: 0,
    phase: 0,
    smooth: 0,
  });

  return useCallback<ModeFrame>(
    (sz, _tSec, opts) => {
      const { mode, speed: baseSpeed } = resolvePreset(state, size);
      const now = typeof performance !== "undefined" ? performance.now() / 1000 : 0;
      const m = motionRef.current;
      const dt = m.lastNow > 0 ? Math.max(0, Math.min(0.05, now - m.lastNow)) : 0;
      m.lastNow = now;

      const isReactive = reactiveRef.current;
      const target = isReactive ? clamp01(getLevelRef.current()) : 0;
      // Fast attack on spoken syllables, smooth release between words.
      m.smooth = target > m.smooth ? m.smooth + (target - m.smooth) * 0.45 : m.smooth * 0.86 + target * 0.14;

      const speedMult = isReactive ? 0.45 + m.smooth * 3.1 : 1;
      m.phase += dt * baseSpeed * speedMult;

      const base = MODE_FRAMES[mode](sz, m.phase, opts);
      return isReactive ? applyVoiceToOrbFrame(base, sz, m.phase, m.smooth) : base;
    },
    [state, size],
  );
}
