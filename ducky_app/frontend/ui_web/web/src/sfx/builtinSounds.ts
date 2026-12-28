/**
 * Built-in sounds: short recordings, inlined into the bundle (the phone panel's release
 * delivers no .wav files).
 */

import chimeUrl from "./sounds/chime.wav?inline";
import clickUrl from "./sounds/click.wav?inline";
import dingUrl from "./sounds/ding.wav?inline";
import errorUrl from "./sounds/error.wav?inline";
import multiSelectUrl from "./sounds/multi-select.wav?inline";
import popUrl from "./sounds/pop.wav?inline";
import selectUrl from "./sounds/select.wav?inline";
import swooshUrl from "./sounds/swoosh.wav?inline";

/** Ids are saved in people's settings: "error-buzz" keeps its old name. */
export const BUILTIN_SOUND_URLS = {
  click: clickUrl,
  pop: popUrl,
  select: selectUrl,
  "multi-select": multiSelectUrl,
  chime: chimeUrl,
  ding: dingUrl,
  swoosh: swooshUrl,
  "error-buzz": errorUrl,
};

export type BuiltinSoundName = keyof typeof BUILTIN_SOUND_URLS;

export const BUILTIN_SOUNDS: { id: BuiltinSoundName; label: string }[] = [
  { id: "click", label: "Click" },
  { id: "pop", label: "Pop" },
  { id: "select", label: "Select" },
  { id: "multi-select", label: "Select several" },
  { id: "chime", label: "Chime" },
  { id: "ding", label: "Ding" },
  { id: "swoosh", label: "Swoosh" },
  { id: "error-buzz", label: "Error" },
];

export function isBuiltinSoundName(value: string): value is BuiltinSoundName {
  return BUILTIN_SOUNDS.some((s) => s.id === value);
}
