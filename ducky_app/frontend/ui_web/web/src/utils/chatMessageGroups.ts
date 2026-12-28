import { isStandaloneToolCard } from "../components/tool-cards/toolCategories";
import type { ChatMessage } from "../types/panel";
import { isWebRoundTool } from "./agentActivity";
import { parseAutomatedPrompt } from "./automatedPrompt";
import { effectiveFileEdits } from "./fileEditDiff";
import { unwrapCodingAgentTool } from "./unwrapCodingAgentTool";

export type ActivityItem =
  | {
      kind: "thinking";
      id: string;
      text: string;
      durationMs?: number;
      startedAt?: number;
      isStreaming?: boolean;
      incomplete?: boolean;
      author?: ChatMessage["author"];
      /** Thought beside the answer to a message sent into the turn: stays folded, never speaks. */
      quiet?: boolean;
    }
  | { kind: "tool"; id: string; intent: ChatMessage; result: ChatMessage | null };

export type ChatRow =
  | {
      kind: "bubble";
      id: string;
      role: ChatMessage["role"];
      text: string;
      attachments?: ChatMessage["attachments"];
      tours?: ChatMessage["tours"];
      isStreaming?: boolean;
      thinking?: string;
      thinkingDurationMs?: number;
      thinkingStartedAt?: number;
      incomplete?: boolean;
      error?: string;
      run_id?: string;
      live_run?: boolean;
      author?: ChatMessage["author"];
      /** Sent into the running turn and not taken in yet: shown at once, faded, never editable. */
      waiting?: boolean;
      /** The running turn took it in: it sits inside that turn, not before it. */
      steered?: boolean;
      /** Taken in by the running turn, with nothing said to the person since. */
      unanswered?: boolean;
      /** Its thought came beside the answer to such a message (see markAnswers). */
      quiet?: boolean;
      /** The agent's answer to such a message: drawn bright, apart from its working notes. */
      answer?: boolean;
      ts?: ChatMessage["ts"];
    }
  | { kind: "tool"; id: string; intent: ChatMessage; result: ChatMessage | null }
  /** Consecutive tools + thinking-only bubbles, collapsed like Cursor's activity accordion. */
  | { kind: "activity"; id: string; items: ActivityItem[]; author?: ChatMessage["author"] };

function isThinkingOnlyBubble(row: ChatRow): row is Extract<ChatRow, { kind: "bubble" }> {
  return (
    row.kind === "bubble" &&
    row.role === "assistant" &&
    !!row.thinking?.trim() &&
    !row.text?.trim() &&
    !row.incomplete
  );
}

function toolFromRow(row: Pick<Extract<ChatRow, { kind: "tool" }>, "intent" | "result">): { name: string; arguments: Record<string, unknown> } {
  const rawName = row.intent.tool?.name ?? row.result?.tool?.name ?? "";
  const rawArgs = row.intent.tool?.arguments ?? row.result?.tool?.arguments ?? {};
  return unwrapCodingAgentTool(
    rawName,
    rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs)
      ? (rawArgs as Record<string, unknown>)
      : {},
  );
}

/** File-edit diffs must never fold into the "N tools" accordion; edits that changed
 *  nothing (0/0, not a new file) are no diff and fold like any tool. */
function toolHasFileEdit(row: Extract<ChatRow, { kind: "tool" }>): boolean {
  return effectiveFileEdits(row.result?.tool, row.intent.tool).length > 0;
}

/** Tools + thinking coalesce into the accordion; writes/diffs/ask and quick helpers stay standalone. */
function isGroupableRow(row: ChatRow): boolean {
  if (isThinkingOnlyBubble(row)) return true;
  if (row.kind !== "tool" || row.intent.tool?.helper) return false;
  if (toolHasFileEdit(row)) return false;
  const tool = toolFromRow(row);
  return !isStandaloneToolCard(tool.name, tool.arguments);
}

function activityAuthorOf(item: ActivityItem): ChatMessage["author"] | undefined {
  if (item.kind === "tool") return item.intent.author ?? item.result?.author;
  return item.author;
}

function activityAuthorKey(item: ActivityItem | undefined): string {
  if (!item) return "";
  return activityAuthorOf(item)?.member_conv_id ?? "";
}

