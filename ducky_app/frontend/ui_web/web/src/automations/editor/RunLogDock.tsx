import { useCallback, useRef, useState, type RefObject } from "react";
import type { AutomationRunStepDto } from "../../types/panel";
import { Icons } from "../../icons/Icons";
import { copyText } from "../../utils/copyText";
import { CODE_TYPE } from "../codeNode";
import { formatRunLog, runLogHasContent } from "../runLog";
import { clampLogHeight } from "./savedView";
import type { WorkflowRunner } from "./useWorkflowRunner";

/** `onOpenCode`: a failed custom code step opens its code at the line that failed. */
function RunSteps({ steps, onOpenCode }: { steps: AutomationRunStepDto[]; onOpenCode?: (step: AutomationRunStepDto) => void }) {
  return <>{steps.map((s, i) => {
    const text = `${s.label || s.type} ${s.ok === false ? `— ${s.error}` : s.stop ? "ok · no Return reached, this path stopped" : "ok"}`;
    const code = !!onOpenCode && !!s.id && s.ok === false && (!!s.code_error || s.type === CODE_TYPE);
    return <li key={i} className={s.ok === false ? "is-err" : ""} data-aw-log-node={s.id || undefined}>
      {code ? <button type="button" className="aw-log-step-link" title="Open its code at the line that failed" onClick={() => onOpenCode?.(s)}>{text}</button> : text}
      {s.substeps?.length ? <ol className="aw-log-substeps"><RunSteps steps={s.substeps} /></ol> : null}
    </li>;
  })}</>;
}

/** The run log under the canvas: the run going on now or the last one, copy, clear and resize. Always
 *  mounted so it can grow out of (and shrink back into) the Run log button. */
export function RunLogDock({ boardRef, name, logHeight, setLogHeight, openCodeAt, runs }: {
  boardRef: RefObject<HTMLDivElement | null>;
  /** The workflow's name, for the copied text. */
  name?: string;
  logHeight: number;
  setLogHeight: (height: number) => void;
  openCodeAt: (step: AutomationRunStepDto) => void;
  runs: WorkflowRunner;
}) {
  const { log, logOpen, setLogOpen, live, visibleRun, workflowRuns, busy, runningNode, canClearRuns, clearingRuns, clearLog } = runs;
  const [logCopied, setLogCopied] = useState(false);
  const logResizeRef = useRef<{ startY: number; startH: number } | null>(null);
  const copyLog = useCallback(
    (override?: string) => {
      const text = override || formatRunLog(log, name);
      if (!text) return;
      void copyText(text).then((ok) => {
        if (!ok) return;
        setLogCopied(true);
        window.setTimeout(() => setLogCopied(false), 2000);
      });
    },
    [log, name],
  );

  const onLogResizeDown = (e: React.PointerEvent) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    e.preventDefault();
    logResizeRef.current = { startY: e.clientY, startH: logHeight };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  };

  const onLogResizeMove = (e: React.PointerEvent) => {
    const drag = logResizeRef.current;
    if (!drag) return;
    e.stopPropagation();
    setLogHeight(clampLogHeight(drag.startH + (drag.startY - e.clientY), boardRef.current?.clientHeight || 0));
  };

  const onLogResizeUp = () => {
    logResizeRef.current = null;
  };

  return (
        <div
            data-aw-zoom="log"
            className={`aw-log-dock${logOpen ? " is-open" : ""}`}
            aria-hidden={!logOpen}
            style={{ height: logHeight }}
            onPointerDown={(e) => e.stopPropagation()}
            onPointerMove={(e) => e.stopPropagation()}
            onPointerUp={(e) => e.stopPropagation()}
            onWheel={(e) => e.stopPropagation()}
            onContextMenu={(e) => {
              e.preventDefault();
              e.stopPropagation();
              const picked = window.getSelection()?.toString().trim();
              copyLog(picked || undefined);
            }}
          >
            <div
              className="aw-log-resize"
              title="Drag to resize"
              onPointerDown={onLogResizeDown}
              onPointerMove={onLogResizeMove}
              onPointerUp={onLogResizeUp}
              onPointerCancel={onLogResizeUp}
            />
            <div className="aw-log-dock-head">
              <strong>{visibleRun ? `Run ${workflowRuns.indexOf(visibleRun) + 1} · ${visibleRun.state}` : "Run log"}</strong>
              <button
                type="button"
                className="aw-log-copy"
                title="Copy log"
                disabled={!runLogHasContent(log)}
                onClick={() => copyLog()}
              >
                {logCopied ? "Copied" : "Copy log"}
              </button>
              <button type="button" className="aw-log-copy aw-log-clear" title="Clear this PC's run log for this workflow" disabled={!canClearRuns || clearingRuns} onClick={() => void clearLog()}>
                Clear log
              </button>
              <button type="button" className="icon-btn" title="Hide" aria-label="Hide run log" onClick={() => setLogOpen(false)}>
                <Icons.Close />
              </button>
            </div>
            <div className="aw-log-dock-body selectable-text">
              {/* Live while anything runs: a test, one node, Try again or Use this. */}
              {visibleRun?.state === "running" || (!visibleRun && (busy || runningNode)) || (live && !visibleRun?.result) ? (
                <ol className="aw-live-steps" aria-live="polite">
                  {live?.lines.length ? live.lines.map((line, index) => <li key={index} className={`aw-live-line is-${line.state}${line.state === "error" ? " is-err" : ""}`}>
                    {line.state === "running" ? <span className="aw-live-spin" aria-hidden="true"><Icons.Spinner /></span> : null}
                    {line.label} {line.state === "running" ? "· running…" : line.state === "ok" ? "ok" : line.state === "stopped" ? "· stopped" : `— ${line.error || "failed"}`}
                  </li>) : <li className="aw-live-line is-running"><span className="aw-live-spin" aria-hidden="true"><Icons.Spinner /></span>Starting…</li>}
                </ol>
              ) : runLogHasContent(log) ? (<>
                <ol>
                  {log?.ok === false && log.error ? <li className="is-err">{log.error}</li> : null}
                  <RunSteps steps={log?.steps || []} onOpenCode={openCodeAt} />
                </ol>
                {log?.outputs && Object.keys(log.outputs).length ? <p className="aw-log-returned">Returned: {Object.entries(log.outputs).map(([key, value]) => `${key} = ${typeof value === "string" ? value : JSON.stringify(value)}`).join(", ")}</p> : null}
              </>) : (
                <p>
                  Test a workflow to see steps here. Return to user sends results back to your chat. Schedules only fire while the panel is running.
                </p>
              )}
            </div>
          </div>
  );
}
