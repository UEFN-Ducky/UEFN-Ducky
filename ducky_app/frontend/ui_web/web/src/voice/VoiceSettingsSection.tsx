import { useEffect, useState } from "react";

import { ChoiceDropdown } from "../components/ChoiceDropdown";
import { DuckyModelPicker } from "../components/ducky/DuckyModelPicker";
import { Icons } from "../icons/Icons";
import { runBridgeJob } from "../hooks/bridgeJobAsync";
import { getApi, isRemote } from "../hooks/usePanelApi";
import type { OfflineDictation, OfflineEngine } from "../types/panel";
import { GeneralSectionHeader } from "../views/settings/GeneralSectionHeader";
import { SettingsToggleRow } from "../views/settings/SettingsToggleRow";
import { DICTATION_SHORTCUT_OPTIONS, getDictationShortcut, setDictationShortcut, type DictationShortcut } from "./dictationShortcut";
import { OFFLINE_ENGINES } from "./offlineEngines";
import { SpeedDropdown } from "./SpeedDropdown";
import { ttsEngine } from "./ttsEngine";
import { useTtsVoiceOptions } from "./pluginVoices";
import { localWhisperUsable, windowsSpeechUsable } from "./transcriptionSession";
import {
  dictationLanguageOptions,
  getDictationLanguage,
  getVoiceSettings,
  loadVoiceSettings,
  setDictationLanguage,
  normalizeReplyLength,
  normalizeSttProvider,
  REPLY_LENGTH_OPTIONS,
  saveVoiceSettings,
  type ReplyLength,
  type SpokenStyle,
  type SttProvider,
  subscribeVoiceSettings,
} from "./voiceSettings";

type EngineState = "missing" | "installing" | "installed" | "failed";

function OfflineEngineRow({ engine, installed }: { engine: OfflineEngine; installed: boolean }) {
  const { name, size, about } = OFFLINE_ENGINES[engine];
  const [state, setState] = useState<EngineState>(installed ? "installed" : "missing");
  const [error, setError] = useState("");
  const install = async () => {
    setState("installing");
    setError("");
    const result = await runBridgeJob<{ ok: boolean; error?: string }>("voice_whisper_install", [engine], 1_800_000)
      .catch((e: unknown) => ({ ok: false, error: String(e) }));
    setState(result?.ok ? "installed" : "failed");
    if (!result?.ok) setError(result?.error || "Installation failed.");
  };
  const status = {
    missing: `Not installed — ${size}, downloaded once`,
    installing: `Downloading (${size})…`,
    installed: "Installed",
    failed: error,
  }[state];
  return (
    <div className="voice-settings-row">
      <span className="voice-settings-label">{name}: {about}</span>
      <p className="general-tab-section-desc" role="status">{status}</p>
      {state === "missing" || state === "failed" ? (
        <button type="button" className="voice-notice-action" onClick={() => void install()}>
          {state === "failed" ? "Retry install" : `Install ${name}`}
        </button>
      ) : null}
    </div>
  );
}

/** The offline engines as one-time add-ons: kept in app data, so app updates never download them again. */
export function OfflineDictationRow() {
  const [status, setStatus] = useState<OfflineDictation | null>(null);
  useEffect(() => {
    let live = true;
    void Promise.resolve(getApi()?.voice_whisper_installed?.(getDictationLanguage())).then((next) => {
      if (live && next) setStatus(next);
    });
    return () => {
      live = false;
    };
  }, []);
  return (
    <>
      <div className="voice-settings-row">
        <span className="voice-settings-label">Offline dictation</span>
        <p className="general-tab-section-desc">
          {status?.available.includes("parakeet") === false
            ? "Whisper works without internet."
            : "Both work without internet, and one is enough. With both installed, Parakeet Ultra takes its languages and Whisper all others."}
        </p>
      </div>
      {status?.available.map((engine) => (
        <OfflineEngineRow key={engine} engine={engine} installed={status.installed.includes(engine)} />
      )) ?? <p className="general-tab-section-desc" role="status">Checking…</p>}
    </>
  );
}

/**
 * Settings → Audio → AI Voice.
 * Defaults + live-voice prefs always editable; spoken-replies toggle is separate
 * and does not gate mic / live voice / these pickers.
 */
