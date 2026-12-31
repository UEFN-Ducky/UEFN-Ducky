import { useCallback, useEffect, useReducer, useRef, useState } from "react";

import type { AgentEvent, ChatMessage, MessageAttachmentDto } from "../types/panel";

import { getCachedChatMessages, setCachedChatMessages } from "./chatMessagesCache";
import { CHAT_LOAD_TIMEOUT_MS, ChatLoadTimeout, fetchChatRows, firstLoadReport, spliceTail, withTimeout } from "./chatRowsFetch";
import { getApi } from "./usePanelApi";
import { useAgentEventSubscription } from "./useAgentEventBus";
import { REMOTE_RESYNC } from "../remote/protocol";
import {
  chatRunReducer,
  initialRunState,
  isRunActive,
  type RunState,
} from "./chatRun/chatRunReducer";
import { installBackgroundRuns, markChatMounted, snapshotOf } from "./chatRun/backgroundRuns";
import { markChatTurnIdle, markChatTurnRunning } from "./chatTurnTimer";
import { setRoutedModel } from "./routedModel";
import { prefixSpeaker } from "../utils/agentActivity";

/**
 * The one chat message pipeline — a thin controller around {@link chatRunReducer}.
 *
 *   backend load_messages(convId) ──► dispatch(loaded) ──┐
 *   agent events ──► dispatch(agentEvent) ───────────────┤
 *   send / stop / scroll ──► dispatch(...) ──────────────┼─► chatRunReducer ─► state
 *   running-set poll ──► dispatch(reconcile) ────────────┘         │
 *                                                                  └─► cache (instant tab restore)
 *
 * ALL run + message-tail state lives in the reducer. This hook only does I/O:
 * fetch the conversation, subscribe to the event bus, poll the backend to un-stick
 * a stalled run, and mirror the view into the cache. Every result is turned back
 * into a reducer action, so there is exactly one place that decides what the run
 * is doing. The public API returned here is unchanged, so ChatPane is untouched.
 */

/** How long a run must stay silent AND absent from the global running-set before
 *  we do one authoritative liveness check. Must comfortably exceed the
 *  useRunningAgents poll interval so a live-but-quiet run is confirmed first. */
const RECONCILE_GRACE_MS = 15000;

/** A chat load slower than this is written to Settings → Errors. */
const SLOW_CHAT_LOAD_MS = 10_000;

/** The chat's size on a slow/timed-out code, so a long chat can be told from a queued panel API. */
function sizeTag(rows: number): string {
  return rows < 100 ? "short" : rows <= 500 ? "mid" : "long";
}

/** A reload of a chat already on screen (every finished turn) fetches only this many
 *  newest rows: a team lead's 2,000-row chat took 12-27 s to re-send in full (Oct 24 2026). */
const RELOAD_TAIL_ROWS = 300;

/** Opening a chat with nothing on screen yet fetches only this many newest rows, so a
 *  300-751 message chat shows in under a second (10-24 s whole, Nov 2 2026); older rows
 *  come from loadOlder as the reader scrolls up. */
const FIRST_PAGE_ROWS = 80;

/** A chat tab hidden this long with no run lets go of its rows and what is drawn from them.
 *  Every visited tab stays mounted (EditorGroupPane keeps them), and ten long chats opened
 *  one after another held the page at +70 MB after going back to an empty chat (Dec 10 2026).
 *  Shown again, it takes the rows from the chat cache, else loads the newest page. */
export const HIDDEN_RELEASE_MS = 2 * 60_000;

/** The load of the rows above the oldest one shown. */
export type OlderState = "idle" | "loading" | "error";

/** Row id of the oldest saved message shown (live rows have "opt-N" ids). */
export function oldestSavedId(messages: readonly ChatMessage[]): number | undefined {
  return messages.find((m) => typeof m.id === "number")?.id as number | undefined;
}

/** Seed reducer state from the in-memory cache so a tab switch restores instantly.
 *  ChatPane is keyed by chat.id, so chatId is constant for the hook's lifetime and
 *  this runs exactly once per mount. */
