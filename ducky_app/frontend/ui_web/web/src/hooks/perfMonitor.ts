/**
 * Lightweight UI-thread stall monitor for the Ducky panel.
 * Reports long animation frames (or long tasks) to Python via PanelApi.report_ui_perf.
 */

import { getApi } from "./usePanelApi";
import { APP_LIGHT_CLASS } from "../utils/lightDraw";
import { setVisibleInterval } from "../utils/visibleInterval";
import { memoryStats } from "../utils/memoryStats";

export type UiPerfEntry = {
  /** `ui_memory`: the page's memory numbers (utils/memoryStats), once a minute. */
  kind: "ui_stall" | "ui_frame" | "ui_memory";
  name: string;
  duration_ms: number;
  pending_depth?: number;
  peak_pending?: number;
  /** Number of observations represented by this interval's summary. */
  samples?: number;
  total_duration_ms?: number;
  delivered?: number;
  /** The long frame's slowest script: who called it and where it lives. */
  source?: string;
  /** Where a long frame's time went: all its scripts, layout forced from script, and the
   *  render phase after them. A row with no source and a big render_ms is layout or paint. */
  script_ms?: number;
  layout_ms?: number;
  render_ms?: number;
  /** How long the page truly could not respond (the browser's own count for the frame).
   *  A long frame with 0 here was not busy: it waited for the screen to draw. */
  blocked_ms?: number;
  /** The window was hidden, or shown but not the one in use, when the frame ended. */
  hidden?: boolean;
  unfocused?: boolean;
  /** Plugin panels on screen ("plugin:panel", comma-joined): their pages run inside this
   *  window and none of their work shows in `source`. */
  panel?: string;
  /** The window was drawing light (utils/lightDraw). */
  light?: boolean;
};

type LoafScript = {
  duration?: number;
  invoker?: string;
  sourceFunctionName?: string;
  sourceURL?: string;
  /** Offset in the bundle: the function name is minified ("P"), this finds it in the source map. */
  sourceCharPosition?: number;
  forcedStyleAndLayoutDuration?: number;
};