function toActivityItem(row: ChatRow): ActivityItem | null {
  if (row.kind === "tool") {
    return { kind: "tool", id: row.id, intent: row.intent, result: row.result };
  }
  if (isThinkingOnlyBubble(row)) {
    return {
      kind: "thinking",
      id: row.id,
      text: row.thinking!,
      durationMs: row.thinkingDurationMs,
      startedAt: row.thinkingStartedAt,
      isStreaming: row.isStreaming,
      incomplete: row.incomplete,
      author: row.author,
      ...(row.quiet ? { quiet: true } : {}),
    };
  }
  return null;
}

function flushActivityBuffer(buffer: ActivityItem[]): ChatRow | null {
  if (buffer.length === 0) return null;
  // A lone thought or a single tool is a group too: a thought looks the same before its
  // tools come (live) as after, never a loose "Thought for 2s" row under the last group.
  return { kind: "activity", id: `activity-${buffer[0].id}`, items: buffer, author: activityAuthorOf(buffer[0]) };
}

function rowAuthorKey(row: ChatRow): string {
  if (row.kind === "tool") return row.intent.author?.member_conv_id ?? row.result?.author?.member_conv_id ?? "";
  return row.author?.member_conv_id ?? "";
}

/** A message the person (not Ducky or another agent) sent into the running turn. */
function isPersonSteer(row: ChatRow): boolean {
  return row.kind === "bubble" && row.role === "user" && !!row.steered && !parseAutomatedPrompt(row.text);
}

/** The agent's first reply after a message sent into the turn is marked as the answer to it.
 *  What it says next is a working note again, also before a tool call: Claude Code answers in a
 *  reply of its own, is told to go on, and says "Now file 5". The thoughts before the answer and up to the next call are marked quiet: a
 *  thought's first sentence there ("The user asks for an ETA, so I ...") read like a weak or
 *  a second answer beside the real one. A marked row is kept as it is, so rows do not change twice. */
function markAnswers(rows: ChatRow[]): ChatRow[] {
  let out: ChatRow[] | null = null;
  let at: "work" | "waiting" | "answer" = "work";
  rows.forEach((row, i) => {
    if (row.kind !== "bubble") {
      const called = row.kind === "tool" || row.items.some((item) => item.kind === "tool");
      if (at === "answer" && called) at = "work";
      return;
    }
    if (row.role === "user") {
      at = row.steered && (at === "waiting" || isPersonSteer(row)) ? "waiting" : "work";
      return;
    }
    if (at === "work" || row.role !== "assistant") return;
    const quiet = !!row.thinking?.trim();
    const answer = at === "waiting" && !!row.text?.trim();
    if (answer) at = "answer";
    if ((quiet && !row.quiet) || (answer && !row.answer)) {
      out ??= rows.slice();
      out[i] = { ...row, ...(quiet ? { quiet } : {}), ...(answer ? { answer } : {}) };
    }
  });
  return out ?? rows;
}

/** The person's last message into the running turn, while the agent has said nothing since. */
export function unansweredSteerIndex(rows: ChatRow[]): number {
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i];
    if (row.kind !== "bubble") continue;
    if (isPersonSteer(row)) return i;
    if (row.role === "user" ? !row.steered : !!row.text?.trim()) return -1;
  }
  return -1;
}

/** A thought, the agent's words ("Let me read X"), then tools: the words show first and the
 *  thought heads the tools it led to, the same live (its own row) and saved (one row with the
 *  words). Rows come back as they were when nothing moves. */
function liftThoughtsPastText(rows: ChatRow[]): ChatRow[] {
  let out: ChatRow[] | null = null;
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    const next = rows[i + 1];
    const words = row.kind === "bubble" && row.role === "assistant" && !row.incomplete && !!row.text?.trim();
    if (!words || next?.kind !== "tool" || !isGroupableRow(next) || rowAuthorKey(next) !== rowAuthorKey(row)) {
      out?.push(row);
      continue;
    }
    out ??= rows.slice(0, i);
    if (row.kind === "bubble" && row.thinking?.trim()) {
      const { thinking, thinkingDurationMs, thinkingStartedAt, quiet, ...said } = row;
      out.push(said, { kind: "bubble", id: `${row.id}-thought`, role: "assistant", text: "", thinking, thinkingDurationMs, thinkingStartedAt, author: row.author, ...(quiet ? { quiet } : {}) });
      continue;
    }
    let at = out.length;
    while (at > 0 && isThinkingOnlyBubble(out[at - 1]) && rowAuthorKey(out[at - 1]) === rowAuthorKey(row)) at--;
    out.splice(at, 0, row);
  }
  return out ?? rows;
}

