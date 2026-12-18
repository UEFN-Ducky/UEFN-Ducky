import { confirmFromHost } from "../contexts/ConfirmModalContext";
import { runBridgeJob } from "../hooks/bridgeJobAsync";
import { getApi } from "../hooks/usePanelApi";
import { agree, liveText, words } from "./localAgreement";
import { requestMicAccess } from "./micPermission";
import {
  blobToBase64, concatFloat32, encodeWavPcm16, isTooShortRecording,
  resampleClean, startPcmCapture, type PcmCapture,
} from "./pcmCapture";
import { toSpeechError } from "./speechErrors";
import type { TranscriptionHandlers, TranscriptionSession } from "./transcriptionSession";
import { getDictationLanguage } from "./voiceSettings";

const RATE = 16_000;
/** A pause this long ends the phrase. */
const PAUSE_S = 1.2;
/** At 20 seconds the base64 PCM stays below the native bridge's 1 MiB message limit. */
const MAX_PHRASE_S = 20;
/** New audio between two live re-reads of the growing phrase. */
const INTERIM_EVERY_S = 1;
/** Audio Whisper needs before its language guess is trusted for the rest of the session. */
const LOCK_LANG_S = 2;
/** Below this the frame is silence; the server's Silero VAD does the real speech test. */
const SILENT_PEAK = 0.008;

type Reply = { ok: boolean; text?: string; language?: string; error?: string };

/** `onDecline`: the engine to use instead when the person says Later to the download. */
export function createLocalDictationSession(onDecline?: () => TranscriptionSession): TranscriptionSession {
  let closed = false;
  let instead: TranscriptionSession | null = null;
  let recording = false;
  let capture: PcmCapture | null = null;
  let handlers: TranscriptionHandlers = {};
  // The phrase being spoken, at the device rate.
  let rate = 48_000;
  let chunks: Float32Array[] = [];
  let length = 0;
  let quiet = 0;
  let sinceInterim = 0;
  let phrase = 0;
  // Live re-reads: one at a time, never queued behind each other.
  let interimBusy = false;
  let agreed: string[] = [];
  let lastPass: string[] = [];
  // Session context: the locked language and what was already said.
  let lang = getDictationLanguage();
  let said = "";
  let pending = Promise.resolve();

  function release() {
    closed = true;
    recording = false;
    chunks = [];
    const running = capture;
    capture = null;
    return running?.stop();
  }

  async function transcribe(samples: Float32Array): Promise<Reply> {
    const clean = await resampleClean(samples, rate, RATE);
    // Whisper needs at least one second even for a single short word.
    const padded = clean.length < RATE ? new Float32Array(RATE) : clean;
    if (padded !== clean) padded.set(clean);
    const audio = await blobToBase64(encodeWavPcm16(padded, RATE));
    const reply = await runBridgeJob<Reply>("voice_whisper_transcribe", [audio, lang, said], 100_000);
    if (reply?.ok && !lang && reply.language && samples.length >= rate * LOCK_LANG_S) lang = reply.language;
    return reply;
  }

  function interimPass() {
    if (interimBusy || closed) return;
    interimBusy = true;
    const mine = phrase;
    void transcribe(concatFloat32(chunks)).then((reply) => {
      if (closed || mine !== phrase || !reply?.ok) return;
      const next = words(reply.text || "");
      agreed = agree(agreed, lastPass, next);
      lastPass = next;
      const text = liveText(agreed, next);
      if (text) handlers.onInterim?.(text);
    }).catch(() => {
      /* a missed live read: the phrase's final pass still runs */
    }).finally(() => {
      interimBusy = false;
    });
  }

  function flushPhrase() {
    const samples = concatFloat32(chunks);
    chunks = [];
    length = 0;
    quiet = 0;
    sinceInterim = 0;
    phrase += 1;
    agreed = [];
    lastPass = [];
    if (isTooShortRecording(samples, rate)) return;
    pending = pending.then(async () => {
      if (closed) return;
      const reply = await transcribe(samples);
      if (closed) return;
      if (!reply?.ok) throw new Error(reply?.error || "Local transcription failed.");
      const text = reply.text?.trim();
      if (text) {
        said = `${said} ${text}`.trim().slice(-400);
        handlers.onFinal?.(text);
      }
    }).catch((error) => {
      if (closed) return;
      void release();
      handlers.onError?.(toSpeechError(error));
      handlers.onStateChange?.("error");
    });
  }

  function onFrame(input: Float32Array, sampleRate: number) {
    if (!recording) return;
    let energy = 0;
    for (let i = 0; i < input.length; i += 1) energy += input[i]! * input[i]!;
    // Speech RMS sits around 0.02-0.15: scaled so normal talk fills most of the meter.
    handlers.onLevel?.(Math.min(1, Math.sqrt(energy / (input.length || 1)) * 8));
    const audible = input.some((value) => Math.abs(value) >= SILENT_PEAK);
    if (!audible && !length) return;
    rate = sampleRate;
    chunks.push(input.slice());
    length += input.length;
    sinceInterim += input.length;
    quiet = audible ? 0 : quiet + input.length;
    if (quiet >= rate * PAUSE_S || length >= rate * MAX_PHRASE_S) {
      flushPhrase();
      return;
    }
    if (audible && sinceInterim >= rate * INTERIM_EVERY_S && !interimBusy) {
      sinceInterim = 0;
      interimPass();
    }
  }

  return {
    kind: "batch",
    async start(next = {}) {
      handlers = next;
      handlers.onStateChange?.("connecting");
      // Asking also warms the model in the backend while the mic opens.
      const installed = await getApi()?.voice_whisper_installed?.();
      if (closed) return;
      if (installed !== true) {
        const confirmed = await confirmFromHost({
          title: "Install offline dictation?",
          message: "Download Whisper large-v3-turbo and its speech engine (about 583 MB). Dictate in 99 languages on this PC, even offline.",
          confirmLabel: "Install and dictate",
          cancelLabel: "Later",
        });
        if (closed) return;
        if (confirmed !== true) {
          if (onDecline) {
            instead = onDecline();
            await instead.start(handlers);
            return;
          }
          handlers.onStateChange?.("idle");
          return;
        }
        handlers.onStateChange?.("installing");
        const result = await runBridgeJob<{ ok: boolean; error?: string }>("voice_whisper_install", [], 1_800_000);
        if (closed) return;
        if (!result?.ok) throw new Error(result?.error || "Installation failed. Click Dictate to retry.");
        handlers.onStateChange?.("connecting");
      }
      const stream = await requestMicAccess();
      if (closed) {
        stream.getTracks().forEach((track) => track.stop());
        return;
      }
      try {
        capture = await startPcmCapture(stream, onFrame);
      } catch (error) {
        stream.getTracks().forEach((track) => track.stop());
        throw error;
      }
      if (closed) {
        await release();
        return;
      }
      recording = true;
      handlers.onStateChange?.("listening");
    },
    async stop() {
      if (instead) return instead.stop();
      if (!recording) {
        this.abort();
        return;
      }
      recording = false;
      handlers.onStateChange?.("transcribing");
      flushPhrase();
      const running = capture;
      capture = null;
      await running?.stop();
      await pending;
      if (!closed) handlers.onStateChange?.("idle");
    },
    abort() {
      instead?.abort();
      void release();
      handlers.onStateChange?.("idle");
    },
  };
}
