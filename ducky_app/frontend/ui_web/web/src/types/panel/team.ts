// Shared plugin data: whose copy a panel shows, live editing, locks, changes and the Team modal.

/** Whose plugin data a panel shows (host scope bar). */
export interface PluginScopeView {
  kind: "personal" | "shared" | "sandbox";
  label: string;
  spaceId: string;
  readOnly: boolean;
}

export interface PluginScopeUsage {
  usedBytes?: number;
  limitBytes?: number;
  docsBytes?: number;
  assetsBytes?: number;
  packagesBytes?: number;
}

/** A teammate live in the same room, and how this PC reaches them. */
export interface PluginLivePeer {
  name?: string;
  user?: string;
  device?: string;
  /** Their PC's name. */
  label?: string;
  /** `direct`: straight link; `forwarded`: through a teammate; `none`: not linked (changes come with sync). */
  path?: "direct" | "forwarded" | "none";
  /** forwarded: the teammate it goes through. */
  via?: string;
}

/** One live group of a plugin (backend/uefn_plugins/live.py `groups`): a room named after
 * the PC that started it. */
export interface PluginLiveGroup {
  room: string;
  /** The leader's name: the PC the room is named after while it is in it, else whoever has
   * been in the group longest; one on an older app leads only when nobody up to date is in it. */
  host: string;
  hostDevice?: string;
  hostIsMe?: boolean;
  /** The first to come first; this PC is `me`. `older`: on an older UEFN Ducky, whose screen
   * doesn't follow the group (the leader still does their tab clicks for everyone). */
  members: { name: string; user?: string; device?: string; label?: string; me?: boolean; older?: boolean }[];
  /** This PC is in it. */
  mine?: boolean;
}

/** A control a teammate is pressing (backend/uefn_plugins/live.py `roster_holds`). */
export interface PluginLiveHold {
  device: string;
  name: string;
  anchor: string;
  /** When it was pressed (ms). */
  t: number;
  /** The view it was pressed in. */
  v: string;
}

/** Live editing on a team copy (backend/uefn_plugins/live.py `status`). */
export interface PluginLiveStatus {
  supported?: boolean;
  /** Why not, when not supported. */
  reason?: string;
  on?: boolean;
  room?: string;
  state?: string;
  peers?: PluginLivePeer[];
  /** Names of people in this PC's group with no link to this PC yet (just joined), and
   * with none after that (pointers, follow and "pull now" never reach them). */
  connecting?: string[];
  unlinked?: string[];
  /** The plugin's live groups in the team, this PC's first. */
  groups?: PluginLiveGroup[];
  /** What this PC goes back into on the team copy while not live (after a restart): "start"
   * (Start live), a teammate's room still live, or "" (Leave, or everyone else left). */
  rejoin?: string;
}

/** One person in a live group of a team copy (backend/uefn_plugins/live.py `team_groups`). */
export interface LiveTeamMember {
  name: string;
  user?: string;
  device?: string;
  label?: string;
  me?: boolean;
  /** On an older UEFN Ducky whose screen doesn't follow the group. */
  older?: boolean;
  /** Live in one plugin only: an app from before one Live covered every plugin. */
  partial?: boolean;
  /** The plugin they have on screen, and its name ("" for none). */
  plugin?: string;
  pluginLabel?: string;
}

/** A teammate with the app open on the team copy, not in this PC's group (live.py `online`). */
export interface LiveTeamOnline {
  name: string;
  user?: string;
  device: string;
  /** Live in another group. */
  live?: boolean;
  /** An invite from this PC still stands (30 s). */
  invited?: boolean;
}

export interface LiveTeamGroup extends Omit<PluginLiveGroup, "members"> {
  members: LiveTeamMember[];
}

/** One team copy in the title bar's Live menu (live.py `overview`). */
export interface LiveTeam {
  account: string;
  space: string;
  label: string;
  /** A plugin here can go live on it; `reason` says why not. */
  supported: boolean;
  reason?: string;
  on: boolean;
  room?: string;
  state?: string;
  /** This PC's plugins in the group. */
  plugins?: string[];
  groups: LiveTeamGroup[];
  /** People in this PC's group with no link yet (just joined), and with none after that. */
  connecting?: string[];
  unlinked?: string[];
  rejoin?: string;
  online?: LiveTeamOnline[];
}

