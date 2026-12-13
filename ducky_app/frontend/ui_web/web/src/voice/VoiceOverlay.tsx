import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { Icons } from "../icons/Icons";
import { getApi } from "../hooks/usePanelApi";
import {
  getLiveVoiceState,
  subscribeLiveVoiceChats,
  type LiveVoiceState,
  type LiveVoiceUiStatus,
} from "./liveChats";
import { isAudioMuted, saveAudioSettings, subscribeAudioSettings } from "./audioSettings";
import { LiveVoicePickers } from "./LiveVoicePickers";
import { runSpeechErrorAction, speechErrorActionLabel } from "./speechErrors";
import { ttsEngine, type TtsProgress } from "./ttsEngine";
import { VoiceOrb, type VoiceOrbStatus } from "./VoiceOrb";
import "../theme/styles/live-voice.css";

export type VoiceOverlayProps = {
  chatId: string;
  open: boolean;
  onClose: () => void;
  onBack: () => void;
  onForward: () => void;
  onNewest: () => void;
  /** Stop Ducky talking now; listening continues. */
  onStopSpeaking?: () => void;
  /** Reopen the mic after an error. */
  onRetry?: () => void;
  hasPrev?: boolean;
  hasNext?: boolean;
  hasNewer?: boolean;
  /** Send each spoken turn on a pause (off = words go into the chat box). */
  autoSend?: boolean;
  setAutoSend?: (value: boolean) => void;
  voiceId?: string;
  speed?: number;
  setVoiceId?: (value: string) => void;
  setSpeed?: (value: number) => void;
  processTalk?: number;
  setProcessTalk?: (value: number) => void;
  /** Sit above the composer textarea instead of floating over the chat. */
  inline?: boolean;
  /** When false, voice/speed pickers stay off this panel. */
  showPickers?: boolean;
  /** Mic off — type only; replies still speak. */
  muted?: boolean;
  /** Mute / unmute the mic from the bar. */
  setMuted?: (value: boolean) => void;
  chatModel?: string;
  setChatModel?: (value: string) => void;
  codingAgent?: string;
  setCodingAgent?: (value: string) => void;
  showChatModel?: boolean;
};

/** The bar's status as the orb's state (connecting / loading a voice read as thinking). */
export function orbStatusFor(status: string): VoiceOrbStatus {
  if (status === "connecting") return "thinking";
  if (status === "thinking" || status === "speaking" || status === "muted" || status === "error") return status;
  return "listening";
}

function statusLabel(status: LiveVoiceUiStatus, loadingVoice: boolean, muted: boolean): string {
  if (status === "error") return "Mic problem";
  if (status === "connecting") return "Starting the mic…";
  if (loadingVoice) return "Loading voice…";
  if (status === "thinking") return "Thinking…";
  if (status === "speaking") return "Speaking…";
  if (muted || status === "muted") return "Muted — type to chat";
  if (status === "listening") return "Listening…";
  return "";
}

/**
 * Live-voice panel. Inline mode slides in above the composer; floating is legacy.
 */
