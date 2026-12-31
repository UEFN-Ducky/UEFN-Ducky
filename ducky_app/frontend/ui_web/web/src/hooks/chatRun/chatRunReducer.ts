import type { AgentEvent, ChatMessage, MessageAttachmentDto, MessageAuthorDto } from "../../types/panel";
import { isStartupStatus } from "../../utils/agentActivity";
import { parseAutomatedPrompt } from "../../utils/automatedPrompt";
import { shortRows, shortTool } from "./shortRows";

/**
 * The one chat-run flow, as a pure state machine.
 *
 *          send()/resend()
 *   idle ─────────────────► sending ──sendAccepted(runId)──► running ──┐
 *    ▲                         │                               │       │ delta / thinking /
 *    │                stopOptimistic                           │◄──────┘ tool / toolResult
 *    │                         ▼                               │        (append, stay running)
 *    │                       idle                              │
 *    │                                          stop /         ▼
 *    │  agentEvent(agent_stopped | error) / reconcile(miss×2)  │
 *    └─────────────────────────────────────────────────────────┘
 *
 * Everything that used to be scattered across handleAgentEvent, appendUserMessage,
 * rewindAndAppendUser, the reconcile poll, and the stop handler lives here as
 * explicit transitions. The reducer is pure and owns ALL run + message-tail
 * state; the hook that wraps it only does I/O (fetch, subscribe, poll, cache)
 * and translates results back into actions.
 *
 * Message-tail semantics preserved from the old hook:
 *   • Optimistic rows minted here get transient string ids ("opt-N") so they
 *     never collide with the backend's numeric ids; a later `loaded` while idle
 *     replaces the whole tail with the canonical copy.
 *   • `reloadToken` is a command channel: whenever a transition needs the backend
 *     copy pulled, it bumps the token and the wrapping hook runs `load()`.
 */

export type RunStatus = "idle" | "sending" | "running";

/** Chat row for a write-pipeline guard event (lane denial, shadow flag, conflict). */
export function fileGuardRowText(event: AgentEvent): string {
  const kind = event.kind || "";
  const detail = (event.text || event.path || "").trim();
  if (kind === "conflict") return `⚠ Conflict: ${detail}`;
  if (kind === "shadow_violation") return `⚠ Out of lane (allowed in shadow mode): ${detail}`;
  if (kind === "lane_denied") return `⛔ Out of lane: ${detail}`;
  return `⛔ Write refused: ${detail}`;
}

export interface RunState {
  /** idle = no run; sending = dispatched, awaiting run_id; running = accepted / streaming. */
  status: RunStatus;
  /** Active backend run id, once send_message resolves. Null while sending/idle. */
  runId: string | null;
  /** Latched by a user stop: ignore all further events until the next send, or until a
   *  different run of this chat starts (see `stoppedRunId`). */
  stopped: boolean;
  /** The run the person stopped: a live event from another run (a team wake-up, a queued
   *  follow-up) starts showing again instead of being dropped by the latch. */
  stoppedRunId?: string | null;
  /** Mirror of the global useRunningAgents membership for this chat (isAgentRunning prop). */
  externalRunning: boolean;
  messages: ChatMessage[];
  /** Live answer text streaming in for the current turn. */
  stream: string;
  /** Live reasoning text streaming in for the current turn. */
  thinking: string;
  /** Wall-clock ms when the current live thinking segment started. */
  thinkingStartedAt: number | null;
  /** Frozen or gateway-provided duration (ms) of the current live thinking segment. */
  thinkingDurationMs: number | null;
  /** Last backend status line (e.g. "Starting Cursor…") for the activity footer. */
  statusText: string;
  /** Group feed: which member last wrote statusText. */
  statusAuthor: MessageAuthorDto | null;
  /** Persistent phase/focus title for the live turn (survives tool calls until replaced or turn ends). */
  focusText: string;
  atBottom: boolean;
  hasNewBelow: boolean;
  /** Bumped whenever a transition wants the wrapping hook to reload from backend. */
  reloadToken: number;
  /** Monotonic source of transient optimistic-row ids. */
  idSeq: number;
  /** The turn this pane watched has ended and nothing live came since: the next load is its
   *  saved copy and replaces the rows on screen, even while the app's running list still
   *  names the chat for a moment. Merged instead, that load kept only the live rows and
   *  dropped the saved reply; a chat that got no live text ("Done" with no answer until the
   *  tab was reopened) lost the whole turn. */
  settling?: boolean;
  /** The live turn's older rows were let go while the pane was hidden ("trim"): the next
   *  load puts the saved ones back above the rows kept (see joinTrimmed). */
  trimmed?: boolean;
}

/** Rows a hidden pane keeps of a running turn. */
export const TRIM_KEEP_ROWS = 80;

