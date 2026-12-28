import { afterEach, describe, expect, it, vi } from "vitest";
import { mediaToken, resetLocalSecretForTests } from "../remote/remoteSocket";
import { APP_HOOKS } from "./appHooks";
import { BUILTIN_SOUNDS } from "./builtinSounds";
import {
  DEFAULT_SOUNDS,
  normalizeSounds,
  parseSoundRef,
  playHookSound,
  resolveSoundRef,
  soundUrlForRef,
} from "./soundFx";

describe("soundFx mapping", () => {
  it("normalizes missing/partial settings onto defaults", () => {
    const n = normalizeSounds(null);
    expect(n.enabled).toBe(false);
    expect(n.mapping["agent.done"]).toBe("builtin:ding");
  });

  it("resolves hook → soundRef with empty fallback", () => {
    const settings = normalizeSounds({
      enabled: true,
      volume: 0.8,
      mapping: { "tab.changed": "builtin:click", "agent.done": "" },
    });
    expect(resolveSoundRef(settings, "tab.changed")).toBe("builtin:click");
    expect(resolveSoundRef(settings, "agent.done")).toBe("");
    expect(resolveSoundRef(settings, "unknown.hook")).toBe(DEFAULT_SOUNDS.mapping["unknown.hook"] ?? "");
  });

  it("parses soundRef kinds", () => {
    expect(parseSoundRef("")).toEqual({ kind: "none" });
    expect(parseSoundRef("builtin:chime")).toEqual({ kind: "builtin", name: "chime" });
    expect(parseSoundRef("builtin:nope")).toEqual({ kind: "none" });
    expect(parseSoundRef("plugin:discord:ping")).toEqual({
      kind: "plugin",
      pluginId: "discord",
      soundId: "ping",
    });
    expect(parseSoundRef("file:my_sound_ab12.wav")).toEqual({
      kind: "file",
      filename: "my_sound_ab12.wav",
    });
    expect(parseSoundRef("file:../escape.wav")).toEqual({
      kind: "file",
      filename: "..escape.wav",
    });
  });

  it("builds URLs for plugin and file refs", () => {
    expect(
      soundUrlForRef("plugin:demo:ping", { "demo:ping": "assets/ping.wav" }),
    ).toBe("/plugin-ui/demo/assets/ping.wav");
    expect(soundUrlForRef("plugin:demo:missing", {})).toBeNull();
    expect(soundUrlForRef("file:hello.mp3")).toBe("/user-sounds/hello.mp3");
  });
});

describe("recorded built-in sounds", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("plays the recording for a finished agent and a sent message, also with older saved settings", async () => {
    const played: string[] = [];
    vi.stubGlobal("Audio", class {
      volume = 1;
      currentTime = 0;
      constructor(public src: string) {}
      async play() { played.push(this.src); }
    });
    const saved = normalizeSounds({ enabled: true, mapping: { "agent.done": "builtin:ding" } });
    playHookSound(saved, "agent.done");
    playHookSound(saved, "message.sent");
    await vi.waitFor(() => expect(played).toHaveLength(2));
    expect(played).toEqual([soundUrlForRef("builtin:ding"), soundUrlForRef("builtin:swoosh")]);
  });

  it("are all different and inside the bundle, where the phone panel has them too", () => {
    const urls = BUILTIN_SOUNDS.map((s) => soundUrlForRef(`builtin:${s.id}`));
    for (const url of urls) expect(url).toMatch(/^data:audio\/[a-z-]*wav[a-z]*;base64,UklGR/);
    expect(new Set(urls).size).toBe(BUILTIN_SOUNDS.length);
  });

  it("every default is a built-in sound on a hook Settings lists", () => {
    for (const [hook, ref] of Object.entries(DEFAULT_SOUNDS.mapping)) {
      expect(APP_HOOKS.map((h) => h.id)).toContain(hook);
      expect(parseSoundRef(ref).kind).toBe("builtin");
    }
    expect(DEFAULT_SOUNDS.mapping["items.selected"]).not.toBe(DEFAULT_SOUNDS.mapping["file.selected"]);
  });

  it("plays nothing while sound effects are off", () => {
    const made = vi.fn();
    vi.stubGlobal("Audio", made);
    playHookSound(normalizeSounds(null), "message.sent");
    expect(made).not.toHaveBeenCalled();
  });
});

describe("signed sound links", () => {
  afterEach(() => resetLocalSecretForTests());

  it("carry the token for their file or plugin, plain without a secret", () => {
    resetLocalSecretForTests("s3cret");
    const file = mediaToken("user-sounds", "my%20ding.mp3");
    expect(soundUrlForRef("file:my ding.mp3")).toBe(`/user-sounds/~${file}/my%20ding.mp3`);
    const plugin = mediaToken("plugin-ui", "demo");
    expect(soundUrlForRef("plugin:demo:ping", { "demo:ping": "assets/ping.wav" })).toBe(`/plugin-ui/~${plugin}/demo/assets/ping.wav`);
    resetLocalSecretForTests();
    expect(soundUrlForRef("file:my ding.mp3")).toBe("/user-sounds/my%20ding.mp3");
  });
});
