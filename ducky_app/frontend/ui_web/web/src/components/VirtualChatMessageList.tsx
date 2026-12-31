import { requestToolActivity, toolActivityId, useToolActivityTarget } from "../navigation/toolActivity";
import {
  chatMatchExpired,
  clearChatMatch,
  findChatMatch,
  findMatchRange,
  markChatMatch,
  ROW_ID_STEP,
  useChatMatchTarget,
  type ChatMatchPlace,
} from "../navigation/chatMatch";
import {
  createContext,
  forwardRef,
  memo,
  useContext,
  useImperativeHandle,
  useLayoutEffect,
  useRef,
  useState,
  useCallback,
  useEffect,
  useMemo,
  type ReactNode,
} from "react";

import { Icons } from "../icons/Icons";

import { AgentActivityPanel } from "./AgentActivityPanel";
import type { TurnAi } from "../hooks/turnAi";

import { MessageBubble } from "./MessageBubble";

import { EditableUserMessage } from "./EditableUserMessage";
import { AutomatedPromptMessage } from "./AutomatedPromptMessage";
import { parseAutomatedPrompt } from "../utils/automatedPrompt";

import { QuickHelperCard } from "./QuickHelpers";
import { ToolExecutionCard } from "./ToolExecutionCard";

import { AgentActivityGroup } from "./AgentActivityGroup";
import { ShowMeButtons } from "./ShowMeButtons";
import { WebSources } from "./tool-cards/WebLookup";

import type { ActivityLine } from "../utils/agentActivity";

import {
  groupChatRowsIntoTurns,
  reconcileTurns,
  type ActivityItem,
  type ChatRow,
  type ChatTurn,
} from "../utils/chatMessageGroups";

import { turnEndLabel } from "../utils/turnEnd";
import { ChatCollapseScopeProvider } from "../hooks/useChatCollapseState";
import type { OlderState } from "../hooks/useChatMessages";
import type { SavedTurn } from "../hooks/useChatTurnIndex";
import { useStickyQuestions } from "../hooks/useStickyQuestions";
import { DOCK_LAYOUT_IDLE_EVENT, dockLayoutBusy } from "../workspace/dockLayoutEvents";

import { ChatPlanPopup } from "./ChatPlanPopup";
import { ConversationScrollPeek } from "./ConversationScrollPeek";
import { watchScrollFades } from "../utils/scrollFades";

import { AskUserForm } from "../ask-user";
import type { AskUserSession } from "../ask-user";
import { settleAskUser } from "../ask-user";
import { ChatTerminalApprovals } from "../terminal/TerminalApprovalCard";
import { subscribePendingCard } from "../navigation/pendingCard";

import type { AgentMode, ChatPlan, ChatTab, LinkedAgent, MessageAttachmentDto, PlanProgress } from "../types/panel";

export interface VirtualChatMessageListHandle {
  scrollToLatest: () => void;
  /** Briefly highlight the live activity row (opened from the background tray). */
  flashActivity: () => void;
}

interface VirtualChatMessageListProps {
  rows: ChatRow[];
  showActivityPanel: boolean;
  activityHeaderOnly: boolean;
  activityStatusText?: string;
  /** Persistent phase/focus title for the active turn (survives tool calls). */
  activityFocusText?: string;
  /** Show frozen "Took Xm" footer after the turn finishes. */
  showIdleTurnTimer?: boolean;
  isWaitingOnLinked: boolean;
  waitingLinked: LinkedAgent[];
  isAtBottom: boolean;
  hasNewBelow: boolean;
  /** Id of the last user row — the only one that can be edited/resent. */
  editableRowId: string | null;
  composerMode: AgentMode;
  composerModel: string;
  setComposerModel: (id: string) => void;
  composerCodingAgent: string;
  setComposerCodingAgent: (id: string) => void;
  convId: string;
  /** Bind ask-user number/Enter shortcuts only for the focused visible pane. */
  captureAskKeys?: boolean;
  /** Live ask-user questionnaire — rendered inside the scrollable chat, not the composer dock. */
  askSession?: AskUserSession | null;
  onResend: (text: string, mode: AgentMode, model: string, attachments?: MessageAttachmentDto[]) => void;
  /** Restart from here on a saved user message (its stored row id, text and attachments). */
  onRestartFrom?: (rowId: number, text: string, attachments?: MessageAttachmentDto[]) => void;
  /** Stop the live run (shown on sticky last question + collapsed live headers). */
  onStop?: () => void;
  /** Resume the last interrupted assistant turn in place. */
  onContinue?: () => void;
  onAtBottomChange: (atBottom: boolean) => void;
  /** The reader came near the top: show older saved rows above, if there are any (up to the
   *  row `until`, when given). */
  onReachTop?: (until?: number) => void;
  olderState?: OlderState;
  /** The person's messages above the loaded rows, for the dots. */
  earlierTurns?: readonly SavedTurn[];
  onJumpToLatest: () => void;
  onOpenChat: (chat: ChatTab) => void;
  onStopLinked: (childConvId: string) => void;
  onOpenFile?: (path: string, name: string, options?: { line?: number }) => void;
  allChats: ChatTab[];
  linkedAgents: LinkedAgent[];
  duckyStyle?: string;
  /** The chat's own AI: the working row shows it until the turn says which AI runs it. */
  chatAi?: TurnAi;
  activityLines: ActivityLine[];
  chatPlan: ChatPlan | null;
  chatPlanProgress: PlanProgress | null;
  planAllDone: boolean;
  onOpenPlan?: () => void;
  onStopTrackingPlan?: () => void | Promise<void>;
  /** When true, UI language may translate message text (per-chat hover toggle). */
  translateMessages?: boolean;
}

/** Closer than this to the top (or two views, if that is more) asks for older rows, so they
 *  are there before the reader is. */
const REACH_TOP_PX = 400;

const NO_TURNS: readonly SavedTurn[] = [];

/** Fixed breathing room below the last turn. */
const BOTTOM_SPACER_MIN_PX = 24;

/** A jump to a search hit follows the layout this many frames at most, until it holds still. */
const MATCH_JUMP_FRAMES = 120;
const MATCH_STILL_FRAMES = 4;

/** Distance from scroll bottom that still counts as "pinned to bottom". */
const AT_BOTTOM_THRESHOLD_PX = 24;

/**
 * Turns per windowing chunk. Off-screen chunks are unmounted and replaced
 * with a height spacer so the scrollbar stays full-size. Boundaries are
 * index-based, so older chunks never change membership when new turns arrive.
 */
// A turn can contain a whole report. Eight turns per chunk plus two chunks of
// overscan kept up to 40 reports mounted, even in a modest 17-turn conversation.
const CHUNK_TURNS = 1;
const OVERSCAN_CHUNKS = 1;
/** First-paint stand-in until a chunk is measured. Over-estimate so the thumb
 *  only grows as real heights land — never shrinks from back-fill. */
const ESTIMATE_CHUNK_PX = 800;

/** Replies mounted per turn; a long swarm turn shows its tail and loads more on scroll-up. */
export const TURN_ROW_PAGE = 60;

export function resetChatListMountCache(): void {
  /* height cache is per-list instance; kept so existing tests can call it */
}

/** Visible chunk index range for a scroll position, plus `overscan` on each side. */
export function chatListWindowRange(
  scrollTop: number,
  clientHeight: number,
  heights: readonly number[],
  overscan = OVERSCAN_CHUNKS,
): { start: number; end: number } {
  const n = heights.length;
  if (n === 0) return { start: 0, end: -1 };
  // Unknown viewport: the *range helper* covers the whole list. applyWindow
  // must not use this on first paint — clientHeight 0 would mount every chunk.
  if (clientHeight <= 0) return { start: 0, end: n - 1 };

  const offsets = new Array<number>(n + 1);
  offsets[0] = 0;
  for (let i = 0; i < n; i++) offsets[i + 1] = offsets[i] + heights[i];
  const total = offsets[n];
  const viewTop = Math.max(0, Math.min(scrollTop, total));
  const viewBottom = Math.max(viewTop, Math.min(scrollTop + clientHeight, total));

  let start = 0;
  while (start < n - 1 && offsets[start + 1] <= viewTop) start++;
  let end = start;
  while (end < n - 1 && offsets[end + 1] < viewBottom) end++;

  return {
    start: Math.max(0, start - overscan),
    end: Math.min(n - 1, end + overscan),
  };
}

