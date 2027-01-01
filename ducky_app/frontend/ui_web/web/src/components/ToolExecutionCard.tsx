import { formatElapsedMs } from "../hooks/chatTurnTimer";
import { getBackgroundJobs } from "../hooks/backgroundActivity";
import { getApi } from "../hooks/usePanelApi";
import { toolActivityId, useToolActivityTarget } from "../navigation/toolActivity";
import { toolExitCode } from "../utils/toolExitCode";
import { memo, useEffect, useMemo, useState, type KeyboardEvent, type MouseEvent } from "react";
import { useNow } from "../utils/sharedClock";
import { getAskUserSessionForConv, subscribeAskUser } from "../ask-user";
import { Icons } from "../icons/Icons";
import { chatCollapseKey, useChatCollapseScope, useChatCollapseState } from "../hooks/useChatCollapseState";
import { ChatListPanel, SingleChatPanel } from "./ChatListPanel";
import { LinkedAgentCard } from "./LinkedAgentCard";
import { ToolFileEditDiff } from "./ToolFileEditDiff";
import type { FileEditData } from "../types/panel";
import { DefaultBody } from "./tool-cards/bodies/DefaultBody";
import { FileProtectionRecovery } from "./FileProtectionRecovery";
import { walkthroughStepsFromTool } from "./tool-cards/bodies/WalkthroughBody";
import { replayShowMe, showMeLabel, showMeRequestFromTool } from "./tool-cards/bodies/ShowMeBody";
import { isLookAtPicture, isPictureSearch, resolveToolCategory, webToolIcon } from "./tool-cards/toolCategories";
import { ToolInlineView, ToolOpenChip, openTargetFor } from "./tool-cards/ToolInlineView";
import { bareToolName, hasViewContent, toolPage, toolViewSpec } from "./tool-cards/toolView";
import { FinishedTerminalTail, LiveTerminalTail, terminalRunOutput, terminalRunSession } from "./TerminalTail";
import { useToolOwners } from "../hooks/useToolView";
import { usePluginContributions } from "../hooks/usePluginContributions";
import { runAgentWalkthrough } from "../walkthrough/agentWalkthrough";
import type { ChatMessage, ChatTab, LinkedAgent, ToolCallData } from "../types/panel";
import {
  parseChatListFromToolResult,
  parseListedChatFromToolResult,
  resolveChatTab,
} from "../utils/chatList";
import {
  isChatToolName,
  linkedAgentFromToolResult,
  pendingLinkedFromChatTool,
} from "../utils/linkedAgents";
import { formatToolDuration, humanToolLabel, isWebLookupTool, shortPathName, toolCardDetail, toolFiles, webToolLabel } from "../utils/agentActivity";
import { fmtCompactTokens } from "../utils/contextFormat";
import { unwrapCodingAgentTool } from "../utils/unwrapCodingAgentTool";
import { effectiveFileEdits } from "../utils/fileEditDiff";
import { basename } from "../verse-editor/utils/isVerseFile";
import { RichFileLink } from "./rich-content/RichFileLink";

type LoadFileEdits = (convId: string, rowId: number | null, toolCallId?: string) =>
  Promise<{ ok: boolean; fileEdits?: FileEditData[]; error?: string }>;
/** A live card's edit is stored by the turn's checkpoint about a second after the card
 *  shows: asked before that, it is asked again a few times. */
const LIVE_EDIT_TRIES = 5;
const LIVE_EDIT_WAIT_MS = 600;

/** Reads one file edit whole for a card that came without the edit's texts
 *  (`contentOmitted`): a saved row by its id, a running turn's card by its tool call id. */
function fullEditLoader(convId: string, rowId: unknown, callId: unknown, path: string): (() => Promise<FileEditData | null>) | undefined {
  const saved = typeof rowId === "number";
  if (!convId || (!saved && (typeof callId !== "string" || !callId))) return undefined;
  return async () => {
    const api = getApi() as { load_tool_file_edits?: LoadFileEdits } | undefined;
    for (let tries = 1; ; tries += 1) {
      const res = await (saved ? api?.load_tool_file_edits?.(convId, rowId) : api?.load_tool_file_edits?.(convId, null, callId as string));
      const found = res?.ok ? (res.fileEdits ?? []).find((edit) => edit.path === path) ?? null : null;
      if (found || saved || tries >= LIVE_EDIT_TRIES) return found;
      await new Promise((resolve) => setTimeout(resolve, LIVE_EDIT_WAIT_MS));
    }
  };
}

