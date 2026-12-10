import { toolActivityId, useToolActivityTarget } from "../navigation/toolActivity";
import { memo, useMemo, useEffect } from "react";
import { Icons } from "../icons/Icons";
import {
  ChatCollapseScopeProvider,
  chatCollapseKey,
  useChatCollapseScope,
  useChatCollapseState,
} from "../hooks/useChatCollapseState";
import { ToolExecutionCard } from "./ToolExecutionCard";
import { ThinkingBlock } from "./ThinkingBlock";
import { formatThoughtSeconds, ThoughtText } from "./ThoughtText";
import { ToolViewStrip } from "./tool-cards/ToolInlineView";
import type { ActivityItem } from "../utils/chatMessageGroups";
import type { ChatTab, LinkedAgent, MessageAuthorDto } from "../types/panel";
import { replayShowMe, showMeLabel, showMeRequestFromTool } from "./tool-cards/bodies/ShowMeBody";
import { unwrapCodingAgentTool } from "../utils/unwrapCodingAgentTool";
import { useNow } from "../utils/sharedClock";
import type { ShowMeRequest } from "../showme/ShowMeService";

interface AgentActivityGroupProps {
  items: ActivityItem[];
  author?: MessageAuthorDto;
  convId?: string;
  captureAskKeys?: boolean;
  /** Persistent phase/focus title while this activity group is live. */
  focusText?: string;
  onOpenChat?: (chat: ChatTab) => void;
  onStopLinked?: (childConvId: string) => void;
  onOpenFile?: (path: string, name: string, options?: { line?: number }) => void;
  allChats?: ChatTab[];
  liveLinkedAgents?: LinkedAgent[];
  externalAgent?: boolean;
}

function toolRunning(item: Extract<ActivityItem, { kind: "tool" }>): boolean {
  const status = item.result?.tool?.status ?? item.intent.tool?.status;
  if (status) return status === "pending" || status === "running";
  return !item.result;
}

function findLiveThinking(items: ActivityItem[]): Extract<ActivityItem, { kind: "thinking" }> | null {
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (item.kind === "thinking" && item.isStreaming && item.text.trim()) return item;
  }
  return null;
}

function totalThinkingDurationMs(items: ActivityItem[]): number {
  let total = 0;
  for (const item of items) {
    if (item.kind === "thinking" && typeof item.durationMs === "number" && item.durationMs > 0) {
      total += item.durationMs;
    }
  }
  return total;
}

const THOUGHT_TITLE_CHARS = 80;

/** A thought's first line as plain text: what that step was for. Markdown marks go;
 *  code keeps its own underscores and stars (`upsert_run_message`, `src/**`). */
