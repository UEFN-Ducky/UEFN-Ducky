import { useEffect, useMemo, useState, type RefObject } from "react";
import type { AutomationDto, AutomationRunDto } from "../../types/panel";
import { getApi } from "../../hooks/usePanelApi";
import { runBridgeJob } from "../../hooks/bridgeJobAsync";
import { clearWorkflowRunHistory, hydrateWorkflowRunHistory, stopWorkflowRun, subscribeWorkflowEvents, useWorkflowRuns } from "../../hooks/workflowRunsByChat";
import type { LiveNodeRun } from "../LiveNodeStatus";
import { runLogHasContent } from "../runLog";
import type { WorkflowHistory } from "../useWorkflowHistory";
import { liveRunReducer, madeByNode, type LiveRun } from "./liveRun";

/** A test run may take long (UEFN, duckies); Stop ends it any time. */
const RUN_TIMEOUT_MS = 6 * 60 * 60 * 1000;

export type WorkflowRunner = ReturnType<typeof useWorkflowRunner>;

/** Runs of the open workflow: the one going on now step by step, older ones, and test, play one node, stop and clear. */
export function useWorkflowRunner({ draft, history, loadGen, saveBeforeRun, setActionError }: {
  draft: AutomationDto | null;
  history: WorkflowHistory;
  loadGen: RefObject<number>;
  saveBeforeRun: (doc: AutomationDto) => Promise<unknown>;
  setActionError: (error: string) => void;
}) {
  const [logOpen, setLogOpen] = useState(false);
  const [latestLog, setLog] = useState<AutomationRunDto | null>(null);
  const [made, setMade] = useState<Record<string, Record<string, unknown>>>({});
  useEffect(() => { if (latestLog?.node_outputs) setMade((before) => ({ ...before, ...madeByNode([latestLog]) })); }, [latestLog]);
  const [liveByRun, setLiveByRun] = useState<Record<string, LiveRun>>({});
  const [selectedRun, setSelectedRun] = useState("");
  const workflowRuns = useWorkflowRuns(draft?.id || "");
  const activeWorkflowRuns = workflowRuns.filter((run) => run.state === "running");
  const busy = activeWorkflowRuns.length > 0;
  const visibleRun = workflowRuns.find((run) => run.run === selectedRun)
    || activeWorkflowRuns[activeWorkflowRuns.length - 1]
    || workflowRuns[workflowRuns.length - 1];
  const live = visibleRun ? liveByRun[visibleRun.run] ?? null : null;
  const log: AutomationRunDto | null = visibleRun
    ? visibleRun.result || (latestLog?.run === visibleRun.run ? latestLog : {
        run: visibleRun.run, ok: visibleRun.state !== "error", error: visibleRun.error,
        steps: visibleRun.steps.filter((step) => step.state !== "pending").map((step) => ({
          id: step.node, label: step.label, type: step.type, ok: step.state !== "error", error: step.error,
        })),
      })
    : latestLog;
  const pendingHistoryIds = workflowRuns.filter((run) => run.state !== "running" && !run.result).map((run) => run.run).join(",");
  // A scheduled/chat run saves its full output just after the finish event.
  useEffect(() => {
    if (!draft?.id || !pendingHistoryIds) return;
    let cancelled = false;
    let timer: number;
    const wanted = pendingHistoryIds.split(",");
    const refresh = async (attempt: number) => {
      try {
        const response = await getApi()?.get_workflow?.(draft.id);
        if (cancelled) return;
        if (response?.workflow) {
          const results = response.workflow.runs || [];
          hydrateWorkflowRunHistory(draft.id, draft.name, results);
          if (wanted.every((run) => results.some((result) => result.run === run))) return;
        }
      } catch { /* Retry if saving or the bridge has not finished yet. */ }
      if (!cancelled && attempt < 3) timer = window.setTimeout(() => void refresh(attempt + 1), 1000);
    };
    timer = window.setTimeout(() => void refresh(0), 250);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [draft?.id, draft?.name, pendingHistoryIds]);
  const pickRun = (run: string) => { setSelectedRun(run); setLogOpen(true); };
  useEffect(() => subscribeWorkflowEvents((event) => {
    const run = String(event.run || "");
    if (!run) return;
    setLiveByRun((current) => {
      const next = liveRunReducer(current[run] ?? null, event);
      return next ? { ...current, [run]: next } : current;
    });
  }), []);
  // Each step of the run going on now: its state, time, error and terminal log.
  const liveNodes = useMemo(() => {
    if (!live) return undefined;
    const nodes: Record<string, LiveNodeRun> = {};
    for (const [id, state] of Object.entries(live.states)) nodes[id] = { state, ...live.times[id] };
    for (const line of live.lines) if (line.error && nodes[line.node]) nodes[line.node]!.error = line.error;
    for (const [id, output] of Object.entries(live.outputs)) nodes[id] = { ...(nodes[id] || { state: "running" }), output };
    for (const [id, log] of Object.entries(live.logs)) nodes[id] = { ...(nodes[id] || { state: "running" }), log };
    return nodes;
  }, [live]);

  const [stopping, setStopping] = useState(false);
  const runTest = async () => {
    if (!draft?.id) return;
    const gen = loadGen.current;
    setStopping(false);
    setSelectedRun("");
    setLogOpen(true);
    try {
      await saveBeforeRun(draft);
      const res = await runBridgeJob<AutomationRunDto>("run_workflow", [draft.id], RUN_TIMEOUT_MS);
      if (res && gen === loadGen.current) {
        if (res.run) {
          hydrateWorkflowRunHistory(draft.id, draft.name, [res]);
          setSelectedRun((picked) => picked || res.run!);
        }
        setLog(res);
      }
    } catch (error) {
      if (gen === loadGen.current) setActionError(error instanceof Error ? error.message : "Could not run the workflow");
    } finally {
      setStopping(false);
    }
  };
  const [runningNode, setRunningNode] = useState("");
  /** Play on one node (you pressing it is the approval for its paid steps), or "Use
   *  this" on a picture (the steps that take the picture on screen). */
  const runNode = async (nodeId: string, how: "run" | "keep" = "run") => {
    // The newest draft: code typed a moment ago reaches it just before the click.
    const doc = history.current.current || draft;
    if (!doc?.id || busy) return;
    const gen = loadGen.current;
    setRunningNode(nodeId);
    setSelectedRun("");
    setLogOpen(true);
    try {
      await saveBeforeRun(doc);
      const res = how === "keep"
        ? await runBridgeJob<AutomationRunDto>("keep_workflow_preview", [doc.id, nodeId], RUN_TIMEOUT_MS)
        : await runBridgeJob<AutomationRunDto>("run_workflow_node", [doc.id, nodeId, true], RUN_TIMEOUT_MS);
      if (res && gen === loadGen.current) {
        if (res.run) {
          hydrateWorkflowRunHistory(doc.id, doc.name, [res]);
          setSelectedRun((picked) => picked || res.run!);
        }
        setLog(res);
        if (res.ok === false && res.error) setActionError(res.error);
      }
    } catch (error) {
      if (gen === loadGen.current) setActionError(error instanceof Error ? error.message : "Could not run the node");
    } finally {
      setRunningNode("");
    }
  };
  const stopRun = async () => {
    if (!draft?.id || !visibleRun) return;
    setStopping(true);
    try {
      await stopWorkflowRun(draft.id, visibleRun.run);
    } catch (error) {
      setActionError(error instanceof Error ? error.message : "Could not stop the workflow");
    } finally {
      setStopping(false);
    }
  };

  const [clearingRuns, setClearingRuns] = useState(false);
  const canClearRuns = workflowRuns.some((run) => run.state !== "running") || runLogHasContent(latestLog);
  const clearLog = async () => {
    const id = draft?.id;
    if (!id || clearingRuns) return;
    const gen = loadGen.current;
    const finished = new Set(workflowRuns.filter((run) => run.state !== "running").map((run) => run.run));
    setClearingRuns(true);
    try {
      const response = await getApi()?.clear_workflow_runs?.(id);
      if (!response?.ok) throw new Error(response?.error || "Could not clear run history");
      const removed = new Set(clearWorkflowRunHistory(id, finished));
      setLiveByRun((current) => Object.fromEntries(Object.entries(current).filter(([run]) => !removed.has(run))));
      if (gen !== loadGen.current) return;
      setSelectedRun("");
      setLog(null);
      setMade({});
    } catch (error) {
      if (gen === loadGen.current) setActionError(error instanceof Error ? error.message : "Could not clear run history");
    } finally { setClearingRuns(false); }
  };

  return {
    log, setLog, made, setMade, logOpen, setLogOpen, live, liveNodes, selectedRun, setSelectedRun, pickRun,
    workflowRuns, activeWorkflowRuns, visibleRun, busy, stopping, runTest, runningNode, runNode, stopRun, clearingRuns, canClearRuns, clearLog,
  };
}