export type RunAction =
  | { type: "send"; text: string; attachments?: MessageAttachmentDto[] }
  | { type: "resend"; text: string; attachments?: MessageAttachmentDto[] }
  | { type: "continue" }
  | { type: "sendAccepted"; runId: string }
  | { type: "stopOptimistic" }
  | { type: "stop" }
  | { type: "invalidate" }
  | { type: "clearStream" }
  | { type: "agentEvent"; event: AgentEvent }
  | { type: "loaded"; rows: ChatMessage[] }
  /** An older page of saved rows, shown above what is already there. */
  /** `before`: the oldest saved row shown when the page was asked for. */
  | { type: "older"; rows: ChatMessage[]; before?: number }
  /** A hidden, idle pane lets go of its rows; showing it again loads them back. */
  | { type: "release" }
  /** A hidden pane with a turn running keeps only its newest rows. */
  | { type: "trim" }
  | { type: "externalRunning"; running: boolean }
  | { type: "reconcile"; running: boolean }
  | { type: "atBottom"; atBottom: boolean };

export const initialRunState: RunState = {
  status: "idle",
  runId: null,
  stopped: false,
  externalRunning: false,
  messages: [],
  stream: "",
  thinking: "",
  thinkingStartedAt: null,
  thinkingDurationMs: null,
  statusText: "",
  statusAuthor: null,
  focusText: "",
  atBottom: true,
  hasNewBelow: false,
  reloadToken: 0,
  idSeq: 0,
};

/** Content fingerprint used to recognise an optimistic row's canonical twin.
 *  Role + text + tool name + attachment count is enough to match the just-sent
 *  user message against the copy the backend persisted under a numeric id. */
function contentSig(m: ChatMessage): string {
  const attach = m.attachments?.length ?? 0;
  return `${m.role}\u0000${m.text ?? ""}\u0000${m.tool?.name ?? ""}\u0000${attach}`;
}

function squash(text: string | undefined): string {
  return (text ?? "").replace(/\s+/g, " ").trim();
}

/** The backend's saved copy of the user bubble this pane sent. Its text can differ from
 *  the typed one (whitespace, hints or capture paths added on save) and its attachment
 *  list can differ too, so an exact fingerprint missed it and a tab reopened mid-run
 *  showed the message twice. */
export function isUserTwin(saved: ChatMessage, sent: ChatMessage): boolean {
  if (contentSig(saved) === contentSig(sent)) return true;
  if (saved.role !== "user" || sent.role !== "user") return false;
  const a = squash(saved.text);
  const b = squash(sent.text);
  if (!a || !b) return a === b;
  if (a === b) return true;
  // The save adds hints or capture paths before or after the typed text; a short "ok" found
  // somewhere inside an earlier long prompt is a new message, not that prompt's copy (its
  // saved reply was hidden until the next reload).
  const [short, long] = a.length <= b.length ? [a, b] : [b, a];
  return long.startsWith(short) || long.endsWith(short) || (short.length >= long.length * 0.8 && long.includes(short));
}

function isOptimistic(m: ChatMessage): boolean {
  return String(m.id).startsWith("opt-");
}

/** Rows that are a tool call or its result. */
function toolRows(rows: readonly ChatMessage[]): number {
  let n = 0;
  for (const m of rows) if (m.tool && m.role !== "assistant" && m.role !== "user") n++;
  return n;
}

/** A tool call or result row's key: the same call saved and live share its tool id. */
function toolKey(m: ChatMessage): string {
  const id = m.tool?.id;
  if (!id || m.role === "assistant" || m.role === "user") return "";
  return `${m.role === "tool" ? "call" : "done"}:${id}`;
}

/** The live rows the saved rows already hold (same tool call, same id) drop out: a reload
 *  mid-turn saved the ask_user card and its answer, and the live copy showed it twice. */
function withoutSavedTools(saved: readonly ChatMessage[], live: ChatMessage[]): ChatMessage[] {
  const have = new Set(saved.map(toolKey).filter(Boolean));
  return have.size ? live.filter((m) => !have.has(toolKey(m))) : live;
}

/** The saved copy on screen already holds this tool call ("call") or its result ("done").
 *  A chat opened mid-turn loads that copy and also gets what the app held for it while it
 *  was hidden; when the copy lands first, the held rows would show a second time. */
function savedHas(messages: readonly ChatMessage[], kind: "call" | "done", toolId: string | undefined): boolean {
  if (!toolId) return false;
  const key = `${kind}:${toolId}`;
  return messages.some((m) => !isOptimistic(m) && toolKey(m) === key);
}

/** The saved copy up to the turn's last finished row: the reply still being written
 *  (a trailing checkpoint bubble) stays out, the live stream shows that. */
