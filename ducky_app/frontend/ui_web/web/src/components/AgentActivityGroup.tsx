import { toolActivityId, useToolActivityTarget } from "../navigation/toolActivity";
import { memo, useMemo, useEffect } from "react";
import { Icons } from "../icons/Icons";
import {
  chatCollapseKey,
  useChatCollapseScope,
  useChatCollapseState,
} from "../hooks/useChatCollapseState";
import { ToolExecutionCard } from "./ToolExecutionCard";
import { SpeakMessageButton } from "../voice/VoiceControls";
import { formatSeconds } from "../utils/format";
import { ThoughtText } from "./ThoughtText";
import { ToolViewStrip } from "./tool-cards/ToolInlineView";
import { SiteIcons, WebAsks, webCallsOf, WebRoundBody } from "./tool-cards/WebLookup";
import type { ActivityItem } from "../utils/chatMessageGroups";
import type { ChatTab, LinkedAgent, MessageAuthorDto } from "../types/panel";
import { ShowMeButtons } from "./ShowMeButtons";
import { toolRowText } from "../utils/agentActivity";
import { useNow } from "../utils/sharedClock";
import { webRound } from "../utils/webLookup";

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

/** The first sentence of a thought's first paragraph, raw (inline code kept): what the agent says. */
function firstSentence(text: string): string {
  const para = (text.split(/\r?\n\s*\r?\n/).find((p) => p.trim()) ?? "").replace(/\s+/g, " ").trim();
  const m = /^(.+?[.!?])(?:\s|$)/.exec(para);
  return m ? m[1] : para;
}

type ToolItem = Extract<ActivityItem, { kind: "tool" }>;

/** "3 tools · 4s": the tools and the time they and the thinking took, whole seconds. */
function groupStats(items: ActivityItem[]): string {
  const tools = items.filter((i) => i.kind === "tool").length;
  let ms = totalThinkingDurationMs(items);
  for (const i of items) if (i.kind === "tool") ms += i.result?.tool?.durationMs ?? i.intent.tool?.durationMs ?? 0;
  const parts: string[] = [];
  if (tools) parts.push(tools === 1 ? "1 tool" : `${tools} tools`);
  if (ms >= 1000) parts.push(formatSeconds(Math.round(ms / 1000)));
  return parts.join(" · ");
}

/** The small row under what the agent said: what its tools did (the first, then "+N more"),
 *  or, with no tools, how long it thought. Live with a phase, the phase. */
