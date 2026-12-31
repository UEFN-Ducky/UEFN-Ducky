import { useSyncExternalStore } from "react";

import type { AgentEvent, AutomationRunDto, PanelPushEvent } from "../types/panel";
import { subscribeAgentEvents } from "./useAgentEventBus";
import { subscribePanelPush } from "./usePanelPushBus";
import { getApi } from "./usePanelApi";
import { getBackgroundJobs, upsertBackgroundJob } from "./backgroundActivity";
import { workflowIdFromJobId } from "./graphActivity";
import { REMOTE_RESYNC } from "../remote/protocol";
import { setVisibleInterval } from "../utils/visibleInterval";

/** Tray title for a run: always says it is a workflow, and which (runner.workflow_run_title). */
export function workflowRunTitle(name: string | undefined): string {
  const clean = String(name || "").trim();
  return `Workflow: ${clean && clean !== "Untitled" && clean !== "Workflow" ? clean : "Unnamed workflow"}`;
}

/**
 * The workflow a chat's ducky is running, step by step, for the card above the plan.
 *
 * The runner's `workflow_run` start event names the calling chat, the workflow and its
 * happy-path steps; `workflow_step` events then say which step runs and how it ended.
 * Kept at module level so it follows the run while the chat's tab is not mounted.
 * The events can reach either UI bus, so applying one twice changes nothing.
 */

export type WorkflowStepState =
  "pending" | "running" | "ok" | "error" | "stopped";

export interface ChatWorkflowStep {
  node: string;
  label: string;
  type: string;
  state: WorkflowStepState;
  error?: string;
  /** Ran but is not on the happy path (a failure report, a fix step). */
  extra?: boolean;
  /** When it last started / finished (ms), for the time a long step has taken. */
  startedAt?: number;
  endedAt?: number;
  /** Live terminal output of a terminal step (bounded snapshot) and its session. */
  output?: string;
  sessionId?: string;
}

export interface ChatWorkflowRun {
  workflowId: string;
  run: string;
  name: string;
  state: "running" | "done" | "error" | "stopped";
  error?: string;
  steps: ChatWorkflowStep[];
  /** Node id of the step running now ("" when none). */
  current: string;
  startedAt: number;
  endedAt?: number;
  /** Saved steps and output values for this execution. */
  result?: AutomationRunDto;
}

type WorkflowEvent = PanelPushEvent;

const byRun = new Map<string, ChatWorkflowRun>();
const clearedRuns = new Set<string>();
const dismissedCards = new Set<string>();
const cardKey = (chat: string, run: string) => JSON.stringify([chat, run]);
const eventListeners = new Set<(event: PanelPushEvent) => void>();
const latestEvents = new Map<string, PanelPushEvent>();
const snapshots = new Map<string, ChatWorkflowRun[]>();
const EMPTY: ChatWorkflowRun[] = [];
const runToChat = new Map<string, string>();
const listeners = new Set<() => void>();
const NO_CHATS: ReadonlySet<string> = new Set();
let runningChats: ReadonlySet<string> | null = null;
let installed = false;
/**
 * Finished runs kept per workflow, as many as its saved history holds. Every run and its
 * events (a terminal step's output is up to 16,000 characters) used to stay until the app
 * closed, so a scheduled or looping workflow grew this all day.
 */
const FINISHED_RUNS_KEPT = 20;
/** Runs let go for age: the run snapshot lists them for a day and must not bring them back. */
const droppedRuns = new Set<string>();

function dropOldRuns(workflowId: string): void {
  const finished = [...byRun.values()]
    .filter((run) => run.workflowId === workflowId && run.state !== "running")
    .sort((a, b) => a.startedAt - b.startedAt);
  const old = finished.slice(0, Math.max(0, finished.length - FINISHED_RUNS_KEPT));
  if (!old.length) return;
  for (const { run } of old) {
    droppedRuns.add(run);
    byRun.delete(run);
    runToChat.delete(run);
  }
  for (const [key, event] of latestEvents) if (droppedRuns.has(String(event.run || ""))) latestEvents.delete(key);
}

function emit(): void {
  snapshots.clear();
  runningChats = null;
  for (const listener of listeners) listener();
}

function stepState(raw: string | undefined): WorkflowStepState {
  return raw === "ok" || raw === "error" || raw === "stopped" ? raw : "running";
}