function tailWindow(n: number, overscan = OVERSCAN_CHUNKS): { start: number; end: number } {
  if (n <= 0) return { start: 0, end: -1 };
  const keep = 1 + overscan * 2;
  return { start: Math.max(0, n - keep), end: n - 1 };
}

function sameWindow(
  a: { start: number; end: number },
  b: { start: number; end: number },
): boolean {
  return a.start === b.start && a.end === b.end;
}

/**
 * Everything a row needs that is NOT per-row data. Lives in context so the
 * memoized turn/row views take only their own row as a prop: a streamed delta
 * re-renders exactly the turn that grew, never the whole history.
 */
interface ChatRowEnv {
  convId: string;
  captureAskKeys: boolean;
  composerMode: AgentMode;
  composerModel: string;
  setComposerModel: (id: string) => void;
  composerCodingAgent: string;
  setComposerCodingAgent: (id: string) => void;
  onResend: VirtualChatMessageListProps["onResend"];
  onRestartFrom?: VirtualChatMessageListProps["onRestartFrom"];
  onStop?: () => void;
  onContinue?: () => void;
  onOpenChat: (chat: ChatTab) => void;
  onStopLinked: (childConvId: string) => void;
  onOpenFile?: VirtualChatMessageListProps["onOpenFile"];
  allChats: ChatTab[];
  linkedAgents: LinkedAgent[];
  chatPlan: ChatPlan | null;
  chatPlanProgress: PlanProgress | null;
  activityFocusText: string;
  onOpenPlan?: () => void;
  onStopTrackingPlan?: () => void | Promise<void>;
  /** Is the list following its end (not a reader further up)? */
  isFollowing: () => boolean;
  /** Remember what the reader sees; the returned call puts it back after rows went in above. */
  holdPlace: () => () => void;
}

const ChatRowEnvContext = createContext<ChatRowEnv | null>(null);

function useChatRowEnv(): ChatRowEnv {
  const env = useContext(ChatRowEnvContext);
  if (!env) throw new Error("ChatRowEnvContext missing");
  return env;
}

/** "3:42 PM" today, "Dec 12, 3:42 PM" on another day; the full date on hover. */
export function formatMessageTime(ts: number, now: Date = new Date()): string {
  const at = new Date(ts * 1000);
  const time = at.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  return at.toDateString() === now.toDateString()
    ? time
    : `${at.toLocaleDateString([], { month: "short", day: "numeric" })}, ${time}`;
}

function MessageTime({ ts }: { ts?: number }) {
  if (!ts) return null;
  return (
    <time className="chat-message-time" dateTime={new Date(ts * 1000).toISOString()} title={new Date(ts * 1000).toLocaleString()}>
      {formatMessageTime(ts)}
    </time>
  );
}

interface ChatRowViewProps {
  row: ChatRow;
  /** This user row is the last one and may be edited/resent. */
  editable: boolean;
  /** Play-audio control — only the latest assistant text bubble. */
  showSpeakButton: boolean;
  /** Offer "Continue" on this interrupted bubble. */
  showContinue: boolean;
}

/** One chat row. Memoized on row identity: history rows never re-render while streaming. */
const ChatRowView = memo(function ChatRowView({
  row,
  editable,
  showSpeakButton,
  showContinue,
}: ChatRowViewProps) {
  const env = useChatRowEnv();
  const scope = String(row.id);
  const externalAgent = env.composerCodingAgent !== "ducky";

  if (row.kind === "bubble" && row.role === "user") {
    // Turns another agent or Ducky started: show who sent them, and never offer to edit them.
    const automated = parseAutomatedPrompt(row.text);
    if (automated) {
      return (
        <ChatCollapseScopeProvider scope={scope}>
          <div className="virtual-chat-message-list-query" data-chat-row-id={row.id}>
            <AutomatedPromptMessage prompt={automated} onStop={editable ? env.onStop : undefined} />
            <MessageTime ts={row.ts} />
          </div>
        </ChatCollapseScopeProvider>
      );
    }
    // A whole saved message only (chat_rows.ROW_ID_STEP = 2**32): not a send still on its way,
    // nor a message sent into a running turn.
    const storedId = /^\d+$/.test(row.id) && Number(row.id) % 2 ** 32 === 0 ? Number(row.id) : null;
    const restartFrom = env.onRestartFrom;
    return (
      <ChatCollapseScopeProvider scope={scope}>
        <div className={`virtual-chat-message-list-query${row.waiting ? " is-waiting" : ""}`} data-chat-row-id={row.id}>
          <EditableUserMessage
            text={row.text}
            attachments={row.attachments}
            editable={editable}
            currentMode={env.composerMode}
            currentModel={env.composerModel}
            codingAgent={env.composerCodingAgent}
            setCodingAgent={env.setComposerCodingAgent}
            convId={env.convId}
            onResend={env.onResend}
            onStop={editable ? env.onStop : undefined}
            onRestart={
              storedId !== null && restartFrom
                ? () => restartFrom(storedId, row.text, row.attachments)
                : undefined
            }
          />
          <MessageTime ts={row.ts} />
          {row.waiting ? (
            <div className="chat-waiting-note" role="status">
              Goes in at the agent's next step
            </div>
          ) : row.unanswered ? (
            <div className="chat-waiting-note" role="status">
              The agent has your message. No answer yet
            </div>
          ) : null}
        </div>
      </ChatCollapseScopeProvider>
    );
  }

  let body: ReactNode;
  const helper = row.kind === "tool" ? row.result?.tool?.helper ?? row.intent.tool?.helper : undefined;
  if (row.kind === "tool" && helper) {
    const ended = Boolean(row.result) || row.intent.tool?.status === "cancelled";
    body = <QuickHelperCard helper={helper} chatId={env.convId ?? ""} inChat ended={ended} onOpenFile={env.onOpenFile} />;
  } else if (row.kind === "tool") {
    body = (
      <ToolExecutionCard
        intent={row.intent}
        result={row.result}
        convId={env.convId}
        captureKeys={env.captureAskKeys}
        onOpenChat={env.onOpenChat}
        onStopLinked={env.onStopLinked}
        onOpenFile={env.onOpenFile}
        allChats={env.allChats}
        liveLinkedAgents={env.linkedAgents}
        externalAgent={externalAgent}
      />
    );
  } else if (row.kind === "activity") {
    body = (
      <AgentActivityGroup
        items={row.items}
        author={row.author}
        convId={env.convId}
        captureAskKeys={env.captureAskKeys}
        focusText={env.activityFocusText}
        onOpenChat={env.onOpenChat}
        onStopLinked={env.onStopLinked}
        onOpenFile={env.onOpenFile}
        allChats={env.allChats}
        liveLinkedAgents={env.linkedAgents}
        externalAgent={externalAgent}
      />
    );
  } else {
    body = (
      <>
      <MessageBubble
        role={row.role}
        text={row.text}
        isStreaming={row.isStreaming}
        thinking={row.thinking}
        thinkingDurationMs={row.thinkingDurationMs}
        thinkingStartedAt={row.thinkingStartedAt}
        incomplete={row.incomplete}
        error={row.error}
        author={row.author}
        voiceId={row.author?.tts_voice}
        speed={row.author?.tts_speed}
        onOpenFile={env.onOpenFile}
        onStop={env.onStop}
        onContinue={showContinue ? env.onContinue : undefined}
        selectedModel={env.composerModel}
        setSelectedModel={env.setComposerModel}
        codingAgent={env.composerCodingAgent}
        setCodingAgent={env.setComposerCodingAgent}
        convId={env.convId}
        showSpeakButton={showSpeakButton}
        attachments={row.attachments}
        tours={row.tours}
      />
      {row.isStreaming ? null : <MessageTime ts={row.ts} />}
      </>
    );
  }

  return (
    <ChatCollapseScopeProvider scope={scope}>
      <div
        className={`virtual-chat-message-list-item${row.kind === "bubble" && row.answer ? " is-answer" : ""}`}
        data-chat-row-id={row.id}
      >
        {body}
      </div>
    </ChatCollapseScopeProvider>
  );
});

