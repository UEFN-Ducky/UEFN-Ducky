import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ComponentPropsWithoutRef, type Ref } from "react";
import { ChatPaneEmptyState } from "./ChatPaneEmptyState";
import { CtrlWheelZoomRoot } from "./CtrlWheelZoomRoot";
import { DuckyParadeOverlay } from "./DuckyParade";
import { VirtualChatMessageList, type VirtualChatMessageListHandle } from "./VirtualChatMessageList";
import { buildActivityLines, splitTurnMessages } from "../utils/agentActivity";
import { appendStreamRow, buildCommittedChatRows, coalesceActivityRows, unansweredSteerIndex, type ChatRow } from "../utils/chatMessageGroups";

type Messages = Parameters<typeof splitTurnMessages>[0];
type Waiting = readonly { id: string; text: string }[];
const NO_WAITING: Waiting = [];

/** The chat's rows: committed history plus the live turn, regrouped only when messages change. */
export function useChatRowModel({
  messages,
  agentRunning,
  activeRunId,
  streamBuffer,
  streamThinking,
  streamThinkingStartedAt = null,
  streamThinkingDurationMs = null,
  waiting = NO_WAITING,
}: {
  messages: Messages;
  agentRunning: boolean;
  activeRunId: Parameters<typeof buildCommittedChatRows>[3];
  streamBuffer: string;
  streamThinking: string;
  streamThinkingStartedAt?: number | null;
  streamThinkingDurationMs?: number | null;
  /** Texts sent into the running turn that it hasn't taken in yet (the Queued bar's). */
  waiting?: Waiting;
}) {
  const { committed, turnMessages } = useMemo(
    () => splitTurnMessages(messages, agentRunning),
    [messages, agentRunning],
  );

  // Regroup history only when messages change — not on every text/thinking delta.
  const committedRows = useMemo(
    () => buildCommittedChatRows(committed, turnMessages, agentRunning, activeRunId),
    [committed, turnMessages, agentRunning, activeRunId],
  );

  const liveRows = useMemo(
    () =>
      agentRunning
        ? coalesceActivityRows(
            appendStreamRow(
              committedRows,
              streamBuffer,
              true,
              streamThinking,
              streamThinkingStartedAt,
              streamThinkingDurationMs,
            ),
          )
        : committedRows,
    [committedRows, streamBuffer, streamThinking, streamThinkingStartedAt, streamThinkingDurationMs, agentRunning],
  );

  // Only the most recent user message is editable/resendable (Cursor: edit mid-answer).
  const editableRowId = useMemo(() => {
    for (let i = liveRows.length - 1; i >= 0; i--) {
      const r = liveRows[i];
      if (r.kind === "bubble" && r.role === "user") return r.id;
    }
    return null;
  }, [liveRows]);

  // Taken in but not answered yet: its bubble says so. Kept as one object while the agent
  // thinks, so the bubble does not render again on every delta.
  const unansweredAt = agentRunning ? unansweredSteerIndex(liveRows) : -1;
  const unansweredRow = unansweredAt >= 0 ? liveRows[unansweredAt] : null;
  const unanswered = useMemo(
    (): ChatRow | null => (unansweredRow?.kind === "bubble" ? { ...unansweredRow, unanswered: true } : null),
    [unansweredRow],
  );
  const shownRows = useMemo(
    () => (unanswered ? liveRows.map((row, i) => (i === unansweredAt ? unanswered : row)) : liveRows),
    [liveRows, unanswered, unansweredAt],
  );

  // A message sent into the running turn shows at once, after everything said so far; the
  // turn's user_steered replaces it with the real bubble at its next step (Dec 11 2026: it
  // sat only in the Queued bar until then, minutes in a long step).
  const rows = useMemo(
    () =>
      agentRunning && waiting.length
        ? [
            ...shownRows,
            ...waiting.map((w): ChatRow => ({ kind: "bubble", id: `waiting-${w.id}`, role: "user", text: w.text, waiting: true })),
          ]
        : shownRows,
    [shownRows, waiting, agentRunning],
  );

  const hasInlineTurnContent =
    turnMessages.length > 0 || !!streamBuffer.trim() || !!streamThinking.trim();

  const activityLines = useMemo(
    () =>
      buildActivityLines(
        turnMessages,
        agentRunning ? streamBuffer : "",
        agentRunning ? streamThinking : "",
      ),
    [turnMessages, streamBuffer, streamThinking, agentRunning],
  );

  return { rows, editableRowId, hasInlineTurnContent, activityLines };
}

