import { useEffect, useRef, useState } from "react";

import { terminalText } from "../automations/TerminalOutput";
import { getApi } from "../hooks/usePanelApi";
import { requestOpenTerminalTab } from "../navigation/openTerminalTab";

export const TerminalGlyph = () => (
  <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden>
    <path d="M4 17l6-5-6-5" />
    <path d="M12 19h8" />
  </svg>
);

/** Terminal text a person reads: no colour codes, no Ducky's run wrapper (its echo and markers). */
export function tailText(output: string): string {
  return terminalText(output)
    .split("\n")
    .filter((line) => !line.includes("__DUCKY_") && !line.includes("$__duckyWas"))
    .join("\n")
    .replace(/\n+$/, "");
}

/** A terminal's output folding open under its row; Open terminal shows the session's tab. */
export function TerminalTail({
  output,
  open,
  live,
  sessionId = "",
  label = "Terminal",
}: {
  output: string;
  open: boolean;
  live: boolean;
  sessionId?: string;
  label?: string;
}) {
  const ref = useRef<HTMLPreElement | null>(null);
  const follow = useRef(true);
  // A terminal Ducky closed after the run: the button says so instead of doing nothing.
  const [gone, setGone] = useState("");
  const closed = gone !== "" && gone === sessionId;
  const text = tailText(output);
  useEffect(() => {
    if (open && ref.current && follow.current) ref.current.scrollTop = ref.current.scrollHeight;
  }, [open, text]);
  return (
    <div className={`chat-workflow-run-term${open ? " is-open" : ""}`} aria-hidden={!open}>
      <div className="chat-workflow-run-term-inner">
        <div className="chat-workflow-run-term-head">
          <span className={`chat-workflow-run-term-live${live ? " is-live" : ""}`} />
          <span>{live ? "Live output" : "Output"}</span>
          {sessionId ? (
            <button
              type="button"
              className="chat-workflow-run-term-open"
              tabIndex={open ? 0 : -1}
              disabled={closed}
              onClick={() => void requestOpenTerminalTab(sessionId).then((shown) => { if (!shown) setGone(sessionId); })}
              title={closed ? "This terminal was closed after the command. Its output is below." : "Open this terminal in a tab"}
            >
              <TerminalGlyph />
              {closed ? "Terminal closed" : "Open terminal"}
            </button>
          ) : null}
        </div>
        <pre
          ref={ref}
          aria-label={`${label} output`}
          onScroll={(event) => {
            const el = event.currentTarget;
            follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
          }}
        >
          {text || "Waiting for output…"}
        </pre>
      </div>
    </div>
  );
}

/** A terminal run's result as an object, null when it isn't one. */
function runRecord(result: unknown): Record<string, unknown> | null {
  let value = result;
  if (Array.isArray(value)) {
    // MCP content blocks: [{type: "text", text: "{...}"}]
    const block = value.find((b) => b && typeof b === "object" && typeof (b as { text?: unknown }).text === "string");
    value = block ? (block as { text: string }).text : "";
  }
  if (typeof value === "string") {
    try {
      value = JSON.parse(value);
    } catch {
      return null;
    }
  }
  return value && typeof value === "object" ? (value as Record<string, unknown>) : null;
}

/** The terminal a run was in, when its result names it (a sandbox run does). */
export function terminalRunSession(result: unknown): string {
  const id = runRecord(result)?.session_id;
  return typeof id === "string" ? id : "";
}

/** What a finished terminal command printed, from its tool result (an object or its JSON text). */
export function terminalRunOutput(result: unknown): string {
  const rec = runRecord(result);
  if (!rec) return "";
  for (const key of ["output_tail", "output_so_far", "output", "stdout"]) {
    const text = rec[key];
    if (typeof text === "string" && tailText(text).trim()) return text;
  }
  return "";
}

/** A finished command's output stays on its card, open: a test run's results, not a folded row
 *  (Nov 5 2026: the live tail vanished the moment the run ended). */
export function FinishedTerminalTail({ output, sessionId = "" }: { output: string; sessionId?: string }) {
  return (
    <div className="tool-execution-card-terminal-tail">
      <TerminalTail output={output} open live={false} sessionId={sessionId} />
    </div>
  );
}

const POLL_MS = 700;

/** A terminal session's recent output, polled while the caller is mounted. */
export function useTerminalOutput(sessionId: string, maxChars = 8000): string {
  const [output, setOutput] = useState("");
  useEffect(() => {
    if (!sessionId) return;
    let stopped = false;
    let timer = 0;
    const poll = async () => {
      try {
        const res = await getApi()?.terminal_read_output(sessionId, maxChars);
        if (!stopped && res) setOutput(String(res.output ?? ""));
      } catch {
        // the next poll tries again
      }
      if (!stopped) timer = window.setTimeout(() => void poll(), POLL_MS);
    };
    void poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [sessionId, maxChars]);
  return output;
}

/** While a terminal command runs, show what it prints (polled), never just a spinner. */
export function LiveTerminalTail({ sessionId }: { sessionId: string }) {
  const output = useTerminalOutput(sessionId);
  return (
    <div className="tool-execution-card-terminal-tail">
      <TerminalTail output={output} open live sessionId={sessionId} />
    </div>
  );
}
