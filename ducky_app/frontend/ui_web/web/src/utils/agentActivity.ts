import type { AgentEvent, ChatMessage } from "../types/panel";
import { stripMcpServerPrefix, unwrapCodingAgentTool } from "./unwrapCodingAgentTool";
import { webCallText } from "./webLookup";

export interface ActivityLine {
  id: string;
  text: string;
  status: "pending" | "success" | "error" | "streaming" | "thinking";
}

export function turnStartIndex(messages: ChatMessage[]): number {
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role === "user") return i + 1;
  }
  return 0;
}

export function splitTurnMessages(messages: ChatMessage[], inFlight: boolean) {
  if (!inFlight) {
    return { committed: messages, turnMessages: [] as ChatMessage[] };
  }
  const start = turnStartIndex(messages);
  return {
    committed: messages.slice(0, start),
    turnMessages: messages.slice(start),
  };
}

const TOOL_ACTIVITY_LABELS: Record<string, string> = {
  workspace_read_file: "Read file",
  workspace_read_files: "Read files",
  workspace_file_outline: "File outline",
  view_image: "Look at picture",
  workspace_tree: "Folder tree",
  workspace_search: "Search File Content",
  workspace_find: "Find files",
  workspace_edit_file: "Edit file",
  workspace_multi_edit: "Edit file",
  workspace_replace_lines: "Edit file",
  workspace_move_file: "Move file",
  workspace_delete_file: "Delete file",
  workspace_git: "Git",
  workspace_write_file: "Write file",
  workspace_list_verse_errors: "Verse errors",
  workspace_list_dir: "List Directories",
  workspace_compile_verse: "Compile Verse Workspace",
  create_verse_device: "Create Verse Device",
  list_verse_devices: "List Verse Devices",
  ducky_get_local_project: "Reading local project",
  project_memory_list: "Listing project memory",
  project_memory_get: "Pulling project memory",
  project_memory_save: "Saving project memory",
  project_memory_append: "Updating project memory",
  project_memory_delete: "Deleting memory entry",
  ducky_memory_overview: "Surveying ducky memories",
  ping: "Checking UEFN listener",
  inspect_verse_device: "Inspecting Verse device",
  get_all_actors: "Query Actors",
  find_devices: "Finding devices",
  search_assets: "Search Asset Registry",
  execute_python: "Editor Python Script",
  save_current_level: "Save Level",
  take_high_res_screenshot: "Capture Screenshot",
  create_landscape: "Generate Landscape",
  sculpt_landscape: "Sculpt Terrain",
  get_ground_z: "Raycast Ground Height",
  set_viewport_camera: "Move Editor Camera",
  spawn_actor: "Spawn Actor in Level",
  get_level_bounds: "Level Bounds",
  Skill: "Agent Knowledge Retrieval",
  read: "Read file",
  read_file: "Read file",
  view_file: "Read file",
  view_file_outline: "File outline",
  view_code_item: "Read symbol",
  edit: "Edit file",
  edit_file: "Edit file",
  write: "Write file",
  write_file: "Write file",
  Glob: "Glob Scan",
  Grep: "Search File Content",
  grep_search: "Search File Content",
  find_by_name: "Find files",
  list_dir: "List Directories",
  ls: "List Directories",
  grep: "Search File Content",
  glob: "Glob Scan",
  semSearch: "Semantic Search",
  shell: "Bash Shell",
  run_command: "Run command",
  ToolSearch: "Tool Registry Search",
  Bash: "Bash Shell",
  PowerShell: "PowerShell",
  file_change: "Editing files",
  web_search: "Searching the web",
  web_fetch: "Reading a page",
  web_video: "Watching a video",
  web_github: "Reading GitHub",
  Agent: "Quick helper",
  sandbox_copy_in: "Copy into container",
  sandbox_publish: "Open port",
  sandbox_debug: "Debug container",
  sandbox_image_search: "Search Docker Hub",
  sandbox_image_report: "Image report",
  sandbox_stack_watch: "Stack watch",
  sandbox_revisions: "Service revisions",
  sandbox_models: "Local AI models",
  sandbox_stack_job: "Stack job",
  sandbox_k8s_port: "Cluster port",
  sandbox_template: "Sandbox templates",
  sandbox_connections: "Sandbox connections",
  sandbox_image_save: "Save as image",
};