interface ChatTurnViewProps {
  turn: ChatTurn;
  /** The query of this turn is the editable (last) user message. */
  queryEditable: boolean;
  /** Row id inside this turn that owns the speak button, if any. */
  speakRowId: string | null;
  /** Row id inside this turn that owns the "Continue" affordance, if any. */
  continueRowId: string | null;
  /** Finished plan popup docks under this turn's query. */
  showPlan: boolean;
  /** Row id inside this turn a search hit opened: mounted even above the shown tail. */
  revealRowId: string | null;
  /** Row id inside this turn the reader was at when older rows came: stays mounted too. */
  heldRowId: string | null;
}

/**
 * One user query (sticky) + its reply rows. Memoized on the turn object, and
 * `reconcileTurns` keeps turn identity stable across frames, so during a run
 * only the last turn re-renders — and inside it only the row that changed.
 */
const ChatTurnView = memo(function ChatTurnView({
  turn,
  queryEditable,
  speakRowId,
  continueRowId,
  showPlan,
  revealRowId,
  heldRowId,
}: ChatTurnViewProps) {
  const env = useChatRowEnv();
  const [planOpen, setPlanOpen] = useState(false);
  const plan = showPlan ? env.chatPlan : null;
  const [shownRows, setShownRows] = useState(TURN_ROW_PAGE);
  // A requested tool card above the mounted tail pulls the window up to it.
  const toolTarget = useToolActivityTarget(env.convId);
  const need = Math.max(
    0,
    ...turn.responses.map((row, i) =>
      row.id === revealRowId || row.id === heldRowId || (toolTarget && rowHasTool(row, toolTarget.toolId)) ? turn.responses.length - i : 0,
    ),
  );
  let firstShown = Math.max(0, turn.responses.length - Math.max(shownRows, need));
  const { isFollowing, holdPlace } = env;
  // While a reader is further up, new rows at the end never push out the ones they read.
  const firstRowIdRef = useRef<string | null>(null);
  if (firstShown > 0 && firstRowIdRef.current !== null && !isFollowing()) {
    const at = turn.responses.findIndex((row) => row.id === firstRowIdRef.current);
    if (at >= 0 && at < firstShown) firstShown = at;
  }
  firstRowIdRef.current = turn.responses[firstShown]?.id ?? null;
  const shownCountRef = useRef(0);
  shownCountRef.current = turn.responses.length - firstShown;
  const putBackRef = useRef<(() => void) | null>(null);
  const showEarlier = useCallback(() => {
    putBackRef.current = holdPlace();
    setShownRows(shownCountRef.current + TURN_ROW_PAGE);
  }, [holdPlace]);
  useLayoutEffect(() => {
    putBackRef.current?.();
    putBackRef.current = null;
  }, [shownRows]);
  const lastRow = turn.responses[turn.responses.length - 1];
  const answered = lastRow?.kind === "bubble" && lastRow.role === "assistant" && !lastRow.isStreaming && !!lastRow.text?.trim();
  // Every tool of the finished turn, so its Show me buttons repeat under the answer.
  const turnTools = useMemo<ActivityItem[]>(
    () =>
      answered
        ? turn.responses.flatMap((row): ActivityItem[] =>
            row.kind === "activity" ? row.items : row.kind === "tool" ? [{ kind: "tool", id: row.id, intent: row.intent, result: row.result }] : [],
          )
        : [],
    [answered, turn.responses],
  );
  const queryClass =
    "virtual-chat-message-list-row virtual-chat-turn-query" +
    (plan ? " has-plan" : "") +
    (plan && planOpen ? " is-plan-open" : "");

  return (
    <div className="virtual-chat-turn" data-chat-turn-id={turn.id}>
      {turn.query ? (
        <div className={queryClass}>
          <ChatRowView
            row={turn.query}
            editable={queryEditable}
            showSpeakButton={false}
            showContinue={false}
          />
          {plan ? (
            <ChatPlanPopup
              plan={plan}
              progress={env.chatPlanProgress}
              onOpenPlan={env.onOpenPlan}
              onStopTracking={env.onStopTrackingPlan}
              onOpenFile={env.onOpenFile}
              onOpenChange={setPlanOpen}
            />
          ) : null}
        </div>
      ) : null}
      {turn.responses.length > 0 ? (
        <div className="virtual-chat-turn-response" data-chat-turn-response={turn.id}>
          {firstShown > 0 ? <ShowEarlierSentinel hidden={firstShown} onShow={showEarlier} /> : null}
          {turn.responses.slice(firstShown).map((row) => (
            <div
              key={`row-${row.id}${row.kind === "bubble" && row.isStreaming ? "-s" : ""}`}
              className="virtual-chat-message-list-row"
            >
              <ChatRowView
                row={row}
                editable={false}
                showSpeakButton={row.id === speakRowId || (row.kind === "bubble" && row.role === "assistant")}
                showContinue={row.id === continueRowId}
              />
            </div>
          ))}
          {turnTools.length && lastRow?.kind === "bubble" ? <WebSources answer={lastRow.text} items={turnTools} /> : null}
          {turnTools.length ? <ShowMeButtons items={turnTools} className="virtual-chat-turn-showme" /> : null}
        </div>
      ) : null}
    </div>
  );
});

/** Shows TURN_ROW_PAGE more replies: the list presses it as the reader comes near (askOlder). */
function ShowEarlierSentinel({ hidden, onShow }: { hidden: number; onShow: () => void }) {
  return (
    <button type="button" className="virtual-chat-show-earlier" data-show-earlier onClick={onShow}>
      Show earlier ({hidden})
    </button>
  );
}

/** A drawn row's box, read from the element around it: a row out of view is skipped by the
 *  browser (content-visibility), and reading anything inside it lays that row out first, 0.3 s
 *  for a long turn. */
function rowBox(row: HTMLElement): DOMRect {
  return (row.parentElement ?? row).getBoundingClientRect();
}

function rowHasTool(row: ChatRow, toolId: string): boolean {
  return row.kind === "tool"
    ? toolActivityId(row.intent.tool) === toolId
    : row.kind === "activity" && row.items.some((item) => item.kind === "tool" && toolActivityId(item.intent.tool) === toolId);
}

/** Index of the last turn whose responses contain `rowId` (reverse scan, early exit). */
function turnIndexOfResponse(turns: ChatTurn[], rowId: string | null): number {
  if (rowId == null) return -1;
  for (let t = turns.length - 1; t >= 0; t--) {
    const responses = turns[t].responses;
    for (let i = responses.length - 1; i >= 0; i--) {
      if (responses[i].id === rowId) return t;
    }
  }
  return -1;
}

function turnIndexOfQuery(turns: ChatTurn[], rowId: string | null): number {
  if (rowId == null) return -1;
  for (let t = turns.length - 1; t >= 0; t--) {
    if (turns[t].query?.id === rowId) return t;
  }
  return -1;
}

const MeasuredChunk = memo(function MeasuredChunk({
  id,
  index,
  onHeight,
  children,
}: {
  /** The chunk's turn: its height is kept under it. */
  id: string;
  index: number;
  onHeight: (id: string, height: number) => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const report = () => onHeight(id, el.offsetHeight);
    report();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(report);
    observer.observe(el);
    return () => observer.disconnect();
  }, [id, onHeight]);
  return (
    <div ref={ref} className="virtual-chat-chunk" data-chat-chunk={index}>
      {children}
    </div>
  );
});

