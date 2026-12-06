import { useEffect, useRef } from "react";
import { Icons } from "../icons/Icons";
import {
  chatCollapseKey,
  readChatCollapseFlag,
  useChatCollapseScope,
  useChatCollapseState,
  writeChatCollapseFlag,
} from "../hooks/useChatCollapseState";
import { useNow } from "../utils/sharedClock";
import { InlineStopButton } from "./InlineStopButton";
import { formatThoughtLabel, ThoughtText } from "./ThoughtText";

interface ThinkingBlockProps {
  text: string;
  /** True while reasoning is still streaming in for this turn. */
  isStreaming?: boolean;
  /** True when the turn crashed/stalled mid-thought — keep the reasoning shown. */
  interrupted?: boolean;
  /** Completed (or gateway-provided) thought duration in milliseconds. */
  durationMs?: number;
  /** Wall-clock ms when this live thought segment began streaming. */
  startedAt?: number;
  /** Embedded inside an AgentActivityGroup — compact Antigravity-style row. */
  compact?: boolean;
  /** Stop the live run (visible on the collapsed header while thinking). */
  onStop?: () => void;
}

/**
 * Antigravity-style collapsible reasoning panel (`Thought for 6s ⌄`).
 * Auto-expands while the model is thinking, collapses to a one-line summary once
 * finished, and formats inline code/bold cleanly without raw HTML injection.
 */
export function ThinkingBlock({
  text,
  isStreaming,
  interrupted,
  durationMs,
  startedAt,
  compact = false,
  onStop,
}: ThinkingBlockProps) {
  const collapseScope = useChatCollapseScope();
  const openKey = chatCollapseKey(collapseScope, "thinking");
  const userToggledKey = chatCollapseKey(collapseScope, "thinking-user");
  const defaultOpen = !!isStreaming || !!interrupted;
  const [open, setOpen] = useChatCollapseState(openKey, defaultOpen);
  const userToggled = useRef(readChatCollapseFlag(userToggledKey));
  const bodyRef = useRef<HTMLDivElement>(null);
  const now = useNow(1000, Boolean(isStreaming && startedAt));

  useEffect(() => {
    if (userToggled.current) return;
    setOpen(!!isStreaming || !!interrupted);
  }, [isStreaming, interrupted, setOpen]);

  // Keep the newest reasoning in view while streaming and expanded.
  useEffect(() => {
    if (open && isStreaming && bodyRef.current) {
      bodyRef.current.scrollTop = bodyRef.current.scrollHeight;
    }
  }, [text, open, isStreaming]);

  const trimmed = text.trim();
  if (!trimmed) return null;

  const elapsedMs = isStreaming && startedAt ? Math.max(0, now - startedAt) : undefined;
  const label = formatThoughtLabel({ isStreaming, interrupted, durationMs, elapsedMs });

  return (
    <div
      className={[
        "thinking-block",
        isStreaming ? "thinking-block--streaming" : "",
        compact ? "thinking-block--compact" : "",
      ]
        .filter(Boolean)
        .join(" ")}
    >
      <div className="thinking-block-header-row">
        <button
          type="button"
          className="thinking-block-header"
          onClick={() => {
            userToggled.current = true;
            writeChatCollapseFlag(userToggledKey, true);
            setOpen((v) => !v);
          }}
          aria-expanded={open}
        >
          <span className={`thinking-block-caret${open ? " is-open" : ""}`}>
            <Icons.ChevronDown />
          </span>
          <span className="thinking-block-label">{label}</span>
          {isStreaming ? <span className="thinking-block-pulse" aria-hidden="true" /> : null}
        </button>
        {isStreaming && onStop ? <InlineStopButton onClick={onStop} /> : null}
      </div>
      {open ? (
        <div ref={bodyRef} className="thinking-block-body">
          <ThoughtText text={trimmed} />
        </div>
      ) : null}
    </div>
  );
}