export function applyWorkflowEvent(event: WorkflowEvent): void {
  const run = String(event.run || "");
  if (!run || clearedRuns.has(run) || droppedRuns.has(run)) return;
  const eventKey = [event.id, run, event.type, event.node, event.source, event.type === "workflow_run" ? event.state : ""].join(":");
  const previous = latestEvents.get(eventKey);
  const replayFinish = event.type === "workflow_run" && event.state !== "started" && byRun.get(run)?.state === "running";
  if (!replayFinish && previous?.workflow_sequence && event.workflow_sequence && event.workflow_sequence <= previous.workflow_sequence) return;
  if (!replayFinish && JSON.stringify(previous) === JSON.stringify(event)) return;
  latestEvents.set(eventKey, event);
  for (const listener of eventListeners) listener(event);
  if (event.type === "workflow_run" && event.state === "started") {
    const chat = String(event.conv || "");
    if (byRun.has(run)) return;
    runToChat.set(run, chat);
    byRun.set(run, {
      workflowId: String(event.id || ""),
      run,
      name: String(event.name || "Workflow"),
      state: "running",
      steps: (event.plan || []).map((p) => ({
        node: p.node,
        label: p.label || p.node,
        type: p.type || "",
        state: "pending",
      })),
      current: "",
      startedAt: Date.now(),
    });
    // A chat's ducky started it: that chat shows the run's card, the tray does not.
    if (!chat) upsertBackgroundJob({ id: `graph-run:${event.id}:${run}`, source: "workflow", title: workflowRunTitle(event.name), phase: "working", cancelable: true });
    emit();
    // The two push buses can deliver the finish before the start.
    const finished = [...latestEvents.values()].find((saved) =>
      saved.id === event.id && saved.run === run && saved.type === "workflow_run" && saved.state !== "started");
    if (finished) applyWorkflowEvent(finished);
    return;
  }
  const current = byRun.get(run);
  if (!current) return;

  if (event.type === "workflow_run") {
    if (current.state !== "running") return;
    const state =
      event.state === "stopped"
        ? "stopped"
        : event.state === "error"
          ? "error"
          : "done";
    const now = Date.now();
    const steps = current.steps.map((s) =>
      s.state === "running"
        ? ({
            ...s,
            state: state === "done" ? "ok" : state,
            endedAt: now,
          } as ChatWorkflowStep)
        : s,
    );
    byRun.set(run, {
      ...current,
      state,
      error: event.error || undefined,
      steps,
      current: "",
      endedAt: now,
    });
    if (!runToChat.get(run)) upsertBackgroundJob({ id: `graph-run:${current.workflowId}:${run}`, source: "workflow", title: workflowRunTitle(current.name), phase: state === "error" ? "error" : "done", detail: state === "stopped" ? "Stopped" : event.error || "Finished", cancelable: false });
    dropOldRuns(current.workflowId);
    emit();
    return;
  }
  if (event.type === "workflow_output") {
    // A code step's log stays in the Workflows editor; the card shows terminal output.
    if (event.source === "log" || !event.node) return;
    const output = String(event.output || "");
    const sessionId = String(event.session_id || "");
    const at = current.steps.findIndex((s) => s.node === event.node);
    const step = current.steps[at];
    if (!step || (step.output === output && (step.sessionId || "") === sessionId)) return;
    byRun.set(run, { ...current, steps: current.steps.map((s, i) => (i === at ? { ...s, output, sessionId } : s)) });
    emit();
    return;
  }
  if (event.type !== "workflow_step" || current.state !== "running") return;
  const node = String(event.node || "");
  if (!node) return;
  const state = stepState(event.state);
  const index = current.steps.findIndex((s) => s.node === node);
  const prev = index >= 0 ? current.steps[index] : undefined;
  if (
    prev &&
    prev.state === state &&
    (prev.error || "") === (event.error || "")
  )
    return;
  const now = Date.now();
  const times =
    state === "running"
      ? { startedAt: now, endedAt: undefined }
      : { endedAt: now };
  const next: ChatWorkflowStep = prev
    ? { ...prev, state, error: event.error || undefined, ...times }
    : {
        node,
        label: event.label || node,
        type: "",
        state,
        error: event.error || undefined,
        extra: true,
        ...times,
      };
  const steps =
    index >= 0
      ? current.steps.map((s, i) => (i === index ? next : s))
      : [...current.steps, next];
  byRun.set(run, {
    ...current,
    steps,
    current:
      state === "running"
        ? node
        : current.current === node
          ? ""
          : current.current,
  });
  emit();
}

function onEvent(event: AgentEvent | PanelPushEvent): void {
  const type = String(event.type || "");
  if (type === "workflow_run" || type === "workflow_step" || type === "workflow_output")
    applyWorkflowEvent(event as WorkflowEvent);
}

let refreshPending: Promise<boolean> | undefined;

