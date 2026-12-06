import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { HeaderProblemsAction, HeaderVerseWorkflowAction } from "../contexts/AppHeaderActionsContext";
import { useProblemsMenuOpen } from "../contexts/AppHeaderActionsContext";
import { useVerseDiagnosticsSettings } from "../contexts/VerseDiagnosticsSettingsContext";
import type { ScanFileStatus } from "../verse-editor/lsp/fileDiagnosticRegistry";
import { Icons } from "../icons/Icons";
import { TruncatedText } from "./TruncatedText";
import { popOrigin, useDropdownDismiss, useMenuPop } from "./DropdownPanel";
import { VerseProblemsDuckyMenu } from "./VerseProblemsDuckyMenu";

type VerseProblemsDropdownProps = HeaderProblemsAction & {
  onOpenChange?: (open: boolean) => void;
  /** Verse build/push buttons, shown in the menu header instead of the app header. */
  workflow?: HeaderVerseWorkflowAction | null;
};

const MENU_WIDTH = 420;
const MENU_GAP = 6;
const MENU_MARGIN = 12;
const MENU_MAX_HEIGHT = 480;
const MENU_MIN_HEIGHT = 200;

type MenuPosition = { top: number; left: number; width: number; maxHeight: number };

function formatTitle(
  status: HeaderProblemsAction["status"],
  errorCount: number,
  warningCount: number,
  scanMessage?: string,
  scanInProgress?: boolean,
  fileCheckInProgress?: boolean,
  incrementalTotal?: number,
): string {
  if (fileCheckInProgress && !scanInProgress) return "Checking current file…";
  if (status === "scanning") {
    if (scanMessage) return scanMessage;
    if (incrementalTotal && incrementalTotal > 0) {
      return `Checking ${incrementalTotal} updated file${incrementalTotal === 1 ? "" : "s"}…`;
    }
    return "Checking Verse project…";
  }
  if (errorCount > 0 || warningCount > 0) {
    const parts: string[] = [];
    if (errorCount > 0) parts.push(`${errorCount} error${errorCount === 1 ? "" : "s"}`);
    if (warningCount > 0) parts.push(`${warningCount} warning${warningCount === 1 ? "" : "s"}`);
    return parts.join(", ");
  }
  return "No problems";
}

function computeMenuPosition(trigger: HTMLElement): MenuPosition {
  const rect = trigger.getBoundingClientRect();
  const width = Math.min(MENU_WIDTH, Math.max(280, window.innerWidth - 16));
  let left = rect.right - width;
  if (left < 8) left = 8;
  if (left + width > window.innerWidth - 8) {
    left = Math.max(8, window.innerWidth - width - 8);
  }
  const top = rect.bottom + MENU_GAP;
  const maxHeight = Math.max(MENU_MIN_HEIGHT, Math.min(MENU_MAX_HEIGHT, window.innerHeight - top - MENU_MARGIN));
  return { top, left, width, maxHeight };
}

function formatElapsed(startedAt: number | undefined, now: number): string {
  if (!startedAt) return "";
  const secs = Math.max(0, Math.floor((now - startedAt) / 1000));
  if (secs < 1) return "";
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return `${mins}m ${rem}s`;
}