function withoutReplyInProgress(incoming: ChatMessage[], lastUser: number): ChatMessage[] {
  let end = incoming.length;
  while (end > lastUser + 1 && incoming[end - 1].role === "assistant" && (incoming[end - 1].incomplete || incoming[end - 1].checkpoint)) end--;
  return end === incoming.length ? incoming : incoming.slice(0, end);
}

/** While a run is live, keep the live (optimistic) tail on screen and take
 *  everything before it from the backend, in the backend's order.
 *
 *  The live tail is the trailing run of "opt-N" rows this pane built from send()
 *  and agent events. The backend's copy of the turn in flight (a coding agent's
 *  crash-safe checkpoint) lags behind that tail and is skipped; the next idle
 *  reload replaces everything with the canonical rows.
 *
 *  This used to prepend every backend row the pane didn't have. A tab that came
 *  back mid-run then showed the agent's newer output ABOVE the user's message,
 *  and each reload stacked another copy of the checkpoint, whose row ids shift as
 *  it grows.
 *
 *  One case takes the saved copy of the turn instead: it has more tool rows than the
 *  pane does. The app sends a chat that is not on screen (another tab in front, the
 *  window covered or minimized) one status line a second and none of its tool rows
 *  (agent_host/batching.py), so the live tail has holes that only the saved copy can
 *  fill. Nov 12 2026: a chat whose first three tools ran while the window was covered
 *  showed "Working · 462s" and nothing else for the whole turn. */
export function mergeCommitted(existing: ChatMessage[], incoming: ChatMessage[]): ChatMessage[] {
  let tailStart = existing.length;
  while (tailStart > 0 && isOptimistic(existing[tailStart - 1])) tailStart--;
  const tail = existing.slice(tailStart);
  if (tail.length === 0) return incoming.length ? incoming : existing;

  let lastUser = -1;
  for (let i = incoming.length - 1; i >= 0; i--) {
    // A message sent into the turn (Send now) belongs to that turn, not its prompt.
    if (incoming[i].role === "user" && !incoming[i].steered) {
      lastUser = i;
      break;
    }
  }
  // A long turn: the page starts after everything this pane had saved, inside the turn, so its
  // prompt is not in it. Keep the history and the prompt above whichever copy has more steps.
  const head = existing.slice(0, tailStart);
  const firstNew = Number(incoming[0]?.id ?? 0);
  if (lastUser < 0 && tail[0].role === "user" && firstNew > Number(head[head.length - 1]?.id ?? 0)) {
    return toolRows(incoming) > toolRows(tail) ? [...head, tail[0], ...withoutReplyInProgress(incoming, -1)] : existing;
  }
  if (tail[0].role === "user") {
    // This pane sent the turn. Once the backend has saved that message, use its
    // copy and the live rows after it; until then the backend only has history.
    // (A matching fingerprint stops a second copy of the same user bubble.)
    if (lastUser >= 0 && isUserTwin(incoming[lastUser], tail[0])) {
      const live = tail.slice(1);
      if (toolRows(incoming.slice(lastUser + 1)) > toolRows(live)) return withoutReplyInProgress(incoming, lastUser);
      return [...incoming.slice(0, lastUser + 1), ...live];
    }
    return [...incoming, ...withoutSavedTools(incoming, tail)];
  }
  // A run this pane didn't send (a group hub's prompt, or one started while the
  // tab was in the background): the backend holds its prompt. Keep rows up to
  // that prompt, plus any later rows already on screen, then the live tail.
  const onScreen = new Set(existing.slice(0, tailStart).map((m) => String(m.id)));
  const kept = incoming.filter((m, i) => i <= lastUser || onScreen.has(String(m.id)));
  const merged = [...kept, ...withoutSavedTools(kept, tail)];
  if (toolRows(incoming.slice(lastUser + 1)) > toolRows(merged.slice(lastUser + 1))) return withoutReplyInProgress(incoming, lastUser);
  return merged;
}

/** A trimmed pane's rows with the saved ones back above them: the saved copy, then the live
 *  rows newer than the last call it holds. Null when the two share no call yet (the saved
 *  copy lags): the rows stay as they are until the next load. */
function joinTrimmed(existing: ChatMessage[], incoming: ChatMessage[]): ChatMessage[] | null {
  const saved = withoutReplyInProgress(incoming, -1);
  const calls = new Set(saved.map(toolKey).filter(Boolean));
  let at = existing.length - 1;
  while (at >= 0 && !calls.has(toolKey(existing[at]))) at--;
  if (at < 0) return null;
  const key = toolKey(existing[at]);
  const said = (m: ChatMessage) => (m.tool ? "" : `${m.role}\u0000${squash(m.text)}\u0000${squash(m.thinking)}`);
  const texts = new Set(saved.slice(saved.findIndex((m) => toolKey(m) === key)).map(said).filter(Boolean));
  return [...saved, ...withoutSavedTools(saved, existing.slice(at + 1)).filter((m) => !texts.has(said(m)))];
}

