// Skill packs, subskills and the ducky profiles that use them.
import type { McpPluginDto } from "./mcp";

export interface SkillFileDto {
  filename: string;
  path: string;
  kind: "primary" | "custom";
  text: string;
  bundled_text?: string;
  is_custom: boolean;
}

export interface SubskillDto {
  id: string;
  label: string;
  description: string;
  default_enabled: boolean;
  always_on?: boolean;
  parent_id?: string | null;
  load_condition?: string | null;
  file?: string;
  text?: string;
  /** ``user`` / ``store`` / ``shipped`` / ``plugin``. */
  origin?: string;
}

export interface SkillPackDto {
  id: string;
  label: string;
  description: string;
  kind: "bundled" | "custom" | "plugin" | "store" | string;
  path: string;
  version: number | string;
  license?: string;
  author?: string;
  copyright?: string;
  homepage?: string;
  contact?: string;
  allow_redistribute?: boolean;
  /** Desktop plugin id when this pack ships inside a plugin. */
  source_plugin_id?: string;
  /** ``store`` when installed from the Store catalog. */
  source?: string;
  /** Store catalog slug for deep-linking to the listing. */
  store_slug?: string;
  /** Pack-level origin (``user`` for studio-created). */
  origin?: string;
  layout?: Record<string, { x: number; y: number }>;
  subskills: SubskillDto[];
}

export interface SkillPackManifestPatchDto {
  label?: string;
  description?: string;
  license?: string | null;
  author?: string | null;
  copyright?: string | null;
  homepage?: string | null;
  contact?: string | null;
  allow_redistribute?: boolean;
}

export interface SkillGraphNodeDto {
  id: string;
  parent_id: string | null;
  type: "skill";
  label: string;
  description: string;
  default_enabled: boolean;
  always_on: boolean;
  load_condition: string | null;
  file: string;
  text: string;
  x: number;
  y: number;
}

export interface SkillPackGraphDto {
  ok: boolean;
  pack_id: string;
  label: string;
  description: string;
  kind: string;
  version: number | string;
  layout: Record<string, { x: number; y: number }>;
  nodes: SkillGraphNodeDto[];
  error?: string;
}

export interface SkillNodePatchDto {
  label?: string;
  description?: string;
  default_enabled?: boolean;
  load_condition?: string | null;
  parent_id?: string | null;
}

export interface SkillPackFileDto {
  id: string;
  file: string;
  label: string;
  description: string;
  default_enabled: boolean;
  always_on: boolean;
  load_condition: string | null;
  text: string;
}

export interface SkillPackFilesDto {
  ok: boolean;
  pack_id: string;
  label: string;
  description: string;
  kind: string;
  version: number | string;
  path?: string;
  files: SkillPackFileDto[];
  error?: string;
}

export interface SkillPackExportResultDto {
  ok: boolean;
  path?: string;
  pack_id?: string;
  filename?: string;
  data_base64?: string;
  cancelled?: boolean;
  error?: string;
}

export interface SkillPackImportResultDto {
  ok: boolean;
  pack_id?: string;
  path?: string;
  label?: string;
  license?: string;
  author?: string;
  allow_redistribute?: boolean;
  conflict?: boolean;
  existing_id?: string;
  cancelled?: boolean;
  error?: string;
}

export interface SkillCatalogEntryDto {
  id?: string;
  filename: string;
  kind: "primary" | "custom" | "bundled" | string;
  label: string;
  description: string;
  subskills?: SubskillDto[];
}

export interface ConversationSkillsDto {
  disabled_packs?: string[];
  enabled_packs: string[];
  enabled_subskills: Record<string, string[]>;
  enabled_skills: string[];
  packs: SkillPackDto[];
  catalog: SkillCatalogEntryDto[];
  primary_filename: string;
}

