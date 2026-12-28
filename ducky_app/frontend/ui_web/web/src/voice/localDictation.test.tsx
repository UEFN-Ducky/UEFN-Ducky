// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { ConfirmModalProvider } from "../contexts/ConfirmModalContext";
import { _resetWhisperDeclined, createBatchTranscriptionSession, localWhisperUsable, prewarmSpeech } from "./transcriptionSession";
import { useDictation } from "./useDictation";
import type { OfflineEngine } from "../types/panel";
import { _resetVoiceSettingsCache, saveVoiceSettings, setDictationLanguage } from "./voiceSettings";

const mock = vi.hoisted(() => ({
  /** The engine the backend names for the next phrase, "" for none. */
  engine: "" as OfflineEngine | "",
  offer: "parakeet" as OfflineEngine | "",
  asked: vi.fn(),
  frame: null as ((input: Float32Array, rate: number) => void) | null,
  microphone: vi.fn(),
  job: vi.fn(),
  stop: vi.fn(),
  final: vi.fn(),
}));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => ({
    voice_whisper_installed: async (lang: string) => {
      mock.asked(lang);
      return { ready: mock.engine !== "", engine: mock.engine, offer: mock.offer, installed: [], available: [] };
    },
  }),
  isRemote: () => false,
}));
vi.mock("../hooks/bridgeJobAsync", () => ({ runBridgeJob: mock.job }));
vi.mock("./micPermission", () => ({ requestMicAccess: mock.microphone }));
vi.mock("./pcmCapture", async (original) => ({
  ...await original<typeof import("./pcmCapture")>(),
  startPcmCapture: async (_stream: unknown, onFrame: typeof mock.frame) => {
    mock.frame = onFrame;
    return { sampleRate: 48_000, stop: mock.stop };
  },
}));

function Dictate() {
  const dictation = useDictation({ onInterim: () => {}, onFinal: mock.final });
  return <>
    <button onClick={dictation.toggle}>Dictate</button>
    <output>{dictation.status}</output>
    {dictation.notice?.message}
  </>;
}
function renderDictate() {
  render(<ConfirmModalProvider><Dictate /></ConfirmModalProvider>);
}
async function click(label: RegExp) {
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: label })); });
}

beforeEach(() => {
  vi.resetAllMocks();
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (Windows NT 10.0; Win64; x64)");
  void saveVoiceSettings({ sttProvider: "whisper" });
  mock.engine = "";
  mock.offer = "parakeet";
  mock.frame = null;
  mock.job.mockImplementation(async (method: string, args: string[]) => {
    if (method === "voice_whisper_install") mock.engine = args[0] as OfflineEngine;
    return { ok: true, text: "Bonjour" };
  });
});
afterEach(() => { cleanup(); vi.restoreAllMocks(); setDictationLanguage(""); _resetVoiceSettingsCache(); _resetWhisperDeclined(); });

it("offers offline dictation on the default listen setting; Later falls back and is not asked again", async () => {
  void saveVoiceSettings({ sttProvider: "" });
  renderDictate();
  await click(/^Dictate$/);
  expect(screen.getByText("Install offline dictation?")).toBeTruthy();
  await click(/^Later/);
  expect(mock.job).not.toHaveBeenCalled();
  expect(mock.microphone).not.toHaveBeenCalled();
  await click(/^Dictate$/);
  expect(screen.queryByText("Install offline dictation?")).toBeNull();
});

it.each(["", "whisper"] as const)("whoever has only Whisper dictates at once, with no question (Listen: %o)", async (sttProvider) => {
  void saveVoiceSettings({ sttProvider });
  mock.engine = "whisper"; // the new engine would fit better and is on offer
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  expect(mock.microphone).toHaveBeenCalledOnce();
  expect(mock.job.mock.calls.map(([method]) => method)).not.toContain("voice_whisper_install");
  session.abort();
});

it.each(["", "whisper"] as const)("hovering the microphone loads no model, the press does (Listen: %o)", async (sttProvider) => {
  void saveVoiceSettings({ sttProvider });
  setDictationLanguage("fr");
  mock.engine = "parakeet";
  prewarmSpeech();
  await new Promise((done) => setTimeout(done));
  expect(mock.asked).not.toHaveBeenCalled();
  expect(mock.job).not.toHaveBeenCalled();
  const session = createBatchTranscriptionSession();
  await session.start({});
  expect(mock.job.mock.calls).toEqual([["voice_whisper_transcribe", ["", "fr", ""], 150_000]]);
  session.abort();
});

it("a damaged model ends the dictation with its reason, and the next press asks to download it", async () => {
  mock.engine = "parakeet";
  mock.microphone.mockResolvedValue({ getTracks: () => [] });
  mock.job.mockImplementationOnce(async () => {
    mock.engine = ""; // the backend removed the file
    return { ok: false, error: "The file was damaged" };
  });
  renderDictate();
  await click(/^Dictate$/);
  await waitFor(() => expect(screen.getByText(/The file was damaged/)).toBeTruthy());
  await click(/^Dictate$/);
  expect(screen.getByText("Install offline dictation?")).toBeTruthy();
});

