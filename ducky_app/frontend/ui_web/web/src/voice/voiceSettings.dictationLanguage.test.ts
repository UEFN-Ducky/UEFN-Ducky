// @vitest-environment jsdom
import { afterEach, expect, it } from "vitest";

import { dictationLanguageOptions, getDictationLanguage, setDictationLanguage, WHISPER_LANGUAGES } from "./voiceSettings";

afterEach(() => setDictationLanguage(""));

it("offers Auto first, then every Whisper language by name", () => {
  const options = dictationLanguageOptions("en");
  expect(options[0]).toEqual({ value: "", label: "Auto-detect" });
  expect(options).toHaveLength(WHISPER_LANGUAGES.length + 1);
  expect(options.find((o) => o.value === "es")?.label).toBe("Spanish");
  expect(new Set(WHISPER_LANGUAGES).size).toBe(WHISPER_LANGUAGES.length);
});

it("keeps the picked language on this device; empty means detect", () => {
  expect(getDictationLanguage()).toBe("");
  setDictationLanguage("ja");
  expect(getDictationLanguage()).toBe("ja");
  setDictationLanguage("");
  expect(getDictationLanguage()).toBe("");
});
