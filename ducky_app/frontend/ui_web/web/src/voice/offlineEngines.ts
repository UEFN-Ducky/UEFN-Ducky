import type { OfflineEngine } from "../types/panel";

/**
 * The two offline dictation engines in plain words. The backend picks one per phrase
 * (voice/offline.rs): Parakeet Ultra for its languages, Whisper for all others.
 */
export const OFFLINE_ENGINES: Record<OfflineEngine, { name: string; size: string; about: string; offer: string }> = {
  whisper: {
    name: "Whisper",
    size: "583 MB",
    about: "100 languages",
    offer: "Dictate in 100 languages on this PC, even offline.",
  },
  parakeet: {
    name: "Parakeet Ultra",
    size: "486 MB",
    about: "25 European languages, faster",
    offer: "Fast dictation in 25 European languages on this PC, even offline. "
      + "You speak another one? Pick it in Settings → Audio → Dictation language, and Ducky offers Whisper instead.",
  },
};

/** "Whisper (583 MB)" */
export function engineWithSize(engine: OfflineEngine): string {
  return `${OFFLINE_ENGINES[engine].name} (${OFFLINE_ENGINES[engine].size})`;
}