export interface LiveOverview {
  ok?: boolean;
  on?: boolean;
  teams?: LiveTeam[];
  error?: string;
}

export interface PluginScopeStatus {
  ok?: boolean;
  /** False while the account has no shared spaces to offer, or the plugin never shares
   * its data (`"data_sharing": false`): no bar at all. */
  visible?: boolean;
  /** False for a plugin that keeps its own files (nothing goes through the host data
   * service): no shared space is offered, and a visible bar says Local only. */
  shareable?: boolean;
  /** How shared spaces are named (the provider's word for it); "space" when unset. */
  kindLabel?: string;
  scope?: PluginScopeView;
  /** The plugin's display name (its id when the manifest has none). */
  pluginLabel?: string;
  email?: string;
  canChange?: boolean;
  members?: number;
  /** ok | paused | offline | error | unavailable | waiting | locked | lost (access to the
   * space lost) | reset (its data was reset on the server) | no_provider (nothing to sync
   * with; changes still queue) | binding (a switch is getting a team's folder files first,
   * see `binding`). `error` carries the reason. */
  state?: string;
  error?: string;
  syncedAt?: number | null;
  /** This plugin's changes still to send (refused and blocked ones aren't counted). */
  pending?: number;
  /** This plugin's changes that aren't going out, per state (shared copy only). */
  refused?: number;
  blocked?: number;
  conflict?: number;
  /** Those changes, newest first, each with its reason. */
  items?: PluginScopeItem[];
  /** State `reset`: what this PC keeps of the space (plugin names, then "Workflows"), all of
   * which Upload my copy / Clear my copy act on. */
  resetContents?: string[];
  usage?: PluginScopeUsage;
  /** This plugin's Local copy, and the copy it shows now (the same when Local). */
  local?: PluginDataTotals;
  current?: PluginDataTotals;
  /** The space has a web page, for "View on the web" (shared copy only). */
  webPage?: boolean;
  /** What a paused (read-only) shared copy says, and a link that helps. */
  pausedText?: string;
  pausedAction?: { label: string; path: string };
  /** Lost access: when (epoch seconds) the locked copy leaves this PC unless access comes back. */
  deleteAt?: number;
  /** Lost access: this PC's changes to the space never sent (Save my unsent changes to Local). */
  unsent?: number;
  /** Lost access: the person already chose what happens to them (saved or discarded). */
  unsentChosen?: boolean;
  /** Who else is in the space now (presence); never this PC. */
  people?: PluginScopePerson[];
  /** Live editing: the Go live button and who is live with you. */
  live?: PluginLiveStatus;
  /** Live locks on this plugin's units. */
  locks?: PluginScopeLock[];
  /** What goes out and comes in (team repo copies). */
  changes?: PluginScopeChanges;
  /** Items changed here and by someone else, kept until resolved. */
  conflicts?: PluginScopeConflict[];
  /** v1: the provider's older sync (no people, locks, history or mode); v2: the new sync. */
  engine?: "v1" | "v2";
  /** auto: rounds push and pull by themselves; manual: only Push and Pull do. */
  mode?: "auto" | "manual";
  /** The last changeset applied on this PC (#482). */
  head?: number;
  /** When (epoch seconds) a failed round tries again. */
  nextTry?: number | null;
  /** The plugin's data is still moving to the new sync: percent done. */
  importing?: number | null;
  /** A plugin's declared folders on a team copy: one row per unit. */
  folders?: PluginScopeFolderUnit[];
  /** A plugin that keeps its own folders (`team_folders` in plugin.json), in any copy: each
   * declared folder, and why it can't be shared with a team from this PC, if so. */
  teamFolders?: PluginScopeTeamFolder[];
  /** Teams this plugin was linked to before its folders could be shared: the bar offers to
   * copy its Local folders into them. */
  folderOffers?: { space: string; label: string }[];
  /** Folder files are stored as the plugin writes them on each PC: the first share and the
   * help say so. */
  folderNote?: string;
  /** State `binding`: a switch to a team is getting that team's folder files first
   * ("Getting Alpha's files… 40%"); the plugin still reads its current copy meanwhile. */
  binding?: { team?: string; pct?: number | null; at?: number; text?: string } | null;
}

