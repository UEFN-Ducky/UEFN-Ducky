// Chat plans, plan templates and the project's memory entries.

export type PlanTodoStatus = "pending" | "in_progress" | "completed" | "cancelled";

export type PlanNodeKind = "step" | "subplan";

export interface PlanNode {
  assignee?: string;
  /** Shown only: the group a lead's unassigned step names ("Edit & Render group implements…"). */
  assignee_inferred?: string;
  id: string;
  content: string;
  status: PlanTodoStatus;
  /** step = leaf todo; subplan = section that may nest children + body_markdown */
  kind?: PlanNodeKind;
  /** Associated details for this node (especially subplans). */
  body_markdown?: string;
  children?: PlanNode[];
}

/** Flat compat mirror of outline nodes (legacy UI paths). */
export interface PlanTodo {
  id: string;
  content: string;
  status: PlanTodoStatus;
}

export interface ChatPlan {
  id: string;
  chat_id: string;
  kind?: "project" | "template";
  title: string;
  overview?: string;
  body_markdown?: string;
  nodes?: PlanNode[];
  todos: PlanTodo[];
  template_id?: string | null;
  created_at?: number;
  updated_at?: number;
  status?: string;
  /** Set when this chat has no plan of its own and shows its group's part of a team plan (read-only). */
  assigned_from?: {
    chat_id: string;
    node_id: string;
    plan_title: string;
    assignee: string;
  };
  /** A member's own plan: the team's main plan it is part of, and the step its group works on. */
  team_plan?: {
    chat_id: string;
    title: string;
    node_id?: string;
  };
}

export interface PlanProgress {
  total: number;
  completed: number;
  cancelled: number;
  in_progress: number;
  pending: number;
}

export interface PlanOutlineRow {
  n: string;
  id: string;
  content: string;
  status?: PlanTodoStatus | string;
}

/** Summary row from Settings → Plans → Project Plans. */
export interface PlanListItem {
  chat_id: string;
  plan_id: string;
  kind?: "project";
  title: string;
  overview?: string;
  progress: PlanProgress;
  updated_at: number;
  created_at?: number;
  status?: string;
  template_id?: string | null;
  nodes?: PlanNode[];
  project_root: string;
  project_name: string;
  chat_title?: string;
}

/** Summary row from Settings → Plans → Templates. */
export interface PlanTemplateListItem {
  template_id: string;
  plan_id: string;
  kind: "template";
  title: string;
  overview?: string;
  updated_at: number;
  created_at?: number;
  status?: string;
  nodes?: PlanNode[];
  node_count?: number;
}

/** One line of a project's memory index (never carries the body). */
export interface MemoryEntryMeta {
  name: string;
  description: string;
  author: string;
  updated: string;
  chars: number;
  /** Sub-entries when the topic split like a skill (name is "entry/sub"). */
  subs?: Array<{ name: string; description: string }>;
}

/** A pulled memory entry: meta plus its full markdown body. */
export interface MemoryEntry extends Omit<MemoryEntryMeta, "chars"> {
  content: string;
  path: string;
}