// While a step runs the status line says what it is doing to what: "Reading ChatPane.tsx".
const TOOL_RUNNING_VERBS: Record<string, string> = {
  workspace_read_file: "Reading",
  workspace_read_files: "Reading",
  read: "Reading",
  workspace_file_outline: "Skimming",
  view_image: "Looking at",
  workspace_tree: "Looking through",
  workspace_list_dir: "Looking through",
  ls: "Looking through",
  workspace_search: "Searching",
  workspace_find: "Finding files in",
  workspace_edit_file: "Editing",
  workspace_multi_edit: "Editing",
  workspace_replace_lines: "Editing",
  edit: "Editing",
  workspace_write_file: "Writing",
  write: "Writing",
  workspace_move_file: "Moving",
  workspace_delete_file: "Deleting",
  workspace_git: "Checking git in",
  sandbox_copy_in: "Copying",
};

// Tools whose target is no file: what they do, and the argument that names it ("Watching web").
const NAMED_TARGET_VERBS: Record<string, [verb: string, arg: string]> = {
  sandbox_publish: ["Opening a port of", "name"],
  sandbox_debug: ["Debugging", "name"],
  sandbox_image_report: ["Checking", "image"],
  sandbox_stack_watch: ["Watching", "name"],
  sandbox_revisions: ["Reading revisions of", "service"],
  sandbox_models: ["Working on model", "model"],
  sandbox_stack_job: ["Running a job in", "stack"],
  sandbox_k8s_port: ["Opening a cluster port of", "service"],
  sandbox_template: ["Starting from template", "name"],
  sandbox_image_save: ["Saving as an image:", "name"],
};

const SHORT_NAME_MAX = 36;

/** A path as just its file name (a status line never shows a long path), and a very long
 *  name with its middle cut out. */
export function shortPathName(path: string): string {
  const parts = path.trim().replace(/\\/g, "/").replace(/\/+$/, "").split("/");
  const name = parts[parts.length - 1] || path.trim();
  if (name.length <= SHORT_NAME_MAX) return name;
  const keep = Math.floor((SHORT_NAME_MAX - 1) / 2);
  return `${name.slice(0, keep)}…${name.slice(-keep)}`;
}

function shortText(text: string, max = 60): string {
  const t = text.trim().replace(/\s+/g, " ");
  return t.length > max ? `${t.slice(0, max - 1)}…` : t;
}

export function formatToolDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "0ms";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

/** Group feed: "Rigging Ducky · Inspecting Verse device". */
export function prefixSpeaker(author: ChatMessage["author"] | null | undefined, text: string): string {
  const name = author?.name?.trim();
  const t = (text || "").trim();
  if (!name || !t) return t;
  return `${name} · ${t}`;
}

export function humanToolLabel(toolName: string): string {
  const bare = stripMcpServerPrefix(toolName);
  return TOOL_ACTIVITY_LABELS[toolName] ?? TOOL_ACTIVITY_LABELS[bare] ?? bare.replace(/_/g, " ");
}

const WEB_LOOKUP_TOOLS = new Set(["web_search", "web_fetch", "web_video", "web_github"]);

/** Ducky's web tools: each gets its own card (results, pictures, frames). */
export function isWebLookupTool(name: string): boolean {
  return WEB_LOOKUP_TOOLS.has(name);
}

/** A search or a page read: these show as one quiet line for a whole round. */
export function isWebRoundTool(name: string): boolean {
  return name === "web_search" || name === "web_fetch";
}