type WholeCall = { result?: string; arguments?: Record<string, unknown> };
/** Newest rows searched for a running turn's call, which has no saved row id on screen yet. */
const LIVE_CALL_ROWS = 300;

/** A call whose texts are cut on screen, read whole from the saved chat. */
async function loadWholeCall(convId: string, rowId: unknown, tool: ToolCallData | undefined): Promise<WholeCall> {
  const api = getApi();
  if (typeof rowId === "number" && !tool?.argumentsCut) {
    const res = await api?.load_tool_result?.(convId, rowId);
    if (res?.ok && typeof res.result === "string") return { result: res.result };
    throw new Error(res?.error || "Could not load the full result");
  }
  let id = rowId;
  if (typeof id !== "number") {
    const rows = tool?.id ? await api?.load_messages(convId, null, LIVE_CALL_ROWS) : [];
    id = (rows ?? []).filter((m) => m.role !== "tool" && m.tool && m.tool.id === tool?.id).pop()?.id;
    if (typeof id !== "number") throw new Error("Not saved yet. Try again in a moment.");
  }
  const [row] = (await api?.load_messages(convId, (id as number) + 1, 1, true)) ?? [];
  if (row?.id !== id || !row.tool) throw new Error("Could not load the full result");
  return { result: row.tool.result, arguments: row.tool.arguments };
}