function parentFolderHint(path: string): string {
  const norm = path.replace(/\\/g, "/");
  const idx = norm.lastIndexOf("/");
  if (idx <= 0) return "";
  const dir = norm.slice(0, idx);
  return dir.replace(/^content\//i, "");
}

function scanStatusLabel(status: ScanFileStatus): string {
  if (status === "active") return "Checking…";
  if (status === "opening") return "In batch…";
  if (status === "skipped") return "Skipped";
  if (status === "done") return "Clean";
  return "Pending";
}

export function VerseProblemsDropdown({
  status,
  errorCount,
  warningCount,
  files,
  scanProgress,
  fullScanActive,
  scanInProgress,
  fileCheckInProgress,
  onNavigate,
  onRefresh,
  onRefreshActiveFile,
  activeFileName,
  onStopScan,
  onOpenChange,
  workflow,
}: VerseProblemsDropdownProps) {
  const { problemsMenuOpen: open, setProblemsMenuOpen } = useProblemsMenuOpen();
  const diagSettings = useVerseDiagnosticsSettings();

  const setOpenState = (next: boolean) => {
    setProblemsMenuOpen(next);
    onOpenChange?.(next);
  };
  const [menuPos, setMenuPos] = useState<MenuPosition | null>(null);
  const [showClean, setShowClean] = useState(false);
  const [showPending, setShowPending] = useState(false);
  const [showSkipped, setShowSkipped] = useState(false);
  const [nowTick, setNowTick] = useState(() => Date.now());
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const totalCount = errorCount + warningCount;
  const scanMessage = scanProgress?.message;
  const activityBusy = scanInProgress || fileCheckInProgress;
  const showScanList = Boolean(scanInProgress && scanProgress && scanProgress.paths.length > 0);
  const incrementalTotal = !fullScanActive && scanInProgress ? scanProgress?.total : undefined;
  const title = formatTitle(
    activityBusy ? "scanning" : status,
    errorCount,
    warningCount,
    scanMessage,
    scanInProgress,
    fileCheckInProgress,
    incrementalTotal,
  );
  const progressPct =
    scanProgress && scanProgress.total > 0
      ? Math.min(100, Math.round((scanProgress.done / scanProgress.total) * 100))
      : 0;

  const problemsByPath = useMemo(() => new Map(files.map((f) => [f.path.toLowerCase(), f])), [files]);

  const scanBuckets = useMemo(() => {
    const active: string[] = [];
    const opening: string[] = [];
    const clean: string[] = [];
    const skipped: string[] = [];
    const pending: string[] = [];
    if (!scanProgress) {
      return { active, opening, clean, skipped, pending };
    }
    for (const path of scanProgress.paths) {
      const fileStatus = scanProgress.fileStatuses.get(path) || "pending";
      const fileProblems = problemsByPath.get(path.toLowerCase());
      const hasIssues = Boolean(fileProblems && (fileProblems.errors > 0 || fileProblems.warnings > 0));
      if (fileStatus === "active") {
        active.push(path);
      } else if (fileStatus === "opening") {
        opening.push(path);
      } else if (fileStatus === "done") {
        if (!hasIssues) clean.push(path);
      } else if (fileStatus === "skipped") {
        skipped.push(path);
      } else {
        pending.push(path);
      }
    }
    return {
      active,
      opening,
      clean,
      skipped,
      pending,
    };
  }, [scanProgress, problemsByPath]);

  const pop = useMenuPop(open);
  useDropdownDismiss(open, () => setOpenState(false), menuRef, triggerRef);

  // Reset collapsed sections when a new scan starts so the user always sees the crisp summary first.
  useEffect(() => {
    if (!scanInProgress) {
      setShowClean(false);
      setShowPending(false);
      setShowSkipped(false);
    }
  }, [scanInProgress]);

  // Tick elapsed seconds only while open and actively scanning.
  useEffect(() => {
    if (!open || !scanInProgress) return;
    setNowTick(Date.now());
    const id = window.setInterval(() => setNowTick(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [open, scanInProgress]);

  // Closing keeps the last spot so the menu zooms back into the icon.
  useLayoutEffect(() => {
    if (!open || !triggerRef.current) return;
    const update = () => {
      const trigger = triggerRef.current;
      if (!trigger) return;
      setMenuPos(computeMenuPosition(trigger));
    };
    update();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [open]);

  const triggerClass = activityBusy
    ? fileCheckInProgress && !scanInProgress
      ? "verse-problems-trigger--checking"
      : "verse-problems-trigger--scanning"
    : status === "error"
      ? "verse-problems-trigger--error"
      : status === "warning"
        ? "verse-problems-trigger--warning"
        : "verse-problems-trigger--ok";

  const elapsedLabel = scanInProgress ? formatElapsed(scanProgress?.startedAt, nowTick) : "";

  const renderProblemGroups = () =>
    files.map((file) => {
      const fileName = file.path.split("/").pop() || file.path;
      const folder = parentFolderHint(file.path);
      return (
        <div key={file.path} className="verse-problems-file-group">
          <div className="verse-problems-file-header" title={file.path}>
            <TruncatedText className="verse-problems-file-name" title={file.path}>
              {fileName}
            </TruncatedText>
            {folder ? <span className="verse-problems-file-folder">{folder}</span> : null}
            <span className="verse-problems-file-counts">
              {file.errors > 0 ? <span className="verse-problems-count-err">{file.errors}</span> : null}
              {file.warnings > 0 ? <span className="verse-problems-count-warn">{file.warnings}</span> : null}
            </span>
          </div>
          {file.items.map((item, i) => (
            <button
              key={`${file.path}:${item.line}:${item.column}:${i}`}
              type="button"
              className={`verse-problems-item verse-problems-item--${item.severity}`}
              onClick={() => {
                onNavigate(file.path, item.line, item.column);
                setOpenState(false);
              }}
            >
              <span className="verse-problems-item-line">Ln {item.line}</span>
              <TruncatedText className="verse-problems-item-msg" title={item.message}>
                {item.message}
              </TruncatedText>
            </button>
          ))}
        </div>
      );
    });

  const renderScanRow = (path: string, fileStatus: ScanFileStatus) => {
    const fileName = path.split("/").pop() || path;
    const folder = parentFolderHint(path);
    return (
      <div
        key={path}
        className={`verse-problems-scan-row verse-problems-scan-row--${fileStatus}${
          scanProgress?.currentPath === path ? " is-active" : ""
        }`}
      >
        <span className={`verse-problems-scan-icon verse-problems-scan-icon--${fileStatus}`} aria-hidden>
          {fileStatus === "active" || fileStatus === "opening" ? (
            <span className="verse-problems-spinner" />
          ) : fileStatus === "done" ? (
            <Icons.Check />
          ) : fileStatus === "skipped" ? (
            "–"
          ) : (
            "·"
          )}
        </span>
        <div className="verse-problems-scan-main">
          <div className="verse-problems-scan-title-line">
            <TruncatedText className="verse-problems-scan-path" title={path}>
              {fileName}
            </TruncatedText>
            <span className="verse-problems-scan-state">{scanStatusLabel(fileStatus)}</span>
          </div>
          {folder ? <span className="verse-problems-scan-folder">{folder}</span> : null}
        </div>
      </div>
    );
  };

  const menu =
    pop.mounted && menuPos ? (
      <div
        ref={menuRef}
        className={`verse-problems-menu verse-problems-menu--portaled no-drag menu-pop${pop.closing ? " is-closing" : ""}`}
        style={{
          top: menuPos.top,
          left: menuPos.left,
          width: menuPos.width,
          maxHeight: menuPos.maxHeight,
          transformOrigin: popOrigin(triggerRef.current, menuPos),
        }}
      >
        <div className="verse-problems-header">
          <div className="verse-problems-header-row">
            <span className="verse-problems-title">
              {fullScanActive
                ? "Checking project…"
                : scanInProgress
                  ? "Checking updated files…"
                  : totalCount > 0
                    ? `Problems (${totalCount})`
                    : "Problems"}
            </span>
            <div className="verse-problems-actions">
              {workflow ? (
                <>
                  <button
                    type="button"
                    className="icon-btn verse-problems-refresh-btn app-header-workflow-btn"
                    onClick={(e) => {
                      e.stopPropagation();
                      workflow.onCompile();
                    }}
                    disabled={workflow.busy || workflow.buildState === 3}
                    title={workflow.lastLog || "Build Verse project"}
                    aria-label="Build Verse project"
                  >
                    <img src={workflow.buildIconSrc} alt="" draggable={false} />
                  </button>
                  {workflow.canPush ? (
                    <button
                      type="button"
                      className="icon-btn verse-problems-refresh-btn app-header-workflow-btn"
                      onClick={(e) => {
                        e.stopPropagation();
                        workflow.onPush();
                      }}
                      disabled={workflow.busy}
                      title="Push Verse changes"
                      aria-label="Push Verse changes"
                    >
                      <img src="./verse-workflow/verse-icon-upload.svg" alt="" draggable={false} />
                    </button>
                  ) : null}
                </>
              ) : null}
              {onRefreshActiveFile ? (
                <button
                  type="button"
                  className={`icon-btn verse-problems-refresh-btn${
                    fileCheckInProgress && !scanInProgress ? " is-spinning" : ""
                  }`}
                  title={
                    activityBusy
                      ? "Check in progress…"
                      : `Recheck current file${activeFileName ? ` (${activeFileName})` : ""}`
                  }
                  aria-label={activityBusy ? "Check in progress" : "Recheck current file"}
                  disabled={activityBusy}
                  onClick={(e) => {
                    e.stopPropagation();
                    onRefreshActiveFile();
                  }}
                >
                  <Icons.File />
                </button>
              ) : null}
              <button
                type="button"
                className={`icon-btn verse-problems-refresh-btn${scanInProgress ? " is-spinning" : ""}`}
                title={scanInProgress ? "Scan in progress…" : "Refresh entire project"}
                aria-label={scanInProgress ? "Scan in progress" : "Refresh entire project"}
                disabled={scanInProgress}
                onClick={(e) => {
                  e.stopPropagation();
                  onRefresh();
                }}
              >
                <Icons.Refresh />
              </button>
              {scanInProgress ? (
                <button
                  type="button"
                  className="icon-btn verse-problems-refresh-btn verse-problems-stop-btn"
                  title="Stop scan"
                  aria-label="Stop scan"
                  onClick={(e) => {
                    e.stopPropagation();
                    onStopScan();
                  }}
                >
                  <svg width="12" height="12" viewBox="0 0 24 24" fill="currentColor" aria-hidden>
                    <rect x="5" y="5" width="14" height="14" rx="2" />
                  </svg>
                </button>
              ) : null}
              <VerseProblemsDuckyMenu
                payload={{ files, errorCount, warningCount }}
                disabled={activityBusy}
                onSent={() => setOpenState(false)}
              />
            </div>
          </div>
          <span className="verse-problems-subtitle">{title}</span>
          {scanInProgress && scanProgress && scanProgress.total > 0 ? (
            <div className="verse-problems-progress">
              <div className="verse-problems-progress-bar" aria-hidden>
                <div
                  className="verse-problems-progress-fill"
                  style={{ width: `${progressPct}%` }}
                />
              </div>
              <div className="verse-problems-progress-meta">
                <span className="verse-problems-progress-label">
                  {scanProgress.done}/{scanProgress.total} files ({progressPct}%)
                </span>
                {elapsedLabel ? <span className="verse-problems-progress-elapsed">{elapsedLabel}</span> : null}
              </div>
            </div>
          ) : null}
        </div>
        <div className="verse-problems-list" ref={listRef}>
          {showScanList && scanProgress ? (
            <div className="verse-problems-scan-body">
              <div className="verse-problems-scan-summary" role="status">
                <span className="verse-problems-pill">
                  {scanProgress.done} checked
                </span>
                {totalCount > 0 ? (
                  <span className={`verse-problems-pill ${errorCount > 0 ? "is-error" : "is-warning"}`}>
                    {totalCount} {totalCount === 1 ? "issue" : "issues"}
                  </span>
                ) : (
                  <span className="verse-problems-pill is-clean">0 issues</span>
                )}
                {scanBuckets.pending.length > 0 ? (
                  <span className="verse-problems-pill is-muted">{scanBuckets.pending.length} pending</span>
                ) : null}
                {scanBuckets.skipped.length > 0 ? (
                  <span className="verse-problems-pill is-warning">{scanBuckets.skipped.length} skipped</span>
                ) : null}
              </div>

              {scanBuckets.active.length > 0 ? (
                <div className="verse-problems-scan-section">
                  <div className="verse-problems-section-label">Checking now</div>
                  {scanBuckets.active.map((path) => renderScanRow(path, "active"))}
                </div>
              ) : scanBuckets.opening.length > 0 ? (
                <div className="verse-problems-scan-section">
                  <div className="verse-problems-section-label">
                    Current batch ({scanBuckets.opening.length})
                  </div>
                  <div className="verse-problems-scan-row verse-problems-scan-row--opening is-active">
                    <span className="verse-problems-scan-icon verse-problems-scan-icon--active" aria-hidden>
                      <span className="verse-problems-spinner" />
                    </span>
                    <div className="verse-problems-scan-main">
                      <div className="verse-problems-scan-title-line">
                        <TruncatedText className="verse-problems-scan-path">
                          {scanBuckets.opening
                            .slice(0, 3)
                            .map((p) => p.split("/").pop() || p)
                            .join(", ")}
                          {scanBuckets.opening.length > 3 ? ` +${scanBuckets.opening.length - 3} more` : ""}
                        </TruncatedText>
                        <span className="verse-problems-scan-state">Analyzing…</span>
                      </div>
                    </div>
                  </div>
                </div>
              ) : null}

              {files.length > 0 ? (
                <div className="verse-problems-scan-section">
                  <div className="verse-problems-section-label">
                    Problems found ({files.length} {files.length === 1 ? "file" : "files"})
                  </div>
                  {renderProblemGroups()}
                </div>
              ) : null}

              {scanBuckets.clean.length > 0 ? (
                <div className="verse-problems-scan-collapse">
                  <button
                    type="button"
                    className="verse-problems-collapse-toggle"
                    aria-expanded={showClean}
                    onClick={() => setShowClean((v) => !v)}
                  >
                    <span className="verse-problems-collapse-caret" aria-hidden>
                      {showClean ? "▾" : "▸"}
                    </span>
                    <span className="verse-problems-collapse-label">Checked clean</span>
                    <span className="verse-problems-collapse-count">{scanBuckets.clean.length}</span>
                  </button>
                  {showClean ? (
                    <div className="verse-problems-collapse-body">
                      {scanBuckets.clean.map((path) => renderScanRow(path, "done"))}
                    </div>
                  ) : null}
                </div>
              ) : null}

              {scanBuckets.skipped.length > 0 ? (
                <div className="verse-problems-scan-collapse">
                  <button
                    type="button"
                    className="verse-problems-collapse-toggle"
                    aria-expanded={showSkipped}
                    onClick={() => setShowSkipped((v) => !v)}
                  >
                    <span className="verse-problems-collapse-caret" aria-hidden>
                      {showSkipped ? "▾" : "▸"}
                    </span>
                    <span className="verse-problems-collapse-label">Skipped</span>
                    <span className="verse-problems-collapse-count">{scanBuckets.skipped.length}</span>
                  </button>
                  {showSkipped ? (
                    <div className="verse-problems-collapse-body">
                      {scanBuckets.skipped.map((path) => renderScanRow(path, "skipped"))}
                    </div>
                  ) : null}
                </div>
              ) : null}

              {scanBuckets.pending.length > 0 ? (
                <div className="verse-problems-scan-collapse">
                  <button
                    type="button"
                    className="verse-problems-collapse-toggle"
                    aria-expanded={showPending}
                    onClick={() => setShowPending((v) => !v)}
                  >
                    <span className="verse-problems-collapse-caret" aria-hidden>
                      {showPending ? "▾" : "▸"}
                    </span>
                    <span className="verse-problems-collapse-label">Pending</span>
                    <span className="verse-problems-collapse-count">{scanBuckets.pending.length}</span>
                  </button>
                  {showPending ? (
                    <div className="verse-problems-collapse-body">
                      {scanBuckets.pending.map((path) => renderScanRow(path, "pending"))}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>
          ) : scanInProgress ? (
            <div className="verse-problems-empty">{scanMessage || "Starting Verse project scan…"}</div>
          ) : totalCount === 0 ? (
            <div className="verse-problems-empty verse-problems-empty--ok">No errors or warnings in this project.</div>
          ) : (
            renderProblemGroups()
          )}
        </div>
        {diagSettings ? (
          <div className="verse-problems-footer">
            <button
              type="button"
              className={`verse-problems-pref-chip${diagSettings.autoCheck ? " is-on" : ""}`}
              title="Automatically check changed Verse files when opening a project"
              aria-pressed={diagSettings.autoCheck}
              onClick={() => void diagSettings.setAutoCheck(!diagSettings.autoCheck)}
            >
              <span className="verse-problems-pref-dot" aria-hidden />
              <span>Auto-check</span>
            </button>
            <button
              type="button"
              className={`verse-problems-pref-chip${diagSettings.cacheEnabled ? " is-on" : ""}`}
              title="Keep Verse diagnostic cache between sessions"
              aria-pressed={diagSettings.cacheEnabled}
              onClick={() => void diagSettings.setCacheEnabled(!diagSettings.cacheEnabled)}
            >
              <span className="verse-problems-pref-dot" aria-hidden />
              <span>Cache</span>
            </button>
          </div>
        ) : null}
      </div>
    ) : null;

  return (
    <div className="verse-problems-root">
      <button
        ref={triggerRef}
        type="button"
        className={`verse-problems-trigger ${open ? "is-active" : ""} ${triggerClass}`}
        title={title}
        aria-label={`Problems: ${title}`}
        aria-busy={activityBusy}
        onClick={() => setOpenState(!open)}
      >
        {activityBusy ? (
          <span className="verse-problems-spinner" aria-hidden />
        ) : status === "ok" ? (
          <Icons.Check />
        ) : status === "error" ? (
          <Icons.ErrorCircle />
        ) : (
          <Icons.AlertTriangle />
        )}
      </button>

      {menu ? createPortal(menu, document.body) : null}
    </div>
  );
}