export type ChatRowsListProps = ComponentPropsWithoutRef<typeof VirtualChatMessageList>;

export interface ChatRowsProps {
  chatId: string;
  isFocus: boolean;
  isPopup: boolean;
  hydrated: boolean;
  loadError: string | null | undefined;
  messageCount: number;
  onRetry: () => void;
  isEmpty: boolean;
  /** An empty chat still shows the list when a question or command card waits in it. */
  showEmptyState: boolean;
  emptyState: ComponentPropsWithoutRef<typeof ChatPaneEmptyState>;
  onZoomChange: (zoom: number) => void;
  listRef: Ref<VirtualChatMessageListHandle>;
  list: ChatRowsListProps;
  /** A tab hidden longer than PARK_HIDDEN_MS unmounts its messages (rows stay in memory). */
  visible?: boolean;
}

export const PARK_HIDDEN_MS = 5 * 60_000;

/**
 * True once the pane has been hidden for PARK_HIDDEN_MS. Tracks the reader's
 * distance from the bottom while shown and restores it when the list remounts.
 */
function useParkedList(visible: boolean) {
  const [parked, setParked] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const fromBottomRef = useRef(0);

  useEffect(() => {
    if (visible) {
      setParked(false);
      return;
    }
    const timer = window.setTimeout(() => setParked(true), PARK_HIDDEN_MS);
    return () => window.clearTimeout(timer);
  }, [visible]);

  // Scroll events do not bubble; listen in the capture phase for the list's scroller.
  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const onScroll = (event: Event) => {
      const el = event.target as HTMLElement;
      if (el.clientHeight > 0) fromBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight;
    };
    root.addEventListener("scroll", onScroll, true);
    return () => root.removeEventListener("scroll", onScroll, true);
  }, []);

  // Remounted after parking: put the reader back where they were, measured from
  // the bottom (the list opens on its tail). ponytail: estimate-height windows can
  // land a few px off; a saved anchor row id would be exact if that ever matters.
  const wasParked = useRef(false);
  useLayoutEffect(() => {
    if (parked) {
      wasParked.current = true;
      return;
    }
    if (!wasParked.current || !visible) return;
    wasParked.current = false;
    const fromBottom = fromBottomRef.current;
    if (fromBottom <= 24) return;
    const frame = requestAnimationFrame(() => {
      const scroller = rootRef.current?.querySelector<HTMLElement>(".virtual-chat-message-list-scroller");
      if (scroller) scroller.scrollTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight - fromBottom);
    });
    return () => cancelAnimationFrame(frame);
  }, [parked, visible]);

  return { parked, rootRef };
}

/** The message area: Loading, a load error, the empty state, or the message list. */
export function ChatRows({
  chatId,
  isFocus,
  isPopup,
  hydrated,
  loadError,
  messageCount,
  onRetry,
  isEmpty,
  showEmptyState,
  emptyState,
  onZoomChange,
  listRef,
  list,
  visible = true,
}: ChatRowsProps) {
  const { parked, rootRef } = useParkedList(visible);
  return (
    <div
      ref={rootRef}
      className={`selectable-text chat-pane-content${isFocus ? " chat-pane-content--focus" : ""}${isPopup ? " chat-pane-content--popup" : ""}`}
    >
      <CtrlWheelZoomRoot
        className={`chat-pane-inner${isEmpty || !hydrated ? " chat-pane-inner--empty" : ""}`}
        storageKey={`uefn-panel-chat-zoom:${chatId}`}
        onZoomChange={onZoomChange}
      >
        {!hydrated ? (
          <DuckyParadeOverlay label="Loading" />
        ) : loadError && messageCount === 0 ? (
          <div className="chat-pane-load-error" role="alert">
            <p>{loadError}</p>
            <button type="button" className="settings-btn general-tab-btn-primary" onClick={onRetry}>
              Retry
            </button>
          </div>
        ) : showEmptyState ? (
          <ChatPaneEmptyState {...emptyState} />
        ) : parked ? null : (
          <VirtualChatMessageList ref={listRef} {...list} />
        )}
      </CtrlWheelZoomRoot>
    </div>
  );
}