function activityGroupLabel(
  items: ActivityItem[],
  live: boolean,
  focusText?: string,
  liveThinking?: Extract<ActivityItem, { kind: "thinking" }> | null,
  liveElapsedMs = 0,
): string {
  const focus = (focusText || "").trim();
  if (live && focus) return focus;
  const tools = items.filter((i): i is ToolItem => i.kind === "tool");
  if (tools.length) {
    const first = tools[0];
    const text = toolRowText(first.intent, first.result, !toolRunning(first));
    return tools.length > 1 ? `${text} +${tools.length - 1} more` : text;
  }
  if (live && liveThinking) {
    const secs = liveElapsedMs >= 1000 ? Math.floor(liveElapsedMs / 1000) : 0;
    return secs >= 1 ? `Thinking… ${formatSeconds(secs)}` : "Thinking…";
  }
  const totalThinkMs = totalThinkingDurationMs(items);
  return totalThinkMs >= 1000 ? `Thought for ${formatSeconds(Math.round(totalThinkMs / 1000))}` : "Thought process";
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
 * One step of the agent's work, read like talk: the thought's first sentence as a chat
 * line, then one small folded row for the tools it ran. Opened, the whole thought and
 * every tool card.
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
  const lead = items[0]?.kind === "thinking" ? items[0] : null;
  // A thought of only markup ("**") says nothing, nor does one before the answer to the
  // person's message: only the answer itself speaks there.
  const said = lead && !lead.quiet && /[\p{L}\p{N}]/u.test(lead.text) ? firstSentence(lead.text) : "";
  const toolCount = items.reduce((n, i) => n + (i.kind === "tool" ? 1 : 0), 0);
  // A lone thought that is only what was said has nothing more to open.
  const foldable = live || toolCount > 0 || items.length > 1 || (lead ? lead.text.replace(/\s+/g, " ").trim() !== said : true);
  // Searches and pages only: one quiet line with the sites' icons, no box when it opens.
  const webCalls = useMemo(() => webCallsOf(items), [items]);
  const web = useMemo(() => (webCalls ? webRound(webCalls) : null), [webCalls]);
  const label = web?.label ?? activityGroupLabel(items, live, focusText, liveThinking, liveElapsedMs);
  const stats = useMemo(() => groupStats(items), [items]);
  const speaker = speakerParts(author);

  return (
    <div className={`agent-activity-group${live ? " agent-activity-group--live" : ""}${lead?.quiet ? " agent-activity-group--quiet" : ""}`}>
      {said ? (
        <div className="agent-activity-group-said">
          {speaker.name ? (
            <span className="agent-activity-group-speaker" style={{ ["--member-color" as string]: author?.color || "var(--accent)" }}>
              {speaker.name}
            </span>
          ) : null}
          <ThoughtText text={said} />
          {lead && !lead.isStreaming ? (
            <div className="message-bubble-voice-actions">
              <SpeakMessageButton text={lead.text} voiceId={author?.tts_voice} speed={author?.tts_speed} />
            </div>
          ) : null}
        </div>
      ) : null}
      {foldable ? (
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
            {speaker.name && !said ? (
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
            {web ? <SiteIcons sites={web.sites} /> : null}
            <span className={`agent-activity-group-label${web ? " web-round-label" : ""}`} title={label}>{label}</span>
            {web?.facts ? <span className="web-round-facts" title={web.facts}>{web.facts}</span> : null}
            {stats && !web ? <span className="agent-activity-group-stats">{stats}</span> : null}
            {live ? <span className="agent-activity-group-pulse" aria-hidden="true" /> : null}
          </button>
        </div>
      ) : null}
      {!open && liveThinking && liveThinking !== lead && !liveThinking.quiet ? (
        <div className="agent-activity-group-live-thought" onClick={() => setOpen(true)}>
          <ThoughtText text={liveThinking.text} />
        </div>
      ) : null}
      {!open ? <ToolViewStrip items={items} /> : null}
      {!open && web ? <WebAsks steps={web.steps} /> : null}
      {open && webCalls ? (
        <div className="web-round-body">
          {items.map((item) =>
            item.kind === "thinking" && /[\p{L}\p{N}]/u.test(item.text) && item.text.replace(/\s+/g, " ").trim() !== said ? (
              <div key={item.id} className="agent-activity-step-thought">
                <ThoughtText text={item.text} />
              </div>
            ) : null,
          )}
          <WebRoundBody calls={webCalls} convId={convId} />
        </div>
      ) : open && foldable ? (
        <div className="agent-activity-group-body">
          {items.map((item) =>
            item.kind === "thinking" ? (
              <div key={item.id} className="agent-activity-step-thought">
                <ThoughtText text={item.text} />
              </div>
            ) : (
              <ToolExecutionCard
                key={item.id}
                intent={item.intent}
                result={item.result}
                convId={convId}
                captureKeys={captureAskKeys}
                embedded
                startOpen={toolCount === 1}
                onOpenChat={onOpenChat}
                onStopLinked={onStopLinked}
                onOpenFile={onOpenFile}
                allChats={allChats}
                liveLinkedAgents={liveLinkedAgents}
                externalAgent={externalAgent}
              />
            ),
          )}
          <ShowMeButtons items={items} className="agent-activity-group-showme--inside" />
        </div>
      ) : null}
    </div>
  );
});
