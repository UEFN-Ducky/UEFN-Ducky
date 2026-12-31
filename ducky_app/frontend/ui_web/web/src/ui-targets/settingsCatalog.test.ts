import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { pluginSettings, searchSettings, settingNamed, SETTINGS_CATALOG } from "./settingsCatalog";

const SRC = fileURLToPath(new URL("..", import.meta.url));

/** Every page of Settings the catalog covers (the Store and plugins' own pages are not settings of Ducky). */
const PAGES = [
  ...readdirSync(`${SRC}/views/settings`).filter((f) => f.endsWith(".tsx") && !f.includes(".test.")).map((f) => `views/settings/${f}`),
  "voice/VoiceSettingsSection.tsx",
  "sfx/SoundsSection.tsx",
];
const source = PAGES.map((f) => readFileSync(`${SRC}/${f}`, "utf-8")).join("\n");

/** One open provider's, server's or skill's own page: reached by its item, not by a setting's name. */
const ITEM_PAGES = new Set(["Coding agent", "Allowed models", "IDE / MCP"]);

describe("the list of every setting", () => {
  it("has each switch the Settings pages draw", () => {
    const drawn = [...source.matchAll(/<SettingsToggleRow\b[^>]*?\bid="([^"]+)"/gs)].map((m) => m[1]);
    expect(drawn.length).toBeGreaterThan(20);
    const listed = SETTINGS_CATALOG.map((s) => s.css);
    expect(drawn.filter((id) => !listed.includes(`[id="${id}"]`))).toEqual([]);
  });

  it("has each titled card the Settings pages draw", () => {
    const drawn = source.split("<GeneralSectionHeader").slice(1).map((after) => /\btitle="([^"]+)"/.exec(after.slice(0, 300))?.[1] ?? "").filter(Boolean);
    expect(drawn.length).toBeGreaterThan(20);
    const listed = SETTINGS_CATALOG.flatMap((s) => [s.css, s.fold?.title]);
    expect(drawn.filter((title) => !ITEM_PAGES.has(title) && !listed.includes(`[data-setting-card="${title}"]`) && !listed.includes(title))).toEqual([]);
  });

  it("names only controls that are in the source, each once", () => {
    const ids = SETTINGS_CATALOG.map((s) => s.id);
    expect(ids.filter((id, i) => ids.indexOf(id) !== i)).toEqual([]);
    const byWords = SETTINGS_CATALOG.filter((s) => s.text && !s.id.startsWith("settings.item.appearance."));
    expect(byWords.filter((s) => !source.includes(s.text!)).map((s) => s.label)).toEqual([]);
    for (const s of SETTINGS_CATALOG) expect(!!(s.css || s.text || s.fold), s.id).toBe(true);
  });
});

describe("looking a setting up", () => {
  const first = (query: string) => searchSettings(query)[0]?.id;

  it.each([
    ["microphone", "settings.item.input.microphone"],
    ["which mic do I use", "settings.item.audio-input-device"],
    ["input device", "settings.item.audio-input-device"],
    ["start with windows", "settings.item.toggle-start-with-windows"],
    ["where do I turn on autostart", "settings.item.toggle-start-with-windows"],
    ["spoken replies", "settings.item.voice.spoken-replies"],
    ["read aloud", "settings.item.voice.spoken-replies"],
    ["sfx volume", "settings.item.audio.sfx-volume"],
    ["tts volume", "settings.item.audio.tts-volume"],
    ["sticky questions", "settings.item.toggle-chat-sticky-questions"],
    ["chat width", "settings.item.appearance.chat-width"],
    ["telemetry", "settings.item.permissions.anonymous-usage-stats"],
    ["api key", "settings.item.llms.providers"],
    ["show me", "settings.item.toggle-show-me-autoplay"],
    ["link colour in chat", "settings.item.appearance.chat-link-color"],
    ["max video size", "settings.item.videos-video_max_mb"],
    ["clear all caches", "settings.item.app-data.clear-caches"],
  ])("%s", (query, id) => expect(first(query)).toBe(id));

  it("says nothing fits rather than anything", () => {
    expect(searchSettings("zebra crossing")).toEqual([]);
    expect(searchSettings("  ")).toEqual([]);
  });

  it("takes an exact name only when it is one setting", () => {
    expect(settingNamed("Enable spoken replies")?.route).toBe("settings.audio");
    expect(settingNamed("enable spoken replies", "settings.general")).toBeNull();
    expect(settingNamed("Memory")).toBeNull();  // a card in General, and a page of LLMs
    expect(settingNamed("Memory", "settings.general")?.id).toBe("settings.item.general.memory");
  });

  it("knows plugins' own settings", () => {
    const extra = pluginSettings(
      [{ id: "main", tab: "Meshy", title: "Account", plugin_id: "meshy", properties: [{ id: "key", type: "secret", label: "API key" }, { id: "auto", label: "Auto rig" }] }],
      [{ id: "Meshy", label: "Meshy", plugin_id: "meshy" }],
    );
    const key = searchSettings("meshy api key", extra)[0]!;
    expect(key).toMatchObject({ route: "settings.tab", item_id: "Meshy", label: "API key", where: "Settings › Meshy › Account" });
    expect(searchSettings("auto rig", extra)[0]?.css).toBe('[id="plugin-meshy-main-auto"]');
  });
});
