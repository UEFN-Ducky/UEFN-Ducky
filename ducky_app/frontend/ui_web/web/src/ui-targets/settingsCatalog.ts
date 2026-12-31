/**
 * Every setting by name, open or not: what Show me and the AI look a setting up in.
 *
 * A page's controls exist only while it is open, so `ducky_ui_list_targets("settings")` used to
 * answer one row (the gear) and the AI guessed the rest. Each row here says what the setting is
 * called, the page it is on, how to find it there and other words people use for it.
 *
 * A new switch or card in Settings needs a row: `settingsCatalog.test.ts` reads the pages' source
 * and fails for one that has none. Plugins' own settings are added from what they contribute.
 */
import type { PluginSettingsSection, PluginSettingsTab } from "../hooks/usePluginContributions";
import { APPEARANCE_UI_SECTIONS, SEMANTIC_PALETTE_TOKENS } from "../theme/appearanceSections";
import { CHAT_COLOR_TOKENS, CHAT_NUMBER_TOKENS } from "../theme/chatAppearanceTokens";
import { FOUNDATION_KEYS, FOUNDATION_LABELS } from "../theme/defaultTokens";
import { ALL_COLOR_TOKEN_DEFS, LAYOUT_TOKENS, STATUS_COLORS } from "../theme/tokenEngine";
import { VERSE_COLOR_TOKENS } from "../theme/verseSyntaxTokens";
import { WORKFLOW_COLOR_TOKENS, WORKFLOW_NUMBER_TOKENS } from "../theme/workflowAppearanceTokens";
import { BUILTIN_HEADER_BUTTONS } from "../workspace/headerVisibilityStorage";

/** A folded group: its title, and which one when two are called the same (0 = first). */
export interface SettingFold {
  title: string;
  nth?: number;
}

export interface SettingEntry {
  /** `settings.item.<key>`, the id Show me takes. */
  id: string;
  label: string;
  /** Where it is, for people: "Settings › Audio › Input". */
  where: string;
  route: string;
  item_id?: string;
  /** Other words for it. */
  words: string;
  /** How to find it on its page: a CSS selector, else its exact words. */
  css?: string;
  text?: string;
  fold?: SettingFold;
  /** App Data's own tab it is under ("Cache"). */
  inner?: string;
}

export const SETTING_PREFIX = "settings.item.";

type Page = Pick<SettingEntry, "where" | "route" | "item_id">;
type Row = [key: string, label: string, words?: string, extra?: Partial<SettingEntry>];