/** A few words saying what a web tool looked at: the query, the page's site, the repo. */
export function webToolDetail(name: string, args: Record<string, unknown>): string {
  const text = (v: unknown) => (typeof v === "string" ? v.trim() : "");
  const site = (u: string) => {
    try {
      return new URL(u).host.replace(/^www\./, "");
    } catch {
      return "";
    }
  };
  if (name === "web_github") {
    const number = Number(args.number) > 0 ? `#${Number(args.number)}` : "";
    return [text(args.action), text(args.repo) || text(args.query), text(args.path), number]
      .filter(Boolean).join(" · ").slice(0, 90);
  }
  if (name === "web_video") {
    const count = (Array.isArray(args.frames) ? args.frames.length : 0) + (Number(args.overview) || 0);
    return [site(text(args.url)), count ? `${count} frames` : ""].filter(Boolean).join(" · ");
  }
  const action = args.action && typeof args.action === "object" && !Array.isArray(args.action)
    ? args.action as Record<string, unknown> : {};
  const queries = Array.isArray(action.queries) ? action.queries.filter((q) => typeof q === "string").join(" · ") : "";
  const query = text(args.query) || text(action.query) || queries;
  return (query ? `"${query}"` : site(text(args.url) || text(action.url))).slice(0, 90);
}

export function webToolLabel(name: string, args: Record<string, unknown>, running: boolean): string {
  const action = args.action;
  const type = action && typeof action === "object" && !Array.isArray(action)
    ? (action as Record<string, unknown>).type : undefined;
  if (type === "open_page" || name === "web_fetch") return running ? "Opening page" : "Open page";
  if (type === "find_in_page") return running ? "Finding in page" : "Find in page";
  if (name === "web_video") {
    const looking = Array.isArray(args.frames) || Number(args.overview) > 0;
    if (looking) return running ? "Looking at video frames" : "Video frames";
    return running ? "Watching a video" : "Watch video";
  }
  if (name === "web_github") return running ? "Reading GitHub" : "GitHub";
  if (type === "search") return running ? "Searching the web" : "Search web";
  // Legacy native events lack the action, even for open/find operations.
  return "Web lookup";
}

// What a shell command is doing, in a few words: the status line never shows the raw
// command (`"C:\Windows\...\powershell.exe" -Command ...`); the tool card still has it.
const SHELL_ACTIVITY: Array<[RegExp, string]> = [
  [/\b(pytest|vitest|jest|mocha|cargo\s+test|go\s+test|(npm|pnpm|yarn)\s+(run\s+)?test|unittest|playwright\s+test)\b/i, "Running tests"],
  [/\bgit\s+(commit|merge|rebase|cherry-pick)\b/i, "Committing"],
  [/\bgit\s+push\b/i, "Pushing"],
  [/\bgit\s+(pull|fetch|clone)\b/i, "Fetching from git"],
  [/\bgit\s+\w/i, "Checking git"],
  [/\b(rg|grep|findstr|select-string|ag)\b/i, "Searching files"],
  [/\b(npm|pnpm|yarn|pip|uv|cargo)\s+(install|add|ci|sync)\b/i, "Installing packages"],
  [/\b(tsc|vite\s+build|cargo\s+(build|check)|(npm|pnpm|yarn)\s+(run\s+)?build|msbuild|dotnet\s+build|make|cmake|pyinstaller)\b/i, "Building"],
  [/\b(eslint|ruff|mypy|prettier|clippy|lint)\b/i, "Checking code"],
  [/\b(get-content|gc|cat|type|head|tail|less|more|awk)\b|\bsed\s+-n\b/i, "Reading files"],
  [/\b(get-childitem|gci|ls|dir|tree|find)\b/i, "Listing files"],
  [/\b(curl|wget|invoke-webrequest|invoke-restmethod|iwr|irm)\b/i, "Fetching from the web"],
  [/\b(sqlite3|psql|mysql)\b/i, "Querying a database"],
  [/\b(python|py|node|deno|bun)\b/i, "Running a script"],
];

const SHELL_WRAPPER_RX = /^\s*"?[^"\s]*(powershell|pwsh|bash|cmd|sh)(\.exe)?"?\s+(-NoProfile\s+)?(-Command|-c|-lc|\/c)\s+/i;

