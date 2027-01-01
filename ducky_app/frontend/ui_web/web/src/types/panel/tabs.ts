// Chat and editor tabs, group members and the editor's split layout.

export interface GroupMemberObservation {
  observed_at: number;
  runtime: "running" | "idle" | "unknown";
  group_id: string;
  project_slug: string | null;
  role: "leader" | "member" | "unknown";
  assignment: { plan_id: string; chat_id: string; node_id: string | null; title: string; status: string } | null;
}

export interface GroupMemberDto {
  observation?: GroupMemberObservation;
  member_conv_id: string;
  profile_id: string;
  /** Role / profile handle (unique for @mentions). */
  name: string;
  /** Duck identity label (Artist, Hacker, …). */
  ducky_name?: string;
  ducky_style?: string;
  /** Qualified backend:model for the member's turns. */
  model?: string;
  coding_agent?: string;
  tts_voice?: string;
  tts_speed?: number;
  color?: string;
  /** Nested group hub — one representative speaks for the subgroup. */
  is_group?: boolean;
  /** Write lane: null/omitted = unrestricted, [] = read-only, else gitignore-style globs. */
  write_allowed?: string[] | null;
  lane_set_by?: string;
  lane_set_at?: number;
}

export interface MessageAuthorDto {
  name: string;
  member_conv_id?: string;
  tts_voice?: string;
  tts_speed?: number;
  color?: string;
  profile_id?: string;
  /** Nested-group labels, outer to inner (e.g. ["Art Team", "Rigging Swarm"]). */
  group_path?: string[];
}

export interface ChatTab {
  id: string;
  name: string;
  duckyStyle?: string;
  duckyName?: string;
  /** Stable library agent-profile id — prefer over duckyName for identity. */
  profileId?: string;
  duckyPersonality?: string;
  ttsVoice?: string;
  ttsSpeed?: number;
  sortOrder?: number;
  updated?: number;
  filePath?: string;
  model?: string;
  provider?: string;
  codingAgent?: string;
  thinkingEffort?: string;
  terminalSessionId?: string;
  /** Parent group hub id when this chat is a group member. */
  parentConvId?: string;
  /** Multi-ducky group chat tab. */
  isGroup?: boolean;
  /** @deprecated Subagents retired — always false. Kept for call-site compat. */
  isSubagent?: boolean;
  /** Group hub: designated leader member_conv_id. */
  leaderConvId?: string;
  /** True when this chat is the leader of its parent group hub. */
  isLeader?: boolean;
  groupMembers?: GroupMemberDto[];
  toolCallCount?: number;
  fileCount?: number;
  /** Latest context-window size (tokens) for sidebar group hover totals. */
  contextTokens?: number;
  /** Home project slug when the Duckies tree is showing all projects. */
  projectSlug?: string;
  /** Home project name for the archive list. */
  projectName?: string;
  /** Collapsed to a progress row in the sidebar and the team bar; the agent keeps working. */
  muted?: boolean;
}

export type EditorTabKind =
  | "chat"
  | "file"
  | "terminal"
  | "plan"
  | "usage"
  | "settings"
  | "discord"
  | "plugin"
  | "verse-translated"
  | "ducky-profile"
  | "changes"
  | "workflows"
  | "sandbox"
  | "sandbox-app";

export interface EditorTab {
  id: string;
  kind: EditorTabKind;
  name: string;
  path?: string;
  chatId?: string;
  /** For plan tabs: explicit project root ("" = app-data). Omit = active project. */
  projectRoot?: string;
  duckyStyle?: string;
  /** Group hub tab — kept on the tab so open works even before hubChats loads. */
  isGroup?: boolean;
  /** VS Code "preview" tab: opened by a single sidebar click, rendered italic, and
   * reused in place when the next file/chat is single-clicked. Cleared (pinned) when
   * the user edits the file, double-clicks the tab, or double-clicks the sidebar row. */
  preview?: boolean;
  terminalSessionId?: string;
  terminalShell?: "bash" | "powershell";
  terminalWsUrl?: string;
  terminalCwd?: string;
  /** The ducky (chat) that opened this terminal; empty for the person's own. */
  terminalOwner?: string;
  /** The chat id that owns this terminal; empty for the person's own. */
  terminalConvId?: string;
}

export type SplitAxis = "row" | "column";

export interface EditorGroup {
  id: string;
  tabIds: string[];
  activeTabId: string | null;
  locked?: boolean;
}

export type EditorLayoutNode =
  | { type: "group"; groupId: string }
  | { type: "split"; id: string; axis: SplitAxis; children: EditorLayoutNode[]; sizes: number[] };

export interface EditorLayoutState {
  root: EditorLayoutNode;
  groups: Record<string, EditorGroup>;
  focusedGroupId: string;
}

export type EditorDropZone = "left" | "right" | "top" | "bottom" | "center";

export interface FocusWindowSnapshot {
  birthTabId: string;
  tabIds: string[];
  titles?: Record<string, string>;
  layout?: EditorLayoutState;
}

export interface EditorWorkspaceSnapshot {
  version: number;
  openTabs: EditorTab[];
  layout: EditorLayoutState;
  focusWindows?: FocusWindowSnapshot[];
  /** The page that saved it (never stored): Ducky tells the other pages to reload the tabs. */
  origin?: string;
}