export interface AgentProfileDto {
  id: string;
  name: string;
  ducky_style: string;
  ducky_personality: string;
  when_to_use?: string;
  /** Pack ids this ducky cannot use. Empty = all packs available (lazy-loaded). */
  disabled_packs: string[];
  /** Per-pack toggleable subskill allowlist (omit pack = all references available). */
  enabled_subskills?: Record<string, string[]>;
  /** Tool/MCP group ids this ducky cannot use. Empty = all available. */
  disabled_tool_ids: string[];
  favorite_models?: string[];
  tts_voice?: string;
  tts_speed?: number;
  kind?: "bundled" | "custom" | string;
}

export interface AgentProfileListDto {
  profiles: AgentProfileDto[];
  archived_profiles?: AgentProfileDto[];
  template_profiles?: AgentProfileDto[];
  blank_profile_id: string;
}

export interface DuckyConfigDto {
  title?: string;
  ducky_name?: string;
  /** Library agent-profile id this chat was created from (stable across renames). */
  profile_id?: string;
  ducky_style?: string;
  ducky_personality?: string;
  disabled_packs?: string[];
  enabled_subskills?: Record<string, string[]>;
  disabled_tool_ids?: string[];
  favorite_models?: string[];
  tts_voice?: string;
  tts_speed?: number;
  /** Anthropic extended-thinking effort for new/edited chats. */
  thinking_effort?: string;
  /** External coding agent when the selected model is Claude Code / Codex / Cursor. */
  coding_agent?: string;
  /** Create the ducky on this island instead of the one that is open. */
  project_slug?: string;
  /** Create the ducky right after this chat, in that chat's folder. */
  after_conv_id?: string;
}

export interface AgentProfileEditorCatalogDto {
  packs: SkillPackDto[];
  default_disabled_packs: string[];
  default_disabled_tool_ids: string[];
  /** Derived: all packs minus default_disabled_packs (compat for older UI). */
  default_enabled_packs?: string[];
  default_enabled_subskills?: Record<string, string[]>;
  tools: McpPluginDto[];
  /** All globally available tool-group ids (compat). */
  default_tool_ids?: string[];
  /** True while UEFN Store plugins are still registering — tools list is partial. */
  plugins_loading?: boolean;
}

export interface ConversationSkillSelectionResultDto {
  ok: boolean;
  enabled_packs: string[];
  enabled_subskills: Record<string, string[]>;
  default_enabled_packs?: string[];
  default_enabled_subskills?: Record<string, string[]>;
  default_enabled_skills?: string[];
  enabled_skills?: string[];
}

export interface SkillInfoDto {
  text: string;
  primary_text: string;
  active_source: string;
  version: number;
  path: string;
  appdata_dir: string;
  skills_dir: string;
  skill_packs_dir?: string;
  appdata_exists: boolean;
  appdata_text: string;
  appdata_version: number;
  bundled_path: string;
  bundled_text: string;
  bundled_version: number;
  is_custom: boolean;
  files: SkillFileDto[];
  packs?: SkillPackDto[];
  primary_filename: string;
  catalog?: SkillCatalogEntryDto[];
  default_enabled_packs?: string[];
  default_enabled_subskills?: Record<string, string[]>;
  default_enabled_skills?: string[];
  error: string;
}

export interface SkillSaveResultDto {
  ok: boolean;
  path: string;
  version: number;
  filename?: string;
  logs: string[];
}

export interface SkillPackCreateResultDto {
  ok: boolean;
  path: string;
  pack_id: string;
}

export interface SkillPackDraftFileDto {
  id: string;
  label: string;
  description: string;
  markdown: string;
}

export interface SkillPackDraftDto {
  label: string;
  description: string;
  core_markdown: string;
  files: SkillPackDraftFileDto[];
}

export interface SkillPackDraftResultDto {
  ok: boolean;
  draft?: SkillPackDraftDto;
  error?: string;
}

export interface SubskillDraftFileDto {
  id: string;
  label: string;
  description: string;
  markdown: string;
}

export interface SubskillDraftResultDto {
  ok: boolean;
  draft?: SubskillDraftFileDto;
  error?: string;
}

export interface SkillDeleteResultDto {
  ok: boolean;
  filename: string;
  error?: string;
}