it("offers the engine that fits the picked language, with its size, and installs that one", async () => {
  setDictationLanguage("ja");
  mock.offer = "whisper";
  renderDictate();
  await click(/^Dictate$/);
  expect(mock.asked).toHaveBeenCalledWith("ja");
  expect(screen.getByText(/Whisper \(583 MB\).*100 languages/)).toBeTruthy();
  await click(/^Install and dictate/);
  expect(mock.job).toHaveBeenCalledWith("voice_whisper_install", ["whisper"], 1_800_000);
});

it("the new engine's offer says where to pick another language", async () => {
  renderDictate();
  await click(/^Dictate$/);
  expect(screen.getByText(/Parakeet Ultra \(486 MB\).*25 European languages.*Dictation language/)).toBeTruthy();
});

it.each([["whisper", 16_000], ["parakeet", 8_000]] as const)("half a second of speech reaches %s as %i samples", async (engine, samples) => {
  mock.engine = engine;
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  mock.frame!(new Float32Array(24_000).fill(0.2), 48_000);
  await session.stop();
  const [, args] = mock.job.mock.calls.at(-1)!;
  const sent = (atob(args[0]).length - 44) / 2; // 16-bit samples after the WAV header
  expect(Math.abs(sent - samples)).toBeLessThan(100);
});

it("keeps Linux desktop dictation on its system backend", () => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (X11; Linux x86_64)");
  expect(localWhisperUsable()).toBe(false);
});

it("offers installation on click, Later keeps the mic closed and the next click offers it again", async () => {
  renderDictate();
  expect(screen.queryByRole("dialog")).toBeNull();
  await click(/^Dictate$/);
  expect(screen.getByText("Install offline dictation?")).toBeTruthy();
  await click(/^Later/);
  expect(mock.job).not.toHaveBeenCalled();
  expect(mock.microphone).not.toHaveBeenCalled();
  await click(/^Dictate$/);
  expect(screen.getByRole("dialog")).toBeTruthy();
});

it("installs once, activates the mic and transcribes the final phrase on Stop", async () => {
  renderDictate();
  await click(/^Dictate$/);
  await click(/^Install and dictate/);
  expect(mock.job.mock.calls.map(([method]) => method)).toEqual(["voice_whisper_install", "voice_whisper_transcribe"]);
  expect(mock.microphone).toHaveBeenCalledOnce();
  mock.frame!(new Float32Array(48_000).fill(0.2), 48_000);
  await click(/^Dictate$/);
  await waitFor(() => expect(mock.final).toHaveBeenCalledWith("Bonjour"));
  await click(/^Dictate$/);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(mock.microphone).toHaveBeenCalledTimes(2);
  // One install; the rest are live re-reads and the final pass.
  expect(mock.job.mock.calls.filter(([method]) => method === "voice_whisper_install")).toHaveLength(1);
});

it("transcribes continuous speech within the native bridge limit and drains the remainder on Stop", async () => {
  mock.engine = "whisper";
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  const frame = new Float32Array(4096).fill(0.2);
  for (let i = 0; i < 265; i++) mock.frame!(frame, 48_000);
  await waitFor(() => expect(mock.final).toHaveBeenCalledTimes(1));
  await session.stop();
  expect(mock.final).toHaveBeenCalledTimes(2);
  for (const [name, args] of mock.job.mock.calls) {
    expect(name).toBe("voice_whisper_transcribe");
    expect(JSON.stringify(args).length).toBeLessThan(1024 * 1024 - 1024);
  }
});

const LOUD = new Float32Array(4096).fill(0.2); // 85 ms at 48 kHz
const QUIET = new Float32Array(4096);

it("shows live words while speaking", async () => {
  mock.engine = "whisper";
  const interim = vi.fn();
  const session = createBatchTranscriptionSession();
  await session.start({ onInterim: interim, onFinal: mock.final });
  for (let i = 0; i < 13; i++) mock.frame!(LOUD, 48_000); // > 1 s
  await waitFor(() => expect(interim).toHaveBeenCalledWith("Bonjour"));
  expect(mock.final).not.toHaveBeenCalled();
  session.abort();
});

it("locks the detected language after 2 s and sends what was said as the prompt", async () => {
  mock.engine = "whisper";
  mock.job.mockImplementation(async () => ({ ok: true, text: "Hola amigos", language: "spanish" }));
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  for (let i = 0; i < 30; i++) mock.frame!(LOUD, 48_000); // 2.6 s
  for (let i = 0; i < 15; i++) mock.frame!(QUIET, 48_000); // 1.3 s pause ends the phrase
  await waitFor(() => expect(mock.final).toHaveBeenCalledWith("Hola amigos"));
  for (let i = 0; i < 5; i++) mock.frame!(LOUD, 48_000);
  await session.stop();
  const [, args] = mock.job.mock.calls.at(-1)!;
  expect(args[1]).toBe("spanish");
  expect(args[2]).toBe("Hola amigos");
});