/** One declared folder of a plugin. */
export interface PluginScopeTeamFolder {
  id: string;
  root?: string;
  /** A `{PROJECT}` folder: the open project's id ("" for other folders). */
  projectId?: string;
  /** Why this folder can't be shared with a team from this PC ("" when it can): a
   * revision-controlled island, OneDrive, a network or non-NTFS drive. */
  refused?: string;
  /** Moved into the Local copy (its old place is a link now). */
  adopted?: boolean;
  /** The space its link points at ("personal" for Local, "" when not linked). */
  bound?: string;
  afterPull?: string;
}

/** A unit of a plugin's Local folder copy that a first share can copy into a team. */
export interface PluginFolderShareUnit {
  folder?: string;
  unit: string;
  name: string;
  files?: number;
  bytes?: number;
}

/** A switch into a team whose folder copy is empty: which Local units to copy first, or
 * start with it empty. */
export interface PluginScopeFirstShare {
  units?: string[];
  start_empty?: boolean;
  /** Ask which Local units to copy even when the team already has files ("Copy Local into"). */
  pick?: boolean;
}

/** Someone in a shared space now. Either one row per activity (`doing`), or a roster row
 * with each plugin's activity in `plugins`. */
export interface PluginScopePerson {
  name?: string;
  user?: string;
  user_name?: string;
  /** The PC's label. */
  device?: string;
  /** The PC's device id (a live peer's `device`). */
  deviceId?: string;
  /** This PC: never listed. */
  me?: boolean;
  /** This account on another PC ("You on MainPC"): locked out here like anyone else. */
  self?: boolean;
  /** viewing | editing | "" (in the space, not in this plugin). */
  doing?: string;
  unitName?: string;
  /** user | agent (one of their duckies). */
  actor?: string;
  ducky?: string;
  /** Epoch seconds. */
  since?: number;
  plugins?: Record<string, {
    viewing?: boolean;
    editing?: { unitName?: string; actor?: string; ducky?: string; since?: number }[];
    /** The live room they are in for this plugin ("" when not live). */
    live?: string;
  }>;
}

export interface PluginScopeLock {
  unit: string;
  /** The unit's name as people know it. */
  name?: string;
  holder?: string;
  /** The PC's name when this account holds it on another PC (holder is "you on <PC>"). */
  elsewhere?: string;
  /** Held by this PC. */
  mine?: boolean;
  /** Epoch seconds. */
  since?: number;
  /** Seconds left on the lease (server clock). */
  leaseLeft?: number;
}

/** One change of this PC not sent yet. */
export interface PluginScopeOutgoing {
  kind: string;
  key: string;
  /** Shown instead of the key (a folder unit's name). */
  name?: string;
  size?: number;
  /** A folder unit (kind `tree`, key `<folder>/<unit>`): its folder, its unit and how many
   * of its files changed. */
  folder_id?: string;
  unit?: string;
  files?: number;
  deleted?: boolean;
  /** queued | sending | refused | blocked | locked_out | conflict; a folder unit also
   * quarantined (changed while someone else holds it) | refetch (the team's version is
   * being fetched again) */
  state: string;
  reason?: string;
  attempts?: number;
}

/** An incoming item that couldn't be applied here; it is retried alone. */
export interface PluginScopeIncomingBlocked {
  kind: string;
  key: string;
  name?: string;
  error?: string;
  attempts?: number;
}

export interface PluginScopeChanges {
  outgoing?: PluginScopeOutgoing[];
  /** Changesets on the server not applied here yet, and who made them. */
  incoming?: number;
  incomingBy?: string[];
  /** The incoming changes wait for Update now (a plugin that restarts to take them, with
   * its panel on screen). */
  held?: boolean;
  blocked?: PluginScopeIncomingBlocked[];
  /** An upload running now: bytes sent of the total. */
  sentBytes?: number;
  totalBytes?: number;
}