export function shellActivityText(command: string, description?: unknown): string {
  const said = typeof description === "string" ? description.trim() : "";
  if (said) return said.length > 80 ? `${said.slice(0, 77)}…` : said;
  // Look past the wrapper (`powershell.exe -Command "..."`, `bash -lc '...'`) at what it runs.
  const inner = command.replace(SHELL_WRAPPER_RX, "");
  for (const [rx, label] of SHELL_ACTIVITY) {
    if (rx.test(inner)) return label;
  }
  return "Running a command";
}

function cleanStr(v: unknown): string {
  return typeof v === "string" ? v.trim() : "";
}

function posInt(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v) && v > 0) return Math.floor(v);
  if (typeof v === "string" && /^\s*\d+\s*$/.test(v)) {
    const n = Number(v.trim());
    return Number.isFinite(n) && n > 0 ? Math.floor(n) : null;
  }
  return null;
}

function pickToolPath(args: Record<string, unknown>): string {
  return (
    cleanStr(args.relative_path) ||
    cleanStr(args.file_path) ||
    cleanStr(args.path) ||
    cleanStr(args.Path) ||
    cleanStr(args.AbsolutePath) ||
    cleanStr(args.absolute_path) ||
    cleanStr(args.TargetFile) ||
    cleanStr(args.target_file) ||
    cleanStr(args.file) ||
    cleanStr(args.dir_path) ||
    cleanStr(args.DirectoryPath) ||
    cleanStr(args.SearchPath) ||
    cleanStr(args.search_path) ||
    cleanStr(args.SearchDirectory) ||
    cleanStr(args.directory) ||
    cleanStr(args.repo_path)
  );
}

/** Format `#Lstart-end` / `#Lstart` from start_line/end_line, StartLine/EndLine, or offset/limit. */
export function formatLineRange(args: Record<string, unknown>): string {
  const start = posInt(args.start_line ?? args.StartLine ?? args.line_start);
  const end = posInt(args.end_line ?? args.EndLine ?? args.line_end);
  if (start !== null && end !== null) {
    return end > start ? `#L${start}-${end}` : `#L${start}`;
  }
  if (start !== null) return `#L${start}`;
  if (end !== null) return `#L1-${end}`;

  const offset = posInt(args.offset);
  const limit = posInt(args.limit);
  if (offset !== null && limit !== null) {
    return limit > 1 ? `#L${offset}-${offset + limit - 1}` : `#L${offset}`;
  }
  if (offset !== null) return `#L${offset}`;
  if (limit !== null) return `#L1-${limit}`;
  return "";
}

const FILE_READ_TOOLS = new Set([
  "read",
  "read_file",
  "view_file",
  "view_file_outline",
  "view_code_item",
  "workspace_read_file",
  "workspace_file_outline",
  "workspace_open_verse_file",
  "code_open_file",
  "ducky_plugin_read_file",
]);

const MULTI_READ_TOOLS = new Set(["workspace_read_files", "read_files"]);

const SEARCH_DETAIL_TOOLS = new Set([
  "workspace_search",
  "grep",
  "grep_search",
  "ripgrep",
  "semsearch",
  "search_verse_digest",
  "search_assets",
  "search_unreal_api",
  "ducky_find",
  "skill_search",
  "find_workflows",
  "toolsearch",
]);

const FIND_LIST_TOOLS = new Set([
  "glob",
  "find_by_name",
  "workspace_find",
  "workspace_list_dir",
  "workspace_tree",
  "list_dir",
  "ls",
  "list_assets",
]);

const SHELL_DETAIL_TOOLS = new Set([
  "bash",
  "powershell",
  "shell",
  "run_command",
  "run_terminal_cmd",
  "command_execution",
  "ducky_terminal_run",
  "sandbox_run",
  "sandbox_launch",
  "sandbox_debug",
  "sandbox_image_build",
  "sandbox_stack_up",
  "sandbox_container_create",
  "sandbox_service_action",
]);