/** "Show full result (40 KB)" under a call the page or `load_messages` cut; the click reads it whole. */
function FullResultButton({ convId, rowId, tool, onLoaded }: {
  convId: string;
  rowId: unknown;
  tool: ToolCallData | undefined;
  onLoaded: (whole: WholeCall) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const load = async () => {
    setBusy(true);
    setError("");
    try {
      onLoaded(await loadWholeCall(convId, rowId, tool));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };
  const size = tool?.resultBytes ? ` (${Math.max(1, Math.round(tool.resultBytes / 1024))} KB)` : "";
  const what = tool?.resultTruncated ? "result" : "call";
  return (
    <div className="tool-execution-card-hint">
      <button type="button" className="tool-execution-card-full-btn" disabled={busy} onClick={() => void load()}>
        {busy ? "Loading…" : `Show full ${what}${size}`}
      </button>
      {error ? <span role="alert"> {error}</span> : null}
    </div>
  );
}

/** Shell commands that may change files: their row stays above the file cards. */
const COMMAND_TOOL = /(^|__)(command_execution|bash|shell|powershell|run_terminal_cmd|ducky_terminal_run|sandbox_run)$/i;
/** A command that changed more files than this shows one folded "N files changed" bar. */
const BULK_SHELL_EDIT_THRESHOLD = 4;

interface ToolExecutionCardProps {
  intent: ChatMessage;
  result: ChatMessage | null;
  /** Owning chat — used to detect a live ask docked above the composer. */
  convId?: string;
  /** When true, this chat pane is visible (unused for ask dock; kept for callers). */
  captureKeys?: boolean;
  onOpenChat?: (chat: ChatTab) => void;
  onStopLinked?: (childConvId: string) => void;
  onOpenFile?: (path: string, name: string, options?: { line?: number }) => void;
  allChats?: ChatTab[];
  liveLinkedAgents?: LinkedAgent[];
  /** Chat runs on a BYOA coding agent — its native tools never touch the UEFN listener. */
  externalAgent?: boolean;
  /** Nested inside an activity accordion — denser chrome, no outer margin. */
  embedded?: boolean;
  /** The only tool of an opened group: one press shows what it did, not a second folded row. */
  startOpen?: boolean;
}

function formatPayload(value: unknown): string {
  if (value === undefined || value === null || value === "") {
    return "";
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!trimmed) return "";
    try {
      return JSON.stringify(JSON.parse(trimmed), null, 2);
    } catch {
      return value;
    }
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function toolMeta(intent: ChatMessage, result: ChatMessage | null): ToolCallData {
  const done = result?.tool;
  const start = intent.tool;
  const rawArgs = done?.arguments ?? start?.arguments ?? {};
  const unwrapped = unwrapCodingAgentTool(
    done?.name ?? start?.name ?? "tool",
    rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs)
      ? (rawArgs as Record<string, unknown>)
      : {},
  );
  return {
    id: start?.id ?? done?.id,
    startedAt: start?.startedAt ?? done?.startedAt,
    name: unwrapped.name,
    arguments: unwrapped.arguments,
    status: done?.status ?? start?.status ?? (result ? (result.role === "success" ? "success" : "error") : "pending"),
    exitCode: done?.exitCode ?? start?.exitCode,
    durationMs: done?.durationMs ?? start?.durationMs,
    result: done?.result ?? start?.result,
    llmTokens: done?.llmTokens ?? start?.llmTokens,
    hint: done?.hint ?? start?.hint,
    fileEdit: done?.fileEdit ?? start?.fileEdit,
    fileEdits: done?.fileEdits ?? start?.fileEdits,
  };
}

export const ToolExecutionCard = memo(function ToolExecutionCard({
  intent,
  result,
  convId = "",
  captureKeys: _captureKeys = false,
  onOpenChat,
  onStopLinked,
  onOpenFile,
  allChats = [],
  liveLinkedAgents = [],
  externalAgent = false,
  embedded = false,
  startOpen = false,
}: ToolExecutionCardProps) {
  const target = useToolActivityTarget(convId);
  const toolId = toolActivityId(intent.tool);
  const meta = toolMeta(intent, result);
  // The whole call, once the person asked for the rest of a cut one.
  const [whole, setWhole] = useState<WholeCall | null>(null);
  if (whole?.result !== undefined) meta.result = whole.result;
  if (whole?.arguments) meta.arguments = unwrapCodingAgentTool(result?.tool?.name ?? meta.name, whole.arguments).arguments;
  const truncated = !whole && Boolean(result?.tool?.resultTruncated || result?.tool?.argumentsCut);
  const isCancelled = meta.status === "cancelled";
  const isRunning = meta.status === "pending" || meta.status === "running";
  // One timer for every running card in the window, not one each (utils/sharedClock).
  const now = useNow(1000, isRunning);
  const isSuccess = meta.status === "success" || result?.role === "success";
  const isChatTool = isChatToolName(meta.name);
  const category = useMemo(() => resolveToolCategory(meta.name), [meta.name]);
  const isWebLookup = isWebLookupTool(meta.name);
  // A picture search shows its pictures folded too; other web rows open like any tool.
  const webInline = isPictureSearch(meta.name, meta.arguments || {});
  const CategoryIcon = isWebLookup ? webToolIcon(meta.name) : category.icon;
  const Body = category.Body ?? DefaultBody;
  const isAskUser = meta.name === "ducky_ask_user";
  const isCapture = category.id === "screenshot";
  // A picture the agent looked at sits folded in the tools list: its row opens on the
  // picture, and a failed read shows the error rather than an empty photo frame.
  const lookedAtPicture = isLookAtPicture(meta.name);
  const captureBody = isCapture && !(lookedAtPicture && !isSuccess);
  const [askSession, setAskSession] = useState(() =>
    convId ? getAskUserSessionForConv(convId) : null,
  );
  useEffect(() => {
    if (!isAskUser || !convId) {
      setAskSession(null);
      return;
    }
    setAskSession(getAskUserSessionForConv(convId));
    return subscribeAskUser(() => setAskSession(getAskUserSessionForConv(convId)));
  }, [isAskUser, convId]);
  const liveAsk = isAskUser && isRunning && askSession;

  const linkedAgent = useMemo(() => {
    if (!isChatTool) return null;
    const base = isRunning
      ? pendingLinkedFromChatTool(meta.name, meta.arguments, liveLinkedAgents)
      : linkedAgentFromToolResult(meta.name, meta.result);
    if (!base) return null;
    if (!base.childConvId) return base;
    const live = liveLinkedAgents.find((a) => a.childConvId === base.childConvId);
    return live ? { ...base, ...live } : base;
  }, [isRunning, isChatTool, meta.name, meta.result, meta.arguments, liveLinkedAgents]);

  const chatList = useMemo(() => {
    if (isRunning || !isSuccess) return null;
    return parseChatListFromToolResult(meta.name, meta.result);
  }, [isRunning, isSuccess, meta.name, meta.result]);

  const listedChat = useMemo(() => {
    if (isRunning || !isSuccess || chatList) return null;
    return parseListedChatFromToolResult(meta.name, meta.result);
  }, [isRunning, isSuccess, chatList, meta.name, meta.result]);

  const resolveChat = (childConvId: string, title: string): ChatTab =>
    resolveChatTab(childConvId, title, allChats);

  const hideRawResult = Boolean(chatList);
  // Edits that changed nothing (0/0, not a new file) get no card.
  const fileEdits = useMemo(
    () => (!isRunning ? effectiveFileEdits(result?.tool, intent.tool) : []),
    [isRunning, result?.tool, intent.tool],
  );
  // Any tool with fileEdit meta (workspace_write_file, Cursor Edit/Write/StrReplace, …).
  const showInlineDiff = fileEdits.length > 0;
  const hideArgsForFileEdit = showInlineDiff && !meta.fileEdits;
  const walkthroughSteps = !isRunning && (meta.name === "ducky_walkthrough_run" || meta.name === "tour_workflow")
    ? walkthroughStepsFromTool(meta)
    : null;
  // Show me stays one click away on the card, even folded.
  const showMe = useMemo(
    () => (isRunning ? null : showMeRequestFromTool(meta.name, meta.arguments || {})),
    [isRunning, meta.name, meta.arguments],
  );
  // A plugin's tool: its Open button, and what the call made drawn on the card.
  const bareName = bareToolName(meta.name);
  const owner = useToolOwners([bareName])[bareName] ?? null;
  const liveTerminalSession =
    isRunning && bareName === "ducky_terminal_run" ? String(meta.arguments?.session_id ?? "") : "";
  const finishedTerminalOutput = useMemo(
    () => (!isRunning && (bareName === "ducky_terminal_run" || bareName === "sandbox_run") ? terminalRunOutput(meta.result) : ""),
    [isRunning, bareName, meta.result],
  );
  const pluginContrib = usePluginContributions();
  const viewSpec = useMemo(
    () => (isRunning || !isSuccess ? null : toolViewSpec(meta.name, meta.arguments || {}, meta.result)),
    [isRunning, isSuccess, meta.name, meta.arguments, meta.result],
  );
  const page = useMemo(() => toolPage(meta.arguments || {}, meta.result), [meta.arguments, meta.result]);
  // What it read or looked at: one file opens from the row, several are listed in the card.
  const files = useMemo(
    () => (isSuccess && onOpenFile ? toolFiles(meta.name, meta.arguments || {}) : []),
    [isSuccess, onOpenFile, meta.name, meta.arguments],
  );
  const openTarget = useMemo(() => {
    const target = openTargetFor(viewSpec, owner, pluginContrib, page);
    if (target || files.length !== 1 || !onOpenFile) return target;
    const { path, line } = files[0];
    const name = basename(path);
    return {
      key: `file:${path}`,
      name,
      label: `Open ${name}`,
      title: `Open ${shortPathName(path)} in a tab`,
      icon: <Icons.File />,
      open: () => onOpenFile(path, name, line ? { line } : undefined),
    };
  }, [viewSpec, owner, pluginContrib, page, files, onOpenFile]);
  const playShowMeAgain = (e: MouseEvent | KeyboardEvent) => {
    e.stopPropagation();
    if (showMe) void replayShowMe(showMe);
  };
  const [walkthroughBusy, setWalkthroughBusy] = useState(false);

  const collapseScope = useChatCollapseScope();
  const [expanded, setExpanded] = useChatCollapseState(chatCollapseKey(collapseScope, "tool-card"), startOpen);
  const [minimized, setMinimized] = useChatCollapseState(chatCollapseKey(collapseScope, "tool-card-min"), false);
  const [bulkOpen, setBulkOpen] = useChatCollapseState(chatCollapseKey(collapseScope, "bulk-file-edits"), false);
  const bulkEdits = COMMAND_TOOL.test(meta.name) && fileEdits.length > BULK_SHELL_EDIT_THRESHOLD;

  useEffect(() => {
    if (target?.toolId !== toolId) return;
    setExpanded(true);
    setMinimized(false);
  }, [target, toolId, setExpanded, setMinimized]);

  const replayWalkthrough = (e: MouseEvent | KeyboardEvent) => {
    e.stopPropagation();
    if (!walkthroughSteps?.length || walkthroughBusy) return;
    setWalkthroughBusy(true);
    void runAgentWalkthrough(walkthroughSteps).finally(() => setWalkthroughBusy(false));
  };

  // A repeat-guard block isn't a real tool result — render it as a compact "skipped"
  // note (no presenter, no raw toggle, no token badge) instead of a full result card.
  const isGuardBlocked = !isRunning && meta.hint === "repeat-call guard";
  // What a card shows the person without a click (a made picture, a screenshot, a picture
  // search's pictures, the questions it asked) starts open, and its header minimizes it.
  // Nov 12 2026: these bodies ignored the header, so an open card could never be closed.
  const selfShown = !isCancelled && !isGuardBlocked
    && (isAskUser || ((webInline || (captureBody && !lookedAtPicture)) && !isRunning));
  const open = selfShown ? !minimized : expanded;
  const toggleOpen = () => (selfShown ? setMinimized((v) => !v) : setExpanded((v) => !v));
  // Successful writes already have the full diff card — the empty "Edit file 32ms"
  // accordion is a duplicate. Keep the shell for errors / cancel / guard skips, and for a
  // command that changed files (its row shows the command).
  const hideShellForFileEdit =
    showInlineDiff && isSuccess && !isGuardBlocked && !isCancelled && !COMMAND_TOOL.test(meta.name);
  // Guard-blocked calls are benign skips, not failures — render them muted, not red.
  const shellTone = isRunning
    ? "running"
    : isCancelled || isGuardBlocked
      ? "cancelled"
      : isSuccess
        ? "success"
        : "error";
  // Pretty-print JSON only when the card is open — formatting large tool results on
  // every flood of collapsed cards stalls the WebView2 UI thread.
  // Ask-user always needs the result payload so Q&A stays visible without expand.
  const argsText = useMemo(
    () => (expanded || isAskUser ? formatPayload(meta.arguments) : ""),
    [expanded, isAskUser, meta.arguments],
  );
  const resultText = useMemo(
    () => (expanded || isAskUser || isCapture || webInline ? formatPayload(meta.result) : ""),
    [expanded, isAskUser, isCapture, webInline, meta.result],
  );
  const llmTokens = meta.llmTokens ?? 0;
  const tokenSuffix =
    !isRunning && !isGuardBlocked && llmTokens > 0 ? ` · ${fmtCompactTokens(llmTokens)} tok` : "";
  const ms = meta.durationMs ?? 0;
  const startedAt = meta.startedAt ?? getBackgroundJobs().find((j) => j.convId === convId && j.toolId === toolId)?.startedAt;
  const displayName =
    isWebLookup
      ? webToolLabel(meta.name, meta.arguments || {}, isRunning)
      : category.label?.(meta.name) ?? humanToolLabel(meta.name);
  const detail = toolCardDetail(meta.name, meta.arguments || {});
  const relPath = meta.arguments?.relative_path ?? meta.arguments?.path;
  const runningSubtitle = liveAsk
    ? "paused — answer in chat, then Submit…"
    : isAskUser && isRunning
      ? "paused — waiting for Submit…"
      : detail
        ? "running…"
        : typeof relPath === "string" && relPath.trim()
          ? relPath.trim().replace(/\\/g, "/")
          : "running…";

  // Chat tools + inline file diffs keep their specialized chrome; category accent
  // only applies to ordinary tool cards.
  const useCategoryChrome = !isChatTool && !showInlineDiff;
  const durationLabel = formatToolDuration(ms);
  const exitCode = toolExitCode(meta);
  const exitLabel = exitCode === undefined ? "" : ` \u00b7 exit ${exitCode}`;

  const editCards = fileEdits.map((edit) => (
    <ToolFileEditDiff
      key={edit.path}
      edit={edit}
      onOpenFile={onOpenFile}
      loadFull={edit.contentOmitted ? fullEditLoader(convId, result?.id, result?.tool?.id, edit.path) : undefined}
    />
  ));

  return (
    <div data-tool-activity-id={toolId} className={`tool-execution-card-wrap${embedded ? " tool-execution-card-wrap--embedded" : ""}`}>
      {/* Diff always mounts above the tool bar — never buried behind expand/accordion.
          A command that changed many files (a rebase, a codegen) shows one folded bar. */}
      {bulkEdits ? (
        <div className="tool-bulk-file-edits">
          <button
            type="button"
            className="tool-bulk-file-edits-toggle"
            aria-expanded={bulkOpen}
            onClick={() => setBulkOpen((v) => !v)}
          >
            <span className="tool-file-edit-diff-header-icon">
              <Icons.File />
            </span>
            <span className="tool-bulk-file-edits-label">{fileEdits.length} files changed</span>
            <span className="tool-file-edit-diff-stats">
              <span className="tool-file-edit-diff-stat tool-file-edit-diff-stat--add">
                +{fileEdits.reduce((sum, e) => sum + e.linesAdded, 0)}
              </span>
              <span className="tool-file-edit-diff-stat tool-file-edit-diff-stat--remove">
                -{fileEdits.reduce((sum, e) => sum + e.linesRemoved, 0)}
              </span>
            </span>
            <span className={`tool-file-edit-diff-chevron${bulkOpen ? " tool-file-edit-diff-chevron--expanded" : ""}`}>
              <Icons.ChevronDown />
            </span>
          </button>
          {bulkOpen ? <div className="tool-bulk-file-edits-list">{editCards}</div> : null}
        </div>
      ) : (
        editCards
      )}
      {hideShellForFileEdit ? null : (
      <div
        className={[
          "no-drag selectable-text tool-execution-card-shell",
          `tool-execution-card-shell--${shellTone}`,
          useCategoryChrome ? `tool-execution-card-shell--cat-${category.id}` : "",
          useCategoryChrome && isWebLookup ? `tool-execution-card-shell--${meta.name.replace(/_/g, "-")}` : "",
          showInlineDiff ? "tool-execution-card-shell--compact" : "",
          embedded ? "tool-execution-card-shell--embedded" : "",
        ]
          .filter(Boolean)
          .join(" ")}
      >
        <button
          type="button"
          onClick={toggleOpen}
          aria-expanded={open}
          className={`tool-execution-card-toggle${open ? " tool-execution-card-toggle--expanded" : ""}`}
        >
          <span className="tool-execution-card-toggle-icon">
            <span className="tool-execution-card-toggle-icon-badge" aria-hidden="true">
              {isRunning ? (
                <span className="tool-execution-card-toggle-icon-badge--spin">
                  <Icons.Spinner />
                </span>
              ) : useCategoryChrome ? (
                <CategoryIcon />
              ) : (
                <Icons.Terminal />
              )}
            </span>
          </span>
          <span className="tool-execution-card-toggle-body">
            <span className="tool-execution-card-toggle-name">
              {displayName}
            </span>
            {detail ? (
              <span className="tool-execution-card-toggle-detail" title={detail}>
                {detail}
              </span>
            ) : null}
            <span className="tool-execution-card-toggle-status">
              {isRunning && isChatTool && linkedAgent
                ? `waiting for ${linkedAgent.title}…`
                : isRunning
                  ? `${runningSubtitle}${startedAt ? ` \u00b7 ${formatElapsedMs(Math.max(0, now - startedAt))}` : ""}`
                  : isCancelled
                    ? "canceled"
                    : isGuardBlocked
                      ? "skipped · repeated call"
                      : isSuccess
                        ? `${durationLabel}${tokenSuffix}`
                        : `failed${exitLabel} · ${durationLabel}${tokenSuffix}`}
            </span>
          </span>
          {showMe ? (
            <span
              className="tool-execution-card-showme"
              role="button"
              tabIndex={0}
              title="Take me there and highlight it"
              aria-label={`Show me: ${showMeLabel(showMe)}`}
              onClick={playShowMeAgain}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  playShowMeAgain(e);
                }
              }}
            >
              <Icons.Sparkles />
              <span>Show me</span>
            </span>
          ) : null}
          {openTarget ? <ToolOpenChip target={openTarget} /> : null}
          {walkthroughSteps?.length ? (
            <span
              className="tool-execution-card-replay"
              role="button"
              tabIndex={0}
              title={walkthroughBusy ? "Playing tutorial…" : "Replay tutorial"}
              aria-label="Replay tutorial"
              aria-disabled={walkthroughBusy || undefined}
              onClick={replayWalkthrough}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  replayWalkthrough(e);
                }
              }}
            >
              <Icons.Refresh />
            </span>
          ) : null}
          <span
            className={`tool-execution-card-toggle-chevron${open ? " tool-execution-card-toggle-chevron--expanded" : ""}`}
          >
            <Icons.ChevronDown />
          </span>
        </button>

        {linkedAgent && linkedAgent.childConvId && onOpenChat && onStopLinked ? (
          <div className="tool-execution-card-linked-essentials">
            <LinkedAgentCard
              agent={linkedAgent}
              duckyStyle={resolveChat(linkedAgent.childConvId, linkedAgent.title).duckyStyle}
              compact
              onOpen={() => onOpenChat(resolveChat(linkedAgent.childConvId, linkedAgent.title))}
              onStop={() => onStopLinked(linkedAgent.childConvId)}
            />
          </div>
        ) : linkedAgent && isRunning ? (
          <div className="tool-execution-card-linked-essentials">
            <div className="tool-execution-card-waiting-row">
              <div className="status-dot online tool-execution-card-waiting-dot" />
              Waiting for linked chat &ldquo;{linkedAgent.title}&rdquo;… Parent continues when it finishes or you stop it.
            </div>
          </div>
        ) : null}

        {/* A running terminal command always shows what it prints, folded card or not. */}
        {liveTerminalSession ? <LiveTerminalTail sessionId={liveTerminalSession} /> : null}
        {finishedTerminalOutput ? (
          <FinishedTerminalTail
            output={finishedTerminalOutput}
            sessionId={String(meta.arguments?.session_id ?? "") || terminalRunSession(meta.result)}
          />
        ) : null}

        {viewSpec && hasViewContent(viewSpec) && !captureBody && !isGuardBlocked ? (
          <div className="tool-execution-card-body tool-execution-card-body--view">
            <ToolInlineView spec={viewSpec} />
          </div>
        ) : null}

        {/* Ask-user Q&A stays visible in the chat stream (not behind expand) until minimized. */}
        {isAskUser && !isCancelled && !isGuardBlocked && !minimized ? (
          <div className="tool-execution-card-body tool-execution-card-body--ask-user">
            {liveAsk || isRunning ? (
              <div className="tool-execution-card-waiting-row ask-user-tool-hint">
                <div className="status-dot online tool-execution-card-waiting-dot" />
                Agent paused — answer the questionnaire in chat, then Submit to continue.
              </div>
            ) : null}
            <Body
              toolName={meta.name}
              args={meta.arguments}
              argsText={argsText}
              resultText={resultText}
              isSuccess={isSuccess}
              isError={!isSuccess && !isRunning}
              showResult={!isRunning && !hideRawResult}
              hideArgs={false}
              hint={!isRunning ? meta.hint : undefined}
              onOpenFile={onOpenFile}
            />
          </div>
        ) : null}

        {captureBody && (lookedAtPicture ? expanded : !minimized) && !isCancelled && !isGuardBlocked && !isRunning ? (
          <div className="tool-execution-card-body">
            <Body
              toolName={meta.name}
              args={meta.arguments}
              argsText=""
              resultText={resultText}
              isSuccess={isSuccess}
              isError={!isSuccess}
              showResult
              hideArgs={false}
              hint={meta.hint}
              onOpenFile={onOpenFile}
            />
          </div>
        ) : null}

        {webInline && !minimized && !isCancelled && !isGuardBlocked && !isRunning ? (
          <div className="tool-execution-card-body tool-execution-card-body--web">
            <Body
              toolName={meta.name}
              args={meta.arguments}
              argsText=""
              resultText={resultText}
              isSuccess={isSuccess}
              isError={!isSuccess}
              showResult
              hideArgs={false}
              hint={meta.hint}
              onOpenFile={onOpenFile}
            />
          </div>
        ) : null}

        <div className={`tool-card-collapse${expanded ? " is-open" : ""}`}>
          {expanded && isWebLookup && !webInline && !isCancelled && !isGuardBlocked && !isRunning ? (
          <div className="tool-card-collapse-inner">
            <div className="tool-execution-card-body tool-execution-card-body--web">
              <Body
                toolName={meta.name}
                args={meta.arguments}
                argsText=""
                resultText={resultText}
                isSuccess={isSuccess}
                isError={!isSuccess}
                showResult
                hideArgs={false}
                hint={meta.hint}
                onOpenFile={onOpenFile}
              />
            </div>
          </div>
          ) : null}
          {expanded && !isAskUser && !(isWebLookup && !isCancelled && !isGuardBlocked && !isRunning) && !captureBody ? (
          <div className="tool-card-collapse-inner">
            {(chatList || listedChat) && onOpenChat && !isRunning ? (
              <div className="tool-execution-card-chat-list-wrap">
                {chatList ? (
                  <ChatListPanel data={chatList} allChats={allChats} onOpenChat={onOpenChat} />
                ) : listedChat ? (
                  <SingleChatPanel chat={listedChat} allChats={allChats} onOpenChat={onOpenChat} />
                ) : null}
              </div>
            ) : null}

            <div className="tool-execution-card-body">
              {isRunning && !isChatTool && (
                <div className="tool-execution-card-waiting-row">
                  <div className="status-dot online tool-execution-card-waiting-dot" />
                  {externalAgent
                    ? "Running inside the coding agent…"
                    : "Waiting for UEFN listener… If this lasts >30s, stay on workspace_* (listener wedged). Never restart UEFN."}
                </div>
              )}

              {isCancelled && (
                <div className="tool-execution-card-hint">
                  Canceled — you stopped the run before this tool finished.
                </div>
              )}

              {isGuardBlocked ? (
                <div className="tool-execution-card-hint">
                  Skipped — this exact call already ran this turn, so it was not repeated. The result is unchanged.
                </div>
              ) : !hideArgsForFileEdit && !isCancelled ? (
                <>
                {files.length > 1 ? (
                  <div className="tool-inline-files">
                    {files.map((file, i) => (
                      <RichFileLink key={`${i}-${file.path}`} path={file.path} line={file.line} onOpenFile={onOpenFile} />
                    ))}
                  </div>
                ) : null}
                <Body
                  toolName={meta.name}
                  args={meta.arguments}
                  argsText={argsText}
                  resultText={resultText}
                  isSuccess={isSuccess}
                  isError={!isSuccess && !isRunning}
                  showResult={!isRunning && !hideRawResult}
                  hideArgs={false}
                  hint={!isRunning ? meta.hint : undefined}
                  onOpenFile={onOpenFile}
                />
                </>
              ) : null}
              {truncated && convId && !isRunning && !isCancelled && !isGuardBlocked ? (
                <FullResultButton convId={convId} rowId={result?.id} tool={result?.tool} onLoaded={setWhole} />
              ) : null}
              {!isSuccess && !isRunning && resultText.includes("AI_FILE_PROTECTION:") ? <FileProtectionRecovery /> : null}
            </div>
          </div>
          ) : null}
        </div>
      </div>
      )}
    </div>
  );
});