export function VoiceSettingsSection() {
  const [enabled, setEnabled] = useState(false);
  const [style, setStyle] = useState<SpokenStyle>("summary");
  const [model, setModel] = useState("");
  const [voice, setVoice] = useState("");
  const [speed, setSpeed] = useState(1);
  const [processTalk, setProcessTalk] = useState(0.7);
  const [sttProvider, setSttProvider] = useState<SttProvider>("");
  const [autoSend, setAutoSend] = useState(false);
  const [liveModel, setLiveModel] = useState("");
  const [replyLength, setReplyLength] = useState<ReplyLength>("short");
  const [dictationLang, setDictationLang] = useState(getDictationLanguage);
  const [langOptions] = useState(() => dictationLanguageOptions());
  const [shortcut, setShortcut] = useState(getDictationShortcut);
  const voices = useTtsVoiceOptions();
  const systemListen = windowsSpeechUsable() ? "Windows speech" : "Browser speech";
  const localDictation = localWhisperUsable();

  useEffect(() => {
    void loadVoiceSettings().then((s) => {
      setEnabled(s.enabled);
      setStyle(s.spokenStyle);
      setModel(s.summaryModel);
      setVoice(s.defaultVoice);
      setSpeed(s.defaultSpeed);
      setProcessTalk(s.processTalk);
      setSttProvider(s.sttProvider);
      setAutoSend(s.liveAutoSend);
      setLiveModel(s.liveModel);
      setReplyLength(s.replyLength);
    });
    return subscribeVoiceSettings(() => {
      const s = getVoiceSettings();
      setEnabled(s.enabled);
      setStyle(s.spokenStyle);
      setModel(s.summaryModel);
      setVoice(s.defaultVoice);
      setSpeed(s.defaultSpeed);
      setProcessTalk(s.processTalk);
      setSttProvider(s.sttProvider);
      setAutoSend(s.liveAutoSend);
      setLiveModel(s.liveModel);
      setReplyLength(s.replyLength);
    });
  }, []);

  return (
    <>
      <section className="general-tab-section">
        <GeneralSectionHeader icon={<Icons.Speaker />} title="Defaults" />
        <p className="general-tab-section-desc">
          Global AI voice defaults. A ducky&apos;s Voice picker &quot;AI Voice default&quot; uses
          these when it has no override.
        </p>
        <div className="general-tab-toggle-card">
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-spoken-style">
              Spoken style
            </label>
            <ChoiceDropdown
              id="voice-spoken-style"
              aria-label="Spoken style"
              mode="radio"
              value={style}
              options={[
                { value: "summary", label: "Short summary after reply" },
                { value: "speak_along", label: "Speak along while typing" },
              ]}
              onChange={(next) => {
                const styleNext: SpokenStyle = next === "speak_along" ? "speak_along" : "summary";
                setStyle(styleNext);
                void saveVoiceSettings({ spokenStyle: styleNext });
              }}
            />
          </div>
          <div className="voice-settings-row">
            <label className="voice-settings-label">Voice summary model</label>
            <DuckyModelPicker
              model={model}
              onChange={(next) => {
                setModel(next);
                void saveVoiceSettings({ summaryModel: next });
              }}
              allowClear
              requireTools={false}
              placeholder="Default model"
              label=""
              labeled
              hint="Cheap model for spoken summaries only. Leave empty for Default Model."
            />
          </div>
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-default-voice">
              Default voice
            </label>
            <ChoiceDropdown
              id="voice-default-voice"
              aria-label="Default voice"
              mode="radio"
              value={voice}
              options={[
                { value: "", label: isRemote() ? "System speech (default)" : "Windows Speech (default)" },
                ...voices.map((v) => ({ value: v.id, label: v.label })),
              ]}
              onChange={(next) => {
                setVoice(next);
                void saveVoiceSettings({ defaultVoice: next });
                ttsEngine.setVoice(next);
              }}
            />
          </div>
          {!isRemote() ? (
            <button type="button" className="voice-notice-action"
              onClick={() => void getApi()?.voice_open_windows_settings?.("voice_download")}>
              Download Windows voices
            </button>
          ) : null}
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-default-speed">
              Talking speed
            </label>
            <SpeedDropdown
              id="voice-default-speed"
              aria-label="Talking speed"
              value={speed || 1}
              onChange={(value) => {
                const next = value || 1;
                setSpeed(next);
                void saveVoiceSettings({ defaultSpeed: next });
                ttsEngine.setRate(next);
              }}
            />
          </div>
        </div>
      </section>

      <section className="general-tab-section">
        <GeneralSectionHeader icon={<Icons.Mic />} title="Live Voice" />
        <div className="general-tab-toggle-card">
          <p className="general-tab-section-desc">
            The mic button writes what you say into the chat box — you press Send. Live voice talks
            back; turn on Auto-send to send each pause as a turn. {systemListen} needs no key
            {systemListen === "Windows speech"
              ? " (Windows Settings → Privacy & security → Speech → Online speech recognition must be on)."
              : "."}
          </p>
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-stt-provider">
              Listen
            </label>
            <ChoiceDropdown
              id="voice-stt-provider"
              aria-label="Listen backend"
              mode="radio"
              value={sttProvider === "webspeech" || (sttProvider === "whisper" && !localDictation) ? "" : sttProvider}
              options={[
                { value: "", label: systemListen, hint: "Free, no extra key" },
                ...(localDictation ? [
                  { value: "whisper", label: "Offline (dictation)", hint: "No internet: Whisper for 100 languages (583 MB) or Parakeet Ultra, faster, for 25 European ones (486 MB). Live voice keeps Windows speech." },
                ] : []),
                { value: "openai", label: "OpenAI", hint: "Fastest live words — needs an OpenAI key" },
              ]}
              onChange={(next) => {
                const value = normalizeSttProvider(next);
                setSttProvider(value);
                void saveVoiceSettings({ sttProvider: value });
              }}
            />
          </div>
          {localDictation ? <OfflineDictationRow /> : null}
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-dictation-language">
              Dictation language
            </label>
            <ChoiceDropdown
              id="voice-dictation-language"
              aria-label="Dictation language"
              mode="radio"
              value={dictationLang}
              options={langOptions}
              onChange={(next) => {
                const code = String(next || "");
                setDictationLang(code);
                setDictationLanguage(code);
              }}
            />
          </div>
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-dictation-shortcut">
              Dictation shortcut
            </label>
            <ChoiceDropdown
              id="voice-dictation-shortcut"
              aria-label="Dictation shortcut"
              mode="radio"
              value={shortcut}
              options={DICTATION_SHORTCUT_OPTIONS}
              onChange={(next) => {
                const value = next as DictationShortcut;
                setShortcut(value);
                setDictationShortcut(value);
              }}
            />
            <p className="general-tab-section-desc">
              Starts and stops the mic of the chat you used last. In live voice it mutes the mic.
            </p>
          </div>
          <div className="voice-settings-row">
            <label className="voice-settings-label">Live voice model</label>
            <DuckyModelPicker
              model={liveModel}
              onChange={(next) => {
                setLiveModel(next);
                void saveVoiceSettings({ liveModel: next });
              }}
              allowClear
              requireTools={false}
              placeholder="The chat's model"
              label=""
              labeled
              hint="Fast model that answers live talk right away while the chat's agent keeps working. Empty = the chat's model."
            />
          </div>
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-reply-length">
              Spoken reply length
            </label>
            <ChoiceDropdown
              id="voice-reply-length"
              aria-label="Spoken reply length"
              mode="radio"
              value={replyLength}
              options={REPLY_LENGTH_OPTIONS}
              onChange={(next) => {
                const value = normalizeReplyLength(next);
                setReplyLength(value);
                void saveVoiceSettings({ replyLength: value });
              }}
            />
          </div>
          <SettingsToggleRow
            id="toggle-voice-live-auto-send"
            label="Auto-send in live voice"
            description="Send what you said when you pause. Off: your words go into the chat box and you press Send."
            checked={autoSend}
            onChange={(value) => {
              setAutoSend(value);
              void saveVoiceSettings({ liveAutoSend: value });
            }}
          />
          <div className="voice-settings-row">
            <label className="voice-settings-label" htmlFor="voice-process-talk">
              Process talk
            </label>
            <p className="general-tab-section-desc">
              How much to narrate tools and thinking during live chat. Final answers still speak.
            </p>
            <div className="live-voice-process-talk live-voice-process-talk--settings">
              <input
                id="voice-process-talk"
                type="range"
                className="live-voice-process-talk-input"
                min={0}
                max={1}
                step={0.05}
                value={processTalk}
                aria-label="Process talk amount"
                onChange={(e) => {
                  const next = Number(e.target.value);
                  setProcessTalk(next);
                  void saveVoiceSettings({ processTalk: next });
                }}
              />
              <span className="live-voice-process-talk-value">
                {processTalk <= 0 ? "Off" : `${Math.round(processTalk * 100)}%`}
              </span>
            </div>
          </div>
        </div>
      </section>

      <section className="general-tab-section">
        <GeneralSectionHeader icon={<Icons.Speaker />} title="Spoken replies" />
        <div className="general-tab-toggle-card">
          <SettingsToggleRow
            id="toggle-voice-enable"
            label="Enable spoken replies"
            description="Read Ducky's answer aloud after you send a message. Only replies to your own messages speak — never background chats or automations. Stop any time with the ■ button by the mic."
            checked={enabled}
            onChange={(value) => {
              setEnabled(value);
              void saveVoiceSettings({ enabled: value });
            }}
          />
        </div>
      </section>
    </>
  );
}
