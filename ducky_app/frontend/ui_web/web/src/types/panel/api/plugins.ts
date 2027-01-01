import type {
  LiveOverview,
  LiveTeam,
  PluginFolderShareUnit,
  PluginLiveHold,
  PluginLivePeer,
  PluginLiveStatus,
  PluginScopeChoice,
  PluginScopeFirstShare,
  PluginScopeHistoryEntry,
  PluginScopeResult,
  PluginScopeStatus,
  TeamOverview,
} from "../team";

/** What a plugin's panel asks: its models and secrets, shared data, live editing and prefs. */
export interface PluginsApi {
  /** Models whose chats may use a plugin's sensitive tools (`agent.tools.sensitive`). */
  get_uefn_plugin_allowed_models?(
    plugin_id: string,
  ): Promise<{ ok: boolean; plugin_id?: string; sensitive?: boolean; models?: string[]; error?: string }>;
  /** Save a plugin's Allowed models list (host Settings only; plugin panels cannot reach it). */
  set_uefn_plugin_allowed_models?(
    plugin_id: string,
    models: string[],
  ): Promise<{ ok: boolean; plugin_id?: string; models?: string[]; error?: string }>;
  /** Which of a plugin's secret keys are set (never returns the values). */
  get_uefn_plugin_secret_status?(
    plugin_id: string,
    keys?: string[],
  ): Promise<{ ok: boolean; plugin_id?: string; status?: Record<string, boolean>; error?: string }>;
  /** Test a plugin secret against the vendor API (draft value or saved key). */
  test_uefn_plugin_secret?(
    plugin_id: string,
    key: string,
    value?: string,
  ): Promise<{ ok: boolean; detail?: string }>;
  plugin_llm_start?(
    plugin_id: string,
    system?: string,
    user?: string,
    model?: string,
  ): Promise<{ ok: boolean; job_id?: string; pending?: boolean; error?: string }>;
  plugin_llm_poll?(
    job_id: string,
  ): Promise<{
    ok: boolean;
    pending?: boolean;
    cancelled?: boolean;
    job_id?: string;
    text?: string;
    error?: string;
    provider?: string;
    model?: string;
  }>;
  plugin_llm_cancel?(job_id: string): Promise<{ ok: boolean; cancelled?: boolean; error?: string }>;
  plugin_llm_complete?(
    plugin_id: string,
    system?: string,
    user?: string,
    model?: string,
  ): Promise<{ ok: boolean; text?: string; error?: string; provider?: string; model?: string }>;
  /** Same pipeline as MCP translate_ui_batch — start then poll. */
  plugin_translate_batch_start?(
    plugin_id: string,
    language: string,
    strings: Record<string, string> | string,
    model?: string,
  ): Promise<{ ok: boolean; job_id?: string; pending?: boolean; error?: string }>;
  plugin_translate_batch_poll?(
    job_id: string,
  ): Promise<{
    ok?: boolean;
    pending?: boolean;
    job_id?: string;
    language?: string;
    map?: Record<string, string>;
    missing?: string[];
    error?: string;
    provider?: string;
    model?: string;
  }>;
  plugin_cache_get?(
    plugin_id: string,
    key: string,
  ): Promise<{ ok: boolean; data?: Record<string, unknown>; error?: string }>;
  plugin_cache_set?(
    plugin_id: string,
    key: string,
    data?: Record<string, unknown>,
  ): Promise<{ ok: boolean; error?: string }>;
  plugin_cache_clear?(
    plugin_id: string,
    key?: string,
  ): Promise<{ ok: boolean; cleared?: string[]; error?: string }>;
  /** Host data service for panels: data.* / files.* / scope.get in the active scope. */
  plugin_data?(
    plugin_id: string,
    op: string,
    params?: Record<string, unknown>,
  ): Promise<Record<string, unknown> & { ok?: boolean; error?: string; code?: string }>;
  /** Where one plugin's data lives: Local or one shared space (picked per plugin). */
  plugin_scope_status?(plugin_id: string): Promise<PluginScopeStatus>;
  plugin_live_join?(plugin_id: string, room?: string): Promise<PluginLiveStatus & { ok?: boolean; error?: string }>;
  plugin_live_leave?(plugin_id: string): Promise<{ ok?: boolean }>;
  /** The title bar's Live menu: every team copy this PC has plugins on, and who is live where. */
  live_overview?(): Promise<LiveOverview>;
  /** Start live (no room) or Join a teammate's group on a team copy: every plugin of it goes in. */
  live_team_join?(account: string, space: string, room?: string): Promise<LiveTeam & { ok?: boolean; error?: string }>;
  live_team_leave?(account: string, space: string): Promise<{ ok?: boolean }>;
  /** Ask a teammate's PC into this PC's group (starts live first): their app asks them for 30 s. */
  live_team_invite?(account: string, space: string, device: string): Promise<{ ok?: boolean; error?: string; expires?: number }>;
  plugin_live_send?(plugin_id: string, topic: string, data: unknown, to?: string, fast?: boolean): Promise<{ ok?: boolean; error?: string; sent?: number }>;
  plugin_live_status?(plugin_id: string): Promise<PluginLiveStatus>;
  /** The page's live script presses (on) or lets go of a control; every teammate greys it out. */
  plugin_live_hold?(plugin_id: string, anchor: string, on: boolean, t: number, view: string): Promise<{ ok?: boolean; error?: string }>;
  /** What teammates hold in this plugin now. */
  plugin_live_holds?(plugin_id: string): Promise<{ ok?: boolean; holds?: PluginLiveHold[] }>;
  /** This PC's own live state in the plugin (an object up to 4 KB; null clears it). */
  plugin_live_set_my_state?(plugin_id: string, state: Record<string, unknown> | null): Promise<{ ok?: boolean; sent?: number; error?: string }>;
  /** The group's value of one of the plugin's components, through its leader (null drops it). */
  plugin_live_share?(plugin_id: string, key: string, value: unknown): Promise<{ ok?: boolean; error?: string }>;
  /** The group's shared values of the plugin now. */
  plugin_live_shared?(plugin_id: string): Promise<{ ok?: boolean; values?: Record<string, { value: unknown; by?: Record<string, unknown> }> }>;
  /** Every groupmate's live state in the plugin now. */
  plugin_live_member_states?(plugin_id: string): Promise<{ ok?: boolean; states?: { from: PluginLivePeer; state: Record<string, unknown> }[] }>;
  /** The main window answers the backend's rtc_cmd (backend/uefn_plugins/rtc.py). */
  rtc_reply?(request_id: string, result: Record<string, unknown>): Promise<boolean>;
  rtc_event?(peer: string, kind: string, payload: Record<string, unknown>): Promise<void>;
  /** Asks the spaces provider — only when a picker opens. */
  plugin_scope_choices?(): Promise<{ ok?: boolean; choices?: PluginScopeChoice[]; kindLabel?: string; emptyNote?: string; error?: string }>;
  /** Switches the plugin's copy; changes still queued for the shared space it leaves are
   * sent first (up to 30 s). `unsent`: how many of them didn't go (they stay in that copy).
   * A plugin with declared folders gets the team's files first (a failed pull changes
   * nothing); when the team has none yet the answer is `needs: "first_share"` with the
   * Local `units` to pick from, and the call again with `first_share` copies them (or
   * starts empty). `refused`: folder id → why it can't be shared from this PC. */
  plugin_scope_set?(
    plugin_id: string,
    scope_id: string,
    first_share?: PluginScopeFirstShare,
  ): Promise<PluginScopeStatus & {
    unsent?: number;
    unsentLabel?: string;
    needs?: "first_share";
    team?: string;
    note?: string;
    units?: PluginFolderShareUnit[];
    /** The team has some of the files already: `units` are the Local ones it lacks. */
    partial?: boolean;
    refused?: Record<string, string>;
  }>;
  /** The Team modal: one team copy ('' = the one most plugins show) and every plugin on it. */
  plugin_team_overview?(space?: string): Promise<TeamOverview>;
  /** Every plugin that can share shows Local or one team; each leaves its old live group at once.
   * `pending`: team copies that need a first share (left as they were). */
  plugin_scope_set_all?(scope_id: string): Promise<{
    ok?: boolean; switched?: string[]; error?: string;
    pending?: { plugin: string; team?: string; note?: string }[];
    errors?: { plugin: string; error: string }[];
  }>;
  /** An error inside a plugin panel (bridge `panel.error`), for ducky_plugin_errors. */
  plugin_panel_error?(plugin_id: string, panel_id: string, kind: string, message: string, stack: string): Promise<{ ok?: boolean }>;
  plugin_scope_sync?(plugin_id: string, force?: boolean): Promise<{ ok?: boolean; started?: boolean; error?: string }>;
  /** Send a refused or blocked change again; without `key`, every one of them. Refused while
   * the space's data is reset on the server (Upload or Clear my copy comes first). */
  plugin_scope_retry?(plugin_id: string, key?: string): Promise<{ ok?: boolean; error?: string }>;
  /** Drop this PC's refused or blocked change (the team's copy comes back on the next pull). */
  plugin_scope_drop?(plugin_id: string, kind: string, key: string): Promise<{ ok?: boolean; error?: string }>;
  /** A space whose data was reset on the server: Upload my copy or Clear my copy, for this
   * PC's whole copy of it (every plugin's data and its workflows). */
  space_reset_settle?(space_id: string, action: "upload" | "clear"): Promise<{ ok?: boolean; error?: string; queued?: number; cleared?: number }>;
  /** The drawer opened: the space is looked at again now (heads, presence; a round, so once
   * per open, never per status), and the status comes back with the drawer's tables. */
  plugin_scope_activity?(plugin_id: string): Promise<PluginScopeStatus>;
  /** Lock a unit by hand (kept until released). */
  plugin_scope_lock?(plugin_id: string, unit: string, name?: string): Promise<PluginScopeResult & { state?: string }>;
  plugin_scope_unlock?(plugin_id: string, unit: string): Promise<PluginScopeResult>;
  /** Break someone's lock (owners and admins, or anyone once its lease ran out). */
  plugin_scope_break?(plugin_id: string, unit: string): Promise<PluginScopeResult>;
  /** Ask the holder to release a unit. */
  plugin_scope_ask?(plugin_id: string, unit: string): Promise<PluginScopeResult>;
  /** Settle a conflict: mine, theirs, both (folder units: kind `tree`, key
   * `<folder>/<unit>`), or compare (returns `diff`, changes nothing). A folder unit changed
   * here while someone else holds it: keep_copy (Keep mine as a copy, beside it; `copy` is
   * where) or discard (Discard mine); the team's version comes back either way. */
  plugin_scope_resolve?(
    plugin_id: string,
    kind: string,
    key: string,
    choice: "mine" | "theirs" | "both" | "compare" | "keep_copy" | "discard",
  ): Promise<PluginScopeResult & { diff?: string; copy?: string }>;
  /** A new changeset on the server: items back to their version at a seq, the plugin as of
   * `toSeq`, or changeset `undoSeq` undone. `skipped`: items whose version is no longer kept. */
  plugin_scope_restore?(plugin_id: string, request: { items?: { kind: string; key: string; seq: number }[]; toSeq?: number; undoSeq?: number; message?: string }): Promise<PluginScopeResult & { seq?: number; skipped?: [string, string][] }>;
  /** Changesets newest first, or one item's versions (`kind` + `key`), before seq `before`. */
  plugin_scope_history?(plugin_id: string, request?: { kind?: string; key?: string; before?: number; limit?: number }): Promise<PluginScopeResult & { entries?: PluginScopeHistoryEntry[]; more?: boolean }>;
  plugin_scope_mode?(plugin_id: string, mode: "auto" | "manual"): Promise<PluginScopeResult & { mode?: string }>;
  /** Send this PC's changes now (Manual mode's Push), with an optional message. */
  plugin_scope_push?(plugin_id: string, message?: string): Promise<PluginScopeResult & { started?: boolean }>;
  /** Bring everyone's changes now (Pull, Update now); with `kind` + `key`, download that one item again. */
  plugin_scope_pull?(plugin_id: string, kind?: string, key?: string): Promise<PluginScopeResult & { started?: boolean }>;
  /** Lost access: copy this PC's unsent changes to the space into Local before it leaves this PC
   * (`save`), or let them go with it (`discard`). */
  plugin_scope_save_unsent?(plugin_id: string, action?: "save" | "discard"): Promise<PluginScopeResult & { saved?: { plugin: string; kind: string; key: string; localKey: string }[] }>;
  /** One way, on request: the plugin's Local data into one shared space's copy (its items are
   * kept). `tooBig`: keys left Local because they wouldn't fit once sealed. */
  plugin_data_copy_to_space?(plugin_id: string, space_id: string): Promise<{ ok?: boolean; copied?: number; kept?: number; tooBig?: string[]; error?: string }>;
  /** Opens the shared space's copy of this plugin's data on the web. */
  plugin_data_open_web?(plugin_id: string): Promise<{ ok?: boolean; url?: string; error?: string }>;
  plugin_prefs_get_all?(): Promise<{
    ok: boolean;
    prefs?: Record<string, Record<string, unknown>>;
    error?: string;
  }>;
  plugin_prefs_set?(
    plugin_id: string,
    prefs: Record<string, unknown>,
  ): Promise<{ ok: boolean; prefs?: Record<string, Record<string, unknown>>; error?: string }>;
}
