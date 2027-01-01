// Workflows: the graph, its nodes and pins, custom code nodes, runs and templates.

export interface AutomationGraphNodeDto {
  width?: number;
  /** Its own title-bar (and wire) color: red, amber, green, blue or purple; none = by kind. */
  color?: string;
  /** Locked: it can't be moved, wired or changed until unlocked. */
  locked?: boolean;
  /** Its own icon (an emoji) picked in its details; none = the icon of its kind. */
  icon?: string;
  id: string;
  type: string;
  x: number;
  y: number;
  config: Record<string, unknown>;
  label?: string;
  description?: string;
}

export interface AutomationGraphEdgeDto {
  source: string;
  target: string;
  /** main | true | false | each | done (white wires) or data (a value from an output pin to an input pin). */
  kind: string;
  source_pin?: string;
  target_pin?: string;
}

/** What a pin carries; wires only join pins whose types fit (automations/pins.ts). */
export type PinType = "text" | "number" | "boolean" | "json" | "any" | "image" | "images" | "audio" | "video" | "mesh" | "svg" | "pdf" | "file";
export interface PinDto {
  id: string;
  label: string;
  type: PinType;
  required?: boolean;
  default?: unknown;
  description?: string;
}
/** A picked file as it travels on a wire. */
export interface FileRefDto {
  kind: string;
  path: string;
  name: string;
  /** Loopback link the editor shows it through (thumbnails, Last run). */
  url?: string;
  /** Made by a generator: which one, its task (Meshy edits reuse it) and its web copy. */
  provider?: string;
  backend?: string;
  task_id?: string;
  stage?: string;
  remote?: string;
}

/** One way an image / 3D node can run: a plugin tool, its cost, ready here or why not. */
export interface AutomationBackendSetupDto {
  /** install / enable the plugin (its Store page) or add the gateway's API key (Settings > LLMs). */
  kind: "install" | "enable" | "key";
  /** openPanelRoute route and item: settings.store + plugin slug, settings.llms + provider id. */
  route: string;
  item: string;
  /** The button's words ("Add your Google API key"). */
  label: string;
}

/** One plugin that makes a kind of media (video, music): its id is what the default setting saves. */
export interface MediaMakerDto {
  id: string;
  label: string;
  /** Its key is saved (or it needs none): it can run now. */
  ready: boolean;
}

export interface AutomationBackendDto {
  id: string;
  label: string;
  /** The installed plugin's own name for itself. */
  plugin: string;
  /** The plugin's id (what default_image_provider / default_mesh_provider save). */
  plugin_id?: string;
  credits: number;
  /** "~5 credits", "Your own API key" on an AI gateway, or the plugin's own words ("Ducky AI credit"). */
  cost?: string;
  available: boolean;
  /** Why it can't run here: install, turn on, or add the key. */
  reason?: string;
  /** Where to fix it: a panel route (+ item) for the details' button and its Show me. */
  setup?: AutomationBackendSetupDto;
  /** Controls declared by the direct image handler (its image models) or a plugin's image tool (size, quality). */
  config_fields?: AutomationFieldDto[];
  model?: string;
  /** An AI gateway billed to the person's own API key. */
  own_key?: boolean;
  /** Spends even at 0 credits (billed to an account), so it needs the Spend credits switch. */
  paid?: boolean;
  /** What runs when nothing is picked: the person's default maker, else the first set up. */
  default?: boolean;
}

export interface AutomationGraphGroupDto {
  id: string;
  name: string;
  /** Nodes directly in this box; a node sits in its innermost group only. */
  node_ids: string[];
  /** The group this box sits inside (nested groups). */
  parent_id?: string;
  /** Box colour: red, amber, green, blue or purple; none is the plain box. */
  color?: string;
  /** Locked: the box and everything in it can't be moved or changed until unlocked. */
  locked?: boolean;
  /** Its own icon (an emoji) for the title and details; none = a box. */
  icon?: string;
}

export interface AutomationGraphDto {
  groups?: AutomationGraphGroupDto[];
  nodes: AutomationGraphNodeDto[];
  edges: AutomationGraphEdgeDto[];
}

export interface AutomationRunStepDto {
  ok?: boolean;
  id?: string;
  type?: string;
  label?: string;
  error?: string;
  result?: unknown;
  branch?: boolean;
  /** Run workflow nodes: the steps of the workflow it ran. */
  substeps?: AutomationRunStepDto[];
  /** Run workflow nodes: it has Return nodes and none was reached, so this path ended. */
  stop?: boolean;
  /** The input values it ran with (long text cut, files as file refs). */
  inputs?: Record<string, unknown>;
  /** Custom code steps: what ducky.log wrote (the last 16 KB). */
  log?: string;
  /** Custom code steps that threw: where in the code, and why. */
  code_error?: CodeErrorDto;
}

