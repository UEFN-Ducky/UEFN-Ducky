import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";
import { ThinkingOrb, type OrbState } from "thinking-orbs";

import { useOrbTheme } from "./orbTheme";
import type { DictationStatus } from "./useDictation";
import { useVoiceReactiveOrbFrame } from "./voiceReactiveOrb";

/**
 * Per-chat dictation status and mic level for the strip under the chat box. The level is a
 * plain number read each animation frame, so a loud mic never re-renders the composer.
 */
const statuses = new Map<string, DictationStatus>();
const levels = new Map<string, number>();
const listeners = new Set<() => void>();

export function setDictationStatus(chatId: string, status: DictationStatus): void {
  if (statuses.get(chatId) === status) return;
  statuses.set(chatId, status);
  if (status !== "listening") levels.set(chatId, 0);
  for (const fn of listeners) fn();
}

/** 0..1, how loud the mic is right now. */
export function setDictationLevel(chatId: string, level: number): void {
  levels.set(chatId, Math.max(0, Math.min(1, level)));
}

function subscribe(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

const LABEL: Partial<Record<DictationStatus, string>> = {
  connecting: "Starting the mic…",
  installing: "Downloading offline dictation…",
  listening: "Listening — your words appear above",
  transcribing: "Writing the last words…",
};

const ORB_STATE: Partial<Record<DictationStatus, OrbState>> = {
  connecting: "connecting",
  installing: "working",
  listening: "listening",
  transcribing: "composing",
};

const BARS = [0.45, 0.8, 1, 0.7, 0.5];

/** Thinking orb, bouncing level bars and what the mic is doing, under the textarea while dictating. */
export function DictationStrip({ chatId }: { chatId: string }) {
  const status = useSyncExternalStore(subscribe, () => statuses.get(chatId) ?? "idle");
  const orbTheme = useOrbTheme();
  const barsRef = useRef<HTMLSpanElement>(null);
  const orbState = ORB_STATE[status] ?? "listening";
  const getLevel = useCallback(() => levels.get(chatId) ?? 0, [chatId]);
  const orbFrame = useVoiceReactiveOrbFrame(orbState, 20, getLevel, status === "listening");

  useEffect(() => {
    if (status !== "listening") return;
    let frame = 0;
    let smooth = 0;
    const tick = () => {
      // Fast attack, slow release: speech pops, pauses settle.
      const level = levels.get(chatId) ?? 0;
      smooth = level > smooth ? level : smooth * 0.9 + level * 0.1;
      barsRef.current?.style.setProperty("--level", smooth.toFixed(3));
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [chatId, status]);

  const label = LABEL[status];
  if (!label) return null;
  return (
    <div className={`dictation-strip dictation-strip--${status}`} role="status" aria-live="polite">
      <ThinkingOrb className="dictation-strip-orb" state={orbState} size={20} theme={orbTheme} frame={orbFrame} aria-hidden />
      <span className="dictation-strip-bars" ref={barsRef} aria-hidden>
        {BARS.map((weight, i) => (
          <span key={i} style={{ "--weight": weight, "--i": i } as React.CSSProperties} />
        ))}
      </span>
      <span className="dictation-strip-label">{label}</span>
    </div>
  );
}

/** Test helper. */
export function _resetDictationStrip(): void {
  statuses.clear();
  levels.clear();
}