export interface PluginScopeConflict {
  kind: string;
  key: string;
  name?: string;
  unit?: string;
  /** A folder unit (kind `tree`, key `<folder>/<unit>`): its folder. */
  folder_id?: string;
  /** edit (both changed it) | deleted (they deleted, you changed) | mine_deleted | lock_broken */
  reason?: string;
  /** Whose version won here, and when (epoch seconds). */
  by?: string;
  at?: number;
  theirsSeq?: number;
}

/** A unit of a declared folder. */
export interface PluginScopeFolderUnit {
  /** The unit inside its folder (a `{PROJECT}` folder's units start with the project id). */
  unit: string;
  name: string;
  /** The declared folder's id. */
  folder_id?: string;
  /** The id its lock goes by (`tree:<folder>/<hash>`). */
  unitId?: string;
  /** up_to_date | changed_here | locked_by | incoming (the team's change waits behind
   * Update now) | conflict | quarantined (changed here while someone else holds it: never
   * sent) | refused (`reason` says why); also synced / ok, changed, locked. */
  state: string;
  holder?: string;
  /** The PC's name when this account holds it on another PC. */
  elsewhere?: string;
  /** Held by this PC. */
  mine?: boolean;
  files?: number;
  bytes?: number;
  reason?: string;
}

/** A changeset (`count` items), or one item's version (`kind`/`key` set). */
export interface PluginScopeHistoryEntry {
  seq: number;
  by?: string;
  at?: number;
  device?: string;
  actor?: string;
  ducky?: string;
  message?: string;
  count?: number;
  kind?: string;
  key?: string;
  deleted?: boolean;
  size?: number;
  /** A changeset's items as [kind, key]. */
  items?: [string, string][];
  /** Sent by this live group's leader for the groupmate in `by` (on the PC in `device`). */
  via?: string;
}

export interface PluginScopeResult {
  ok?: boolean;
  error?: string;
}

/** One of a plugin's changes that isn't going out to its shared space. */
export interface PluginScopeItem {
  /** doc | asset */
  kind: string;
  key: string;
  /** refused (by the server) | blocked (failed too often) | conflict | locked_out */
  state: string;
  reason?: string;
  attempts?: number;
  /** The change is a delete. */
  deleted?: boolean;
}

export interface PluginDataTotals {
  docs: number;
  files: number;
  docsBytes: number;
  filesBytes: number;
}

export interface PluginScopeChoice {
  id: string;
  kind: "personal" | "shared";
  label: string;
  members?: number;
  slug?: string;
  /** A team: this PC's copy of it ("ok", "offline", "paused", …) and changes still to send. */
  state?: string;
  pending?: number;
}

/** One plugin (or Workflows) on a team copy, as the Team modal lists it. */
export interface TeamPluginRow {
  pluginId: string;
  label: string;
  /** A data URL, or "" (Workflows and plugins with no icon). */
  icon: string;
  /** "store" | "local" | "ai" | "workflows". */
  source: string;
  incoming: number;
  incomingBy: string[];
  /** Incoming changes wait for Update now. */
  held: boolean;
  outgoing: PluginScopeOutgoing[];
  pending: number;
  conflicts: number;
  blocked: { kind: string; key: string; name?: string; error?: string; attempts?: number }[];
  state: string;
  error: string;
  /** Docs and files in the team copy. */
  items: number;
  conflictList?: { kind: string; key: string; name: string; by: string; reason: string; at?: number }[];
  locks?: { unit: string; name: string; holder: string; elsewhere: string; mine: boolean; since?: number }[];
  /** Who is in the team copy and what they do in this plugin. */
  people?: { name: string; device: string; me: boolean; viewing: boolean; editing: string[]; live: boolean }[];
  /** The last change applied here (the new sync only). */
  head?: number | null;
  /** "auto" | "manual" ("" on the older sync). */
  mode?: string;
  /** False: Workflows or General storage shows Local or another team (`linkedTo`), not this one. */
  linked?: boolean;
  linkedTo?: string;
  /** Its Local docs and files, which "Use with team" can copy in. */
  localItems?: number;
}

/** The Team modal's team copy: `current` is a space id, or "personal" when no plugin shows a team. */
export interface TeamOverview {
  ok?: boolean;
  current: string;
  label: string;
  plugins: TeamPluginRow[];
  error?: string;
}
