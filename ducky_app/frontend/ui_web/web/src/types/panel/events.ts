// What the app pushes to the page, with Discord's and the Browser's shapes.
import type { ProjectInfo } from "./projects";
import type { AppearanceDto } from "./settings";
import type { PluginLiveHold, PluginLivePeer } from "./team";

export interface WindowBox {
  left?: number;
  top?: number;
  right?: number;
  bottom?: number;
  screen_left?: number;
  screen_top?: number;
  screen_w?: number;
  screen_h?: number;
  primary_w?: number;
  primary_h?: number;
}

export interface DiscordMessageDto {
  id: string;
  author: string;
  author_id: string;
  bot: boolean;
  content: string;
  timestamp: string;
}

export interface DiscordChannelDto {
  id: string;
  name: string;
  position: number;
}

export interface DiscordBotDto {
  id: string;
  label: string;
  guild_id: string;
  post_as: string;
  allowed_ids: string;
  prefix: string;
  enabled: boolean;
  /** When true, Discord shows the bot offline; default false = always Online while responding. */
  show_offline?: boolean;
  channel_id?: string;
  has_token?: boolean;
  configured?: boolean;
}

export type DiscordMemberStatus = "online" | "idle" | "dnd" | "offline";

export interface DiscordMemberDto {
  id: string;
  name: string;
  bot: boolean;
  status: DiscordMemberStatus;
  /** Discord role color as integer RGB, or null. */
  color?: number | null;
}

export interface DiscordMemberGroupDto {
  id: string;
  name: string;
  count: number;
  members: DiscordMemberDto[];
}

export interface BrowserPaneState {
  ok?: boolean;
  error?: string;
  pane_id?: string;
  url?: string;
  title?: string;
  can_back?: boolean;
  can_forward?: boolean;
  loading?: boolean;
  ready?: boolean;
  failed?: string;
  queued?: boolean;
  note?: string;
  connection?: string;
  cert_error?: string;
  visible?: boolean;
  hidden_why?: string;
  /** Ads and trackers stopped on the page; counts only while `shield` is `basic`. */
  blocked?: number;
  private?: boolean;
  refused?: string;
  /** The saved logins: "" open, `locked`, `unlocking`, `gone` (Hello was reset), `blocked` (Hello can't be used now),
   * `busy` (being locked or deleted). */
  locked?: "" | "locked" | "unlocking" | "gone" | "blocked" | "busy";
  /** Why they are locked, in a sentence for the person. */
  locked_why?: string;
  /** Missing on older apps. */
  shield?: "on" | "off" | "basic";
  /** The person lets agents use this page. */
  agents?: boolean;
  /** An account or payment page: agents never use it, whatever the person allowed. */
  person_only?: boolean;
}

/** `browser_pane_logins(action)`: `state` answers the vault, the others `{ok}` or `{ok: false, error, vault}`. */
export interface BrowserLoginsResult {
  ok?: boolean;
  /** `cancelled` when the person said no to Windows Hello. */
  error?: string;
  /** Signed in to Ducky. */
  account?: boolean;
  /** Signed out while an account's logins are on this PC. */
  others?: boolean;
  vault?: "none" | "open" | "locked" | "gone" | "blocked";
  why?: string;
  /** "" or why Windows Hello can't be used here. */
  hello?: string;
  kept?: boolean;
}