function isWebItem(item: ActivityItem): boolean {
  return item.kind === "tool" && isWebRoundTool(toolFromRow(item).name);
}

/** A thought after a group's tools belongs to the tools that follow it, not to that group.
 *  Web lookups and other tools never share a group: a round on the web is a line of its own. */
function startsNewGroup(item: ActivityItem, group: ActivityItem[]): boolean {
  const last = [...group].reverse().find((i) => i.kind === "tool");
  return !!last && (item.kind === "thinking" || isWebItem(item) !== isWebItem(last));
}

/** Tools, and only searches and pages among them. */
function isWebRound(items: ActivityItem[]): boolean {
  return items.some((i) => i.kind === "tool") && items.every((i) => i.kind !== "tool" || isWebItem(i));
}

/** A row that starts with no words of the agent on screen. */
function startsSilent(items: ActivityItem[]): boolean {
  const lead = items[0];
  return lead?.kind === "tool" || (lead?.kind === "thinking" && (!!lead.quiet || !/[\p{L}\p{N}]/u.test(lead.text)));
}

/** Two web rounds with nothing said between them are one line. */
function joinWebRounds(rows: ChatRow[]): ChatRow[] {
  const out: ChatRow[] = [];
  for (const row of rows) {
    const last = out[out.length - 1];
    // Cheap checks first: this runs over every row while a reply streams.
    if (row.kind === "activity" && last?.kind === "activity" && startsSilent(row.items)
      && activityAuthorKey(row.items[0]) === activityAuthorKey(last.items[0]) && isWebRound(row.items) && isWebRound(last.items)) {
      out[out.length - 1] = { ...last, items: [...last.items, ...row.items] };
      continue;
    }
    out.push(row);
  }
  return out;
}

/**
 * Collapse consecutive tool rows and thinking-only assistant bubbles into
 * activity accordions: one per thought, holding the tools that follow it, so a
 * long turn reads as its steps instead of one "46 tools" row.
 * Consecutive events from different group speakers become separate blocks.
 */
export function coalesceActivityRows(rows: ChatRow[]): ChatRow[] {
  const out: ChatRow[] = [];
  let buffer: ActivityItem[] = [];

  const flush = () => {
    const row = flushActivityBuffer(buffer);
    buffer = [];
    if (!row) return;
    out.push(row);
  };

  for (const row of liftThoughtsPastText(markAnswers(rows))) {
    if (row.kind === "activity") {
      flush();
      out.push(row);
      continue;
    }
    if (isGroupableRow(row)) {
      const item = toActivityItem(row);
      if (!item) continue;
      const last = out[out.length - 1];
      const incomingKey = activityAuthorKey(item);
      if (buffer.length === 0 && last?.kind === "activity") {
        const lastKey = last.author?.member_conv_id ?? activityAuthorKey(last.items[0]);
        if (incomingKey === lastKey && !startsNewGroup(item, last.items)) {
          // Clone — never mutate a memoized prior activity row in place.
          out[out.length - 1] = { ...last, items: [...last.items, item] };
          continue;
        }
        buffer.push(item);
        continue;
      }
      if (
        buffer.length > 0 &&
        (incomingKey !== activityAuthorKey(buffer[0]) || startsNewGroup(item, buffer))
      ) {
        flush();
      }
      buffer.push(item);
      continue;
    }
    flush();
    out.push(row);
  }
  flush();
  return joinWebRounds(out);
}

