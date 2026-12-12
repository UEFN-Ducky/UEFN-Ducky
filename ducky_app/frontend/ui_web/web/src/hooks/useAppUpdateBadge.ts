import { useEffect, useSyncExternalStore } from "react";
import type { AppUpdateStatus, AutoUpdateStatus } from "../types/panel";
import { setVisibleInterval } from "../utils/visibleInterval";
import { onApiReady } from "./onApiReady";
import { getApi } from "./usePanelApi";

/** Shared "a new UEFN Ducky is out" badge: the duck icon, its Settings row and Settings → General.
 *  Fed by the feed check (useVersionCheck, Settings → General) and the background download. */

const AUTO_POLL_MS = 60_000; // the background download's status is local: cheap to ask

type Snapshot = { feed: boolean; auto: boolean };

let snapshot: Snapshot = { feed: false, auto: false };
const listeners = new Set<() => void>();
let pollStarted = false;

function set(next: Partial<Snapshot>): void {
  const merged = { ...snapshot, ...next };
  if (merged.feed === snapshot.feed && merged.auto === snapshot.auto) return;
  snapshot = merged;
  for (const fn of [...listeners]) fn();
}

/** The feed's answer: a newer release this copy can install (a dev build never updates). */
export function noteAppUpdateStatus(status: AppUpdateStatus | null | undefined): void {
  if (!status) return;
  const newer = status.update_available || status.feed_status === "update_available";
  set({ feed: Boolean(newer) && status.channel !== "dev" });
}

/** The background self-update: on its way, or downloaded and waiting to switch. */
export function noteAutoUpdateStatus(status: AutoUpdateStatus | null | undefined): void {
  if (!status) return;
  set({ auto: status.phase === "downloading" || status.phase === "switching" || status.phase === "ready" });
}

async function pollAuto(): Promise<void> {
  const api = getApi();
  if (typeof api?.get_auto_update_status !== "function") return;
  try {
    noteAutoUpdateStatus(await api.get_auto_update_status());
  } catch {
    /* keep the last answer */
  }
}

function subscribe(fn: () => void): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

const getSnapshot = (): Snapshot => snapshot;

function ensurePolling(): void {
  if (pollStarted) return;
  pollStarted = true;
  onApiReady(() => {
    void pollAuto();
    setVisibleInterval(() => void pollAuto(), AUTO_POLL_MS);
  });
}

export function useAppUpdateBadge(): boolean {
  const snap = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
  useEffect(() => {
    ensurePolling();
  }, []);
  return snap.feed || snap.auto;
}

/** Tests only. */
export function resetAppUpdateBadgeForTests(): void {
  snapshot = { feed: false, auto: false };
  pollStarted = false;
  listeners.clear();
}