/** Custom code nodes (type "code.js"): a problem the check found, 1-based line and column. */
export interface CodeProblemDto {
  line: number;
  col: number;
  message: string;
  severity: "error" | "warning";
}

/** Where a custom code step failed (its line in the node's code). */
export interface CodeErrorDto {
  line?: number;
  col?: number;
  message: string;
}

/** The pins a custom code node declares (kept from its last good check). */
export interface CodePinsDto {
  exec: boolean;
  inputs: PinDto[];
  outputs: PinDto[];
}

/** The MCP tools and built-in node types a custom code node may call. */
export interface CodeUsesDto {
  tools: string[];
  builtins: string[];
}

/** check_workflow_node_code: the code's declaration parsed, and what is wrong with it. */
export interface CodeCheckDto {
  ok: boolean;
  error?: string;
  problems: CodeProblemDto[];
  node?: Record<string, unknown> | null;
  pins: CodePinsDto;
  settings_spec: AutomationFieldDto[];
  uses: CodeUsesDto;
  code_sha: string;
}

/** A custom code node made from a built-in: which one, and its settings when it was converted. */
export interface CodeBasedOnDto {
  type: string;
  config: Record<string, unknown>;
  code_sha?: string;
}

/** get_workflow_node_code: the JavaScript a node runs (a built-in's is generated from its settings). */
export interface WorkflowNodeCodeDto {
  ok?: boolean;
  error?: string;
  kind: "builtin" | "custom" | "flow";
  code: string;
  code_sha: string;
  based_on?: CodeBasedOnDto | null;
  /** The built-in's generated code it was made from, for Compare. */
  based_on_code?: string;
  pins: CodePinsDto;
  settings_spec: AutomationFieldDto[];
  uses: CodeUsesDto;
  problems: CodeProblemDto[];
  /** Whether Edit as custom code can turn it into a custom code node; `reason` says why not, or what changes. */
  convertible: boolean;
  reason: string;
  /** Its code may run unattended: a person ran it, saved it, or reviewed it. */
  approved: boolean;
  /** The inputs of its latest recorded run, for Test. */
  last_inputs?: Record<string, unknown>;
}

/** test_workflow_node: one run of a custom code node's (unsaved) code. */
export interface CodeTestResultDto {
  ok: boolean;
  outputs?: Record<string, unknown>;
  log?: string;
  tool_calls?: Array<{ name: string; args?: unknown; dry_run?: boolean }>;
  error?: CodeErrorDto | null;
  ms?: number;
  /** It did not run: an agent changed the saved code and nobody reviewed it yet. */
  needs_review?: boolean;
}

/** workflow_code_api: the `ducky` object's types and docs, for the code editor. */
export interface WorkflowCodeApiDto {
  ok?: boolean;
  error?: string;
  /** declare module "ducky" { ... } */
  dts: string;
  manifest?: Array<{ name: string; ts: string; doc: string; async?: boolean }>;
  blank?: string;
  declaration_schema?: unknown;
  examples?: unknown;
  tools_dts?: string;
}

export interface AutomationRunDto {
  /** Unique execution id, separate from the workflow id. */
  run?: string;
  ok?: boolean;
  error?: string;
  id?: string;
  steps?: AutomationRunStepDto[];
  conv_id?: string;
  started?: number;
  ended?: number;
  trigger_id?: string;
  /** The run picker's name for it (a run_title field or return), e.g. "Grey Wolf". */
  title?: string;
  /** A Run workflow step's run: the run that called it. */
  parent?: { workflow: string; run: string };
  /** Values its Return nodes handed back. */
  outputs?: Record<string, unknown>;
  /** Each node's output pin values from this run (long text cut, files as file refs). */
  node_outputs?: Record<string, Record<string, unknown>>;
}

/** Who owns a workflow: Local (this PC only) or a shared space (synced to everyone in it). */
export interface WorkflowOwnerDto {
  id: string;
  kind: "local" | "shared";
  label: string;
  state?: string;
  readOnly?: boolean;
  /** Why it is read-only here (no permission, waiting for the space's data, …). */
  reason?: string;
  /** How a shared owner is named (the provider's word for it), and what its paused line says. */
  kindLabel?: string;
  pausedLabel?: string;
  sync?: {
    state?: string;
    error?: string;
    syncedAt?: number | null;
    pending?: number;
    members?: number;
  };
  /** The space's web page id (shared folders), for "Open on the web". */
  slug?: string;
  /** The owner's kept folders, empty ones too (a space's sync to everyone in it); the list adds the folders its rows are filed in. */
  folders?: string[];
  /** State `reset`: what this PC keeps of the space (plugin names, then "Workflows"), all of
   * which Upload my copy / Clear my copy act on. */
  resetContents?: string[];
}