/** A late event belongs to the current run when: we haven't been stopped, and it
 *  either carries no run id or matches the one we're tracking (a null runId means
 *  we sent but haven't learned the id yet, so accept anything). */
export function eventMatchesRun(event: AgentEvent, runId: string | null, stopped: boolean): boolean {
  if (stopped) return false;
  if (!event.run_id) return true;
  if (!runId) return true;
  return event.run_id === runId;
}

function optId(seq: number): string {
  return `opt-${seq}`;
}

function markNewBelow(state: RunState): boolean {
  return state.atBottom ? state.hasNewBelow : true;
}

function eventThinkingDurationMs(event: AgentEvent): number | null {
  const raw = event.duration_ms ?? event.durationMs;
  return typeof raw === "number" && Number.isFinite(raw) && raw > 0 ? Math.round(raw) : null;
}

function resolveThinkingDurationMs(state: RunState): number | undefined {
  if (state.thinkingDurationMs !== null && state.thinkingDurationMs > 0) {
    return Math.round(state.thinkingDurationMs);
  }
  if (state.thinkingStartedAt !== null) {
    const elapsed = Math.max(0, Date.now() - state.thinkingStartedAt);
    return elapsed > 0 ? elapsed : undefined;
  }
  return undefined;
}

// "Writing <tool> · 87 chars" / "· 2.0 KB" counts up while a tool's input streams: progress, never a title.
const TRANSIENT_STATUS_RX = /^(starting\b|resumed\b|working\b|thinking\b|stopping\b|writing\b)/i;

function isPersistentFocusStatus(event: AgentEvent, text: string): boolean {
  if (event.heartbeat) return false;
  if (event.focus || event.phase) return true;
  if (TRANSIENT_STATUS_RX.test(text)) return false;
  return text.length >= 4;
}

function focusFromToolCall(tool: AgentEvent["tool"]): string {
  if (!tool) return "";
  const bare = (tool.name || "").replace(/^mcp__[^_]+__/i, "").toLowerCase();
  const args = tool.arguments && typeof tool.arguments === "object" && !Array.isArray(tool.arguments)
    ? (tool.arguments as Record<string, unknown>)
    : null;
  if (!args) return "";
  if (bare === "update_focus") {
    for (const k of ["title", "focus", "text", "summary"]) {
      const v = args[k];
      if (typeof v === "string" && v.trim()) return v.trim();
    }
  }
  if (bare === "update_steps" && Array.isArray(args.steps)) {
    const active = args.steps.find(
      (s) => s && typeof s === "object" && (s as Record<string, unknown>).status === "in_progress",
    ) as Record<string, unknown> | undefined;
    if (active && typeof active.title === "string" && active.title.trim()) {
      return active.title.trim();
    }
  }
  return "";
}

/** What streamed so far as rows of their own: the thought, then the words. */
function spokenRows(state: RunState, author: Pick<ChatMessage, "author"> = {}): { rows: ChatMessage[]; idSeq: number } {
  const rows: ChatMessage[] = [];
  let seq = state.idSeq;
  if (state.thinking.trim()) {
    const thinkingDurationMs = resolveThinkingDurationMs(state);
    rows.push({
      id: optId(seq++),
      role: "assistant",
      text: "",
      thinking: state.thinking,
      ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
      ...author,
    });
  }
  if (state.stream.trim()) rows.push({ id: optId(seq++), role: "assistant", text: state.stream, ...author });
  return { rows, idSeq: seq };
}

/** Are the words streaming now said to a message the person sent into this turn, before the next
 *  tool call? The stretch in which markAnswers (chatMessageGroups.ts) keeps thoughts quiet. */
function answersPerson(messages: readonly ChatMessage[]): boolean {
  let worked = false;
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.role === "user") {
      if (!m.steered) return false;
      if (!parseAutomatedPrompt(m.text)) return true;
      worked = true;
    } else if (m.role !== "assistant") worked = true;
    else if (worked && m.text?.trim()) return false;
  }
  return false;
}

/** Fold live stream/thinking into a committed bubble so Stop keeps what was on screen. */
function flushPartialToMessages(
  state: RunState,
  opts?: { error?: string },
): { messages: ChatMessage[]; idSeq: number } {
  if (!state.stream.trim() && !state.thinking.trim()) {
    return { messages: state.messages, idSeq: state.idSeq };
  }
  const seq = state.idSeq;
  const thinkingDurationMs = state.thinking.trim() ? resolveThinkingDurationMs(state) : undefined;
  const row: ChatMessage = {
    id: optId(seq),
    role: "assistant",
    text: state.stream,
    thinking: state.thinking || undefined,
    ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
    incomplete: true,
    error: opts?.error,
  };
  return { messages: [...state.messages, row], idSeq: seq + 1 };
}