const slug = (text: string) => text.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
const quoted = (text: string) => text.replace(/["\\]/g, "\\$&");

/** `#x` finds the control with that id; `card` finds a titled card; anything else its words. */
function rows(page: Page, list: Row[], extra: Partial<SettingEntry> = {}): SettingEntry[] {
  return list.map(([key, label, words = "", more = {}]) => {
    const byId = key.startsWith("#");
    const card = key === "card";
    const css = byId ? `[id="${quoted(key.slice(1))}"]` : card ? `[data-setting-card="${quoted(label)}"]` : undefined;
    return {
      id: `${SETTING_PREFIX}${byId ? key.slice(1) : card ? `${slug(page.item_id || page.route.replace("settings.", ""))}.${slug(label)}` : key}`,
      label,
      words,
      ...page,
      ...(css ? { css } : { text: label }),
      ...extra,
      ...more,
    };
  });
}

const page = (route: string, ...where: string[]): Page => ({ route, where: ["Settings", ...where].join(" › ") });
const section = (route: string, item_id: string, ...where: string[]): Page => ({ ...page(route, ...where), item_id });

const GENERAL = page("settings.general", "General");
const APP_DATA = page("settings.app_data", "General", "App Data");
const PERMISSIONS = page("settings.permissions", "General", "Permissions and rules");
const LOG = section("settings.log_errors", "log", "General", "Log & Errors", "Log");
const ERRORS = section("settings.log_errors", "errors", "General", "Log & Errors", "Errors");
const LLMS = page("settings.llms", "LLMs");
const MEMORY = section("settings.memory", "entries", "LLMs", "Memory", "Entries");
const CONTEXT = section("settings.memory", "context", "LLMs", "Memory", "Context");
const APPEARANCE = page("settings.appearance", "Appearance");
const AUDIO_IN = section("settings.audio", "input", "Audio", "Input");
const AUDIO_OUT = section("settings.audio", "output", "Audio", "Output");
const AUDIO_VOICE = section("settings.audio", "voice", "Audio", "AI Voice");
const VIDEOS: Page = { route: "settings.tab", item_id: "Videos", where: "Settings › Videos" };
const FEEDBACK: Page = { route: "settings.tab", item_id: "Support", where: "Settings › Feedback" };
const LANGUAGES = page("settings.languages", "Languages");

const inside = (title: string, nth?: number): Partial<SettingEntry> => ({ fold: nth === undefined ? { title } : { title, nth } });
const within = (base: Page, title: string): Page => ({ ...base, where: `${base.where} › ${title}` });

/** A row of Appearance's color and size lists, found by its token. */
const token = (id: string, name: string, words: string): Row => [`appearance.${id}`, name, `${words} --${id}`, { text: undefined, css: `[data-setting="${id}"]` }];

/** Appearance's folded groups and everything in them, from the same tables the page draws. */
function appearanceGroups(): SettingEntry[] {
  const names = new Map(ALL_COLOR_TOKEN_DEFS.map((t) => [t.id, t.name]));
  const seen = new Set<string>();
  const out: SettingEntry[] = [];
  const group = (key: string, title: string, words: string, list: Row[], nth?: number) => {
    const at = within(APPEARANCE, title);
    out.push(...rows(APPEARANCE, [[`appearance.group.${key}`, title, `${words} theme`, { text: undefined, fold: { title, ...(nth ? { nth } : {}) } }]]));
    // One color can be in two groups ("Overlay"): the first is where it is shown.
    const fresh = list.filter(([k]) => !seen.has(k) && !!seen.add(k));
    out.push(...rows(at, fresh, inside(title, nth)));
  };
  const color = (id: string, name: string, words: string) => token(id, name, `color colour ${words}`);
  for (const ui of APPEARANCE_UI_SECTIONS) {
    const words = `${ui.title} ${ui.subtitle}`;
    let list: Row[] = [];
    if (ui.id === "effects") {
      list = [
        ["#appearance-effects-enabled", "Background effect", "animation matrix rain fullscreen turn off"],
        ["appearance.effect", "Effect", "background animation which matrix pick", { text: undefined, css: ".appearance-effect-select" }],
      ];
    } else if (ui.id === "sounds") {
      list = [
        ["appearance.sounds.mute", "Mute all", "sound effects silence", { text: undefined, css: ".appearance-sounds-mute-btn" }],
        ["appearance.sounds.enable", "Enable sound effects", "sfx sounds clicks"],
        ["appearance.sounds.volume", "Volume", "sound effects sfx loudness"],
      ];
    } else if (ui.id === "chat") {
      list = [
        ["#toggle-chat-mentions", "@ mentions", "at sign tag a ducky"],
        ["#toggle-chat-slash-references", "/ references", "slash commands skills insert"],
        ["#toggle-chat-sticky-questions", "Sticky questions", "pin my question top of chat scroll"],
        ...CHAT_COLOR_TOKENS.map((t) => color(t.id, t.name, "chat message")),
        ...CHAT_NUMBER_TOKENS.map((t) => token(t.id, t.name, "chat text size spacing font")),
      ];
    } else if (ui.id === "workflows") {
      list = [...WORKFLOW_COLOR_TOKENS.map((t) => color(t.id, t.name, "workflow canvas node")), ...WORKFLOW_NUMBER_TOKENS.map((t) => token(t.id, t.name, "workflow size"))];
    } else if (ui.id === "semantic") {
      list = SEMANTIC_PALETTE_TOKENS.map((t) => color(t.id, t.name, "palette"));
    } else if (ui.id === "status") {
      list = STATUS_COLORS.map((s) => [`appearance.status.${s.id}`, s.name, "message card banner alert color"]);
    } else if (ui.id === "layout") {
      list = LAYOUT_TOKENS.filter((t) => t.id !== "font-ui" && t.id !== "font-mono").map((t) => token(t.id, t.name, "corners round shadow blur"));
    } else {
      list = (ui.tokenIds ?? []).filter((id) => names.has(id)).map((id) => color(id, names.get(id)!, ui.title));
    }
    group(ui.id, ui.title, words, list);
  }
  group("verse", "Verse editor", "code syntax highlighting colors", VERSE_COLOR_TOKENS.map((t) => color(t.id, t.name, "verse code syntax editor")));
  group("fonts", "Fonts", "typeface text size", [
    ["#toggle-font-ui", "Use custom UI font", "typeface change font"],
    ["appearance.font.size", "Base size", "text size bigger smaller font zoom", { text: undefined, css: ".appearance-font-size-row" }],
    ["appearance.font.add", "Add a font", "google font link install typeface", { text: undefined, css: ".appearance-font-drop-input" }],
  ]);
  group("page-layout", "Layout", "chat width editor tabs", [
    ["appearance.chat-width", "Chat width", "column wide narrow size"],
    ["appearance.editor-tabs", "Editor tabs", "chrome style scrollbar overflow"],
  ], 1);
  group("page-header", "Header", "title bar top bar buttons show hide", BUILTIN_HEADER_BUTTONS.map((b) => [`#appearance-header-${b.id}`, b.label, "header top bar button show hide"]));
  group("page-sidebar", "Sidebar", "left right dock panels show hide", [
    ["#appearance-sidebar-enable-left", "Left sidebar", "show hide dock rail"],
    ["#appearance-sidebar-enable-right", "Right sidebar", "show hide dock rail"],
    ["appearance.sidebar.panels", "Panels", "duckies content outline history where left right move"],
  ], 1);
  return out;
}

const CORE: SettingEntry[] = [
  ...rows(GENERAL, [
    ["card", "App Info", "update version check for updates uninstall about what's new"],
    ["#toggle-start-with-windows", "Start with Windows", "startup boot login autostart tray sign in"],
    ["#toggle-pc-memory-warnings", "PC memory warnings", "ram low memory notification graphics"],
    ["card", "Memory", "ram usage chats slow stop"],
    ["card", "Walkthrough", "tour tutorial replay guide"],
    ["#toggle-first-open-tours", "Show a tour the first time I open something", "walkthrough tutorial first"],
    ["#toggle-show-me-autoplay", "Let Ducky show me things", "show me highlight spotlight point take over screen"],
    ["card", "Project Files", "file tree"],
    ["#toggle-hidden", "Show hidden project files", "dot files ignored"],
    ["card", "Add to UEFN", "listener connect link editor python"],
    ["card", "Exit All Processes", "quit close kill end"],
    ["general.force-exit", "Force Exit All", "quit close kill stuck"],
  ]),
  ...rows(APP_DATA, [
    ["card", "Local data", "storage disk space folder"],
    ["app-data.sweep-backups", "Sweep backups", "delete old backups disk space"],
    ["app-data.sandbox-limits", "Sandbox limits…", "memory cpu ram container"],
    ["app-data.clear-caches", "Clear all caches", "delete cache disk space", { inner: "Cache" }],
    ["app-data.database", "Database", "ducky.db sqlite", { text: undefined, css: '[data-setting-card="ducky.db"]', inner: "Database" }],
    ["app-data.check-integrity", "Check integrity", "database broken corrupt", { inner: "Database" }],
    ["app-data.snapshot", "Snapshot now", "backup database copy", { inner: "Database" }],
    ["app-data.compact", "Compact", "shrink database smaller", { inner: "Database" }],
    ["app-data.optimize", "Optimize indexes", "database faster", { inner: "Database" }],
    ["app-data.sweep-blobs", "Sweep blobs", "database clean", { inner: "Database" }],
    ["app-data.search-index", "Search index", "find search rebuild", { inner: "Database" }],
    ["app-data.rebuild-index", "Rebuild index", "search broken", { inner: "Database" }],
    ["app-data.tables", "Tables", "database export clear", { inner: "Database" }],
    ["app-data.snapshots", "Snapshots", "restore backup database", { inner: "Database" }],
    ["app-data.projects", "Projects", "project storage delete", { inner: "Projects" }],
    ["app-data.installed", "Installed", "engines downloads delete", { inner: "Installed" }],
    ["app-data.move-to-linux", "Move to Linux", "export import transfer computer", { text: undefined, css: ".move-to-linux" }],
  ]),
  ...rows(PERMISSIONS, [
    ["card", "AI access", "what the ai can see control"],
    ["#allow_settings_write", "Allow AI settings changes", "agent change settings"],
    ["#allow_agent_clicks", "Allow AI clicks", "agent press buttons"],
    ["#allow_see_uefn", "Allow AI to see UEFN", "screenshot editor"],
    ["#allow_see_other_programs", "Allow AI to see other programs", "screenshot window screen"],
    ["#terminals_enabled", "Allow terminals", "command line shell powershell"],
    ["card", "AI ignore list", "protect files private hide block"],
    ["#ai-ignore-patterns", "Additional protected files and folders", "ignore patterns hide from ai"],
    ["#ai-ignore-strict", "Strict protection", "ignore block files"],
    ["card", "Web access", "internet online"],
    ["#select-web-access", "Web search", "internet google online allow ask"],
    ["card", "Questions and approvals", "permission cards ask"],
    ["#allow_everything_all_chats", "Allow everything in every chat", "no permission cards auto approve yolo"],
    ["permissions.saved", "Saved chat permissions", "always allow rules remove"],
    ["card", "Anonymous usage stats", "telemetry tracking privacy analytics"],
    ["#usage_stats", "Send anonymous usage stats", "telemetry tracking privacy analytics"],
  ]),
  ...rows(LOG, [["card", "Log", "app log copy discord clear"]]),
  ...rows(ERRORS, [
    ["card", "Errors", "crash problem copy discord clear"],
    ["errors.pull", "Pull editor log", "uefn log"],
  ]),
  ...rows(LLMS, [
    ["llms.default-models", "Default models", "which model default ai pick", { text: undefined, css: ".llms-default-model-card" }],
    ...(["Chats and duckies", "Live voice", "Spoken summaries", "Memory summaries", "Pictures", "3D models", "Videos", "Music"] as const).map((name): Row => [
      `llms.default.${slug(name)}`, name, "default model which ai", { text: undefined, css: `.llms-defaults-row[aria-label="${name}"]` },
    ]),
    ["llms.default.helpers", "Sub-agents (quick helpers)", "default model haiku helper", { text: undefined, css: '.llms-defaults-row[aria-label^="Sub-agents"]' }],
    ["card", "Providers", "api key gateway openai anthropic claude chatgpt gemini login account"],
    ["card", "Chat naming", "title rename"],
    ["#toggle-chat-auto-title", "Auto-name new duckies by role", "chat title rename"],
    ["card", "Prompt prefix", "cache tokens"],
    ["#toggle-cache-freeze", "Freeze prompt prefix per chat", "cache tokens cheaper"],
    ["card", "Follow Code", "watch agent edits editor"],
    ["#toggle-follow-edits", "Follow agent edits in the editor", "watch code live open files"],
    ["#toggle-follow-tabs", "Open files in a tab group beside the chat", "split editor side"],
    ["#select-walkthrough", "Walkthrough speed", "follow code slow fast"],
    ["card", "Key Storage", "where saved credentials encrypted folder"],
  ]),
  ...rows(page("settings.skills", "LLMs", "Skills"), [["llms.skills", "Skills", "skill packs turn on off", { text: undefined, css: ".skill-pack-studio, .catalog-slide-title" }]]),
  ...rows(page("settings.mcp", "LLMs", "MCPs"), [["llms.mcps", "MCP servers", "mcp tools connect server add", { text: undefined, css: ".catalog-slide-title" }]]),
  ...rows(MEMORY, [
    ["memory.entries", "Memory", "project memory lessons entries", { text: undefined, css: ".catalog-slide-title" }],
    ["memory.new", "New memory entry", "add create lesson", { text: undefined, css: '[aria-label="New memory entry"]' }],
    ["memory.search", "Search memory", "find lesson", { text: undefined, css: ".catalog-slide-search-input" }],
  ]),
  ...rows(CONTEXT, [
    ["#memory-auto-compress", "Auto-compress chat context", "summary compact long chat tokens"],
    ["#prompt-dedupe-exact-blocks", "Strip exact duplicate paste blocks", "paste tokens"],
    ["context.keep-last", "Keep last messages", "compress how many"],
    ["context.at-messages", "Compress at messages", "compact when"],
    ["context.at-tokens", "Compress at tokens", "compact when limit"],
    ["context.index-max", "Index max chars", "memory index size"],
    ["context.model", "Summary model", "compress which ai"],
    ["context.now", "Compress now", "compact this chat"],
  ]),
  ...rows(APPEARANCE, [
    ["appearance.profiles", "Theme profiles", "theme skin look dark light switch", { text: undefined, css: '[aria-label="Theme profiles"]' }],
    ["appearance.save-as", "Save as new profile", "own theme copy create", { text: undefined, css: '[aria-label="Save as new profile"]' }],
    ["card", "Foundation", "main colors theme"],
    ...FOUNDATION_KEYS.map((key): Row => [`appearance.foundation.${key}`, FOUNDATION_LABELS[key], "main theme color colour foundation"]),
  ]),
  ...appearanceGroups(),
  ...rows(AUDIO_IN, [
    ["card", "Microphone", "mic input record voice"],
    ["audio.permission", "Permission", "microphone allow block access", { text: undefined, css: ".audio-tab-status-row" }],
    ["#audio-input-device", "Input device", "microphone mic which select headset"],
    ["audio.test-mic", "Test microphone", "mic level working"],
  ]),
  ...rows(AUDIO_OUT, [
    ["card", "Playback", "speakers sound output"],
    ["#audio-output-device", "Output device", "speakers headphones which select"],
    ["#toggle-audio-mute", "Mute all audio", "silence sound off quiet"],
    ["audio.sfx", "Enable sound effects", "sfx clicks sounds"],
    ["audio.sfx-volume", "SFX volume", "sound effects loud quiet"],
    ["audio.tts-volume", "TTS volume", "voice spoken replies loud quiet speech"],
    ["audio.test-speaker", "Test speaker", "sound working"],
  ]),
  ...rows(AUDIO_VOICE, [
    ["card", "Defaults", "voice"],
    ["#voice-spoken-style", "Spoken style", "how it talks"],
    ["audio.summary-model", "Voice summary model", "which ai spoken"],
    ["#voice-default-voice", "Default voice", "which voice speaker tts change"],
    ["#voice-default-speed", "Talking speed", "voice faster slower rate"],
    ["card", "Live Voice", "talk dictation conversation"],
    ["#voice-stt-provider", "Listen", "speech to text dictation whisper backend"],
    ["audio.offline-dictation", "Offline dictation", "whisper parakeet local speech"],
    ["#voice-dictation-language", "Dictation language", "speech language"],
    ["#voice-dictation-shortcut", "Dictation shortcut", "hotkey key push to talk"],
    ["audio.live-model", "Live voice model", "which ai talk"],
    ["#voice-reply-length", "Spoken reply length", "short long voice"],
    ["#toggle-voice-live-auto-send", "Auto-send in live voice", "send after talking"],
    ["#voice-process-talk", "Process talk", "thinking words while working"],
    ["card", "Spoken replies", "read aloud tts"],
    ["#toggle-voice-enable", "Enable spoken replies", "read aloud tts voice talk turn on off"],
  ]),
  ...rows(VIDEOS, [
    ["card", "Limits", "video image size"],
    ["#videos-video_max_mb", "Max video size", "attach upload megabytes"],
    ["#videos-video_frames_per_video", "Frames per video", "pictures attach"],
    ["#videos-max_images_per_message", "Max images per message", "pictures attach limit"],
    ["card", "ffmpeg", "install video tool"],
  ]),
  ...rows(FEEDBACK, [
    ["card", "Send feedback", "bug report contact support help idea"],
    ["#support-message", "Message", "feedback bug report text"],
    ["#support-email", "Email (optional)", "feedback contact reply"],
    ["#support-include-errors", "Include error log", "feedback bug"],
    ["#support-include-log", "Include app log", "feedback bug"],
    ["card", "Crash reports", "crashed send"],
  ]),
  ...rows(LANGUAGES, [
    ["card", "Live progress", "translation"],
    ["card", "Translation model", "translate which ai"],
    ["languages.plans", "Translate Plans", "language"],
    ["languages.verse", "Auto-translate all Verse files", "language code comments"],
    ["languages.chats", "Auto-translate all chats", "language messages"],
    ["card", "Your languages", "change language spanish german french"],
    ["languages.add", "Add language", "new translation", { text: undefined, css: '[aria-label="Add language"]' }],
    ["card", "Cache", "translation clear"],
  ]),
];

/** Settings' own rows (no plugins). */
export const SETTINGS_CATALOG: readonly SettingEntry[] = CORE;

/** The settings a plugin adds, by what it contributes. */
export function pluginSettings(sections: PluginSettingsSection[], tabs: PluginSettingsTab[]): SettingEntry[] {
  const out: SettingEntry[] = [];
  for (const tab of tabs) {
    const label = tab.label || tab.id;
    out.push({
      id: `${SETTING_PREFIX}plugin.${slug(tab.id)}`, label: `${label} settings`, words: `plugin ${tab.plugin_id || ""} ${label}`,
      route: "settings.tab", item_id: tab.id, where: `Settings › ${label}`, css: ".settings-view-content",
    });
  }
  for (const s of sections) {
    const plugin = (s.plugin_id || "").trim().toLowerCase();
    if (!plugin) continue;
    const tab = tabs.find((t) => t.id === s.tab);
    const name = tab?.label || s.tab;
    const title = s.title || s.id;
    for (const p of s.properties) {
      const label = p.label || p.id;
      out.push({
        id: `${SETTING_PREFIX}plugin.${plugin}.${slug(s.id)}.${slug(p.id)}`, label, words: `${plugin} ${name} ${title} ${p.description || ""} ${p.type === "secret" ? "api key" : ""}`,
        route: "settings.tab", item_id: s.tab, where: `Settings › ${name} › ${title}`, text: label,
        ...((p.type || "boolean") === "boolean" ? { css: `[id="${quoted(`plugin-${plugin}-${s.id}-${p.id}`)}"]` } : {}),
        ...(s.collapsed ? { fold: { title } } : {}),
      });
    }
  }
  return out;
}

const plain = (text: string) => text.toLowerCase().replace(/[^\p{L}\p{N}@/]+/gu, " ").trim();
/** Words that say nothing about which setting it is. */
const NOISE = new Set(["the", "a", "an", "my", "of", "to", "in", "on", "for", "is", "it", "i", "do", "how", "where", "what", "can", "setting", "settings", "option", "options", "button", "switch", "toggle", "find", "change", "turn"]);
const stem = (word: string) => (word.length > 3 && word.endsWith("s") && !word.endsWith("ss") ? word.slice(0, -1) : word);
const tokens = (text: string) => plain(text).split(" ").filter(Boolean).map(stem);

/** How well a setting fits what was asked, 0 = not at all. Its name counts most, then other words. */
function score(entry: SettingEntry, asked: string[], phrase: string): number {
  const label = plain(entry.label);
  if (label === phrase) return 1000;
  const name = tokens(entry.label);
  const rest = tokens(`${entry.words} ${entry.where}`);
  let points = 0;
  let missed = 0;
  for (const word of asked) {
    if (name.includes(word)) points += 10;
    else if (rest.includes(word)) points += 5;
    else if (word.length > 3 && [...name, ...rest].some((w) => w.startsWith(word))) points += 2;
    else missed += 1;
  }
  if (!points) return 0;
  if (label.includes(phrase) && phrase.length > 2) points += 20;
  // The whole name was said: "sfx volume" is that one, not each setting with "volume".
  if (name.length && name.every((w) => asked.includes(w))) points += 12;
  return Math.max(0, points - missed * 6);
}

/** The settings that fit `query`, best first. */
export function searchSettings(query: string, extra: readonly SettingEntry[] = [], limit = 12): SettingEntry[] {
  const all = tokens(query);
  const asked = all.filter((w) => !NOISE.has(w));
  const words = asked.length ? asked : all;
  if (!words.length) return [];
  const phrase = plain(query);
  return [...CORE, ...extra]
    .map((entry, at) => ({ entry, at, points: score(entry, words, phrase) }))
    .filter((row) => row.points > 0)
    .sort((a, b) => b.points - a.points || a.at - b.at)
    .slice(0, limit)
    .map((row) => row.entry);
}

/** The one setting called exactly `name` (on `route`'s page when given), or null when none or several are. */
export function settingNamed(name: string, route = "", extra: readonly SettingEntry[] = []): SettingEntry | null {
  const want = plain(name);
  if (!want) return null;
  const named = [...CORE, ...extra].filter((e) => plain(e.label) === want && (!route || route === "settings" || e.route === route));
  return named.length === 1 ? named[0]! : null;
}

export function settingById(id: string, extra: readonly SettingEntry[] = []): SettingEntry | null {
  return [...CORE, ...extra].find((e) => e.id === id) ?? null;
}
