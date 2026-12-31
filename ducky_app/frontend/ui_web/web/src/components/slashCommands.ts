import { FEEDBACK_QUESTION, feedbackPrompt, runAskUser, type FeedbackKind } from "../ask-user";
import { getApi } from "../hooks/usePanelApi";
import { requestOpenPlanTab } from "../navigation/openPlanTab";
import { requestPendingCard } from "../navigation/pendingCard";
import { canSnip } from "./snipCapture";
import type { AgentMode } from "../types/panel";

/** What the composer knows about itself — decides which commands are offered. */
export interface SlashCommandScope {
  codingAgent: string;
  isGroup: boolean;
}

export interface SlashCommandContext {
  chatId: string;
  /** Everything typed after the command name, trimmed. */
  argument: string;
  setAgentMode: (mode: AgentMode) => void;
  openModelPicker: () => void;
  captureSnip: () => void;
  showHelp: () => void;
  /** Send *text* to this chat's ducky as if typed (the composer keeps its draft). */
  send: (text: string) => void;
  /** Transient status line under the composer. */
  report: (message: string) => void;
}

export interface SlashCommand {
  /** Command name without the leading slash. */
  name: string;
  /** Argument hint shown next to the name, e.g. "<goal>". */
  args?: string;
  description: string;
  /** Extra terms the filter matches on, so "/objective" still finds /goal. */
  keywords?: string[];
  /** Refuse to run with an empty argument, and keep the menu hint visible. */
  requiresArgument?: boolean;
  /** Omitted means the command is offered for every agent and chat kind. */
  isAvailable?: (scope: SlashCommandScope) => boolean;
  run: (ctx: SlashCommandContext) => void | Promise<void>;
}

/** Modes and the model picker live in the solo-chat toolbar only. */
const soloChatOnly = (scope: SlashCommandScope) => !scope.isGroup;

function modeCommand(mode: AgentMode, description: string): SlashCommand {
  return {
    name: mode,
    description,
    keywords: ["mode"],
    isAvailable: soloChatOnly,
    run: ({ setAgentMode, report }) => {
      setAgentMode(mode);
      report(`Mode set to ${mode}.`);
    },
  };
}

async function createTask(
  ctx: SlashCommandContext,
  title: string,
  goal: string,
): Promise<void> {
  const api = getApi();
  if (!api?.create_task) {
    ctx.report("Tasks are unavailable — the panel API did not expose create_task.");
    return;
  }
  try {
    const task = await api.create_task(title, goal, [ctx.chatId]);
    const created = String(task?.title || title);
    ctx.report(`Task created: ${created}`);
  } catch (err) {
    ctx.report(`Could not create the task: ${String(err)}`);
  }
}

/** First sentence or first 60 characters — a task title, not a paragraph. */
function titleFromGoal(goal: string): string {
  const firstLine = goal.split("\n")[0].trim();
  if (firstLine.length <= 60) return firstLine;
  return `${firstLine.slice(0, 57).trimEnd()}…`;
}

/**
 * What `/swarm <goal>` sends: the ducky swarms this chat's plan, one member per sub plan, after
 * the schedule review a lead would do by hand (Dec 13 2026: one did, on a 227-step plan, and
 * went from 8 to 19 seats starting at once and from a 24-step to an 8-step longest chain).
 * The backend's preview carries the review (`schedule`); this says what to do with it.
 */
export function swarmPrompt(goal: string): string {
  return (
    "Start a swarm on this chat's plan: call ducky_swarm_create with from_plan=true, so each sub plan " +
    "gets one member and is assigned to it. No plan with sub plans yet: create it first (one sub plan " +
    "per member, each with its Files), then swarm it. Organize the plan for the least waiting before you " +
    "build: keep every task; one owner per file, sub plans split by file ownership and interface (a first " +
    '"Split:" step publishes what the others build against, a "Hand-off:" step in the owner\'s section ' +
    "connects it); give independent work a way to start at once and keep the longest chain of `after` " +
    "short; every test run in one last phase whose `after` names every build section, on one revision; " +
    "shipping stays with me. Then read the preview's `schedule`: fix its problems and warnings in the " +
    "plan, preview again, tell me how many seats start at once and how long the longest chain is, and " +
    `only then confirm. Goal: ${goal}`
  );
}

type SwarmSuggestApi = { swarm_suggest?: (chatId: string, projectRoot: string | null) => Promise<{ suggestion?: unknown } | null> };

/** `/swarm` alone opens the plan's swarm card; `/swarm <goal>` asks the ducky to start one. */
async function runSwarm(ctx: SlashCommandContext): Promise<void> {
  if (ctx.argument) {
    ctx.send(swarmPrompt(ctx.argument));
    ctx.report("Asked the ducky to start a swarm on this chat's plan.");
    return;
  }
  const suggest = (getApi() as unknown as SwarmSuggestApi | null)?.swarm_suggest;
  const res = suggest ? await suggest(ctx.chatId, null).catch(() => null) : null;
  if (!res?.suggestion) {
    ctx.report("No plan to swarm here: it needs 2+ unassigned sub plans with separate Files. Type /swarm <goal> to have the ducky plan and start one.");
    return;
  }
  requestOpenPlanTab({ chatId: ctx.chatId, swarm: true });
  ctx.report("Swarm card opened on this chat's plan.");
}

/**
 * `/suggest` and `/bug`: the feedback card opens at once with what was typed, and the ducky
 * writes it up (its version replaces the card). With nothing typed the card opens empty.
 */