/** `seconds` of a sound at 48 kHz, in the frames the microphone gives. */
function hear(seconds: number, sample: (at: number) => number) {
  const total = Math.round(seconds * 48_000);
  for (let start = 0; start < total; start += 4096) {
    mock.frame!(Float32Array.from({ length: Math.min(4096, total - start) }, (_, i) => sample(start + i)), 48_000);
  }
}
/** A voice: a tone that swells and fades like syllables. */
const voice = (loud: number) => (at: number) => loud * Math.abs(Math.sin(at / 4000)) * Math.sin(at / 40);
const hiss = (loud: number) => () => loud * (Math.random() * 2 - 1);
const silence = () => 0;
/** Phrases that reached the engine; the empty one only loads the model. */
const read = () => mock.job.mock.calls.filter(([, args]) => args[0] !== "");

it.each([
  ["silence", (at: number) => (at % 40_000 === 0 ? 0.01 : 0)],
  ["a fan", hiss(0.03)],
  ["key presses", (at: number) => (at % 24_000 < 480 ? 0.3 : 0.001)],
])("%s never reaches Parakeet Ultra and adds no text", async (_name, sound) => {
  mock.engine = "parakeet";
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  hear(3, sound);
  await session.stop();
  expect(read()).toHaveLength(0);
  expect(mock.final).not.toHaveBeenCalled();
});

it.each([["normal", 0.2, 0], ["quiet, beside a fan", 0.05, 0.005]] as const)("a %s voice reaches Parakeet Ultra", async (_name, loud, fan) => {
  mock.engine = "parakeet";
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  const [speech, noise] = [voice(loud), hiss(fan)];
  hear(1, (at) => speech(at) + noise());
  await session.stop();
  expect(mock.final).toHaveBeenCalledWith("Bonjour");
});

it.each([[0.8, 1], [1.2, 2]])("a pause of %f seconds inside speech gives %i sentence(s)", async (pause, sentences) => {
  mock.engine = "parakeet";
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  hear(1, voice(0.2));
  hear(pause, silence);
  hear(1, voice(0.2));
  await session.stop();
  expect(mock.final).toHaveBeenCalledTimes(sentences);
});

it("reads a growing phrase again less often on a slow PC", async () => {
  mock.engine = "parakeet";
  let now = 0;
  vi.spyOn(performance, "now").mockImplementation(() => now);
  mock.job.mockImplementation(async (_method: string, args: string[]) => {
    if (args[0]) now += 1000; // each read takes a second
    return { ok: true, text: "Bonjour" };
  });
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  hear(0.6, voice(0.2));
  await waitFor(() => expect(now).toBe(1000));
  await new Promise((done) => setTimeout(done));
  hear(1.5, voice(0.2));
  expect(read()).toHaveLength(1);
  hear(0.6, voice(0.2));
  await waitFor(() => expect(read()).toHaveLength(2));
  session.abort();
});

it("never locks a language for Parakeet Ultra", async () => {
  mock.engine = "parakeet";
  mock.job.mockImplementation(async () => ({ ok: true, text: "Hola", language: "es" }));
  const session = createBatchTranscriptionSession();
  await session.start({ onFinal: mock.final });
  hear(3, voice(0.2));
  hear(1.2, silence);
  await waitFor(() => expect(mock.final).toHaveBeenCalled());
  hear(1, voice(0.2));
  await session.stop();
  expect(read().map(([, args]) => args[1])).not.toContain("es");
});

it("keeps a failed installation retryable without opening the microphone", async () => {
  mock.job.mockResolvedValueOnce({ ok: false, error: "Download failed" });
  renderDictate();
  await click(/^Dictate$/);
  await click(/^Install and dictate/);
  expect(screen.getByText("Download failed")).toBeTruthy();
  expect(mock.microphone).not.toHaveBeenCalled();
  await click(/^Dictate$/);
  expect(screen.getByRole("dialog")).toBeTruthy();
});

it("does not open the microphone if the chat closes while the model downloads", async () => {
  let finish!: () => void;
  mock.job.mockImplementation(() => new Promise(resolve => { finish = () => resolve({ ok: true }); }));
  render(<ConfirmModalProvider><div /></ConfirmModalProvider>);
  const session = createBatchTranscriptionSession();
  let started!: Promise<void>;
  await act(async () => { started = session.start(); });
  await click(/^Install and dictate/);
  session.abort();
  finish();
  await started;
  expect(mock.microphone).not.toHaveBeenCalled();
});