/** Reconcile saved activity with the authoritative process-shared run snapshot. */
export function refreshWorkflowRuns(): Promise<boolean> {
  if (refreshPending) return refreshPending;
  const pending = reconcileWorkflowRuns();
  refreshPending = pending;
  void pending.finally(() => { if (refreshPending === pending) refreshPending = undefined; });
  return pending;
}

async function reconcileWorkflowRuns(): Promise<boolean> {
  const jobsBefore = getBackgroundJobs().filter((job) => job.phase === "working" && workflowIdFromJobId(job.id));
  const runsBefore = [...byRun.values()].filter((run) => run.state === "running");
  try {
    const result = await getApi()?.workflow_run_snapshot?.();
    if (!result?.ok || !Array.isArray(result.events)) return false;
    const dismissedBefore = dismissedCards.size;
    for (const card of result.dismissed || []) dismissedCards.add(cardKey(card.chat_id, card.run_id));
    if (dismissedCards.size !== dismissedBefore) emit();
    const states = new Map<string, PanelPushEvent>();
    const listed = new Set<string>();
    for (const event of result.events) {
      if (event.type === "workflow_run") states.set(`${event.id}:${event.run}`, event);
      listed.add(String(event.run || ""));
      onEvent(event);
    }
    for (const run of droppedRuns) if (!listed.has(run)) droppedRuns.delete(run);
    for (const run of runsBefore) {
      if (byRun.get(run.run) !== run || states.has(`${run.workflowId}:${run.run}`)) continue;
      applyWorkflowEvent({ type: "workflow_run", id: run.workflowId, run: run.run, state: "stopped", error: "No longer running" });
    }
    for (const job of jobsBefore) {
      // A push during the request is newer than this snapshot.
      if (getBackgroundJobs().find((current) => current.id === job.id) !== job) continue;
      const wid = workflowIdFromJobId(job.id);
      const event = job.id.startsWith("graph-run:")
        ? states.get(job.id.slice("graph-run:".length))
        : [...states.values()].find((event) => event.id === wid && event.state === "started");
      if (event?.state === "started") continue;
      upsertBackgroundJob({
        id: job.id, phase: event?.state === "error" ? "error" : "done", cancelable: false,
        detail: event?.error || (event?.state === "stopped" ? "Stopped" : event ? "Finished" : "No longer running"),
      });
    }
    return true;
  } catch { return false; /* Keep live controls when the bridge is unavailable. */ }
}

/** A run that already ended is a successful reconciliation, not a Stop error. */
export async function stopWorkflowRun(workflowId: string, runId = ""): Promise<void> {
  const result = await getApi()?.stop_workflow?.(workflowId, runId);
  if (!result?.ok) throw new Error(result?.error || "Could not stop the workflow");
  const refreshed = await refreshWorkflowRuns();
  if (!result.stopped && !refreshed) throw new Error("Could not refresh the workflow status");
}

/** Runs report themselves by push; the snapshot only catches what a push missed. */
export const LIVE_SNAPSHOT_MS = 5000;
const IDLE_SNAPSHOT_MS = 15000;
let lastSnapshotAt = 0;

function anyRunLive(): boolean {
  return [...byRun.values()].some((run) => run.state === "running")
    || getBackgroundJobs().some((job) => job.phase === "working" && !!workflowIdFromJobId(job.id));
}

/** Asked at every tick: always while a run is live, every third tick while none is. */
export function snapshotDue(now: number, live: boolean, last: number): boolean {
  return live || now - last >= IDLE_SNAPSHOT_MS;
}

function install(): void {
  if (installed) return;
  installed = true;
  subscribePanelPush(onEvent);
  const hydrate = async (missedPushes = false) => {
    if (!listeners.size && !eventListeners.size) return;
    const now = Date.now();
    if (!missedPushes && !snapshotDue(now, anyRunLive(), lastSnapshotAt)) return;
    lastSnapshotAt = now;
    await refreshWorkflowRuns();
  };
  subscribeAgentEvents((event) => {
    if (event.type === REMOTE_RESYNC) void hydrate(true); // the link was down: pushes are lost
    else onEvent(event);
  });
  void hydrate();
  setVisibleInterval(() => void hydrate(), LIVE_SNAPSHOT_MS);
}