const FILE_EDIT_TOOLS = new Set([
  "edit",
  "edit_file",
  "write",
  "write_file",
  "strreplace",
  "applypatch",
  "workspace_edit_file",
  "workspace_multi_edit",
  "workspace_replace_lines",
  "workspace_write_file",
  "workspace_move_file",
  "workspace_delete_file",
  "ducky_plugin_edit_file",
  "ducky_plugin_write_file",
  "ducky_plugin_delete_file",
]);

/** Edits whose file isn't there afterwards, or whose path is inside a plugin's own folder. */
const NO_FILE_TO_OPEN = new Set(["workspace_move_file", "workspace_delete_file", "ducky_plugin_edit_file", "ducky_plugin_write_file", "ducky_plugin_delete_file", "ducky_plugin_read_file"]);

export type ToolFile = { path: string; line?: number };

/** The files a tool row is about, for its Open button: what it read, looked at or wrote, and
 *  the line it began at. Empty for every other tool. */
export function toolFiles(name: string, args: Record<string, unknown>): ToolFile[] {
  const lower = stripMcpServerPrefix(name).toLowerCase();
  const one = (from: Record<string, unknown>): ToolFile | null => {
    const path = pickToolPath(from);
    const line = posInt(from.start_line ?? from.StartLine ?? from.line_start ?? from.offset);
    return path ? { path, ...(line && line > 1 ? { line } : {}) } : null;
  };
  if (MULTI_READ_TOOLS.has(lower)) {
    const list = Array.isArray(args.paths) ? args.paths : Array.isArray(args.files) ? args.files : [];
    return list
      .map((entry) => (typeof entry === "string" ? one({ path: entry }) : entry && typeof entry === "object" ? one(entry as Record<string, unknown>) : null))
      .filter((file): file is ToolFile => file !== null);
  }
  if (NO_FILE_TO_OPEN.has(lower) || !(lower === "view_image" || FILE_READ_TOOLS.has(lower) || FILE_EDIT_TOOLS.has(lower))) return [];
  const file = one(args);
  return file ? [file] : [];
}

/** Concise target detail shown inline on EVERY ToolExecutionCard row (running & finished):
 *  `Header.tsx #L1-450`, `"pattern" in src`, `git status`, `media.png`, etc. */