/** A stop that lands while a tool call is still executing leaves its intent row
 *  on screen with no result, so ToolExecutionCard spins on "running…" forever.
 *  Close that dangling tool (the trailing "tool" row) with a synthetic
 *  "cancelled" result so the card flips to CANCELED. */
function closeDanglingTool(
  messages: ChatMessage[],
  idSeq: number,
): { messages: ChatMessage[]; idSeq: number } {
  const last = messages[messages.length - 1];
  if (!last || last.role !== "tool") {
    return { messages, idSeq };
  }
  const row: ChatMessage = {
    id: optId(idSeq),
    role: "error",
    text: "",
    tool: {
      name: last.tool?.name ?? "tool",
      arguments: last.tool?.arguments ?? {},
      status: "cancelled",
    },
  };
  return { messages: [...messages, row], idSeq: idSeq + 1 };
}

/** Stop-time tail fold, shared by the user stop action and the backend cancel
 *  events: close any in-flight tool as cancelled, then commit whatever partial
 *  stream/thinking was on screen as a "Stopped" bubble. */
function foldStoppedTail(state: RunState): { messages: ChatMessage[]; idSeq: number } {
  const closed = closeDanglingTool(state.messages, state.idSeq);
  return flushPartialToMessages(
    { ...state, messages: closed.messages, idSeq: closed.idSeq },
    { error: "Stopped" },
  );
}

/** True when a run is in flight from the point of view of a backend reload: don't
 *  clobber the optimistic tail while the local run OR the global running-set says
 *  something is live. A user stop wins outright — once `stopped` is latched we want
 *  the next reload to replace the tail with the canonical copy. */
export function isInFlight(state: RunState): boolean {
  if (state.stopped) return false;
  return state.status !== "idle" || state.externalRunning;
}

/** Derived: should the Stop button / activity panel show.
 *
 *  The user's stop latch beats `externalRunning`. Otherwise a run whose backend
 *  thread is wedged in a blocking tool call stays in the global running-set, so
 *  `externalRunning` holds the Stop button visible and every further press is a
 *  no-op ("Stop does nothing / it's stuck"). Latching off `stopped` makes the very
 *  first press go idle; the backend still gets its cancel flag and unwinds at the
 *  next checkpoint, and the next send clears `stopped` (see startTurn). */
export function isRunActive(state: RunState): boolean {
  if (state.stopped) return false;
  return state.status !== "idle" || state.externalRunning;
}

function reset(state: RunState, patch: Partial<RunState>): RunState {
  const next = { ...state, ...patch };
  if (patch.statusText === "" && patch.statusAuthor === undefined) {
    next.statusAuthor = null;
  }
  return next;
}

function startTurn(state: RunState, messages: ChatMessage[]): RunState {
  return reset(state, {
    messages,
    settling: false,
    status: "sending",
    runId: null,
    stopped: false,
    stream: "",
    thinking: "",
    thinkingStartedAt: null,
    thinkingDurationMs: null,
    statusText: "",
    focusText: "",
  });
}

/** Events that put a turn's live rows or text on screen. */
const LIVE_EVENTS = new Set(["text_delta", "thinking", "tool", "tool_done", "helper", "user_steered", "assistant_done", "error"]);