function initFromCache(arg: { chatId: string; externalRunning: boolean }): RunState {
  const cached = getCachedChatMessages(arg.chatId);
  if (!cached) return { ...initialRunState, externalRunning: arg.externalRunning };
  // Kept current by backgroundRuns while the tab was away.
  if (cached.run) return { ...cached.run, externalRunning: arg.externalRunning };
  return {
    ...initialRunState,
    externalRunning: arg.externalRunning,
    messages: cached.messages,
    stream: cached.streamBuffer,
    thinking: cached.streamThinking ?? "",
    status: cached.optimisticRunning ? "running" : "idle",
    runId: cached.activeRunId,
    stopped: cached.stoppedRun,
    hasNewBelow: cached.hasNewBelow,
    atBottom: cached.isAtBottom,
  };
}

export function useChatMessages(chatId: string, visible: boolean, isAgentRunning: boolean) {
  const [state, dispatch] = useReducer(chatRunReducer, { chatId, externalRunning: isAgentRunning }, initFromCache);
  const [hydrated, setHydrated] = useState(() => !!getCachedChatMessages(chatId));
  // Set when a load failed or timed out, so the pane offers Retry instead of spinning.
  const [loadError, setLoadError] = useState("");

  // A ref mirror so visibility/mount effects can read the latest run state without
  // re-subscribing on every keystroke of the stream.
  const stateRef = useRef(state);
  stateRef.current = state;

  const loadSeqRef = useRef(0);
  const lastLoadedAtRef = useRef(0);
  // The rows were let go while hidden (HIDDEN_RELEASE_MS); the next show brings them back.
  const releasedRef = useRef(false);

  // While this pane is mounted it applies the chat's events itself; once it is
  // gone backgroundRuns keeps the cached run state current (see backgroundRuns.ts).
  useEffect(() => {
    installBackgroundRuns();
    return markChatMounted(chatId);
  }, [chatId]);

  // The single load path: fetch the whole conversation, hand it to the reducer,
  // which decides merge-vs-replace based on whether a run is in flight.
  const load = useCallback(async () => {
    const api = getApi();
    if (!api) {
      setHydrated(true);
      return;
    }
    const seq = ++loadSeqRef.current;
    const startedAt = performance.now();
    // Settings → Errors gets a line for loads that fail or crawl, so a chat stuck on
    // Loading always leaves a trace (the chat's short id and timing, never its text).
    // The source says which (slow, timed out, failed): it is also the anonymous error code,
    // and "chat" alone (102 in a week on 7 PCs) could not tell a slow load from a broken one.
    // Slow and timed-out codes carry the chat's size (`chat_slow.long`); the once-per-chat
    // gate stays on the base kind.
    const report = (source: "chat_slow" | "chat_timeout" | "chat_failed", text: string, size = "") => {
      if (!firstLoadReport(source, chatId)) return;
      const code = size ? `${source}.${size}` : source;
      void Promise.resolve(api.report_ui_error?.(code, text)).catch(() => undefined);
    };
    try {
      const shown = stateRef.current.messages.some((m) => typeof m.id === "number");
      // Only the newest page, never the whole chat: an 867-message chat sent in full took
      // 16 s to open, and every open tab holding its full transcript ran WebView2 out of
      // memory (Oct 2026). Older rows come one page at a time from loadOlder.
      const limit = shown ? RELOAD_TAIL_ROWS : FIRST_PAGE_ROWS;
      const page = await fetchChatRows(chatId, CHAT_LOAD_TIMEOUT_MS, limit);
      const rows = shown ? spliceTail(stateRef.current.messages, page, limit) ?? page : page;
      const tookMs = performance.now() - startedAt;
      if (tookMs > SLOW_CHAT_LOAD_MS) {
        report("chat_slow", `Chat ${chatId.slice(0, 8)} took ${(tookMs / 1000).toFixed(1)}s to load (${rows.length} messages).`, sizeTag(rows.length));
      }
      if (seq !== loadSeqRef.current) return; // a newer load superseded this one
      lastLoadedAtRef.current = Date.now();
      setLoadError("");
      releasedRef.current = false;
      dispatch({ type: "loaded", rows });
    } catch (err) {
      const timedOut = err instanceof ChatLoadTimeout;
      const shownCount = stateRef.current.messages.length;
      report(
        timedOut ? "chat_timeout" : "chat_failed",
        `Chat ${chatId.slice(0, 8)} didn't load: ${
          timedOut ? `no reply after ${Math.round(CHAT_LOAD_TIMEOUT_MS / 1000)}s` : err instanceof Error ? err.message : String(err)
        }.`,
        timedOut ? (shownCount ? sizeTag(shownCount) : "unknown") : "",
      );
      // Keep the cached conversation on transient failures; a later reload retries.
      if (seq === loadSeqRef.current) {
        setLoadError(timedOut ? "This chat is taking too long to load." : "This chat couldn't be loaded.");
      }
    } finally {
      if (seq === loadSeqRef.current) setHydrated(true);
    }
  }, [chatId]);

  // The list came near its top: the page of saved rows before the oldest one shown. Row ids
  // are message index * ROW_ID_STEP + row, so the chat's first row is id 0 and nothing is older.
  // With `until`, page after page up to that row, shown together (a dot of a message that isn't
  // loaded yet). Asked while a page is on its way, that load goes on to it.
  const olderBusyRef = useRef(false);
  const noOlderBeforeRef = useRef<number | null>(null);
  const olderUntilRef = useRef(Infinity);
  const [olderState, setOlderState] = useState<OlderState>("idle");
  const loadOlder = useCallback(async (until?: number) => {
    if (until !== undefined) olderUntilRef.current = Math.min(olderUntilRef.current, until);
    if (olderBusyRef.current) return;
    const first = oldestSavedId(stateRef.current.messages);
    if (first === undefined) {
      // Only live rows are left of a trimmed turn: the reload puts the saved ones back above them.
      // (At most every 5 s: a saved copy that lags behind changes nothing yet.)
      if (stateRef.current.trimmed && Date.now() - lastLoadedAtRef.current > 5_000) void load();
      return;
    }
    if (first <= 0 || first === noOlderBeforeRef.current) {
      olderUntilRef.current = Infinity;
      return;
    }
    olderBusyRef.current = true;
    setOlderState("loading");
    const pages: ChatMessage[][] = [];
    let oldest = first;
    let failed = false;
    try {
      do {
        const page = await fetchChatRows(chatId, CHAT_LOAD_TIMEOUT_MS, RELOAD_TAIL_ROWS, oldest);
        if (page.length) {
          pages.unshift(page);
          oldest = page[0].id as number;
        }
        // A short page reached the start of the chat.
        if (page.length < RELOAD_TAIL_ROWS) {
          noOlderBeforeRef.current = oldest;
          break;
        }
      } while (oldest > olderUntilRef.current);
      olderUntilRef.current = Infinity;
    } catch {
      failed = true; // the list offers Retry, which goes on to the same row
    }
    olderBusyRef.current = false;
    if (pages.length) dispatch({ type: "older", rows: pages.flat(), before: first });
    setOlderState(failed ? "error" : "idle");
  }, [chatId, load]);

  // Keep the reducer's mirror of the global running-set in sync with the prop.
  const wasRunningRef = useRef(isAgentRunning);
  useEffect(() => {
    dispatch({ type: "externalRunning", running: isAgentRunning });
    const ended = wasRunningRef.current && !isAgentRunning;
    wasRunningRef.current = isAgentRunning;
    // The app says this chat's run is over and this pane is idle: take the saved copy once
    // more. A load while the app still listed the run was merged with the live rows, and a
    // pane that missed the turn's last events has nothing else to tell it the reply is there.
    const s = stateRef.current;
    if (ended && s.status === "idle" && !s.stopped && s.atBottom) void load();
  }, [isAgentRunning, load]);

  // Latch the shared turn clock as soon as this pane knows a run is live
  // (covers the gap before the first agent event hits the global running-set).
  const runActive = isRunActive(state);
  useEffect(() => {
    if (runActive) markChatTurnRunning(chatId);
    else markChatTurnIdle(chatId);
  }, [chatId, runActive]);

  // Fetch the conversation once on mount (even while hidden, so a background pane
  // is ready). A run in flight keeps its optimistic tail; loaded() merges.
  //
  // A pane restored from the cache as "running" was unmounted (closed or moved
  // between editor groups; inactive open tabs stay mounted), so it may not know
  // how the run ended. Ask the backend first: a run that finished while the tab
  // was away goes idle at once and reconcile's reload pulls the final copy,
  // instead of showing the stale "Running tools…" until the 15 s reconcile grace.
  useEffect(() => {
    let cancelled = false;
    const restoredRunning = stateRef.current.status === "running";
    void (async () => {
      const api = getApi();
      if (restoredRunning && api?.list_running_agents) {
        try {
          const live = (await withTimeout(api.list_running_agents(), 5_000)).includes(chatId);
          if (cancelled) return;
          dispatch({ type: "reconcile", running: live });
          if (!live) return; // reconcile bumped reloadToken: that reload replaces the tail
        } catch {
          // Fall through to the normal load; the reconcile timer still covers it.
        }
      }
      if (!cancelled) void load();
    })();
    return () => {
      cancelled = true;
      loadSeqRef.current += 1;
    };
  }, [chatId, load]);

  // Safety-net refresh when the pane (re)appears while idle and pinned to the
  // bottom — catches anything missed while hidden without yanking a scrolled-up
  // reader. Mounted hidden panes still receive live events, so rapid switching
  // needs no disk/bridge round trip. Refresh only after a minute without a load.
  const wasVisibleRef = useRef(visible);
  useEffect(() => {
    const becameVisible = visible && !wasVisibleRef.current;
    wasVisibleRef.current = visible;
    if (becameVisible && releasedRef.current) {
      // Back from a release: the cache's copy at once when it still has one, then the newest page.
      const cached = getCachedChatMessages(chatId);
      if (cached?.messages.length) {
        releasedRef.current = false;
        dispatch({ type: "loaded", rows: cached.messages });
        setHydrated(true);
      }
      void load();
      return;
    }
    const s = stateRef.current;
    if (becameVisible && Date.now() - lastLoadedAtRef.current >= 60_000 && s.status === "idle" && s.atBottom && !s.stopped) {
      void load();
    }
    // Back on screen mid-run: while it was away the app sent this chat a status line, not
    // its tool rows. The saved copy of the turn fills them in (mergeCommitted). A trimmed
    // pane gets its older rows back the same way, whether or not the turn still runs.
    if (becameVisible && (isRunActive(s) || s.trimmed)) void load();
  }, [chatId, visible, load]);

  // Hidden long enough with the reader at the bottom: let go of the rows. A run keeps its
  // newest ones, and all go at the next look once it has ended (a timer that looked only
  // once kept every row of a turn that ended in a hidden tab). A scrolled-up reader keeps
  // their place.
  useEffect(() => {
    if (visible) return;
    const timer = window.setInterval(() => {
      const s = stateRef.current;
      if (s.status === "running") dispatch({ type: "trim" });
      if (s.status !== "idle" || s.stopped || !s.atBottom || !s.messages.length) return;
      releasedRef.current = true;
      loadSeqRef.current += 1; // a load still in flight must not put the rows back
      setHydrated(false);
      dispatch({ type: "release" });
    }, HIDDEN_RELEASE_MS);
    return () => window.clearInterval(timer);
  }, [visible]);

  // The same when the whole window was covered or minimized and is shown again: the pane
  // stayed mounted, so nothing else reloads it, and the turn showed only "Working · 462s".
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onShown = () => {
      if (!document.hidden && visibleRef.current && isRunActive(stateRef.current)) void load();
    };
    document.addEventListener("visibilitychange", onShown);
    return () => document.removeEventListener("visibilitychange", onShown);
  }, [load]);

  // Command channel: the reducer bumps reloadToken whenever a transition wants the
  // canonical backend copy pulled (context change, run finished at bottom,
  // cancel, reconcile clear). Only act on increments, not the initial value.
  const lastReloadRef = useRef(state.reloadToken);
  useEffect(() => {
    if (state.reloadToken === lastReloadRef.current) return;
    lastReloadRef.current = state.reloadToken;
    void load();
  }, [state.reloadToken, load]);

  // Reconcile a run we believe is streaming against the backend — the safety net
  // for a missed agent_stopped event or a stale cache after remount.
  //
  // We lean on the ONE global running-set poller (useRunningAgents) instead of a
  // second continuous poll: this effect only arms while status === "running" AND
  // the global set doesn't list this chat. Any activity event (text/thinking/tool)
  // or the global poll re-adds the chat → isAgentRunning flips true → this effect
  // tears the timer down, so a live run is never touched. Only if the chat stays
  // silent and unlisted past a full poll cycle do we make ONE authoritative check
  // and, if it's really gone, clear. The "sending" state is excluded entirely so a
  // freshly sent run (whose worker thread may still be spinning up) is never a
  // candidate here.
  useEffect(() => {
    if (state.status !== "running" || isAgentRunning) return;
    let cancelled = false;
    let timer = 0;
    const check = async () => {
      const api = getApi();
      if (!api?.list_running_agents) {
        if (!cancelled) dispatch({ type: "reconcile", running: false });
        return;
      }
      // A failed or empty answer (a blip, a 502) is "unknown": ask again later instead of
      // leaving the pane "running" forever with an unhandled rejection.
      let ids: unknown;
      try {
        ids = await withTimeout(api.list_running_agents(), 5_000);
      } catch {
        ids = undefined;
      }
      if (cancelled) return;
      if (!Array.isArray(ids)) {
        timer = window.setTimeout(() => void check(), RECONCILE_GRACE_MS);
        return;
      }
      dispatch({ type: "reconcile", running: ids.includes(chatId) });
    };
    timer = window.setTimeout(() => void check(), RECONCILE_GRACE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [chatId, state.status, isAgentRunning]);

  // Mirror the live view into the cache so a tab switch / hidden→visible pane
  // restores instantly (the backend file stays the source of truth).
  // A released pane keeps the cache's last copy (the cache bounds it) instead of an empty one.
  useEffect(() => {
    if (releasedRef.current && !state.messages.length) return;
    setCachedChatMessages(chatId, snapshotOf(state));
  }, [chatId, state]);

  // Single live path: every agent event for this chat becomes one reducer action.
  // dispatch is stable, so this subscription is installed once and never churns.
  const onEvent = useCallback(
    (event: AgentEvent) => {
      // Phone link back after a drop: this chat's events meanwhile never arrived. Ask
      // whether its run is still going (else it stays "Running…"), then pull the tail.
      if (event.type === REMOTE_RESYNC) {
        void (async () => {
          const api = getApi();
          if (stateRef.current.status === "running" && api?.list_running_agents) {
            try {
              const live = (await withTimeout(api.list_running_agents(), 5_000)).includes(chatId);
              dispatch({ type: "reconcile", running: live });
              if (!live) return; // reconcile bumped reloadToken: that reload pulls the tail
            } catch {
              // Load anyway; the reconcile timer still covers the run state.
            }
          }
          void load();
        })();
        return;
      }
      if (event.conv_id && event.conv_id !== chatId) return;
      // A write warning is for the chat that wrote; one with no chat (a disk change) is no chat's.
      if (event.type === "file_guard" && event.conv_id !== chatId) return;
      if (event.type === "status" && event.routed_model) setRoutedModel(chatId, event.routed_model);
      dispatch({ type: "agentEvent", event });
    },
    [chatId, load],
  );
  useAgentEventSubscription(chatId, onEvent, [onEvent]);

  const appendUserMessage = useCallback((text: string, attachments?: MessageAttachmentDto[]) => {
    dispatch({ type: "send", text, attachments });
  }, []);

  const continueInterrupted = useCallback(() => {
    dispatch({ type: "continue" });
  }, []);

  const rewindAndAppendUser = useCallback((text: string, attachments?: MessageAttachmentDto[]) => {
    dispatch({ type: "resend", text, attachments });
  }, []);

  const setActiveRunId = useCallback((runId: string) => {
    dispatch({ type: "sendAccepted", runId });
  }, []);

  const invalidateActiveRun = useCallback(() => {
    dispatch({ type: "invalidate" });
  }, []);

  const onAtBottomChange = useCallback((atBottom: boolean) => {
    dispatch({ type: "atBottom", atBottom });
  }, []);

  const clearStream = useCallback(() => {
    dispatch({ type: "clearStream" });
  }, []);

  const stopRun = useCallback(() => {
    dispatch({ type: "stop" });
  }, []);

  const stopOptimistic = useCallback(() => {
    dispatch({ type: "stopOptimistic" });
  }, []);

  return {
    messages: state.messages,
    streamBuffer: state.stream,
    streamThinking: state.thinking,
    streamThinkingStartedAt: state.thinkingStartedAt,
    streamThinkingDurationMs: state.thinkingDurationMs,
    streamStatus: prefixSpeaker(state.statusAuthor, state.statusText),
    streamFocus: state.focusText,
    hydrated,
    loadError,
    agentRunning: isRunActive(state),
    activeRunId: state.runId,
    optimisticRunning: state.status !== "idle",
    hasNewBelow: state.hasNewBelow,
    isAtBottom: state.atBottom,
    reloadMessages: load,
    loadOlder,
    olderState,
    appendUserMessage,
    continueInterrupted,
    rewindAndAppendUser,
    setActiveRunId,
    invalidateActiveRun,
    onAtBottomChange,
    clearStream,
    stopOptimistic,
    stopRun,
  };
}