export function toolCardDetail(name: string, args: Record<string, unknown>): string {
  const bare = stripMcpServerPrefix(name);
  const lower = bare.toLowerCase();

  if (isWebLookupTool(bare)) {
    return webToolDetail(bare, args);
  }

  if (FILE_READ_TOOLS.has(lower)) {
    const p = pickToolPath(args);
    if (!p) return "";
    const range = formatLineRange(args);
    return range ? `${shortPathName(p)} ${range}` : shortPathName(p);
  }

  if (MULTI_READ_TOOLS.has(lower)) {
    const rawList = Array.isArray(args.paths) ? args.paths : Array.isArray(args.files) ? args.files : [];
    const items = rawList
      .map((entry) => {
        if (typeof entry === "string") return entry.trim();
        if (entry && typeof entry === "object" && !Array.isArray(entry)) {
          return pickToolPath(entry as Record<string, unknown>);
        }
        return "";
      })
      .filter(Boolean);
    if (items.length === 0) return "";
    const first = shortPathName(items[0]);
    return items.length > 1 ? `${first} +${items.length - 1} more` : first;
  }

  if (lower === "view_image") {
    const p = pickToolPath(args);
    return p ? shortPathName(p) : "";
  }

  if (SEARCH_DETAIL_TOOLS.has(lower)) {
    const q =
      cleanStr(args.pattern) ||
      cleanStr(args.query) ||
      cleanStr(args.Query) ||
      cleanStr(args.q) ||
      cleanStr(args.text) ||
      cleanStr(args.name);
    const inPath =
      cleanStr(args.path) ||
      cleanStr(args.relative_path) ||
      cleanStr(args.SearchPath) ||
      cleanStr(args.search_path) ||
      cleanStr(args.SearchDirectory) ||
      cleanStr(args.directory) ||
      cleanStr(args.glob);
    const scope = inPath && inPath !== "." ? shortPathName(inPath) : "";
    if (q && scope) return `"${shortText(q, 42)}" in ${scope}`;
    if (q) return `"${shortText(q, 60)}"`;
    return scope;
  }

  if (FIND_LIST_TOOLS.has(lower)) {
    const pat = cleanStr(args.pattern) || cleanStr(args.Pattern) || cleanStr(args.glob);
    const p =
      cleanStr(args.path) ||
      cleanStr(args.relative_path) ||
      cleanStr(args.dir_path) ||
      cleanStr(args.DirectoryPath) ||
      cleanStr(args.SearchDirectory);
    const dir = p && p !== "." ? shortPathName(p) : p === "." ? "." : "";
    if (pat && dir && dir !== ".") return `${shortText(pat, 36)} in ${dir}`;
    if (pat) return shortText(pat, 60);
    return dir;
  }

  if (SHELL_DETAIL_TOOLS.has(lower)) {
    const desc = cleanStr(args.description) || cleanStr(args.toolSummary) || cleanStr(args.title);
    if (desc) return shortText(desc, 64);
    const rawCmd =
      typeof args.command === "string"
        ? args.command.trim()
        : Array.isArray(args.command)
          ? args.command.map(String).join(" ").trim()
          : typeof args.cmd === "string"
            ? args.cmd.trim()
            : cleanStr(args.CommandLine);
    if (!rawCmd) return "";
    const inner = rawCmd.replace(SHELL_WRAPPER_RX, "").replace(/^["']|["']$/g, "").trim();
    return inner ? shortText(inner, 64) : shellActivityText(rawCmd, args.description);
  }

  if (lower === "workspace_git") {
    const sub = cleanStr(args.command);
    const gitArgs = Array.isArray(args.args) ? args.args.map(String).join(" ").trim() : "";
    const combined = [sub, gitArgs].filter(Boolean).join(" ");
    return combined ? shortText(combined, 60) : "";
  }

  if (lower === "skill_read_subskill" || lower === "uefn_skill" || lower === "skill") {
    const parts = [
      cleanStr(args.pack_id) || cleanStr(args.pack) || cleanStr(args.skill),
      cleanStr(args.subskill_id) || cleanStr(args.subskill),
      cleanStr(args.section),
    ].filter(Boolean);
    return parts.length ? shortText(parts.join(" / "), 64) : "";
  }

  if (
    lower === "ducky_create_plan" ||
    lower === "ducky_update_plan" ||
    lower === "ducky_plan_update_node" ||
    lower === "ducky_plan_add_node" ||
    lower === "ducky_get_plan"
  ) {
    const detail =
      cleanStr(args.title) ||
      cleanStr(args.section) ||
      cleanStr(args.node_id) ||
      cleanStr(args.content) ||
      cleanStr(args.status);
    return detail ? shortText(detail, 60) : "";
  }

  if (lower === "sandbox_worktree" || lower === "sandbox_clone" || lower === "sandbox_setup") {
    const target = cleanStr(args.name) || (cleanStr(args.repo_path) ? shortPathName(cleanStr(args.repo_path)) : "");
    const ref = cleanStr(args.branch) || cleanStr(args.commit);
    const combined = [target, ref].filter(Boolean).join(" @ ");
    return combined ? shortText(combined, 60) : "";
  }

  if (
    lower === "ducky_spawn_chat" ||
    lower === "ducky_send_chat_message" ||
    lower === "ducky_read_chat" ||
    lower === "ducky_group_create" ||
    lower === "ducky_agent_send" ||
    lower === "ducky_agent_inbox"
  ) {
    const label = cleanStr(args.title) || cleanStr(args.name) || cleanStr(args.ducky);
    if (label) return shortText(label, 60);
    const id = cleanStr(args.conv_id) || cleanStr(args.to);
    return id ? id.slice(0, 8) : "";
  }

  if (lower === "ducky_plugin_apply") {
    const rows: unknown[] = Array.isArray(args.changes) ? args.changes : [];
    const paths = [...new Set(rows.map((row) => cleanStr((row as Record<string, unknown> | null)?.path)).filter(Boolean))];
    if (!paths.length) return cleanStr(args.id);
    return paths.length > 1 ? `${shortPathName(paths[0])} +${paths.length - 1}` : shortPathName(paths[0]);
  }

  if (FILE_EDIT_TOOLS.has(lower)) {
    const p = pickToolPath(args);
    if (!p) return "";
    const range = formatLineRange(args);
    return range ? `${shortPathName(p)} ${range}` : shortPathName(p);
  }

  const fallbackPath = pickToolPath(args);
  if (fallbackPath) {
    const range = formatLineRange(args);
    return range ? `${shortPathName(fallbackPath)} ${range}` : shortPathName(fallbackPath);
  }
  const fallbackText =
    cleanStr(args.query) ||
    cleanStr(args.pattern) ||
    cleanStr(args.title) ||
    cleanStr(args.name) ||
    cleanStr(args.target) ||
    cleanStr(args.url);
  return fallbackText ? shortText(fallbackText, 60) : "";
}

function toolLineText(msg: ChatMessage, completed = false): string {
  if (msg.tool?.helper) return `Quick helper · ${shortText(msg.tool.helper.task)}`;
  const rawArgs = msg.tool?.arguments ?? {};
  const unwrapped = unwrapCodingAgentTool(
    msg.tool?.name ?? "",
    rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs)
      ? (rawArgs as Record<string, unknown>)
      : {},
  );
  const name = unwrapped.name;
  const args = unwrapped.arguments;
  if (name) {
    const web = isWebRoundTool(name) ? webCallText(name, args, !completed) : "";
    if (web) return web;
    const label = isWebLookupTool(name)
      ? webToolLabel(name, args, !completed) : humanToolLabel(name);
    const bare = stripMcpServerPrefix(name);
    const [namedVerb, namedArg] = NAMED_TARGET_VERBS[bare] ?? [];
    const named = namedArg ? cleanStr(args[namedArg]) : "";
    if (named) {
      const ends = completed || args.on === false;
      return ends ? `${label} · ${shortText(named)}` : `${namedVerb} ${shortText(named)}`;
    }
    const path = pickToolPath(args);
    if (path) {
      const verb = completed ? "" : TOOL_RUNNING_VERBS[bare];
      const range = formatLineRange(args);
      const target = range ? `${shortPathName(path)} ${range}` : shortPathName(path);
      return verb ? `${verb} ${target}` : `${label} · ${target}`;
    }
    const command = args.command ?? args.cmd ?? args.CommandLine;
    if (typeof command === "string" && command.trim()) {
      return shellActivityText(command, args.description ?? args.toolSummary);
    }
    if (Array.isArray(command) && command.length) {
      return shellActivityText(command.map(String).join(" "), args.description ?? args.toolSummary);
    }
    const query = args.pattern ?? args.query ?? args.Query ?? args.q;
    if (typeof query === "string" && query.trim()) {
      // Claude's own tool search picks tools by their code names: "select:mcp__uefn__web_search,…".
      const picked = /^\s*select:(.+)/is.exec(query)?.[1];
      const words = picked ? picked.split(",").map((tool) => stripMcpServerPrefix(tool.trim()).replace(/_+/g, " ")).join(", ") : query;
      return `${label} · ${shortText(words)}`;
    }
    return label;
  }
  const raw = msg.text?.trim();
  if (raw) return raw.replace(/^⚙\s*/, "");
  return "Running tool";
}

/** A tool row in a few words, as the live line says it: "Reading saves.py" while it runs,
 *  "Read file · saves.py" once done (a web lookup's result names what it found). */
export function toolRowText(intent: ChatMessage, result: ChatMessage | null, done = Boolean(result)): string {
  const found = done && isWebLookupTool(stripMcpServerPrefix(intent.tool?.name ?? "")) ? result?.tool : undefined;
  return toolLineText(found ? { ...intent, tool: found } : intent, done);
}

/** A coding agent's start-up line ("Claude Code initialized · claude-opus-5-5", sent again
 *  after each compaction) says nothing about the work: never the live line or a title. */
export function isStartupStatus(text: string): boolean {
  return /\binitiali[sz]ed\b/i.test(text);
}

const THINKING_SNIPPET_MAX = 140;
const THINKING_SNIPPET_SCAN_MAX = 800;

function thinkingSnippet(text: string): string {
  // This runs on every reasoning delta. Scan only the tail instead of repeatedly
  // normalizing an arbitrarily large accumulated thought process.
  const tail = text.length > THINKING_SNIPPET_SCAN_MAX ? text.slice(-THINKING_SNIPPET_SCAN_MAX) : text;
  const trimmed = tail.trim().replace(/\s+/g, " ");
  if (trimmed.length <= THINKING_SNIPPET_MAX) return trimmed;
  return `…${trimmed.slice(-(THINKING_SNIPPET_MAX - 1))}`;
}

export function buildActivityLines(
  turnMessages: ChatMessage[],
  streamBuffer: string,
  streamThinking = "",
): ActivityLine[] {
  const lines: ActivityLine[] = [];

  for (let i = 0; i < turnMessages.length; i++) {
    const msg = turnMessages[i];
    if (msg.role !== "tool") continue;

    const next = turnMessages[i + 1];
    const hasResult = next && (next.role === "success" || next.role === "error");
    lines.push({
      id: String(msg.id),
      text: prefixSpeaker(msg.author, toolRowText(msg, hasResult ? next : null)),
      status: hasResult ? (next.role === "success" ? "success" : "error") : "pending",
    });
    if (hasResult) i++;
  }

  const stream = streamBuffer.trim();
  if (stream) {
    lines.push({ id: "stream", text: stream, status: "streaming" });
  } else {
    const thinking = streamThinking.trim();
    if (thinking) {
      lines.push({ id: "thinking", text: thinkingSnippet(thinking), status: "thinking" });
    }
  }

  return lines;
}

export function activityPanelTitle(
  lines: ActivityLine[],
  isWaitingOnLinked: boolean,
  waitingCount: number,
  waitingTitle?: string,
  statusText?: string,
): string {
  if (isWaitingOnLinked) {
    return waitingCount === 1 && waitingTitle
      ? `Waiting for ${waitingTitle}`
      : `Waiting for ${waitingCount} linked chats`;
  }
  if (lines.length === 0) {
    const status = (statusText || "").trim();
    return status || "Thinking";
  }
  const pending = lines.find((line) => line.status === "pending");
  if (pending) return pending.text;
  // statusText is cleared by every content/tool event, so when set it is the newest thing
  // (e.g. "Writing workspace_write_file · 12.4 KB" while a big tool input streams).
  const status = (statusText || "").trim();
  if (status) return status;
  if (lines.some((line) => line.status === "thinking")) return "Thinking";
  if (lines.some((line) => line.status === "streaming")) return "Writing…";
  const last = lines[lines.length - 1];
  return last?.text ?? "Thought briefly";
}

/** What a live turn is doing, in a few words, from one of its events (undefined: no change). */
export function agentStepText(event: AgentEvent): string | undefined {
  if (event.type === "status") return isStartupStatus(event.text ?? "") ? undefined : event.text || "Working";
  if (event.type === "tool" && event.tool) {
    return buildActivityLines([{ id: 0, role: "tool", text: "", tool: { ...event.tool, status: "pending" } }], "", "")[0]?.text || "Working";
  }
  if (event.type === "thinking") return "Thinking";
  if (event.type === "text_delta") return "Writing response";
  if (event.type === "tool_done") return "Working";
  return undefined;
}