function thoughtTitle(text: string): string {
  const line = text.split(/\r?\n/).find((l) => l.trim()) ?? "";
  const plain = line
    .split("`")
    .map((part, i) =>
      i % 2 ? part : part.replace(/\*+/g, "").replace(/(^|[^A-Za-z0-9])_+/g, "$1").replace(/_+(?![A-Za-z0-9])/g, ""),
    )
    .join("")
    .replace(/^\s*(?:#+|[-•>])\s+/, "")
    .replace(/\s+/g, " ")
    .trim();
  return plain.length > THOUGHT_TITLE_CHARS ? `${plain.slice(0, THOUGHT_TITLE_CHARS - 1).trimEnd()}…` : plain;
}

function activityGroupLabel(
  items: ActivityItem[],
  live: boolean,
  focusText?: string,
  liveThinking?: Extract<ActivityItem, { kind: "thinking" }> | null,
  liveElapsedMs = 0,
): string {
  const toolCount = items.reduce((n, i) => n + (i.kind === "tool" ? 1 : 0), 0);
  const thinkCount = items.length - toolCount;
  const totalThinkMs = totalThinkingDurationMs(items);
  const thoughtSummary =
    totalThinkMs >= 1000
      ? `Thought for ${formatThoughtSeconds(Math.round(totalThinkMs / 1000))}`
      : "Thought process";

  const focus = (focusText || "").trim();
  if (live && focus) {
    return focus;
  }
  if (live && liveThinking) {
    const secs = liveElapsedMs >= 1000 ? Math.floor(liveElapsedMs / 1000) : 0;
    const thinkLabel = secs >= 1 ? `Thinking… ${formatThoughtSeconds(secs)}` : "Thinking…";
    if (toolCount > 0) {
      return `${thinkLabel} · ${toolCount === 1 ? "1 tool" : `${toolCount} tools`}`;
    }
    return thinkLabel;
  }
  if (live && thinkCount > 0 && toolCount === 0) return "Thinking…";
  if (live && toolCount > 0) {
    const done = items.filter(
      (i) => i.kind === "tool" && !toolRunning(i),
    ).length;
    return done < toolCount
      ? `Running tools… ${done}/${toolCount}`
      : thinkCount > 0
        ? `${thoughtSummary} · ${toolCount === 1 ? "1 tool" : `${toolCount} tools`}`
        : `${toolCount === 1 ? "1 tool" : `${toolCount} tools`}`;
  }
  // Finished: a group that opens with a thought is titled with that thought's own words.
  const lead = items[0];
  const leadTitle = !live && lead?.kind === "thinking" ? thoughtTitle(lead.text) : "";
  const parts: string[] = [];
  if (thinkCount > 0) parts.push(leadTitle || thoughtSummary);
  if (toolCount === 1) parts.push("1 tool");
  else if (toolCount > 1) parts.push(`${toolCount} tools`);
  return parts.join(" · ") || "Activity";
}

/** Show me calls in the group that finished: each gets a button that stays visible folded. */
function showMeButtons(items: ActivityItem[]): Array<{ id: string; request: ShowMeRequest }> {
  const out: Array<{ id: string; request: ShowMeRequest }> = [];
  for (const item of items) {
    if (item.kind !== "tool" || toolRunning(item)) continue;
    const tool = item.result?.tool ?? item.intent.tool;
    const rawArgs = item.result?.tool?.arguments ?? item.intent.tool?.arguments ?? {};
    const call = unwrapCodingAgentTool(tool?.name ?? "", rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs) ? rawArgs as Record<string, unknown> : {});
    const request = showMeRequestFromTool(call.name, call.arguments);
    if (request) out.push({ id: item.id, request });
  }
  return out;
}

/** Nested hubs as a breadcrumb, leaf name last. Strips a "Group — " prefix already baked into name. */
function speakerParts(author?: MessageAuthorDto): { path: string[]; name: string } {
  if (!author) return { path: [], name: "" };
  const path = (author.group_path ?? []).map((s) => s.trim()).filter(Boolean);
  let name = (author.name ?? "").trim();
  for (const group of path) {
    const prefix = `${group} — `;
    if (name.startsWith(prefix)) name = name.slice(prefix.length);
  }
  return { path, name };
}

/**
 * Antigravity-grade activity accordion: consecutive per-step collapsible thoughts
 * (`Thought for 6s ⌄`) and rich tool rows (`Read file Header.tsx #L1-450`) share
 * one clean collapsible group, with live phase/focus header and live thinking preview.
 *
 * Open state is sticky (user click only). New tools / live↔idle must not
 * auto-expand or auto-collapse — that caused constant open/close flicker.
 */
export const AgentActivityGroup = memo(function AgentActivityGroup({
  items,
  author,
  convId = "",
  captureAskKeys = false,
  focusText = "",
  onOpenChat,
  onStopLinked,
  onOpenFile,
  allChats = [],
  liveLinkedAgents = [],
  externalAgent = false,
}: AgentActivityGroupProps) {
  const target = useToolActivityTarget(convId);
  const collapseScope = useChatCollapseScope();
  const openKey = chatCollapseKey(collapseScope, "activity-group");

  const liveThinking = useMemo(() => findLiveThinking(items), [items]);
  const live = useMemo(
    () => Boolean(liveThinking) || items.some((i) => i.kind === "tool" && toolRunning(i)),
    [items, liveThinking],
  );
  const now = useNow(1000, Boolean(liveThinking?.startedAt));
  const liveElapsedMs = liveThinking?.startedAt ? Math.max(0, now - liveThinking.startedAt) : 0;

  const [open, setOpen] = useChatCollapseState(openKey, false);
  const targetInside = !!target && items.some((i) => i.kind === "tool" && toolActivityId(i.intent.tool) === target.toolId);
  useEffect(() => { if (targetInside) setOpen(true); }, [target, targetInside, setOpen]);
  const toolCount = items.reduce((n, i) => n + (i.kind === "tool" ? 1 : 0), 0);
  const label = activityGroupLabel(items, live, focusText, liveThinking, liveElapsedMs);
  const speaker = speakerParts(author);
  const shows = useMemo(() => showMeButtons(items), [items]);

  return (
    <div className={`agent-activity-group${live ? " agent-activity-group--live" : ""}`}>
      <div className="agent-activity-group-header-row">
        <button
          type="button"
          className="agent-activity-group-header"
          onClick={() => setOpen((v) => !v)}
          aria-expanded={open}
        >
          <span className={`agent-activity-group-caret${open ? " is-open" : ""}`}>
            <Icons.ChevronDown />
          </span>
          {speaker.name ? (
            <span
              className="agent-activity-group-speaker"
              style={{ ["--member-color" as string]: author?.color || "var(--accent)" }}
            >
              {speaker.path.map((crumb, i) => (
                <span key={`${i}-${crumb}`} className="agent-activity-group-crumb">
                  {crumb}
                  <span className="agent-activity-group-crumb-sep" aria-hidden="true">
                    ›
                  </span>
                </span>
              ))}
              {speaker.name}
            </span>
          ) : null}
          <span className="agent-activity-group-label" title={label}>{label}</span>
          {!open && toolCount > 0 ? (
            <span className="agent-activity-group-meta">{toolCount}</span>
          ) : null}
          {live ? <span className="agent-activity-group-pulse" aria-hidden="true" /> : null}
        </button>
      </div>
      {!open && liveThinking ? (
        <div className="agent-activity-group-live-thought" onClick={() => setOpen(true)}>
          <ThoughtText text={liveThinking.text} />
        </div>
      ) : null}
      {shows.length ? (
        <div className="agent-activity-group-showme" role="group" aria-label="Show me">
          {shows.map(({ id, request }) => (
            <button key={id} type="button" className="tool-card-showme-button" title="Take me there and highlight it" onClick={() => void replayShowMe(request)}>
              <Icons.Sparkles />
              <span>Show me: {showMeLabel(request)}</span>
            </button>
          ))}
        </div>
      ) : null}
      {!open ? <ToolViewStrip items={items} /> : null}
      {open ? (
        <div className="agent-activity-group-body">
          {items.map((item) =>
            item.kind === "thinking" ? (
              <ChatCollapseScopeProvider key={item.id} scope={`${collapseScope}:thought:${item.id}`}>
                <div className="agent-activity-group-thought-row">
                  <ThinkingBlock
                    text={item.text}
                    durationMs={item.durationMs}
                    startedAt={item.startedAt}
                    isStreaming={item.isStreaming}
                    interrupted={item.incomplete}
                    compact
                  />
                </div>
              </ChatCollapseScopeProvider>
            ) : (
              <ToolExecutionCard
                key={item.id}
                intent={item.intent}
                result={item.result}
                convId={convId}
                captureKeys={captureAskKeys}
                embedded
                onOpenChat={onOpenChat}
                onStopLinked={onStopLinked}
                onOpenFile={onOpenFile}
                allChats={allChats}
                liveLinkedAgents={liveLinkedAgents}
                externalAgent={externalAgent}
              />
            ),
          )}
        </div>
      ) : null}
    </div>
  );
});