/** "invoker fn @file:line" for a long animation frame's slowest script; undefined for a plain long task. */
export function stallSource(entry: PerformanceEntry): string | undefined {
  const scripts = (entry as PerformanceEntry & { scripts?: LoafScript[] }).scripts;
  if (!Array.isArray(scripts) || !scripts.length) return undefined;
  const top = scripts.reduce((a, b) => ((b.duration ?? 0) > (a.duration ?? 0) ? b : a));
  const file = (top.sourceURL || "").split(/[?#]/)[0].split("/").pop() || "";
  const at = file && `@${file}${(top.sourceCharPosition ?? -1) >= 0 ? `:${top.sourceCharPosition}` : ""}`;
  const text = [top.invoker, top.sourceFunctionName, at].filter(Boolean).join(" ");
  return text ? text.slice(0, 160) : undefined;
}

const FLUSH_INTERVAL_MS = 5000;
const LONGTASK_MS = 50;
/** Flushes between two `ui_memory` entries: 12 x 5 s = a minute the window is visible. */
const MEMORY_EVERY = 12;
let flushes = 0;

// Plugin panel tabs on screen: tab id -> "plugin:panel".
const shownPanels = new Map<string, string>();

/** A plugin panel tab (`plugin:<plugin>:<panel>`) went on or off screen. */
export function notePanelShown(tabId: string, shown: boolean): void {
  const [kind, plugin, panel] = String(tabId || "").split(":");
  if (kind !== "plugin" || !plugin || !panel) return;
  if (shown) shownPanels.set(tabId, `${plugin}:${panel.split("~")[0]}`);
  else shownPanels.delete(tabId);
}

/** What a freeze is recorded with besides its timing: where the window was and what it showed. */
function frameContext(): Pick<UiPerfEntry, "hidden" | "unfocused" | "panel" | "light"> {
  const out: Pick<UiPerfEntry, "hidden" | "unfocused" | "panel" | "light"> = {};
  if (typeof document === "undefined") return out;
  if (document.hidden) out.hidden = true;
  else if (!document.hasFocus()) out.unfocused = true;
  if (shownPanels.size) out.panel = [...new Set(shownPanels.values())].sort().join(",").slice(0, 120);
  if (document.documentElement.classList.contains(APP_LIGHT_CLASS)) out.light = true;
  return out;
}

let installed = false;
let buffer: UiPerfEntry[] = [];
let peakPending = 0;
// Keep queue/delivery counters outside the stall buffer: a burst must not evict
// the long tasks that explain it. These summaries occupy constant space.
let pendingSummary: UiPerfEntry | undefined;
let deliverySummary: UiPerfEntry | undefined;

function enqueue(entry: UiPerfEntry) {
  buffer.push(entry);
  if (buffer.length > 200) {
    buffer.splice(0, buffer.length - 200);
  }
}

function flush() {
  // ponytail: rides the stall flush, so a hidden window sends none (it trims itself then).
  let memory: UiPerfEntry | undefined;
  if (++flushes % MEMORY_EVERY === 0) {
    try {
      memory = { kind: "ui_memory", name: "window", duration_ms: 0, ...memoryStats() } as UiPerfEntry;
    } catch {
      // a stats read never stops the stall report
    }
  }
  if (!buffer.length && !pendingSummary && !deliverySummary && !memory) return;
  const api = getApi();
  if (!api || typeof api.report_ui_perf !== "function") return;
  const batch = buffer.splice(0, buffer.length);
  if (pendingSummary) batch.push(pendingSummary);
  if (deliverySummary) batch.push(deliverySummary);
  if (memory) batch.push(memory);
  pendingSummary = undefined;
  deliverySummary = undefined;
  peakPending = 0;
  if (batch.length > 200) batch.splice(0, batch.length - 200);
  try {
    // An answer that never comes (backend gone) rejects later, past this try.
    void Promise.resolve(api.report_ui_perf(batch)).catch(() => {});
  } catch {
    // drop if bridge unavailable
  }
}

export function notePendingDepth(depth: number) {
  if (depth > peakPending) peakPending = depth;
  if (depth >= 50) {
    if (!pendingSummary) {
      pendingSummary = { kind: "ui_frame", name: "pending_events", duration_ms: 0, samples: 0 };
    }
    pendingSummary.samples = (pendingSummary.samples ?? 0) + 1;
    pendingSummary.pending_depth = depth;
    pendingSummary.peak_pending = peakPending;
  }
}

export function noteFrameDelivery(durationMs: number, delivered: number, remaining: number) {
  if (remaining > peakPending) peakPending = remaining;
  if (durationMs >= 16 || remaining >= 50) {
    if (!deliverySummary) {
      deliverySummary = { kind: "ui_frame", name: "event_delivery", duration_ms: 0, samples: 0 };
    }
    deliverySummary.samples = (deliverySummary.samples ?? 0) + 1;
    deliverySummary.duration_ms = Math.max(deliverySummary.duration_ms, durationMs);
    deliverySummary.total_duration_ms = (deliverySummary.total_duration_ms ?? 0) + durationMs;
    deliverySummary.delivered = (deliverySummary.delivered ?? 0) + delivered;
    deliverySummary.pending_depth = remaining;
    deliverySummary.peak_pending = peakPending;
  }
}

export function installPerfMonitor() {
  if (installed || typeof window === "undefined") return;
  installed = true;

  // The browser's own long-frame / long-task reports cost nothing while the page is idle.
  // A requestAnimationFrame sampler kept Chromium producing a frame on every vsync for as
  // long as the window was visible, which is all day next to UEFN.
  try {
    const Observer = (window as Window & { PerformanceObserver?: typeof PerformanceObserver }).PerformanceObserver;
    if (typeof Observer === "function") {
      const supported = Observer.supportedEntryTypes ?? [];
      const type = supported.includes("long-animation-frame") ? "long-animation-frame" : "longtask";
      const obs = new Observer((list) => {
        for (const entry of list.getEntries()) {
          if (entry.duration >= LONGTASK_MS) {
            const source = stallSource(entry);
            // 1481 stalls an hour (Nov 16 2026) and most rows had no source: without the
            // split, script time, forced layout and paint all read the same.
            const frame = entry as PerformanceEntry & {
              renderStart?: number;
              scripts?: LoafScript[];
              blockingDuration?: number;
            };
            const scripts = Array.isArray(frame.scripts) ? frame.scripts : [];
            // Nov 20 2026: 92% of a week's freezes had no script, layout or paint time. This
            // says whether the page was busy in them or only waited for the screen.
            const blocked = frame.blockingDuration;
            const scriptMs = Math.round(scripts.reduce((ms, s) => ms + (s.duration ?? 0), 0));
            const layoutMs = Math.round(scripts.reduce((ms, s) => ms + (s.forcedStyleAndLayoutDuration ?? 0), 0));
            const renderMs = frame.renderStart ? Math.round(entry.startTime + entry.duration - frame.renderStart) : 0;
            enqueue({
              kind: "ui_stall",
              name: entry.name || "longtask",
              duration_ms: entry.duration,
              peak_pending: peakPending,
              ...(source ? { source } : {}),
              ...(scriptMs > 0 ? { script_ms: scriptMs } : {}),
              ...(layoutMs > 0 ? { layout_ms: layoutMs } : {}),
              ...(renderMs > 0 ? { render_ms: renderMs } : {}),
              ...(typeof blocked === "number" ? { blocked_ms: Math.round(blocked) } : {}),
              ...frameContext(),
            });
          }
        }
      });
      try {
        obs.observe({ type, buffered: false });
      } catch {
        // entry type not supported here
      }
    }
  } catch {
    // ignore
  }

  // Don't wake to look at an empty buffer while the window is hidden.
  const stopFlush = setVisibleInterval(() => {
    flush();
  }, FLUSH_INTERVAL_MS);

  window.addEventListener("beforeunload", () => {
    flush();
    stopFlush();
  });
}
