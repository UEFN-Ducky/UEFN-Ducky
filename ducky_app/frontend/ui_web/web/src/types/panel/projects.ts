// The UEFN listener's state and the projects Ducky knows.

export interface ListenerStatus {
  online: boolean;
  wedged?: boolean;
  busy?: boolean;
  version: string;
  uptime_sec?: number;
  status_text?: string;
  uefn_project_dir?: string;
  uefn_project_name?: string;
  project_match?: boolean;
  /** The selected island's content mount, the other side of project_match. */
  selected_project_mount?: string;
  port?: number;
  epic_mcp_online?: boolean;
  epic_mcp_reason?: string;
  epic_mcp_url?: string;
  /** Editor holding Epic's MCP port: "uefn", "unreal" (Unreal Editor 5.8+), or "" unknown. */
  epic_mcp_editor?: string;
  epic_mcp_setup_steps?: string[];
  /** Set when Unreal Editor sits on UEFN's port: Ducky moved it to 8001, restart Unreal once. */
  epic_mcp_note?: string;
  /** A UEFN process runs on this PC (read from the process list, never a connection). */
  uefn_running?: boolean;
  uefn_python_editor_scripting?: boolean;
  listener_init_race?: boolean;
  beta_access_note?: string;
  plugin_connections?: PluginConnectionRow[];
  /** The header Online tab: who each plugin knows is around (plugin ``api.people``). */
  plugin_people?: PluginPeopleSection[];
}

export interface PluginPeopleSection {
  id: string;
  label: string;
  people: Array<{ id: string; name: string; detail: string; online: boolean }>;
}

export interface PluginConnectionRow {
  id: string;
  program: string;
  label: string;
  online: boolean;
  warn?: boolean;
  detail: string;
}

/** "uefn": an island (<Name>.uefnproject). "folder": any other folder, e.g. a code repo. */
export type ProjectKind = "uefn" | "folder";

/** What a project is, for its icon only: an island, or a folder that is a Roblox, Unreal,
 * Unity or Godot project, or just a folder. */
export type ProjectFlavor = "uefn" | "roblox" | "unreal" | "unity" | "godot" | "folder";

export interface ProjectInfo {
  path: string;
  name: string;
  slug: string;
  kind?: ProjectKind;
  flavor?: ProjectFlavor;
  /** Content pane root: "Content" on an island, "." for a folder project. */
  content_root?: string;
  /** The island's content mount (its root plugin name) — what UEFN reports as the live
   * project. Usually the folder name, but UEFN names some root plugins by a GUID. Empty
   * for a folder project. */
  mount?: string;
}

/** A row in the Projects window: a project Ducky opened, an island found on disk, or a
 * project a plugin lists. */
export interface KnownProject extends ProjectInfo {
  /** Its tab: "uefn", "other", or a plugin source id. */
  source: string;
  /** Unix seconds; 0 when never opened in Ducky. */
  last_opened: number;
  has_thumbnail?: boolean;
  thumbnail_url?: string;
  active: boolean;
  /** Duckies (chats) in this project. */
  duckies?: number;
  /** An island that already has Ducky's listener set up. */
  listener_ready?: boolean;
}
