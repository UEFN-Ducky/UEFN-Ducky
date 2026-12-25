import { useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { ThinkingOrb, type OrbState } from "thinking-orbs";

import { useOrbTheme } from "./orbTheme";
import { ttsEngine } from "./ttsEngine";
import { useVoiceReactiveOrbFrame } from "./voiceReactiveOrb";

export type VoiceOrbStatus = "listening" | "thinking" | "speaking" | "muted" | "error";

export type VoiceOrbProps = {
  status: VoiceOrbStatus;
  /** Mic stream to read the level from while listening; without it the orb idles gently. */
  stream?: MediaStream | null;
  /** Fixed level 0..1 (overrides the stream; handy for tests and previews). */
  level?: number;
  /** Force reduced motion on or off; default follows `prefers-reduced-motion`. */
  reducedMotion?: boolean;
  size?: "large" | "small";
};

const REDUCED_QUERY = "(prefers-reduced-motion: reduce)";

function readReducedMotion(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
  return window.matchMedia(REDUCED_QUERY).matches;
}

/** True while the OS asks for less motion; follows changes live. */
export function usePrefersReducedMotion(): boolean {
  const [reduced, setReduced] = useState(readReducedMotion);
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia(REDUCED_QUERY);
    const onChange = () => setReduced(mq.matches);
    onChange();
    mq.addEventListener?.("change", onChange);
    return () => mq.removeEventListener?.("change", onChange);
  }, []);
  return reduced;
}

/** Mic loudness 0..1 from an AnalyserNode on `stream`; 0 when there is no stream or no Web Audio. */
function useMicLevel(stream: MediaStream | null | undefined, active: boolean): number {
  const [level, setLevel] = useState(0);
  useEffect(() => {
    if (!stream || !active) {
      setLevel(0);
      return;
    }
    const Ctx: typeof AudioContext | undefined =
      typeof window !== "undefined"
        ? window.AudioContext || (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext
        : undefined;
    if (!Ctx) return;
    let ctx: AudioContext;
    try {
      ctx = new Ctx();
    } catch {
      return;
    }
    const source = ctx.createMediaStreamSource(stream);
    const analyser = ctx.createAnalyser();
    analyser.fftSize = 512;
    source.connect(analyser);
    const buf = new Uint8Array(analyser.fftSize);
    let raf = 0;
    let smooth = 0;
    const tick = () => {
      analyser.getByteTimeDomainData(buf);
      let sum = 0;
      for (let i = 0; i < buf.length; i++) {
        const v = (buf[i] - 128) / 128;
        sum += v * v;
      }
      const rms = Math.min(1, Math.sqrt(sum / buf.length) * 4);
      smooth = smooth * 0.7 + rms * 0.3;
      setLevel(Math.round(smooth * 100) / 100);
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => {
      cancelAnimationFrame(raf);
      source.disconnect();
      void ctx.close().catch(() => undefined);
    };
  }, [stream, active]);
  return level;
}

/** Bumps once per spoken word (TTS char index moves) so the orb swells on each word. */
function useSpokenBeat(active: boolean): number {
  const [beat, setBeat] = useState(0);
  const lastIndex = useRef(-1);
  useEffect(() => {
    if (!active) return;
    return ttsEngine.onProgress((p) => {
      if (p.charIndex === lastIndex.current) return;
      lastIndex.current = p.charIndex;
      setBeat((b) => (b + 1) % 1000);
    });
  }, [active]);
  return beat;
}

const VOICE_ORB_STATE: Record<VoiceOrbStatus, OrbState> = {
  listening: "listening",
  thinking: "working",
  speaking: "composing",
  muted: "breathing",
  error: "shaping",
};

/**
 * Live-voice orb: dotted ThinkingOrb over a reactive halo that ripples with the mic level while
 * listening, pulses while speaking, and breathes slowly while thinking.
 */
export function VoiceOrb({ status, stream, level, reducedMotion, size = "large" }: VoiceOrbProps) {
  const prefersReduced = usePrefersReducedMotion();
  const orbTheme = useOrbTheme();
  const still = reducedMotion ?? prefersReduced;
  const micLevel = useMicLevel(stream, status === "listening" && !still && level === undefined);
  const beat = useSpokenBeat(status === "speaking" && !still);
  const live = level ?? micLevel;
  const reactive = status === "listening" && (level !== undefined || Boolean(stream));
  const levelRef = useRef(0);
  levelRef.current = still ? 0 : live;
  const speakPulseRef = useRef(0);
  useEffect(() => {
    if (status === "speaking" && !still) speakPulseRef.current = 0.85;
  }, [beat, status, still]);
  const getOrbLevel = useCallback(() => {
    if (status === "speaking") {
      speakPulseRef.current *= 0.9;
      return Math.max(0.25, speakPulseRef.current);
    }
    return levelRef.current;
  }, [status]);
  const orbFrame = useVoiceReactiveOrbFrame(
    VOICE_ORB_STATE[status],
    64,
    getOrbLevel,
    !still && (status === "listening" || status === "speaking"),
  );
  const style = { "--orb-level": still ? 0 : live } as CSSProperties;

  return (
    <div
      className={`voice-orb voice-orb--${status} voice-orb--${size}${still ? " voice-orb--still" : ""}${
        reactive ? " voice-orb--reactive" : ""
      }`}
      data-animated={still ? "false" : "true"}
      style={style}
      aria-hidden
    >
      <span className="voice-orb-ring voice-orb-ring--outer" />
      <span className="voice-orb-ring voice-orb-ring--inner" />
      <span key={status === "speaking" ? beat : 0} className="voice-orb-core" />
      <ThinkingOrb
        className="voice-orb-canvas"
        state={VOICE_ORB_STATE[status]}
        size={64}
        theme={orbTheme}
        frame={orbFrame}
        paused={still || status === "muted" || status === "error"}
        aria-hidden
      />
    </div>
  );
}