const isPlanTool = (name: string | undefined) =>
  name === "ducky_create_plan" || name === "ducky_update_plan";

function turnHasPlanTool(turn: ChatTurn): boolean {
  for (const row of turn.responses) {
    if (row.kind === "tool" && isPlanTool(row.intent.tool?.name)) return true;
    if (row.kind === "activity") {
      if (row.items.some((item) => item.kind === "tool" && isPlanTool(item.intent.tool?.name))) {
        return true;
      }
    }
  }
  return false;
}

export const VirtualChatMessageList = memo(forwardRef<VirtualChatMessageListHandle, VirtualChatMessageListProps>(
  function VirtualChatMessageList(
    {
      rows,
      showActivityPanel,
      activityHeaderOnly,
      activityStatusText = "",
      activityFocusText = "",
      showIdleTurnTimer = false,
      isWaitingOnLinked,
      waitingLinked,
      isAtBottom,
      hasNewBelow,
      editableRowId,
      composerMode,
      composerModel,
      setComposerModel,
      composerCodingAgent,
      setComposerCodingAgent,
      convId,
      captureAskKeys = true,
      askSession = null,
      onResend,
      onRestartFrom,
      onStop,
      onContinue,
      onAtBottomChange,
      onReachTop,
      olderState = "idle",
      earlierTurns = NO_TURNS,
      onJumpToLatest,
      onOpenChat,
      onStopLinked,
      onOpenFile,
      allChats,
      linkedAgents,
      duckyStyle,
      chatAi,
      activityLines,
      chatPlan,
      chatPlanProgress,
      planAllDone,
      onOpenPlan,
      onStopTrackingPlan,
      translateMessages = false,
    },
    ref,
  ) {
    const scrollerElRef = useRef<HTMLElement | null>(null);
    const contentElRef = useRef<HTMLDivElement | null>(null);
    const [scrollerReady, setScrollerReady] = useState(0);

    /**
     * Whether we auto-tail the bottom — the browser/terminal behavior: pinned to
     * the newest content while it streams in. Flips to false the instant the user
     * scrolls up, and back to true when they return to the bottom, so an in-flight
     * turn never yanks a scrolled-up reader back down.
     */
    const followingRef = useRef(true);
    const heightsRef = useRef<number[]>([]);
    /** Measured heights by turn id: older turns coming in above never mix them up. */
    const turnHeightsRef = useRef(new Map<string, number>());
    const turnIndexRef = useRef(new Map<string, number>());
    const hadViewportRef = useRef(false);
    const applyWindowRef = useRef<() => unknown>(() => {});
    const [win, setWin] = useState<{ start: number; end: number }>(() =>
      tailWindow(Math.ceil(groupChatRowsIntoTurns(rows).length / CHUNK_TURNS)),
    );
    const [padTick, setPadTick] = useState(0);

    const inputDirectionRef = useRef(0);
    const inputHeightRef = useRef(0);
    const scrollPositionRef = useRef({ top: 0, height: 0, viewport: 0 });
    const followFrameRef = useRef(0);
    const matchJumpRef = useRef(0);
    /** A dot of a message that isn't loaded yet: shown once its rows are here. */
    const pendingTurnRef = useRef<string | null>(null);
    const stopMatchJump = useCallback(() => {
      pendingTurnRef.current = null;
      if (matchJumpRef.current) cancelAnimationFrame(matchJumpRef.current);
      matchJumpRef.current = 0;
    }, []);
    useEffect(() => stopMatchJump, [stopMatchJump]);
    const onReachTopRef = useRef(onReachTop);
    onReachTopRef.current = onReachTop;
    const olderStateRef = useRef(olderState);
    olderStateRef.current = olderState;

    /** What the reader sees now: each drawn row in view with its distance from the top. */
    const rowsInView = useCallback((): { id: string; top: number; question: boolean }[] => {
      const scroller = scrollerElRef.current;
      const content = contentElRef.current;
      if (!scroller || !content || scroller.clientHeight <= 0) return [];
      const view = scroller.getBoundingClientRect();
      const seen: { id: string; top: number; question: boolean }[] = [];
      for (const el of content.querySelectorAll<HTMLElement>("[data-chat-row-id]")) {
        const box = rowBox(el);
        if (box.bottom <= view.top || box.top >= view.bottom) continue;
        // A question can stick to the top of the view: it says where the reader is only when alone.
        const question = el.classList.contains("virtual-chat-message-list-query");
        seen.push({ id: el.dataset.chatRowId ?? "", top: box.top - view.top, question });
      }
      return seen.sort((a, b) => Number(a.question) - Number(b.question));
    }, []);
    const putBack = useCallback((seen: readonly { id: string; top: number }[]): boolean => {
      const scroller = scrollerElRef.current;
      const content = contentElRef.current;
      if (!scroller || !content || !seen.length) return false;
      const drawn = new Map<string, HTMLElement>();
      for (const el of content.querySelectorAll<HTMLElement>("[data-chat-row-id]")) drawn.set(el.dataset.chatRowId ?? "", el);
      const row = seen.find((one) => drawn.has(one.id));
      if (!row) return false;
      const view = scroller.getBoundingClientRect();
      const moved = rowBox(drawn.get(row.id)!).top - view.top - row.top;
      const zoom = view.height / scroller.offsetHeight || 1; // Ctrl+wheel zoom scales the boxes
      if (Math.abs(moved) > 0.5) scroller.scrollTop += moved / zoom;
      scrollPositionRef.current = { top: scroller.scrollTop, height: scroller.scrollHeight, viewport: scroller.clientHeight };
      return true;
    }, []);
    /** What a reader further up saw at the last scroll or size change, and the scroll position then. */
    const lastSeenRef = useRef<{ top: number; seen: { id: string; top: number }[] } | null>(null);
    const noteSeen = useCallback(() => {
      lastSeenRef.current = followingRef.current ? null : { top: scrollerElRef.current?.scrollTop ?? 0, seen: rowsInView() };
    }, [rowsInView]);
    /** Rows above got another height and the browser left the scroll position as it was: it skips
     *  its own correction in a frame where a script scrolled. When it did correct, or the reader
     *  scrolled, the position is another one and nothing is done here. */
    const undoShift = useCallback(() => {
      const last = lastSeenRef.current;
      if (last && !followingRef.current && scrollerElRef.current?.scrollTop === last.top) putBack(last.seen);
    }, [putBack]);
    const holdPlace = useCallback(() => {
      const seen = followingRef.current ? [] : rowsInView();
      return () => { putBack(seen); };
    }, [putBack, rowsInView]);
    const isFollowing = useCallback(() => followingRef.current, []);

    /**
     * The one place that brings in more above: called for every scroll, size change, new page
     * and upward input. At the very top, or with a page too short to scroll, the browser sends
     * no scroll event, so waiting for one left the reader stuck there. `pressed`: the reader's
     * own input, which also tries again after a failed page.
     */
    const askOlder = useCallback((pressed = false) => {
      const scroller = scrollerElRef.current;
      const content = contentElRef.current;
      if (!scroller || !content || scroller.clientHeight <= 0 || dockLayoutBusy()) return;
      const short = scroller.scrollHeight <= scroller.clientHeight + 1;
      if (followingRef.current && !short) return;
      const reach = Math.max(REACH_TOP_PX, scroller.clientHeight * 2);
      // Rows of a long turn that are here but not drawn come first.
      const hidden = content.querySelectorAll<HTMLElement>("[data-show-earlier]");
      if (hidden.length) {
        const view = scroller.getBoundingClientRect();
        for (const el of hidden) {
          const box = el.getBoundingClientRect();
          if (box.bottom > view.top - reach && box.top < view.bottom) {
            el.click();
            return;
          }
        }
      }
      if (scroller.scrollTop >= reach || olderStateRef.current === "loading") return;
      if (olderStateRef.current === "error" && !pressed) return;
      onReachTopRef.current?.();
    }, []);

    const setFollowing = useCallback((following: boolean) => {
      if (!following && followFrameRef.current) {
        cancelAnimationFrame(followFrameRef.current);
        followFrameRef.current = 0;
      }
      if (followingRef.current === following) return;
      followingRef.current = following;
      onAtBottomChange(following);
    }, [onAtBottomChange]);

    const scrollToBottom = useCallback(() => {
      const scroller = scrollerElRef.current;
      if (!scroller || !followingRef.current || scroller.clientHeight <= 0 || dockLayoutBusy()) return;
      const height = scroller.scrollHeight;
      scroller.scrollTo({ top: height, behavior: "auto" });
      // Our own scroll (including a clamp after content shrinks) is not user input.
      scrollPositionRef.current = { top: scroller.scrollTop, height, viewport: scroller.clientHeight };
    }, []);

    const followLatest = useCallback(() => {
      stopMatchJump();
      inputDirectionRef.current = 0;
      setFollowing(true);
      if (followFrameRef.current) cancelAnimationFrame(followFrameRef.current);
      followFrameRef.current = requestAnimationFrame(() => {
        followFrameRef.current = 0;
        scrollToBottom();
        applyWindowRef.current();
      });
    }, [setFollowing, scrollToBottom, stopMatchJump]);

    const setScrollerRef = useCallback((node: HTMLDivElement | null) => {
      if (scrollerElRef.current === node) return;
      scrollerElRef.current = node;
      if (node) setScrollerReady((n) => n + 1);
    }, []);

    const footerRef = useRef<HTMLDivElement>(null);
    const flashActivity = useCallback(() => {
      const panel = footerRef.current?.querySelector<HTMLElement>(".agent-activity-panel");
      if (!panel) return;
      panel.classList.remove("is-flash");
      void panel.offsetWidth; // restart the animation
      panel.classList.add("is-flash");
      window.setTimeout(() => panel.classList.remove("is-flash"), 1600);
    }, []);
    useImperativeHandle(ref, () => ({ scrollToLatest: followLatest, flashActivity }), [followLatest, flashActivity]);
    // "Waiting for your answer" marker or tray entry: show this chat's first unanswered card.
    useEffect(() => subscribePendingCard(convId, () => {
      followLatest();
      requestAnimationFrame(() => requestAnimationFrame(() => {
        const card = contentElRef.current?.querySelector<HTMLElement>("[data-pending-card]");
        card?.scrollIntoView?.({ block: "nearest" });
      }));
    }), [convId, followLatest]);
    useEffect(() => { onAtBottomChange(followingRef.current); }, [scrollerReady, onAtBottomChange]);
    useEffect(() => () => { if (followFrameRef.current) cancelAnimationFrame(followFrameRef.current); }, []);

    // Play-audio only on the latest assistant text bubble — not every mid-turn status line.
    const lastSpeakRowId = useMemo(() => {
      for (let i = rows.length - 1; i >= 0; i--) {
        const row = rows[i];
        if (row.kind === "bubble" && row.role === "assistant" && row.text?.trim()) {
          return row.id;
        }
      }
      return null;
    }, [rows]);

    const endedLabel = useMemo(() => turnEndLabel(rows), [rows]);

    const lastIncompleteRowId = useMemo(() => {
      for (let i = rows.length - 1; i >= 0; i--) {
        const row = rows[i];
        if (row.kind === "bubble" && row.incomplete && !row.isStreaming) {
          return row.id;
        }
      }
      return null;
    }, [rows]);

    // Release following before the browser scrolls or measures lazy content.
    // Only deliberate downward input can re-engage it; layout/anchoring scroll
    // events must never reinterpret a reader's position as permission to follow.
    useEffect(() => {
      const scroller = scrollerElRef.current;
      if (!scroller) return;
      let frame = 0;
      let touchY: number | null = null;
      let draggingScrollbar = false;
      const intent = (direction: number) => {
        stopMatchJump();
        inputDirectionRef.current = direction;
        inputHeightRef.current = scroller.scrollHeight;
        if (direction < 0) {
          setFollowing(false);
          askOlder(true);
        } else if (direction > 0 && scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 1) setFollowing(true);
      };
      const onWheel = (event: WheelEvent) => {
        if (!event.ctrlKey && event.deltaY) intent(Math.sign(event.deltaY));
      };
      const onTouchStart = (event: TouchEvent) => { touchY = event.touches.length === 1 ? event.touches[0].clientY : null; };
      const onTouchMove = (event: TouchEvent) => {
        if (touchY === null || event.touches.length !== 1) return;
        const nextY = event.touches[0].clientY;
        if (nextY !== touchY) intent(Math.sign(touchY - nextY));
        touchY = nextY;
      };
      const onTouchEnd = () => { touchY = null; };
      const onKeyDown = (event: KeyboardEvent) => {
        if (event.defaultPrevented || event.altKey || event.metaKey) return;
        if (event.target instanceof Element && event.target.closest('input, textarea, select, button, [contenteditable="true"], [role="textbox"]')) return;
        if (["ArrowUp", "PageUp", "Home"].includes(event.key) || (event.key === " " && event.shiftKey)) intent(-1);
        else if (["ArrowDown", "PageDown", "End", " "].includes(event.key)) intent(1);
      };
      const onPointerDown = (event: PointerEvent) => {
        if (event.target !== scroller || event.button !== 0) return;
        const bounds = scroller.getBoundingClientRect();
        if (event.clientX < bounds.right - Math.max(12, bounds.width - scroller.clientWidth)) return;
        draggingScrollbar = true;
        stopMatchJump();
        setFollowing(false);
        inputDirectionRef.current = 0;
        inputHeightRef.current = scroller.scrollHeight;
      };
      const onPointerUp = () => { draggingScrollbar = false; };
      const onScroll = () => {
        if (scroller.clientHeight <= 0) return;
        const top = scroller.scrollTop;
        const previous = scrollPositionRef.current;
        if (draggingScrollbar && top !== previous.top) intent(Math.sign(top - previous.top));
        // Scrollbar/assistive scrolling can arrive without wheel or key events.
        // Detect moving up synchronously, but exclude native layout clamping.
        if (followingRef.current && top < previous.top - 0.5 && scroller.scrollHeight === previous.height && scroller.clientHeight === previous.viewport && previous.height - top - previous.viewport > AT_BOTTOM_THRESHOLD_PX) {
          inputDirectionRef.current = -1;
          setFollowing(false);
        }
        scrollPositionRef.current = { ...previous, top };
        if (frame) return;
        frame = window.requestAnimationFrame(() => {
          frame = 0;
          if (scroller.clientHeight <= 0) return;
          const height = scroller.scrollHeight;
          if (!followingRef.current && inputDirectionRef.current > 0 && height === inputHeightRef.current && height - scroller.scrollTop - scroller.clientHeight <= AT_BOTTOM_THRESHOLD_PX) setFollowing(true);
          scrollPositionRef.current = { top: scroller.scrollTop, height, viewport: scroller.clientHeight };
          noteSeen();
          applyWindowRef.current();
          askOlder();
        });
      };
      scroller.addEventListener("wheel", onWheel, { passive: true });
      scroller.addEventListener("touchstart", onTouchStart, { passive: true });
      scroller.addEventListener("touchmove", onTouchMove, { passive: true });
      scroller.addEventListener("touchend", onTouchEnd, { passive: true });
      scroller.addEventListener("touchcancel", onTouchEnd, { passive: true });
      scroller.addEventListener("keydown", onKeyDown);
      scroller.addEventListener("pointerdown", onPointerDown, { passive: true });
      window.addEventListener("pointerup", onPointerUp, { passive: true });
      window.addEventListener("pointercancel", onPointerUp, { passive: true });
      scroller.addEventListener("scroll", onScroll, { passive: true });
      return () => {
        scroller.removeEventListener("wheel", onWheel);
        scroller.removeEventListener("touchstart", onTouchStart);
        scroller.removeEventListener("touchmove", onTouchMove);
        scroller.removeEventListener("touchend", onTouchEnd);
        scroller.removeEventListener("touchcancel", onTouchEnd);
        scroller.removeEventListener("keydown", onKeyDown);
        scroller.removeEventListener("pointerdown", onPointerDown);
        window.removeEventListener("pointerup", onPointerUp);
        window.removeEventListener("pointercancel", onPointerUp);
        scroller.removeEventListener("scroll", onScroll);
        if (frame) window.cancelAnimationFrame(frame);
      };
    }, [scrollerReady, setFollowing, stopMatchJump, askOlder, noteSeen]);

    // Soft edge shadows while text is hidden above or below (chat.css, data-fade-*).
    useEffect(() => {
      const scroller = scrollerElRef.current;
      const host = scroller?.parentElement;
      if (!scroller || !host) return;
      return watchScrollFades(scroller, host, contentElRef.current);
    }, [scrollerReady]);

    // Auto-follow on real tail growth: a ResizeObserver on the content (and the
    // scroller, for pane resizes) fires once per actual height change, after
    // layout — instead of a scrollTo on every prop change every frame.
    useEffect(() => {
      const scroller = scrollerElRef.current;
      const content = contentElRef.current;
      if (!scroller || !content || typeof ResizeObserver === "undefined") return;
      let gutter = -1;
      const observer = new ResizeObserver(() => {
        // The scrollbar's real width (it varies by browser), so the CSS can keep the text the
        // same distance from both edges of the pane.
        const width = scroller.offsetWidth - scroller.clientWidth;
        if (width !== gutter) {
          gutter = width;
          scroller.style.setProperty("--chat-scrollbar-width", `${width}px`);
        }
        if (dockLayoutBusy() || scroller.clientHeight <= 0) return;
        if (followingRef.current) scrollToBottom();
        else {
          inputDirectionRef.current = 0;
          undoShift();
          noteSeen();
          scrollPositionRef.current = { top: scroller.scrollTop, height: scroller.scrollHeight, viewport: scroller.clientHeight };
        }
        applyWindowRef.current();
        askOlder();
      });
      observer.observe(content);
      observer.observe(scroller);
      return () => observer.disconnect();
    }, [scrollerReady, scrollToBottom, askOlder, noteSeen, undoShift]);

    // A page landed (it may have added no height at all) or the pane was just filled.
    const firstRowId = rows[0]?.id;
    useEffect(() => askOlder(), [firstRowId, olderState, askOlder]);

    const handleJumpToLatestClick = useCallback(() => {
      followLatest();
      onJumpToLatest();
    }, [followLatest, onJumpToLatest]);

    // Turn objects keep their identity across frames unless a row inside them
    // changed, so the memoized ChatTurnView skips every untouched turn.
    const prevTurnsRef = useRef<ChatTurn[]>([]);
    const turns = useMemo(() => {
      const next = reconcileTurns(prevTurnsRef.current, groupChatRowsIntoTurns(rows));
      prevTurnsRef.current = next;
      return next;
    }, [rows]);

    // Older rows arrived above the first one: move the window down with the turns it shows and
    // keep the reader where they were (below).
    // ponytail: assumes CHUNK_TURNS === 1 (a chunk is a turn).
    const prevTurnIdsRef = useRef<string[]>(turns.map((t) => t.id));
    const prevFirstRowRef = useRef<string | undefined>(rows[0]?.id);
    const heldRef = useRef<{ seen: { id: string; top: number }[]; top: number; height: number; passes: number } | null>(null);
    /** The row the reader was at: stays drawn when its turn grows above it. */
    const heldRowIdRef = useRef<string | null>(null);
    if (turns.length > 0 && prevFirstRowRef.current !== undefined && prevFirstRowRef.current !== rows[0]?.id) {
      const prev = prevTurnIdsRef.current;
      // A page can start mid-turn ("turn-lead-0"): line up on the first turn with a query, or on
      // the last turn when the page was all one turn.
      const anchor = prev.findIndex((id) => !id.startsWith("turn-lead-"));
      const at = anchor < 0 ? turns.length - 1 : turns.findIndex((t) => t.id === prev[anchor]);
      const added = at - (anchor < 0 ? prev.length - 1 : anchor);
      if (at >= 0 && added >= 0) {
        if (added > 0) setWin((w) => (w.end < 0 ? w : { start: w.start + added, end: w.end + added }));
        if (!followingRef.current) {
          // The page still shows the rows as they were before this render.
          // Their turn may be drawn anew: a row that crosses the top edge then has a guessed
          // height for a moment, so one that starts inside the view says better where they are.
          const inside = (one: { top: number; question: boolean }) => (one.question ? 2 : one.top >= 0 ? 0 : 1);
          const seen = rowsInView().sort((a, b) => inside(a) - inside(b));
          const { top, height } = scrollPositionRef.current;
          heldRef.current = { seen, top, height, passes: 0 };
          heldRowIdRef.current = seen.find((one) => turnIndexOfResponse(turns, one.id) >= 0)?.id ?? null;
        }
      }
    }
    prevFirstRowRef.current = rows[0]?.id;
    prevTurnIdsRef.current = turns.map((t) => t.id);
    if (followingRef.current) heldRowIdRef.current = null;
    const heldTurnIdx = turnIndexOfResponse(turns, heldRowIdRef.current);
    const heightsOfRef = useRef(convId);
    if (heightsOfRef.current !== convId) {
      heightsOfRef.current = convId;
      turnHeightsRef.current.clear();
    }
    useMemo(() => {
      heightsRef.current = turns.map((t) => turnHeightsRef.current.get(t.id) ?? ESTIMATE_CHUNK_PX);
      turnIndexRef.current = new Map(turns.map((t, i) => [t.id, i]));
    }, [turns]);

    const chunks = useMemo(() => {
      const out: ChatTurn[][] = [];
      for (let i = 0; i < turns.length; i += CHUNK_TURNS) out.push(turns.slice(i, i + CHUNK_TURNS));
      return out;
    }, [turns]);

    const winRef = useRef(win);
    winRef.current = win;
    const applyWindow = useCallback((): boolean => {
      const heights = heightsRef.current;
      const n = heights.length;
      if (n === 0) {
        setWin((prev) => (sameWindow(prev, { start: 0, end: -1 }) ? prev : { start: 0, end: -1 }));
        return false;
      }
      const el = scrollerElRef.current;
      // A hidden tab has no viewport. Preserve its measured window and reader
      // position instead of replacing it with the tail. First mount is already
      // initialized to a small tail window, so this never mounts all history.
      if (!el || el.clientHeight <= 0) {
        if (!hadViewportRef.current) {
          const next = tailWindow(n);
          setWin((prev) => (sameWindow(prev, next) ? prev : next));
        }
        return false;
      }
      hadViewportRef.current = true;
      let next = chatListWindowRange(el.scrollTop, el.clientHeight, heights, OVERSCAN_CHUNKS);
      if (followingRef.current) {
        const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
        next = distance > AT_BOTTOM_THRESHOLD_PX ? tailWindow(n) : { start: next.start, end: n - 1 };
      }
      setWin((prev) => (sameWindow(prev, next) ? prev : next));
      return !sameWindow(winRef.current, next);
    }, []);
    applyWindowRef.current = applyWindow;

    const onChunkHeight = useCallback(
      (id: string, height: number) => {
        if (dockLayoutBusy()) return;
        const h = heightsRef.current;
        const index = turnIndexRef.current.get(id);
        if (index === undefined || h[index] === height || height <= 0) return;
        h[index] = height;
        turnHeightsRef.current.set(id, height);
        // Native anchoring owns corrections above the reader. Adjusting
        // scrollTop here as well double-applies lazy height changes.
        setPadTick((t) => t + 1);
        // Older rows just went in and the reader isn't back in place yet: the layout effect does both.
        if (!heldRef.current) applyWindow();
      },
      [applyWindow],
    );

    useEffect(() => {
      const flush = () => {
        if (!scrollerElRef.current?.clientHeight) return;
        const root = contentElRef.current;
        if (root) {
          root.querySelectorAll<HTMLElement>("[data-chat-chunk]").forEach((node) => {
            const index = Number(node.dataset.chatChunk);
            if (!Number.isFinite(index)) return;
            const height = node.offsetHeight;
            const h = heightsRef.current;
            if (index >= h.length || height <= 0) return;
            h[index] = height;
            const id = prevTurnIdsRef.current[index];
            if (id) turnHeightsRef.current.set(id, height);
          });
        }
        setPadTick((t) => t + 1);
        if (followingRef.current) scrollToBottom();
        applyWindowRef.current();
      };
      window.addEventListener(DOCK_LAYOUT_IDLE_EVENT, flush);
      return () => window.removeEventListener(DOCK_LAYOUT_IDLE_EVENT, flush);
    }, [scrollToBottom]);

    useLayoutEffect(() => {
      hadViewportRef.current = false;
      setWin(tailWindow(chunks.length));
    }, [convId]);  

    useLayoutEffect(() => {
      const held = heldRef.current;
      if (!held) return;
      heldRef.current = null;
      const scroller = scrollerElRef.current;
      if (!scroller || followingRef.current) return;
      lastSeenRef.current = null;
      if (!putBack(held.seen)) {
        // None of those rows is drawn any more: the same distance from the bottom as before.
        scroller.scrollTop = scroller.scrollHeight - (held.height - held.top);
        scrollPositionRef.current = { top: scroller.scrollTop, height: scroller.scrollHeight, viewport: scroller.clientHeight };
      }
      // Other turns come into the window, with a real height for the guessed one: once more
      // after that render, which is still before anything is painted.
      if (applyWindow() && held.passes < 3) heldRef.current = { ...held, passes: held.passes + 1 };
    });

    useLayoutEffect(() => {
      if (followingRef.current) scrollToBottom();
      applyWindow();
    }, [chunks.length, scrollerReady, applyWindow, scrollToBottom]);

    const toolTarget = useToolActivityTarget(convId);
    const handledToolTarget = useRef(0);
    useEffect(() => {
      if (!toolTarget || handledToolTarget.current === toolTarget.serial) return;
      let index = -1;
      for (let i = turns.length - 1; i >= 0; i--) {
        if (turns[i].responses.some((row) => rowHasTool(row, toolTarget.toolId))) {
          index = i; break;
        }
      }
      if (index < 0) return; // History may still be loading.
      handledToolTarget.current = toolTarget.serial;
      const chunk = Math.floor(index / CHUNK_TURNS);
      followingRef.current = false;
      const scroller = scrollerElRef.current;
      if (scroller) scroller.scrollTop = heightsRef.current.slice(0, chunk).reduce((a, b) => a + b, 0);
      setWin({ start: Math.max(0, chunk - 1), end: Math.min(chunks.length - 1, chunk + 1) });
      requestAnimationFrame(() => {
        requestAnimationFrame(() => {
          if (handledToolTarget.current !== toolTarget.serial) return;
          const nodes = contentElRef.current?.querySelectorAll<HTMLElement>("[data-tool-activity-id]");
          const node = Array.from(nodes || []).reverse().find((el) => el.dataset.toolActivityId === toolTarget.toolId);
          node?.scrollIntoView?.({ block: "center" });
        });
      });
    }, [toolTarget, turns, chunks.length]);

    // A search hit clicked in the sidebar: bring its words to the middle of the view.
    const [revealRowId, setRevealRowId] = useState<string | null>(null);
    const jumpToMatch = useCallback(
      (place: ChatMatchPlace, query: string) => {
        stopMatchJump();
        inputDirectionRef.current = 0;
        setFollowing(false);
        setRevealRowId(place.rowId);
        let frames = 0;
        let still = 0;
        const step = () => {
          matchJumpRef.current = 0;
          const scroller = scrollerElRef.current;
          // The tab may still be coming on screen.
          if (scroller && scroller.clientHeight > 0) {
            if (place.tool) {
              requestToolActivity(convId, toolActivityId(place.tool)); // opens the card too
              return;
            }
            const el = Array.from(contentElRef.current?.querySelectorAll<HTMLElement>("[data-chat-row-id]") ?? [])
              .find((node) => node.dataset.chatRowId === place.rowId);
            const before = scroller.scrollTop;
            if (el) {
              const range = findMatchRange(el, query);
              if (range) markChatMatch(range);
              const box = range?.getBoundingClientRect?.() ?? el.getBoundingClientRect();
              const view = scroller.getBoundingClientRect();
              // Words not found on screen: the top of the message, which can be taller than the view.
              const at = range ? box.top + box.height / 2 : box.top;
              scroller.scrollTop = before + at - (view.top + scroller.clientHeight / 2);
              still = Math.abs(scroller.scrollTop - before) < 1 ? still + 1 : 0;
            } else {
              const all = prevTurnsRef.current;
              const index = all.findIndex((t) => t.query?.id === place.rowId || t.responses.some((r) => r.id === place.rowId));
              if (index < 0) return;
              const chunk = Math.floor(index / CHUNK_TURNS);
              scroller.scrollTop = heightsRef.current.slice(0, chunk).reduce((a, b) => a + b, 0);
              setWin({ start: Math.max(0, chunk - 1), end: Math.min(heightsRef.current.length - 1, chunk + 1) });
            }
          }
          if (still < MATCH_STILL_FRAMES && ++frames < MATCH_JUMP_FRAMES) matchJumpRef.current = requestAnimationFrame(step);
        };
        matchJumpRef.current = requestAnimationFrame(step);
      },
      [convId, setFollowing, stopMatchJump],
    );
    // A dot: its message at the top of the view, held there until the layout stands still.
    const jumpToTurn = useCallback(
      (rowId: string) => {
        stopMatchJump();
        inputDirectionRef.current = 0;
        setFollowing(false);
        const turnId = `turn-${rowId}`;
        if (!turnIndexRef.current.has(turnId)) {
          pendingTurnRef.current = rowId;
          onReachTopRef.current?.(Number(rowId));
          return;
        }
        let frames = 0;
        let still = 0;
        const step = () => {
          matchJumpRef.current = 0;
          const scroller = scrollerElRef.current;
          const index = turnIndexRef.current.get(turnId);
          if (!scroller || index === undefined) return;
          const el = Array.from(contentElRef.current?.querySelectorAll<HTMLElement>("[data-chat-turn-id]") ?? [])
            .find((node) => node.dataset.chatTurnId === turnId);
          const before = scroller.scrollTop;
          if (el) {
            const view = scroller.getBoundingClientRect();
            scroller.scrollTop = before + (el.getBoundingClientRect().top - view.top) / (view.height / scroller.offsetHeight || 1);
            still = Math.abs(scroller.scrollTop - before) < 1 ? still + 1 : 0;
          } else {
            scroller.scrollTop = heightsRef.current.slice(0, index).reduce((a, b) => a + b, 0);
            setWin({ start: Math.max(0, index - 1), end: Math.min(heightsRef.current.length - 1, index + 1) });
          }
          if (still < MATCH_STILL_FRAMES && ++frames < MATCH_JUMP_FRAMES) matchJumpRef.current = requestAnimationFrame(step);
        };
        matchJumpRef.current = requestAnimationFrame(step);
      },
      [setFollowing, stopMatchJump],
    );
    useEffect(() => {
      const rowId = pendingTurnRef.current;
      if (rowId !== null && turnIndexRef.current.has(`turn-${rowId}`)) jumpToTurn(rowId);
    }, [turns, jumpToTurn]);

    const matchTarget = useChatMatchTarget(convId);
    useEffect(() => {
      if (!matchTarget) return;
      if (chatMatchExpired(matchTarget)) {
        clearChatMatch(convId, matchTarget);
        return;
      }
      const place = findChatMatch(rows, matchTarget);
      if (place === "older") onReachTopRef.current?.(matchTarget.seq * ROW_ID_STEP); // its rows run this again
      else if (place) {
        clearChatMatch(convId, matchTarget);
        jumpToMatch(place, matchTarget.query);
      }
    }, [matchTarget, rows, convId, jumpToMatch]);
    const revealTurnIdx = useMemo(() => turnIndexOfResponse(turns, revealRowId), [turns, revealRowId]);

    const { topPad, bottomPad } = useMemo(() => {
      void padTick;
      const h = heightsRef.current;
      let top = 0;
      let bottom = 0;
      for (let i = 0; i < win.start; i++) top += h[i] ?? ESTIMATE_CHUNK_PX;
      for (let i = win.end + 1; i < chunks.length; i++) bottom += h[i] ?? ESTIMATE_CHUNK_PX;
      return { topPad: top, bottomPad: bottom };
    }, [win.start, win.end, chunks.length, padTick]);

    const editableTurnIdx = useMemo(() => turnIndexOfQuery(turns, editableRowId), [turns, editableRowId]);
    const speakTurnIdx = useMemo(() => turnIndexOfResponse(turns, lastSpeakRowId), [turns, lastSpeakRowId]);
    const continueTurnIdx = useMemo(
      () => turnIndexOfResponse(turns, lastIncompleteRowId),
      [turns, lastIncompleteRowId],
    );

    // Finished plans stay under the turns that created/updated them (scroll history).
    // Active plans are docked above the composer in ChatPane — not in this scroller.
    const planTurnIds = useMemo(() => {
      if (!planAllDone || chatPlan == null) return null;
      const ids = new Set<string>();
      for (const turn of turns) {
        if (turnHasPlanTool(turn)) ids.add(turn.id);
      }
      return ids;
    }, [turns, planAllDone, chatPlan]);

    const env = useMemo<ChatRowEnv>(
      () => ({
        convId,
        captureAskKeys,
        composerMode,
        composerModel,
        setComposerModel,
        composerCodingAgent,
        setComposerCodingAgent,
        onResend,
        onRestartFrom,
        onStop,
        onContinue,
        onOpenChat,
        onStopLinked,
        onOpenFile,
        allChats,
        linkedAgents,
        chatPlan,
        chatPlanProgress,
        activityFocusText,
        onOpenPlan,
        onStopTrackingPlan,
        isFollowing,
        holdPlace,
      }),
      [
        convId,
        captureAskKeys,
        composerMode,
        composerModel,
        setComposerModel,
        composerCodingAgent,
        setComposerCodingAgent,
        onResend,
        onRestartFrom,
        onStop,
        onContinue,
        onOpenChat,
        onStopLinked,
        onOpenFile,
        allChats,
        linkedAgents,
        chatPlan,
        chatPlanProgress,
        activityFocusText,
        onOpenPlan,
        onStopTrackingPlan,
        isFollowing,
        holdPlace,
      ],
    );

    const { sticky: stickyQuestions } = useStickyQuestions();
    const askSessionId = askSession?.id;
    const handleAskComplete = useCallback(
      (result: Parameters<typeof settleAskUser>[0]) => {
        if (askSessionId) settleAskUser(result, askSessionId);
      },
      [askSessionId],
    );

    return (
      <ChatRowEnvContext.Provider value={env}>
        <div
          className={`virtual-chat-message-list-root${stickyQuestions ? " is-sticky-questions" : ""}`}
          {...(translateMessages ? {} : { "data-no-translate": "" })}
        >
          <div
            ref={setScrollerRef}
            tabIndex={0}
            role="region"
            aria-label="Conversation messages"
            className="virtual-chat-message-list-scroller"
            data-chat-window={`${win.start}-${win.end}`}
          >
            <div ref={contentElRef} className="virtual-chat-message-list-content">
              {topPad > 0 ? (
                <div className="virtual-chat-window-spacer" style={{ height: topPad }} aria-hidden />
              ) : null}
              {chunks.map((chunk, c) =>
                c < win.start || c > win.end ? null : (
                  <MeasuredChunk key={chunk[0].id} id={chunk[0].id} index={c} onHeight={onChunkHeight}>
                    {chunk.map((turn, j) => {
                      const i = c * CHUNK_TURNS + j;
                      return (
                        <ChatTurnView
                          key={turn.id}
                          turn={turn}
                          queryEditable={i === editableTurnIdx}
                          speakRowId={i === speakTurnIdx ? lastSpeakRowId : null}
                          continueRowId={i === continueTurnIdx ? lastIncompleteRowId : null}
                          showPlan={planTurnIds?.has(turn.id) ?? false}
                          revealRowId={i === revealTurnIdx ? revealRowId : null}
                          heldRowId={i === heldTurnIdx ? heldRowIdRef.current : null}
                        />
                      );
                    })}
                  </MeasuredChunk>
                ),
              )}
              {bottomPad > 0 ? (
                <div className="virtual-chat-window-spacer" style={{ height: bottomPad }} aria-hidden />
              ) : null}
              {askSession ? (
                <div
                  className="virtual-chat-message-list-row virtual-chat-ask-row"
                  data-ask-session={askSession.id}
                  data-pending-card="question"
                >
                  <div className="virtual-chat-ask-panel">
                    <AskUserForm
                      questions={askSession.questions}
                      title={askSession.title}
                      queueAhead={askSession.queueAhead}
                      author={askSession.author}
                      captureKeys={captureAskKeys}
                      showDismiss
                      chatId={convId}
                      late={askSession.late}
                      onComplete={handleAskComplete}
                    />
                  </div>
                </div>
              ) : null}
              <ChatTerminalApprovals convId={convId} />
              <div className="virtual-chat-message-list-footer" ref={footerRef}>
                {showActivityPanel ? (
                  <AgentActivityPanel
                    lines={activityLines}
                    duckyStyle={duckyStyle}
                    chatCodingAgent={chatAi?.codingAgent}
                    chatProvider={chatAi?.provider}
                    chatModel={chatAi?.model}
                    headerOnly={activityHeaderOnly || showIdleTurnTimer}
                    isWaitingOnLinked={isWaitingOnLinked}
                    waitingTitle={waitingLinked.length === 1 ? waitingLinked[0].title : undefined}
                    waitingCount={waitingLinked.length}
                    autoExpand={!showIdleTurnTimer}
                    statusText={activityStatusText || activityFocusText}
                    chatId={convId}
                    showIdleTimer={showIdleTurnTimer}
                    endedLabel={endedLabel}
                  />
                ) : null}
                <div
                  className="virtual-chat-message-list-footer-spacer"
                  style={{ height: BOTTOM_SPACER_MIN_PX }}
                />
              </div>
            </div>
          </div>
          <ConversationScrollPeek
            turns={turns}
            earlier={earlierTurns}
            chunkHeights={heightsRef.current}
            turnsPerChunk={CHUNK_TURNS}
            scroller={scrollerElRef.current}
            heightsTick={padTick}
            onJump={jumpToTurn}
          />
          {olderState === "loading" && !isAtBottom ? (
            <div className="virtual-chat-older" role="status">Loading earlier messages…</div>
          ) : olderState === "error" ? (
            <button type="button" className="virtual-chat-older is-error" onClick={() => onReachTop?.()}>
              Earlier messages didn't load. Try again
            </button>
          ) : null}
          {!isAtBottom ? (
            <button
              type="button"
              onClick={handleJumpToLatestClick}
              title={hasNewBelow ? "New messages — jump to latest" : "Scroll to bottom"}
              aria-label={hasNewBelow ? "New messages — jump to latest" : "Scroll to bottom"}
              className={`virtual-chat-message-list-jump-btn${hasNewBelow ? " virtual-chat-message-list-jump-btn--has-new" : ""}`}
            >
              <Icons.ChevronDown />
              {hasNewBelow ? <span className="virtual-chat-message-list-jump-btn-badge" /> : null}
            </button>
          ) : null}
        </div>
      </ChatRowEnvContext.Provider>
    );
  },
));