async function openFeedback(ctx: SlashCommandContext, kind: FeedbackKind): Promise<void> {
  const draft = { kind, title: "", message: ctx.argument };
  const writing = Boolean(ctx.argument);
  const card = runAskUser(
    [{ id: FEEDBACK_QUESTION, prompt: "Feedback for the UEFN Ducky team", feedback: { ...draft, own: true, writing } }],
    "",
    ctx.chatId,
  );
  requestPendingCard(ctx.chatId);
  if (writing) ctx.send(feedbackPrompt(draft));
  const done = await card;
  if ("ok" in done && done.answers[FEEDBACK_QUESTION]?.selected.includes("sent")) {
    ctx.report("Sent to the UEFN Ducky team. Thank you!");
  }
}

export const SLASH_COMMANDS: SlashCommand[] = [
  modeCommand("agent", "Let the ducky edit files and run tools."),
  modeCommand("plan", "Have the ducky draft a plan before touching code."),
  modeCommand("ask", "Read-only answers — no edits, no tools."),
  {
    name: "goal",
    args: "<goal>",
    description: "Track an objective for this chat as a task.",
    keywords: ["objective", "task"],
    requiresArgument: true,
    run: (ctx) => createTask(ctx, titleFromGoal(ctx.argument), ctx.argument),
  },
  {
    name: "task",
    args: "<title>",
    description: "Create a task linked to this chat.",
    keywords: ["todo"],
    requiresArgument: true,
    run: (ctx) => createTask(ctx, ctx.argument, ""),
  },
  {
    name: "swarm",
    args: "[goal]",
    description: "Open the swarm card for this chat's plan, or start a swarm on it with a goal.",
    keywords: ["team", "agents"],
    isAvailable: soloChatOnly,
    run: runSwarm,
  },
  {
    name: "model",
    description: "Pick the model this chat runs on.",
    keywords: ["llm", "agent"],
    isAvailable: soloChatOnly,
    run: ({ openModelPicker }) => openModelPicker(),
  },
  {
    name: "snip",
    description: "Capture a region of the screen into the composer.",
    keywords: ["screenshot", "capture"],
    isAvailable: () => canSnip(),
    run: ({ captureSnip }) => captureSnip(),
  },
  {
    name: "suggest",
    args: "[your idea]",
    description: "Send the UEFN Ducky team an idea. Your ducky writes it, you check and send it.",
    keywords: ["feedback", "idea", "feature", "request"],
    run: (ctx) => openFeedback(ctx, "idea"),
  },
  {
    name: "bug",
    args: "[what goes wrong]",
    description: "Report a problem with Ducky. Your ducky writes it, you check and send it.",
    keywords: ["feedback", "report", "problem", "issue"],
    run: (ctx) => openFeedback(ctx, "bug"),
  },
  {
    name: "help",
    description: "List every command available here.",
    keywords: ["commands"],
    run: ({ showHelp }) => showHelp(),
  },
];

export function commandsForScope(scope: SlashCommandScope): SlashCommand[] {
  return SLASH_COMMANDS.filter((cmd) => cmd.isAvailable?.(scope) ?? true);
}

export interface ComposerPlaceholderInput {
  liveVoiceMuted: boolean;
  isGroup: boolean;
  groupEmpty: boolean;
  agentRunning: boolean;
  noModelsAvailable: boolean;
  modelLabel: string;
  /** Default on. Off drops the @ hint; `/` commands stay discoverable. */
  mentionsEnabled?: boolean;
}

function commandHint(mentionsEnabled?: boolean): string {
  if (mentionsEnabled === false) return " · / commands";
  return " · @ duckies · / commands";
}

/** A few words: what to type, plus `@` and `/` so mentions and the command palette are discoverable. */
export function composerPlaceholder(p: ComposerPlaceholderInput): string {
  if (p.liveVoiceMuted) return "Muted — type to chat";
  if (p.isGroup) {
    if (p.groupEmpty) return "Invite a ducky above to start";
    if (p.agentRunning) return "Add a follow-up…";
    return `Message the group${commandHint(p.mentionsEnabled)}`;
  }
  if (p.noModelsAvailable) return "No models — open Settings → LLMs below";
  if (p.agentRunning) return "Add a follow-up…";
  return `Ask ${p.modelLabel}${commandHint(p.mentionsEnabled)}`;
}

/**
 * The command name being typed, or null when the composer is not in that state.
 * Only a leading slash counts, and only until the first space — once the user
 * starts on the argument the menu gets out of the way.
 */
export function readSlashQuery(text: string): string | null {
  const match = /^\/([a-z0-9_-]*)$/i.exec(text);
  return match ? match[1] : null;
}

export function filterCommands(commands: SlashCommand[], query: string): SlashCommand[] {
  const q = query.trim().toLowerCase();
  if (!q) return commands;
  const matches = commands.filter(
    (cmd) =>
      cmd.name.startsWith(q) ||
      cmd.keywords?.some((kw) => kw.toLowerCase().startsWith(q)),
  );
  // Prefix hits on the name itself rank above keyword-only hits.
  return matches.sort((a, b) => {
    const an = a.name.startsWith(q) ? 0 : 1;
    const bn = b.name.startsWith(q) ? 0 : 1;
    return an - bn || a.name.localeCompare(b.name);
  });
}

/** A fully typed command line, ready to run instead of being sent to the ducky. */
export function matchSlashCommand(
  text: string,
  commands: SlashCommand[],
): { command: SlashCommand; argument: string } | null {
  const match = /^\/([a-z0-9_-]+)(?:[ \t]+([\s\S]*))?$/i.exec(text.trim());
  if (!match) return null;
  const name = match[1].toLowerCase();
  const command = commands.find((cmd) => cmd.name === name);
  if (!command) return null;
  return { command, argument: (match[2] ?? "").trim() };
}