export function groupChatMessages(messages: ChatMessage[]): ChatRow[] {
  const grouped: ChatRow[] = [];

  // Backend numeric ids and optimistic "opt-N" ids can occasionally collide (e.g.
  // an optimistic tail minted around a server disconnect). Duplicate row ids become
  // duplicate React/virtuoso keys, which makes the list re-render the same item
  // forever while scrolling and crashes. Disambiguate here so every row id is
  // unique: the first occurrence keeps the raw id (stable keys), later ones get a
  // deterministic "#N" suffix based on their order.
  const seen = new Map<string, number>();
  const uniqueId = (base: string): string => {
    const n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    return n === 0 ? base : `${base}#${n}`;
  };

  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if (msg.role === "tool") {
      const nextMsg = messages[i + 1];
      if (nextMsg && (nextMsg.role === "success" || nextMsg.role === "error")) {
        grouped.push({
          kind: "tool",
          id: uniqueId(String(msg.id)),
          intent: msg,
          result: nextMsg,
        });
        i++;
      } else {
        grouped.push({
          kind: "tool",
          id: uniqueId(String(msg.id)),
          intent: msg,
          result: null,
        });
      }
    } else if ((msg.role === "error" || msg.role === "success") && msg.tool) {
      // A result whose call is already on screen without one (saved call, live result)
      // completes that card instead of drawing the call a second time.
      const open = msg.tool.id
        ? grouped.findIndex((r) => r.kind === "tool" && !r.result && r.intent.tool?.id === msg.tool?.id)
        : -1;
      if (open >= 0) {
        const row = grouped[open] as Extract<ChatRow, { kind: "tool" }>;
        grouped[open] = { ...row, result: msg };
        continue;
      }
      // A paged/reloaded result can arrive without its intent. It is still a
      // tool outcome, never a turn-level interruption.
      grouped.push({ kind: "tool", id: uniqueId(String(msg.id)),
        intent: { ...msg, role: "tool" }, result: msg });
    } else if (msg.role === "error") {
      // Standalone LLM/agent crash (not a tool result). Previously dropped here,
      // so timeouts showed as empty "Done" with no message.
      grouped.push({
        kind: "bubble",
        id: uniqueId(String(msg.id)),
        role: "assistant",
        text: "",
        incomplete: true,
        error: msg.text || msg.error || "Error",
      });
    } else if (msg.role !== "success") {
      grouped.push({
        kind: "bubble",
        id: uniqueId(String(msg.id)),
        role: msg.role,
        text: msg.text,
        attachments: msg.attachments,
        ...(msg.tours?.length ? { tours: msg.tours } : {}),
        thinking: msg.thinking,
        ...(msg.thinkingDurationMs ? { thinkingDurationMs: msg.thinkingDurationMs } : {}),
        incomplete: msg.incomplete || msg.checkpoint,
        run_id: msg.run_id,
        live_run: msg.live_run,
        error: msg.error,
        author: msg.author,
        ...(msg.steered ? { steered: true } : {}),
        ...(msg.ts ? { ts: msg.ts } : {}),
      });
    }
  }
  return grouped;
}

export function appendStreamRow(
  rows: ChatRow[],
  streamBuffer: string,
  isStreaming = false,
  streamThinking = "",
  streamThinkingStartedAt?: number | null,
  streamThinkingDurationMs?: number | null,
): ChatRow[] {
  // Show the live bubble when there's answer text OR reasoning still streaming,
  // so the "Thinking…" section appears even before any visible answer arrives.
  if (!streamBuffer && !streamThinking) return rows;
  return [
    ...rows,
    {
      kind: "bubble",
      id: "stream",
      role: "assistant",
      text: streamBuffer,
      isStreaming: isStreaming || undefined,
      thinking: streamThinking || undefined,
      thinkingStartedAt: streamThinkingStartedAt ?? undefined,
      thinkingDurationMs: streamThinkingDurationMs ?? undefined,
    },
  ];
}

/**
 * Group committed + live-turn messages once. Callers should memoize this against
 * message arrays only — not against streamBuffer/streamThinking — so text deltas
 * do not re-walk the full history every frame.
 */