function applyAgentEvent(current: RunState, event: AgentEvent): RunState {
  // A new run of this chat after a Stop: lift the latch and follow it.
  if (current.stopped && event.run_id && current.stoppedRunId && event.run_id !== current.stoppedRunId && LIVE_EVENTS.has(event.type)) {
    current = { ...current, stopped: false, stoppedRunId: null, status: "running", runId: event.run_id };
  }
  if (!eventMatchesRun(event, current.runId, current.stopped)) return current;
  // Another turn is live on screen: a load now belongs to it and merges as before.
  const state = current.settling && LIVE_EVENTS.has(event.type) ? { ...current, settling: false } : current;

  switch (event.type) {
    case "context_changed":
      return reset(state, { reloadToken: state.reloadToken + 1 });

    case "text_delta": {
      const freezeDuration =
        state.thinking.trim() && state.thinkingDurationMs === null && state.thinkingStartedAt !== null
          ? Math.max(1, Date.now() - state.thinkingStartedAt)
          : state.thinkingDurationMs;
      return reset(state, {
        status: "running",
        stream: state.stream + (event.text ?? ""),
        thinkingDurationMs: freezeDuration,
        statusText: "",
        hasNewBelow: markNewBelow(state),
      });
    }

    case "thinking": {
      const explicitMs = eventThinkingDurationMs(event);
      // A thought after the answer to the person's message stays after it, as the saved chat
      // has it; joined to the thought before it, it changed its place on a reload.
      const spoken = event.text && state.stream.trim() && answersPerson(state.messages)
        ? spokenRows(state, event.author ? { author: event.author } : {})
        : null;
      const before = spoken ? { thinking: "", thinkingStartedAt: null, thinkingDurationMs: null } : state;
      return reset(state, {
        ...(spoken ? { messages: [...state.messages, ...spoken.rows], idSeq: spoken.idSeq, stream: "" } : {}),
        status: "running",
        thinking: before.thinking + (event.text ?? ""),
        thinkingStartedAt: before.thinkingStartedAt ?? Date.now(),
        thinkingDurationMs: explicitMs ?? before.thinkingDurationMs,
        statusText: "",
        hasNewBelow: markNewBelow(state),
      });
    }

    case "status": {
      const text = (event.text ?? "").trim();
      if (!text) return state;
      if (isStartupStatus(text) && !event.focus && !event.phase) {
        // Dec 10 2026: "Claude Code initialized · claude-opus-5-5" became the turn's focus,
        // so it was the live line for minutes and a running group's title.
        return reset(state, { status: state.status === "idle" ? "running" : state.status, statusText: "" });
      }
      return reset(state, {
        status: state.status === "idle" ? "running" : state.status,
        statusText: text,
        statusAuthor: event.author ?? null,
        ...(isPersistentFocusStatus(event, text) ? { focusText: text } : {}),
      });
    }

    case "tool": {
      // The saved copy holds this call and the text streamed before it.
      if (savedHas(state.messages, "call", event.tool?.id)) {
        return reset(state, {
          status: "running",
          stream: "",
          thinking: "",
          thinkingStartedAt: null,
          thinkingDurationMs: null,
          statusText: "",
        });
      }
      // Flush reasoning/answer streamed before this tool into committed bubbles so
      // they stay interleaved *above* the tool (Cursor-style) while still live.
      const author = event.author ? { author: event.author } : {};
      const { rows: flushed, idSeq: seq } = spokenRows(state, author);
      const toolFocus = focusFromToolCall(event.tool);
      const toolRow: ChatMessage = { id: optId(seq), role: "tool", text: event.text ?? "", tool: event.tool ? { ...shortTool(event.tool), startedAt: event.tool.startedAt ?? Date.now() } : undefined, ...author };
      return reset(state, {
        status: "running",
        messages: [...state.messages, ...flushed, toolRow],
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        ...(toolFocus ? { focusText: toolFocus } : {}),
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "user_steered": {
      // The person's Send now, taken in by the running turn: their bubble goes where the
      // turn is now (after what streamed so far) and the run keeps going.
      const text = (event.text ?? "").trim();
      if (!text) return state;
      const { rows, idSeq: seq } = spokenRows(state);
      rows.push({ id: optId(seq), role: "user", text, steered: true });
      return reset(state, {
        messages: [...state.messages, ...rows],
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "tool_done": {
      if (savedHas(state.messages, "done", event.tool?.id)) return state;
      const seq = state.idSeq;
      const row: ChatMessage = {
        id: optId(seq),
        role: event.success ? "success" : "error",
        text: event.text ?? "",
        tool: shortTool(event.tool),
        ...(event.author ? { author: event.author } : {}),
      };
      return reset(state, {
        messages: [...state.messages, row],
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "helper": {
      // A quick helper started, made a step or ended: its call's row, which its later events
      // update; its result's row once it ended, as a saved call has.
      const { tool: call, helper } = event;
      if (!call?.id || !helper) return state;
      const isCall = (m: ChatMessage) => m.role === "tool" && m.tool?.id === call.id;
      const base = state.messages.some(isCall) ? state : applyAgentEvent(state, { ...event, type: "tool", text: "", tool: { ...call, status: "pending" } });
      const messages = base.messages.map((m) => (isCall(m) ? { ...m, tool: { ...m.tool!, helper } } : m));
      const ended = helper.state !== "working" && !messages.some((m) => toolKey(m) === `done:${call.id}`);
      if (ended) {
        messages.splice(messages.findIndex(isCall) + 1, 0, {
          id: optId(base.idSeq), role: call.status === "success" ? "success" : "error", text: "", tool: { ...call, helper },
        });
      }
      return reset(base, { status: "running", messages, idSeq: base.idSeq + (ended ? 1 : 0), hasNewBelow: markNewBelow(base) });
    }

    case "file_guard": {
      const seq = state.idSeq;
      const row: ChatMessage = {
        id: optId(seq),
        role: "error",
        text: fileGuardRowText(event),
        ...(event.author ? { author: event.author } : {}),
      };
      return reset(state, {
        messages: [...state.messages, row],
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "delegation_warning": {
      const seq = state.idSeq;
      const row: ChatMessage = {
        id: optId(seq),
        role: "error",
        text: `⚠ ${event.text ?? "Delegation was described but not executed."}`,
      };
      return reset(state, {
        messages: [...state.messages, row],
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "assistant_done": {
      // A group note (a member's work posted to its group) is its own row: it never
      // takes over a reply streaming in this chat.
      if (event.note) {
        const text = (event.text ?? "").trim();
        if (!text) return state;
        const row: ChatMessage = {
          id: optId(state.idSeq), role: "assistant", text,
          ...(event.author ? { author: event.author } : {}),
          ...(event.attachments?.length ? { attachments: event.attachments } : {}),
        };
        return reset(state, { messages: [...state.messages, row], idSeq: state.idSeq + 1, hasNewBelow: markNewBelow(state) });
      }
      // Group orchestrator may push the full reply on the event without prior
      // text_delta (or after a missed delta) — prefer stream, fall back to event.text.
      const answer = state.stream.trim() || (event.text ?? "").trim();
      // Pictures the turn's tools made show on its reply at once, as its saved row has them.
      const pictures = event.attachments?.length ? { attachments: event.attachments } : {};
      if (!answer && !state.thinking.trim() && !event.attachments?.length) {
        return reset(state, {
          stream: "",
          thinking: "",
          thinkingStartedAt: null,
          thinkingDurationMs: null,
          statusText: "",
          focusText: "",
        });
      }
      const seq = state.idSeq;
      const thinkingDurationMs = state.thinking.trim() ? resolveThinkingDurationMs(state) : undefined;
      const row: ChatMessage = {
        id: optId(seq),
        role: "assistant",
        text: answer || state.stream,
        thinking: state.thinking || undefined,
        ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
        ...(event.author ? { author: event.author } : {}),
        ...pictures,
      };
      return reset(state, {
        messages: [...state.messages, row],
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    case "agent_stopped": {
      const reason = event.reason ?? "error";
      const flushed = reason === "cancelled" ? foldStoppedTail(state) : null;
      const base = reset(state, {
        status: "idle",
        runId: null,
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        ...(flushed ? { messages: flushed.messages, idSeq: flushed.idSeq } : {}),
      });
      if (reason === "cancelled") {
        return base;
      }
      if (reason === "done") {
        // reconcileTail: pull canonical copy if the user is at the bottom, else
        // just flag that there's something new below without yanking their scroll.
        return state.atBottom
          ? reset(base, { reloadToken: base.reloadToken + 1, settling: true })
          : reset(base, { hasNewBelow: true, settling: true });
      }
      // Error stop: the preceding "error" event already committed the partial;
      // leave it and let a later clean reload reconcile.
      return base;
    }

    case "error": {
      if (event.text === "Cancelled") {
        const flushed = foldStoppedTail(state);
        return reset(state, {
          status: "idle",
          runId: null,
          stopped: true,
          stoppedRunId: event.run_id ?? state.runId,
          messages: flushed.messages,
          stream: "",
          thinking: "",
          thinkingStartedAt: null,
          thinkingDurationMs: null,
          statusText: "",
          focusText: "",
          idSeq: flushed.idSeq,
        });
      }
      // Always use an interrupted assistant bubble — role "error" alone is
      // reserved for tool results and was invisible as a standalone chat row.
      const errText = event.text ?? "Error";
      const seq = state.idSeq;
      const thinkingDurationMs = state.thinking.trim() ? resolveThinkingDurationMs(state) : undefined;
      const row: ChatMessage = {
        id: optId(seq),
        role: "assistant",
        text: state.stream,
        thinking: state.thinking || undefined,
        ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
        incomplete: true,
        error: errText,
      };
      return reset(state, {
        status: "idle",
        runId: null,
        messages: [...state.messages, row],
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        idSeq: seq + 1,
        hasNewBelow: markNewBelow(state),
      });
    }

    default:
      // Non-stream events (usage/linked_agent/editor/etc.) don't touch the
      // run/message state here — the hook handles those separately.
      return state;
  }
}

export function chatRunReducer(state: RunState, action: RunAction): RunState {
  switch (action.type) {
    case "send": {
      const userMsg: ChatMessage = {
        id: optId(state.idSeq),
        role: "user",
        text: action.text,
        attachments: action.attachments?.length ? action.attachments : undefined,
        ts: Date.now() / 1000,
      };
      return startTurn(reset(state, { idSeq: state.idSeq + 1 }), [...state.messages, userMsg]);
    }

    case "continue": {
      const messages = [...state.messages];
      for (let i = messages.length - 1; i >= 0; i--) {
        const row = messages[i];
        if (!(row.incomplete || row.role === "error")) continue;
        const empty = !row.text?.trim() && !row.thinking?.trim();
        if (empty || row.role === "error") {
          messages.splice(i, 1);
        } else {
          const { error: _err, incomplete: _inc, ...kept } = row;
          messages[i] = kept;
        }
        break;
      }
      return startTurn(state, messages);
    }

    case "resend": {
      // Drop the last user turn (last "user" row + everything after) and append
      // the edited message, rewinding the UI immediately.
      let cut = state.messages.length;
      for (let i = state.messages.length - 1; i >= 0; i--) {
        if (state.messages[i].role === "user") {
          cut = i;
          break;
        }
      }
      const userMsg: ChatMessage = {
        id: optId(state.idSeq),
        role: "user",
        text: action.text,
        attachments: action.attachments?.length ? action.attachments : undefined,
        ts: Date.now() / 1000,
      };
      const messages = [...state.messages.slice(0, cut), userMsg];
      return startTurn(reset(state, { idSeq: state.idSeq + 1 }), messages);
    }

    case "sendAccepted":
      return reset(state, { status: "running", runId: action.runId, stopped: false });

    case "stopOptimistic":
      return reset(state, { status: "idle" });

    case "stop": {
      const flushed = foldStoppedTail(state);
      return reset(state, {
        status: "idle",
        runId: null,
        stopped: true,
        stoppedRunId: state.runId,
        messages: flushed.messages,
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        idSeq: flushed.idSeq,
      });
    }

    case "invalidate":
      return reset(state, { stopped: true, runId: null });

    case "clearStream":
      return reset(state, {
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
      });

    case "agentEvent":
      return applyAgentEvent(state, action.event);

    case "loaded": {
      if (!Array.isArray(action.rows)) return state; // a load that brought nothing keeps what is shown
      // The saved copy of a turn that ended here (see RunState.settling).
      const settled = Boolean(state.settling) && state.status === "idle" && !state.stopped;
      const rows = shortRows(action.rows);
      if ((isInFlight(state) && !settled) || state.stopped) {
        const joined = state.trimmed ? joinTrimmed(state.messages, rows) : null;
        return reset(state, joined ? { messages: joined, trimmed: false } : { messages: mergeCommitted(state.messages, rows) });
      }
      return reset(state, {
        messages: rows,
        trimmed: false,
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        hasNewBelow: false,
        settling: false,
      });
    }

    case "release":
      // Only a settled, idle view: a run, a stopped turn or a turn still settling keeps its rows.
      return state.status === "idle" && !state.stopped && !state.settling && state.messages.length
        ? { ...state, messages: [], stream: "", thinking: "", hasNewBelow: false, trimmed: false }
        : state;

    case "trim": {
      if (state.status !== "running" || !state.atBottom || state.messages.length <= TRIM_KEEP_ROWS) return state;
      const messages = state.messages.slice(-TRIM_KEEP_ROWS);
      // Rows above a saved row come back as the reader scrolls up; above a live one, only by the join.
      return { ...state, messages, trimmed: state.trimmed || isOptimistic(messages[0]) };
    }

    case "older": {
      const first = state.messages.find((m) => typeof m.id === "number")?.id;
      // The shown rows were replaced while the page was on its way: it no longer joins them.
      if (action.before !== undefined && first !== action.before) return state;
      const add = typeof first === "number"
        ? shortRows(action.rows.filter((m) => typeof m.id === "number" && m.id < first))
        : [];
      return add.length ? reset(state, { messages: [...add, ...state.messages] }) : state;
    }

    case "externalRunning":
      return state.externalRunning === action.running
        ? state
        : reset(state, { externalRunning: action.running });

    case "reconcile": {
      // Only a run we believe is actively streaming can be reconciled down. While
      // status==="sending" the backend may still be spinning up the worker thread
      // (slow listener ping / skill build before it returns a run_id), so an empty
      // running-list means "not started", never "died". The wrapping hook only
      // dispatches this after a run has gone silent AND a confirming backend check,
      // so a single running===false is decisive here.
      if (state.status !== "running" || action.running) return state;
      return reset(state, {
        status: "idle",
        runId: null,
        stream: "",
        thinking: "",
        thinkingStartedAt: null,
        thinkingDurationMs: null,
        statusText: "",
        focusText: "",
        reloadToken: state.reloadToken + 1,
      });
    }

    case "atBottom":
      {
        const hasNewBelow = action.atBottom ? false : state.hasNewBelow;
        if (state.atBottom === action.atBottom && state.hasNewBelow === hasNewBelow) {
          return state;
        }
        return reset(state, { atBottom: action.atBottom, hasNewBelow });
      }

    default:
      return state;
  }
}
