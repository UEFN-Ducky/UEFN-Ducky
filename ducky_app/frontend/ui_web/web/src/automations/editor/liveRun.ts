import type { AutomationRunDto, PanelPushEvent } from "../../types/panel";
import type { TerminalSnapshot } from "../TerminalOutput";

/** The run picker's name for a run: its title and start time ("Grey Wolf · 13:40"), else its number and state. */
export function runLabel(run: { state: string; result?: AutomationRunDto }, index: number): string {
  const title = (run.result?.title || "").trim();
  if (!title) return `Run ${index + 1} · ${run.state}`;
  const at = run.result?.started ? new Date(run.result.started * 1000) : null;
  return at ? `${title} · ${String(at.getHours()).padStart(2, "0")}:${String(at.getMinutes()).padStart(2, "0")}` : title;
}

/** What each node made, the newest run winning: a card keeps its last picture after a
 *  later run of it fails. */
export function madeByNode(runs: (AutomationRunDto | null | undefined)[]): Record<string, Record<string, unknown>> {
  const out: Record<string, Record<string, unknown>> = {};
  for (const run of runs) {
    for (const [id, values] of Object.entries(run?.node_outputs || {})) {
      if (values && typeof values === "object") out[id] = values as Record<string, unknown>;
    }
  }
  return out;
}

/** A run as it happens: the step running now, the wire it came along, how each step went. */
type LiveState = "running" | "ok" | "error" | "stopped";
export type LiveRun = {
  outputs: Record<string, TerminalSnapshot>;
  /** What a Custom code step wrote with ducky.log, kept apart from its terminal output. */
  logs: Record<string, string>;
  /** When each step started and ended (ms), for its details. */
  times: Record<string, { started: number; ended?: number }>;
  run: string;
  active: string;
  from: string;
  states: Record<string, LiveState>;
  passed: string[];
  finished: "" | "done" | "error" | "stopped";
  lines: { node: string; label: string; state: LiveState; error?: string }[];
};

export function liveRunReducer(current: LiveRun | null, event: PanelPushEvent): LiveRun | null {
  const run = String(event.run || "");
  const fresh: LiveRun = { run, active: "", from: "", states: {}, passed: [], finished: "", lines: [], outputs: {}, logs: {}, times: {} };
  const base = current && current.run === run ? current : fresh;
  if (current?.finished && event.state !== "started") return current;
  // Output and steps belong to a run seen starting; others (a Code-tab Test, an older run) are not this one.
  if ((event.type === "workflow_output" || event.type === "workflow_step") && (!current || current.run !== run)) return current;
  if (event.type === "workflow_output") {
    if (!event.node) return current;
    if (event.source === "log") return { ...base, logs: { ...base.logs, [event.node]: event.output || "" } };
    return { ...base, outputs: { ...base.outputs, [event.node]: { output: event.output || "", sessionId: event.session_id || "" } } };
  }
  if (event.type === "workflow_run") {
    if (event.state === "started") return current?.run === run ? current : fresh;
    const finished = event.state === "stopped" ? "stopped" : event.state === "error" ? "error" : "done";
    return { ...base, active: "", from: "", finished };
  }
  const node = String(event.node || "");
  if (!node) return base;
  const state = (["running", "ok", "error", "stopped"].includes(String(event.state)) ? event.state : "running") as LiveState;
  if (state === "running") {
    const wire = event.from ? `${event.from}>${node}` : "";
    return {
      ...base, active: node, from: event.from || "", states: { ...base.states, [node]: "running" }, times: { ...base.times, [node]: { started: Date.now() } },
      passed: wire && !base.passed.includes(wire) ? [...base.passed, wire] : base.passed,
      lines: [...base.lines, { node, label: event.label || node, state }],
    };
  }
  const lines = [...base.lines];
  const at = lines.map((line) => line.node).lastIndexOf(node);
  if (at >= 0) lines[at] = { ...lines[at], state, ...(event.error ? { error: event.error } : {}) };
  const times = { ...base.times, [node]: { started: base.times[node]?.started ?? Date.now(), ended: Date.now() } };
  return { ...base, active: base.active === node ? "" : base.active, states: { ...base.states, [node]: state }, lines, times };
}