export interface PanelPushEvent {
  type:
    | "key_test_done"
    | "key_test_progress"
    | "appearance_changed"
    | "project_changed"
    | "discord_changed"
    | "uefn_plugins_changed"
    | "duckyos_account_changed"
    /** A plugin's backend changed its own settings prefs (`plugin_id`, `prefs`): Settings repaints. */
    | "plugin_prefs_changed"
    | "gateway_accounts_changed"
    /** The graphics card is full (or has room again): `light` drawing on or off (utils/lightDraw). */
    | "pc_draw"
    | "plugin_scope_changed"
    /** A write of a plugin (an agent's tool call, its folder) was refused: someone holds the unit. */
    | "plugin_write_refused"
    /** A teammate (`holder`) asks this PC to release its lock on `unit`. */
    | "plugin_lock_asked"
    /** A lock this PC held went: `holder` took it (broke it), or its lease ran out (no holder). */
    | "plugin_lock_lost"
    | "models_updated"
    | "coding_agents_updated"
    | "uefn_plugin_trust_request"
    | "browser_pane_state"
    | "browser_pane_new_window"
    /** A page closed its own window (`window.close()` of a popup it opened). */
    | "browser_pane_close_window"
    /** How far a file is that a page saves (`name`; `program`: it runs something when opened). */
    | "browser_pane_download"
    /** Another Google account may be signed in to the Browser. */
    | "browser_account"
    /** An agent asks a Browser tab's page to open / switch / close a page tab. */
    | "browser_tab_command"
    | "background_job"
    | "graphs_changed"
    | "graph_focus"
    | "workflow_run"
    | "workflow_step"
    | "workflow_output"
    | "templates_changed"
    | "starter_plugins_progress"
    | "plugin_hook"
    | "appearance_profile_requested"
    /** A notification was clicked (`at`: when): show this chat, workflow or Settings tab (`kind` + `id`). */
    | "open_target"
    /** Live editing: a teammate's message for `plugin` (`from`, `topic`, `data`). */
    | "live_message"
    /** Live editing: who is live in `plugin` now (`on`, `peers`). */
    | "live_peers"
    /** What teammates hold in `plugin` now (`holds`), from their presence. */
    | "live_holds"
    /** A groupmate's live state in `plugin` (`from`, `state`; null: gone). */
    | "live_member_state"
    /** Who is live where on the team copy `space` moved, or this PC's Live there (`on`, `ended`). */
    | "live_team"
    /** One of the group's shared values in `plugin` changed (`key`, `value`, `by`). */
    | "live_shared"
    /** A teammate invites this PC into their live group (`account`, `space`, `room`, `from`, `expires`). */
    | "live_invite"
    /** Another PC pushed to the island UEFN has open (`island`, `name`, `behind`, `count`, `detail`); or it is up to date again. */
    | "island_updates";
  provider?: string;
  /** plugin_hook: the hook id; appearance_profile_requested: the plugin profile id. */
  id?: string;
  /** background_job: the chat a row opens (a workflow's Message me). */
  conv_id?: string;
  /** plugin_hook / appearance_profile_requested: when the plugin asked (epoch seconds). */
  at?: number;
  /** Already in the server backlog when this page loaded. */
  replayed?: boolean;
  /** plugin_hook: what the plugin passed along with it. */
  payload?: Record<string, unknown>;
  phase?: "working" | "ready" | "done" | "error";
  percent?: number | null;
  cancelable?: boolean;
  ok?: boolean;
  detail?: string;
  appearance?: AppearanceDto;
  project?: ProjectInfo;
  /** uefn_plugin_trust_request — AI/local plugin awaiting user confirm. */
  plugin_id?: string;
  /** plugin_scope_changed — plugins whose data a sync changed (empty = scope switched). */
  plugins?: string[];
  /** plugin_scope_changed from a sync round (status refresh even when nothing changed). */
  synced?: boolean;
  /** plugin_scope_changed after a switch: the plugin restarted on the other copy; its panels reload. */
  switched?: boolean;
  /** plugin_scope_changed for the bar only (a lock, the mode, a switch starting): no data changed. */
  status?: boolean;
  /** plugin_scope_changed from a sync: per plugin, the doc keys and file paths its pull changed. */
  keys?: Record<string, string[]>;
  /** live_message / live_peers / live_holds: the plugin it is for. */
  plugin?: string;
  /** live_message: what it is about (`from` carries who sent it: name, user, device). */
  topic?: string;
  data?: unknown;
  /** live_peers: live in this plugin, and with whom. */
  on?: boolean;
  peers?: PluginLivePeer[];
  /** live_peers / live_team: Live ended by itself ("alone": everyone else left the group). */
  ended?: string;
  /** live_team / live_invite: the team copy. */
  space?: string;
  /** live_invite: the group asked into, and when the invite runs out (epoch seconds). */
  room?: string;
  expires?: number;
  /** live_holds: the controls teammates are pressing. */
  holds?: PluginLiveHold[];
  /** plugin_write_refused: the unit, its name, who holds it and since when (epoch seconds).
   * plugin_lock_asked: who asks. plugin_lock_lost: who has it now, and `kept` (unsent edits
   * kept as a conflict). */
  unit?: string;
  unit_name?: string;
  holder?: string;
  /** plugin_write_refused: the PC's name when this account holds it on another PC. */
  elsewhere?: string;
  since?: number;
  kept?: boolean;
  /** pc_draw: draw light (no blur behind panels, animations in steps) while true. */
  light?: boolean;
  /** duckyos_account_changed — the new account key ("" signed out). */
  account?: string;
  /** plugin_prefs_changed — the plugin's whole prefs slot. */
  prefs?: Record<string, unknown>;
  source?: string;
  kind?: string;
  /** graph_focus: saved, show or deleted. */
  action?: string;
  /** graph_focus: the nodes to bring into view (an agent's change, or what it is showing). */
  nodes?: string[];
  /** graph_focus: select them too (opens their details). */
  select?: boolean;
  /** graph_focus: a short caption shown over the canvas. */
  note?: string;
  /** workflow_run / workflow_step: which run, the step (node id) and the step it came from. */
  run?: string;
  /** Per-run event order, including snapshots from another process. */
  workflow_sequence?: number;
  /** workflow_output: bounded terminal snapshot for this node. */
  output?: string;
  session_id?: string;
  node?: string;
  from?: string;
  /** workflow_run: started | done | error | stopped; workflow_step: running | ok | error | stopped. */
  state?: string;
  error?: string;
  /** workflow_run started: the chat that ran it, the workflow's name and its happy-path steps in order. */
  conv?: string;
  name?: string;
  plan?: { node: string; label: string; type?: string }[];
  /** browser_pane_state fields (native WebView2 pane navigation state). */
  pane_id?: string;
  url?: string;
  title?: string;
  can_back?: boolean;
  can_forward?: boolean;
  loading?: boolean;
  ready?: boolean;
  failed?: string;
  /** browser_pane_new_window: the popup was taken over as a page tab (`<window>::p<id>`). */
  adopted?: string;
  /** browser_pane_download: the saved file runs something when opened. */
  program?: boolean;
  /** starter_plugins_progress — one slug in the popular bundle. */
  slug?: string;
  label?: string;
  index?: number;
  total?: number;
  setup_phase?: "installing" | "installed" | "skipped" | "unlisted" | "error";
  /** island_updates: the island's folder (`name` its name), whether it lacks remote revisions and how many came from another PC. */
  island?: string;
  behind?: boolean;
  count?: number;
}