export function buildCommittedChatRows(
  committed: ChatMessage[],
  turnMessages: ChatMessage[],
  inFlight: boolean,
  activeRunId?: string | null,
): ChatRow[] {
  const combined = inFlight ? [...committed, ...turnMessages] : committed;
  const grouped = groupChatMessages(combined);
  // Only tools in the latest live turn may still run, also the ones above a message the
  // person sent into it. Historical gaps are interrupted calls, never proof that a process
  // is still executing.
  let lastUser = -1;
  for (let i = grouped.length - 1; i >= 0; i--) {
    const row = grouped[i];
    if (row.kind === "bubble" && row.role === "user" && !row.steered) { lastUser = i; break; }
  }
  const settled = grouped.map((row, i) => {
    if (row.kind === "bubble" && row.incomplete && inFlight) {
      const sameRun = activeRunId ? row.run_id === activeRunId : row.live_run;
      return { ...row, incomplete: false, isStreaming: Boolean(sameRun) };
    }
    if (row.kind !== "tool" || (inFlight && i > lastUser)) return row;
    const status = row.result?.tool?.status ?? row.intent.tool?.status;
    if (row.result || (status && status !== "pending" && status !== "running")) return row;
    return { ...row, intent: { ...row.intent, tool: {
      name: row.intent.tool?.name ?? "tool", arguments: row.intent.tool?.arguments ?? {},
      ...row.intent.tool, status: "cancelled",
    } } };
  });
  return coalesceActivityRows(settled);
}

/** Build virtuoso rows: committed history + live turn tools/stream, including live reasoning. */
export function buildChatRows(input: {
  committed: ChatMessage[];
  turnMessages: ChatMessage[];
  streamBuffer: string;
  streamThinking?: string;
  inFlight: boolean;
}): ChatRow[] {
  const { committed, turnMessages, streamBuffer, streamThinking = "", inFlight } = input;
  const rows = buildCommittedChatRows(committed, turnMessages, inFlight);
  if (inFlight) {
    return coalesceActivityRows(appendStreamRow(rows, streamBuffer, true, streamThinking));
  }
  return rows;
}

/** Virtuoso row indices for user queries — turn snap anchors. */
export function userTurnRowIndices(rows: ChatRow[]): number[] {
  const indices: number[] = [];
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    if (row.kind === "bubble" && row.role === "user") indices.push(i);
  }
  return indices;
}

/**
 * One user question + the full AI reply that follows it (tools, thoughts,
 * assistant bubbles) until the next user message.
 */
export type ChatTurn = {
  id: string;
  query: ChatRow | null;
  responses: ChatRow[];
};

/** Group flat rows into turn divs: query + response wrap. */
export function groupChatRowsIntoTurns(rows: ChatRow[]): ChatTurn[] {
  const turns: ChatTurn[] = [];
  let current: ChatTurn | null = null;

  const startTurn = (query: ChatRow | null): ChatTurn => {
    const turn: ChatTurn = {
      id: query ? `turn-${query.id}` : `turn-lead-${turns.length}`,
      query,
      responses: [],
    };
    turns.push(turn);
    return turn;
  };

  for (const row of rows) {
    const isUser = row.kind === "bubble" && row.role === "user";
    if (isUser) {
      current = startTurn(row);
      continue;
    }
    if (!current) current = startTurn(null);
    current.responses.push(row);
  }

  return turns;
}

/**
 * Reuse previous turn objects whose query + responses are element-wise identical,
 * so a memoized turn view skips every turn the latest frame did not touch. During
 * streaming only the last turn (the one growing a stream/activity row) changes;
 * every earlier turn keeps its identity and never re-renders.
 */
export function reconcileTurns(prev: readonly ChatTurn[], next: ChatTurn[]): ChatTurn[] {
  if (prev.length === 0) return next;
  const byId = new Map<string, ChatTurn>();
  for (const turn of prev) byId.set(turn.id, turn);
  let changed = prev.length !== next.length;
  const out = next.map((turn, i) => {
    const old = byId.get(turn.id);
    if (old && sameTurn(old, turn)) {
      if (prev[i] !== old) changed = true;
      return old;
    }
    changed = true;
    return turn;
  });
  return changed ? out : (prev as ChatTurn[]);
}

function sameTurn(a: ChatTurn, b: ChatTurn): boolean {
  if (a.query !== b.query) return false;
  if (a.responses.length !== b.responses.length) return false;
  for (let i = 0; i < a.responses.length; i++) {
    if (a.responses[i] !== b.responses[i]) return false;
  }
  return true;
}