export function VoiceOverlay({
  chatId,
  open,
  onClose,
  onBack,
  onForward,
  onNewest,
  onStopSpeaking,
  onRetry,
  hasPrev = false,
  hasNext = false,
  hasNewer = false,
  autoSend = false,
  setAutoSend,
  voiceId = "",
  speed = 1,
  setVoiceId,
  setSpeed,
  processTalk,
  setProcessTalk,
  inline = false,
  showPickers = true,
  muted = false,
  setMuted,
  chatModel,
  setChatModel,
  codingAgent,
  setCodingAgent,
  showChatModel = false,
}: VoiceOverlayProps) {
  const [state, setState] = useState<LiveVoiceState>(() => getLiveVoiceState(chatId));
  const [tts, setTts] = useState<TtsProgress>(() => ttsEngine.getProgress());

  useEffect(() => {
    setState(getLiveVoiceState(chatId));
    return subscribeLiveVoiceChats(() => setState(getLiveVoiceState(chatId)));
  }, [chatId]);

  useEffect(() => ttsEngine.onProgress(setTts), []);

  // Voice settings live in a popup, not a row of unlabeled chips.
  const [settingsOpen, setSettingsOpen] = useState(false);
  const settingsRef = useRef<HTMLDivElement>(null);
  const settingsBtnRef = useRef<HTMLButtonElement>(null);
  const [settingsPos, setSettingsPos] = useState<{ left: number; bottom: number } | null>(null);
  useLayoutEffect(() => {
    if (!settingsOpen) return;
    const place = () => {
      const r = settingsBtnRef.current?.getBoundingClientRect();
      if (!r) return;
      const width = Math.min(420, window.innerWidth - 16);
      const left = Math.max(8, Math.min(r.right - width, window.innerWidth - width - 8));
      setSettingsPos({ left, bottom: window.innerHeight - r.top + 8 });
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  }, [settingsOpen]);
  useEffect(() => {
    if (!settingsOpen) return;
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node;
      if (settingsRef.current?.contains(t) || settingsBtnRef.current?.contains(t)) return;
      setSettingsOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setSettingsOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [settingsOpen]);

  // "Mute all audio" silences every reply; the panel kept saying "Speaking…" with no sound.
  const [soundMuted, setSoundMuted] = useState<boolean>(() => isAudioMuted());
  useEffect(() => {
    setSoundMuted(isAudioMuted());
    const unsubscribe = subscribeAudioSettings(() => setSoundMuted(isAudioMuted()));
    return () => {
      unsubscribe();
    };
  }, []);

  if (!open) return null;

  const loadingVoice = tts.loading;
  const micMuted = muted || state.muted || state.status === "muted";
  const label =
    soundMuted && state.status === "speaking" ? "Sound is muted" : statusLabel(state.status, loadingVoice, micMuted);
  const pickers = showPickers && Boolean(setVoiceId && setSpeed);
  const busyOrb =
    state.status === "thinking" ||
    state.status === "speaking" ||
    state.status === "error" ||
    state.status === "connecting";
  const orbStatus = loadingVoice
    ? "thinking"
    : busyOrb
      ? state.status === "connecting"
        ? "thinking"
        : state.status
      : micMuted
        ? "muted"
        : state.status;
  const speaking = tts.state === "speaking";
  const paused = tts.state === "paused";
  const talking = speaking || paused;
  const heard = state.status !== "error" ? state.userInterim.trim() : "";

  return (
    <div
      className={`voice-overlay${inline ? " voice-overlay--composer" : ""}`}
      role="dialog"
      aria-label="Live voice"
    >
      <div className={`voice-overlay-card voice-overlay-card--${orbStatus}`}>
        <div className="voice-overlay-top">
          <div className="voice-overlay-identity">
            <div className="voice-overlay-orb-wrap voice-overlay-orb-wrap--live" aria-hidden>
              <VoiceOrb status={orbStatusFor(orbStatus)} size="small" />
            </div>
            <div className="voice-overlay-copy">
              <div
                className={`voice-overlay-status${orbStatus === "listening" ? " voice-overlay-status--live" : ""}`}
                aria-live="polite"
              >
                {label}
              </div>
              {heard ? <div className="voice-overlay-heard">“{heard}”</div> : null}
              {state.nextSpeaker ? <div className="voice-overlay-next">{state.nextSpeaker}</div> : null}
              {soundMuted ? (
                <div className="voice-overlay-next" role="alert">
                  Ducky&apos;s audio is muted, so replies won&apos;t play.
                  <button type="button" className="voice-btn" title="Unmute Ducky" aria-label="Unmute Ducky"
                    onClick={() => void saveAudioSettings({ audioMuted: false })}>
                    <Icons.Speaker />
                  </button>
                </div>
              ) : null}
              {loadingVoice && tts.loadingMessage ? (
                <div className="voice-overlay-next" role="status">{tts.loadingMessage}</div>
              ) : null}
              {tts.error ? (
                <div className="voice-overlay-next" role="alert">
                  {tts.error}
                  {tts.errorCode === "voice_missing" ? (
                    <button type="button" className="voice-btn" title="Download a Windows voice" aria-label="Download a Windows voice"
                      onClick={() => void getApi()?.voice_open_windows_settings?.("voice_download")}>
                      <Icons.Download />
                    </button>
                  ) : null}
                </div>
              ) : null}
              {state.status !== "error" && state.notice ? (
                <div className="voice-overlay-next">{state.notice}</div>
              ) : null}
            </div>
          </div>
          <div className="voice-overlay-transport">
            <button
              type="button"
              className="voice-btn voice-btn--tiny"
              title="Previous line"
              onClick={onBack}
              disabled={!hasPrev}
            >
              <Icons.Back />
            </button>
            <button
              type="button"
              className="voice-btn voice-btn--tiny"
              title={paused ? "Resume" : speaking ? "Pause" : "Play"}
              disabled={!talking && !hasPrev && !hasNext}
              onClick={() => {
                if (paused) ttsEngine.resume();
                else if (talking) ttsEngine.pause();
                else if (hasPrev) onBack();
                else onForward();
              }}
            >
              {paused || !speaking ? <Icons.Play /> : <Icons.Pause />}
            </button>
            <button
              type="button"
              className="voice-btn voice-btn--tiny"
              title="Stop talking"
              aria-label="Stop talking"
              disabled={!talking && !loadingVoice}
              onClick={() => (onStopSpeaking ? onStopSpeaking() : ttsEngine.cancel())}
            >
              <Icons.Stop />
            </button>
            <button
              type="button"
              className="voice-btn voice-btn--tiny"
              title="Next line"
              onClick={onForward}
              disabled={!hasNext}
            >
              <Icons.Skip />
            </button>
            {hasNewer ? (
              <button
                type="button"
                className="voice-btn voice-btn--tiny"
                title="Newest line"
                onClick={onNewest}
              >
                <Icons.SkipToEnd />
              </button>
            ) : null}
            <span className="voice-overlay-transport-split" aria-hidden />
            {setMuted ? (
              <button
                type="button"
                className={`voice-btn voice-btn--tiny${micMuted ? " is-on" : ""}`}
                aria-pressed={micMuted}
                title={micMuted ? "Unmute mic" : "Mute mic — keep hearing replies"}
                aria-label={micMuted ? "Unmute microphone" : "Mute microphone"}
                onClick={() => setMuted(!micMuted)}
              >
                {micMuted ? <Icons.MicOff /> : <Icons.Mic />}
              </button>
            ) : null}
            {pickers ? (
              <button
                ref={settingsBtnRef}
                type="button"
                className={`voice-btn voice-btn--tiny${settingsOpen ? " is-on" : ""}`}
                aria-expanded={settingsOpen}
                aria-haspopup="dialog"
                title="Voice settings"
                aria-label="Voice settings"
                onClick={() => setSettingsOpen((v) => !v)}
              >
                <Icons.Settings />
              </button>
            ) : null}
            {setAutoSend ? (
              <button
                type="button"
                className={`voice-overlay-manual-toggle${autoSend ? " is-on" : ""}`}
                aria-pressed={autoSend}
                title={
                  autoSend
                    ? "Auto-send on: each pause sends what you said"
                    : "Auto-send off: what you say goes into the box — press Send"
                }
                onClick={() => setAutoSend(!autoSend)}
              >
                Auto-send
              </button>
            ) : null}
            <button
              type="button"
              className="voice-btn voice-btn--tiny voice-overlay-exit"
              title="Exit live voice"
              onClick={onClose}
            >
              <Icons.Close />
            </button>
          </div>
        </div>
        {state.status === "error" && state.error ? (
          <div className="voice-notice voice-notice--error voice-notice--inline" role="alert">
            <span className="voice-notice-icon" aria-hidden>
              <Icons.AlertTriangle />
            </span>
            <span className="voice-notice-text">{state.error}</span>
            {state.errorAction ? (
              <button
                type="button"
                className="voice-notice-action"
                onClick={() => runSpeechErrorAction(state.errorAction!)}
              >
                {speechErrorActionLabel(state.errorAction)}
              </button>
            ) : null}
            {onRetry ? (
              <button type="button" className="voice-notice-action" onClick={onRetry}>
                Try again
              </button>
            ) : null}
          </div>
        ) : null}
        {pickers && settingsOpen && settingsPos && setVoiceId && setSpeed ? createPortal(
          <div
            ref={settingsRef}
            className="voice-settings-pop"
            role="dialog"
            aria-label="Voice settings"
            style={{ left: settingsPos.left, bottom: settingsPos.bottom }}
          >
            <div className="voice-settings-pop-head">
              <span>Voice settings</span>
              <button
                type="button"
                className="voice-btn voice-btn--tiny"
                aria-label="Close voice settings"
                onClick={() => setSettingsOpen(false)}
              >
                <Icons.Close />
              </button>
            </div>
            <div className="voice-settings-pop-sub">Changes apply right away, even mid-conversation.</div>
            <LiveVoicePickers
              voiceId={voiceId}
              speed={speed}
              setVoiceId={setVoiceId}
              setSpeed={setSpeed}
              processTalk={processTalk}
              setProcessTalk={setProcessTalk}
              chatModel={chatModel}
              setChatModel={setChatModel}
              codingAgent={codingAgent}
              setCodingAgent={setCodingAgent}
              showChatModel={showChatModel}
            />
          </div>,
          document.body,
        ) : null}
      </div>
    </div>
  );
}
