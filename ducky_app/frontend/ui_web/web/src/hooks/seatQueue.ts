import { useSyncExternalStore } from "react";
import { getApi } from "./usePanelApi";
import { installPanelPushBus, subscribePanelPush } from "./usePanelPushBus";

/**
 * The team seats waiting in the start line. A team's seats start in waves, so a seat in line
 * would otherwise look as if nothing happens. The backend pushes `seat_queue`
 * (`{running, waiting, limit, held, text, waiting_seats}`) whenever the line changes, and
 * `seat_queue_status` gives the same at load.
 */
type SeatQueueStatus = { type?: string; waiting_seats?: unknown };
type SeatQueueApi = { seat_queue_status?: () => Promise<SeatQueueStatus | null | undefined> };

const EMPTY: ReadonlySet<string> = new Set();
let waiting: ReadonlySet<string> = EMPTY;
const subs = new Set<() => void>();
let started = false;

function seatsOf(status: SeatQueueStatus | null | undefined): ReadonlySet<string> {
  const seats = Array.isArray(status?.waiting_seats) ? status.waiting_seats.filter((s): s is string => typeof s === "string" && !!s) : [];
  return seats.length ? new Set(seats) : EMPTY;
}

/** Take a `seat_queue` status: the seats in it wait, every other seat does not. */
export function applySeatQueue(status: SeatQueueStatus | null | undefined): void {
  const next = seatsOf(status);
  if (next.size === waiting.size && [...next].every((s) => waiting.has(s))) return;
  waiting = next;
  subs.forEach((fn) => fn());
}

function start(): void {
  if (started) return;
  started = true;
  installPanelPushBus();
  subscribePanelPush((event) => {
    const status = event as unknown as SeatQueueStatus;
    if (status?.type === "seat_queue") applySeatQueue(status);
  });
  const api = getApi() as unknown as SeatQueueApi | null;
  void api?.seat_queue_status?.().then(applySeatQueue).catch(() => undefined);
}

function subscribe(onChange: () => void): () => void {
  start();
  subs.add(onChange);
  return () => subs.delete(onChange);
}

const snapshot = () => waiting;

/** The chat ids of the team seats waiting to start. */
export function useWaitingSeats(): ReadonlySet<string> {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

/** For tests: forget the line and listen again on the next subscriber. */
export function resetSeatQueueForTests(): void {
  waiting = EMPTY;
  started = false;
  subs.clear();
}