function subscribe(listener: () => void): () => void {
  install();
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Merge saved history without resetting another execution's live controls. */
export function hydrateWorkflowRunHistory(workflowId: string, name: string, results: AutomationRunDto[]): void {
  let changed = false;
  results.forEach((result, index) => {
    const run = result.run || `saved:${workflowId}:${result.started || 0}:${index}`;
    if (clearedRuns.has(run) || droppedRuns.has(run)) return;
    const previous = byRun.get(run);
    if (previous?.state === "running" || JSON.stringify(previous?.result) === JSON.stringify(result)) return;
    const state = previous?.state || (result.error === "Stopped" ? "stopped" : result.ok === false ? "error" : "done");
    byRun.set(run, {
      workflowId, run, name, state,
      error: result.error || previous?.error,
      steps: previous?.steps || (result.steps || []).map((step, i) => ({
        node: step.id || String(i), label: step.label || step.type || "Step", type: step.type || "",
        state: step.ok === false ? "error" : "ok", error: step.error,
      })),
      current: "",
      startedAt: result.started ? result.started * 1000 : previous?.startedAt || Date.now(),
      endedAt: result.ended ? result.ended * 1000 : previous?.endedAt,
      result,
    });
    if (!runToChat.has(run)) runToChat.set(run, result.conv_id || "");
    changed = true;
  });
  if (!changed) return;
  dropOldRuns(workflowId);
  emit();
}

/** Clear completed history while active runs and their Stop controls stay available. */
export function clearWorkflowRunHistory(workflowId: string, runIds?: ReadonlySet<string>): string[] {
  const removed: string[] = [];
  for (const [run, item] of byRun) {
    if (item.workflowId !== workflowId || item.state === "running" || (runIds && !runIds.has(run))) continue;
    clearedRuns.add(run);
    byRun.delete(run);
    runToChat.delete(run);
    removed.push(run);
  }
  for (const [key, event] of latestEvents) if (clearedRuns.has(String(event.run || ""))) latestEvents.delete(key);
  if (removed.length) emit();
  return removed;
}

/** Hide a finished card durably while keeping its execution available in history. */
export async function dismissWorkflowRun(chatId: string, runId: string): Promise<void> {
  if (runToChat.get(runId) !== chatId || byRun.get(runId)?.state === "running") return;
  const result = await getApi()?.dismiss_workflow_run?.(chatId, runId);
  if (!result?.ok) throw new Error(result?.error || "Could not save the hidden workflow card");
  dismissedCards.add(cardKey(chatId, runId));
  emit();
}

function snapshot(key: string, matches: (run: ChatWorkflowRun) => boolean): ChatWorkflowRun[] {
  let value = snapshots.get(key);
  if (!value) {
    value = [...byRun.values()].filter(matches).sort((a, b) => a.startedAt - b.startedAt);
    snapshots.set(key, value.length ? value : EMPTY);
  }
  return snapshots.get(key)!;
}

export function useChatWorkflowRuns(chatId: string): ChatWorkflowRun[] {
  return useSyncExternalStore(subscribe,
    () => snapshot("chat:" + chatId, (run) => runToChat.get(run.run) === chatId &&
      (run.state === "running" || !dismissedCards.has(cardKey(chatId, run.run)))),
    () => EMPTY);
}

export function useWorkflowRuns(workflowId: string): ChatWorkflowRun[] {
  return useSyncExternalStore(subscribe,
    () => snapshot("workflow:" + workflowId, (run) => run.workflowId === workflowId),
    () => EMPTY);
}

/** The chat's workflow run still running, or null (a newer finished run does not hide it). */
export function useRunningChatWorkflow(chatId: string): ChatWorkflowRun | null {
  const runs = useChatWorkflowRuns(chatId);
  for (let i = runs.length - 1; i >= 0; i--) if (runs[i].state === "running") return runs[i];
  return null;
}

/** Chats whose ducky started a workflow that is still running (sidebar marker only, not Stop). */
export function useRunningWorkflowChatIds(): ReadonlySet<string> {
  return useSyncExternalStore(subscribe, () => {
    if (!runningChats) {
      const ids = new Set<string>();
      for (const run of byRun.values()) {
        const chat = runToChat.get(run.run);
        if (chat && run.state === "running") ids.add(chat);
      }
      runningChats = ids.size ? ids : NO_CHATS;
    }
    return runningChats;
  }, () => NO_CHATS);
}

/** Replay saved events when an editor opens, then follow every run independently. */
export function subscribeWorkflowEvents(listener: (event: PanelPushEvent) => void): () => void {
  install();
  eventListeners.add(listener);
  for (const event of latestEvents.values()) listener(event);
  return () => { eventListeners.delete(listener); };
}

export function resetWorkflowRunsForTests(): void {
  byRun.clear();
  clearedRuns.clear();
  droppedRuns.clear();
  dismissedCards.clear();
  runToChat.clear();
  latestEvents.clear();
  emit();
}