/** A folder with everything in it, as one value (export_workflow_folder). Paths are
 *  relative to ``root``; a workflow's ``key`` is the id it had, which Run workflow
 *  steps inside the bundle use to name it. */
export interface WorkflowBundleDto {
  version: number;
  root: string;
  folders: string[];
  workflows: { key: string; name: string; description?: string; enabled?: boolean; folder: string; graph: AutomationGraphDto }[];
}

/** What copying, moving or importing a folder made. ``outside``: workflows its Run
 *  workflow steps call that were not part of it. */
export interface WorkflowFolderCopyDto {
  ok?: boolean;
  error?: string;
  folder?: string;
  owner?: string;
  moved?: number;
  outside?: string[];
  workflows?: { key: string; id: string; name: string }[];
}

export interface WorkflowOwnersDto {
  ok?: boolean;
  error?: string;
  owners?: WorkflowOwnerDto[];
  signedIn?: boolean;
  spacesEnabled?: boolean;
  /** How shared owners are named (the provider's word for it); "space" when unset. */
  kindLabel?: string;
  /** Workflows made while signed out on this PC, offered to the signed-in account. */
  localImport?: number;
}

/** What starts a workflow, for the list badge. */
export interface WorkflowTriggerDto {
  kind: "schedule" | "event" | "function" | "chat" | "manual";
  label: string;
}

export interface AutomationDto {
  id: string;
  name: string;
  enabled: boolean;
  description?: string;
  /** Folder path inside its owner ("Play tests/Tycoon"); "" = top level. */
  folder?: string;
  graph: AutomationGraphDto;
  runs?: AutomationRunDto[];
  updated?: number;
  last_run?: number;
  owner?: WorkflowOwnerDto;
  /** Shared workflows: this PC runs its schedule and triggers. */
  run_here?: boolean;
}

export interface AutomationSummaryDto {
  id: string;
  name: string;
  description?: string;
  enabled: boolean;
  updated?: number;
  last_run?: number;
  node_count?: number;
  owner?: WorkflowOwnerDto;
  run_here?: boolean;
  trigger?: WorkflowTriggerDto;
  folder?: string;
  /** Reusable workflows: what a Run workflow node passes in and gets back. */
  signature?: WorkflowSignatureDto | null;
}

export interface WorkflowSignatureDto {
  inputs: { name: string; default?: string; type?: PinType }[];
  outputs: string[];
  /** Pin types of the return values, when set. */
  output_types?: Record<string, PinType>;
}

export interface AutomationFieldDto {
  id: string;
  label?: string;
  type?: string;
  provider?: string;
  options?: Array<{ id: string; label?: string }>;
  /** file / files fields: what can be picked (image, audio, video, mesh, pdf, svg, any). */
  accept?: string;
  /** Custom code settings: the value used while none is set. */
  default?: unknown;
  /** backend fields: whose backends it picks from (a plugin's picture step lists Text to Image's). */
  node_type?: string;
}

export interface AutomationTemplateDto {
  id: string;
  name: string;
  label?: string;
  description?: string;
  icon?: string;
  kind?: string;
  plugin_id?: string;
  requires_plugins?: string[];
  missing_plugins?: string[];
  ready?: boolean;
  /** Its shelf in the picker: Images, 3D, Characters, Text & AI, Documents, Play tests, UEFN, Yours… */
  category?: string;
  /** "bundle": a folder template, several workflows in nested folders (``bundle``); its ``graph`` is empty. */
  shape?: "workflow" | "bundle";
  workflow_count?: number;
  folder_count?: number;
  /** A folder template's root folder name. */
  root?: string;
  bundle?: WorkflowBundleDto;
  graph: AutomationGraphDto;
}

/** What New workflow made from a template (use_workflow_template): one workflow, or a
 *  folder template's tree (``main`` is its first top-level workflow). */
export interface WorkflowTemplateUseDto extends WorkflowFolderCopyDto {
  shape?: "workflow" | "bundle";
  template?: string;
  main?: string;
  workflow?: AutomationDto;
}

export interface AutomationNodeDto {
  icon?: string;
  type: string;
  label: string;
  group: string;
  role?: string;
  description?: string;
  plugin_id?: string;
  config_fields?: AutomationFieldDto[];
  /** false: a data node (no white pins), run when one of its values is needed. */
  exec?: boolean;
  inputs?: PinDto[];
  outputs?: PinDto[];
  /** Image / 3D nodes: the backends its details offer. */
  backends?: AutomationBackendDto[];
  /** Spends credits on a plugin (needs its Spend credits switch on). */
  paid?: boolean;
}
