import { useSyncExternalStore } from "react";
import { setVisibleInterval } from "../utils/visibleInterval";
import type { AgentEvent } from "../types/panel";
import { getApi } from "./usePanelApi";
import { settleMissedStops } from "./chatRun/backgroundRuns";
import { agentEventRunningSignal } from "./chatRun/runningSignal";
import { syncChatTurnTimersFromRunningSet } from "./chatTurnTimer";
import { subscribeAgentEvents } from "./useAgentEventBus";
import { REMOTE_RESYNC } from "../remote/protocol";

/** Module-level running set so every consumer shares one poll + one event subscription. */
let _runningIds = new Set<string>();
const _listeners = new Set<() => void>();
let _started = false;

function _emit() {
  for (const l of _listeners) l();
}

function _setRunning(next: Set<string>, at = Date.now()) {
  if (next.size === _runningIds.size) {
    let same = true;
    for (const id of next) {
      if (!_runningIds.has(id)) {
        same = false;
        break;
      }
    }
    if (same) return;
  }
  const prev = _runningIds;
  _runningIds = next;
  syncChatTurnTimersFromRunningSet(prev, next, at);
  _emit();
}

function _applyEvent(event: AgentEvent) {
  // Phone link back after a drop: starts and stops sent meanwhile never arrived.
  if (event.type === REMOTE_RESYNC) {
    void _syncFromApi().catch(() => undefined);
    return;
  }
  const convId = event.conv_id;
  // A finished turn's replayed start+stop made a "Took 0ms" clock; the API sync
  // that runs on load already knows which chats are running.
  if (!convId || event.replayed) return;
  const signal = agentEventRunningSignal(event);
  if (!signal) return;
  const has = _runningIds.has(convId);
  if (signal === "start") {
    if (has) return;
    const next = new Set(_runningIds);
    next.add(convId);
    _setRunning(next, event.received_at ?? Date.now());
    return;
  }
  if (!has) return;
  const next = new Set(_runningIds);
  next.delete(convId);
  _setRunning(next, event.received_at ?? Date.now());
}

async function _syncFromApi() {
  const api = getApi();
  if (!api?.list_running_agents) return;
  const ids = await Promise.resolve(api.list_running_agents()).catch(() => undefined);
  if (!Array.isArray(ids)) return; // a blip: keep what is known until the next poll
  const running = new Set(ids);
  _setRunning(running);
  settleMissedStops(running);
}

function _ensureStarted(pollMs: number) {
  if (_started) return;
  _started = true;
  subscribeAgentEvents(_applyEvent);
  void _syncFromApi();
  setVisibleInterval(() => void _syncFromApi(), pollMs);
}

function subscribe(listener: () => void) {
  _listeners.add(listener);
  _ensureStarted(10000);
  return () => {
    _listeners.delete(listener);
  };
}

function getSnapshot() {
  return _runningIds;
}

/** Tracks conversation IDs with an active agent thread (shared store + slow poll). */
export function useRunningAgents(_pollMs = 10000): Set<string> {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

