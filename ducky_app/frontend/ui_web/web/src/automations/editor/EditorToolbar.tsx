import type { MouseEvent, RefObject } from "react";
import type { AutomationDto, AutomationNodeDto, AutomationSummaryDto, WorkflowOwnersDto } from "../../types/panel";
import { ChoiceDropdown } from "../../components/ChoiceDropdown";
import { getApi } from "../../hooks/usePanelApi";
import { Icons } from "../../icons/Icons";
import { targetRef } from "../../ui-targets/registry";
import type { WorkflowHistory } from "../useWorkflowHistory";
import { buildFolderTree, folderPaths, normalizeFolder } from "../workflowFolders";
import { LOCAL_OWNER, ownerHelp, ownerName } from "../WorkflowList";
import { runLabel } from "./liveRun";
import type { WorkflowRunner } from "./useWorkflowRunner";

export type WorkflowVersion = { id: string; name: string; saved_at: number; node_count: number; note?: string };
/** On phones the toolbar actions and the canvas tools each fold into one button; this one is open. */
export type PhoneMenu = "" | "actions" | "canvas";

/** The bar above the canvas: name, delete, undo, history, move, duplicate, save, on/off, runs, stop and test. */
export function EditorToolbar({
  toolbarRef, draft, setDraft, acknowledgeDraft, history, readOnly, dirty, unsavedNow, saveDraft, saveLook, failedSave, persist, setActionError,
  phoneMenu, setPhoneMenu, closePhoneMenuAfterPick, goToEdit, versions, historyStatus, loadVersions, restoreVersion,
  rows, owners, folderLists, refreshList, catalog, deleteWorkflow, sendTo, runs,
}: {
  toolbarRef: RefObject<HTMLDivElement | null>;
  draft: AutomationDto;
  setDraft: WorkflowHistory["setDraft"];
  acknowledgeDraft: WorkflowHistory["replace"];
  history: WorkflowHistory;
  readOnly: boolean;
  dirty: boolean;
  unsavedNow: () => boolean;
  saveDraft: () => void;
  saveLook: "saving" | "error" | "dirty" | "saved" | "idle";
  failedSave: string;
  persist: (next: AutomationDto, owner?: string) => Promise<AutomationDto>;
  setActionError: (error: string) => void;
  phoneMenu: PhoneMenu;
  setPhoneMenu: (next: (open: PhoneMenu) => PhoneMenu) => void;
  closePhoneMenuAfterPick: (event: MouseEvent) => void;
  goToEdit: (index: number) => void;
  versions: WorkflowVersion[];
  historyStatus: string;
  loadVersions: () => Promise<void>;
  restoreVersion: (id: string) => Promise<void>;
  rows: AutomationSummaryDto[];
  owners: WorkflowOwnersDto;
  folderLists: Record<string, string[]>;
  refreshList: () => Promise<void>;
  catalog: AutomationNodeDto[];
  deleteWorkflow: (id: string) => Promise<void>;
  sendTo: (value: string) => Promise<void>;
  runs: WorkflowRunner;
}) {
  const { workflowRuns, activeWorkflowRuns, visibleRun, pickRun, setLogOpen, canClearRuns, clearingRuns, clearLog, stopping, stopRun, runTest } = runs;
  return (
          <div className="aw-toolbar" ref={toolbarRef} role="toolbar" aria-label="Workflow actions" data-aw-zoom="toolbar">
              <div className="aw-toolbar-fields">
              <input
                ref={targetRef("workflows.toolbar.name", { route: "workflows", label: "Workflow name", kind: "input" })}
                className="aw-name"
                aria-label="Workflow name"
                title={ownerHelp(draft.owner)}
                value={draft.name}
                readOnly={readOnly}
                onChange={(e) => setDraft({ ...draft, name: e.target.value })}
                onBlur={() => { if (unsavedNow()) saveDraft(); }}
              />

              </div>
              <button type="button" className={`aw-more-toggle${dirty ? " is-dirty" : ""}`} aria-label="Workflow actions" title={dirty ? "Workflow actions · unsaved changes" : "Workflow actions"} aria-expanded={phoneMenu === "actions"}
                onClick={() => setPhoneMenu((open) => (open === "actions" ? "" : "actions"))}>
                <Icons.MoreHorizontal />
                {dirty ? <span className="aw-save-dot" aria-hidden="true" /> : null}
              </button>
              <div className={`aw-toolbar-actions${phoneMenu === "actions" ? " is-open" : ""}`} onClick={closePhoneMenuAfterPick}>
              <button
                type="button" ref={targetRef("workflows.toolbar.delete", { route: "workflows", label: "Delete workflow" })} title="Delete" aria-label="Delete" disabled={readOnly}
                onClick={() => { if (draft.id) void deleteWorkflow(draft.id); }}
              >
                <Icons.Trash />
              </button>
              <button type="button" ref={targetRef("workflows.toolbar.undo", { route: "workflows", label: "Undo" })} aria-label="Undo" title="Undo (Ctrl+Z)" disabled={readOnly || history.index <= 0} onClick={() => goToEdit(history.index - 1)}><Icons.Undo /></button>
              <button type="button" ref={targetRef("workflows.toolbar.redo", { route: "workflows", label: "Redo" })} aria-label="Redo" title="Redo (Ctrl+Y)" disabled={readOnly || history.index >= history.entries.length - 1} onClick={() => goToEdit(history.index + 1)}><Icons.Redo /></button>
              <ChoiceDropdown aria-label="History" trigger={<Icons.Clock />} hideChevron minWidth={300}
                value={"edit:" + history.index} onOpen={() => void loadVersions()}
                header={<strong>History</strong>} footer={<small>{historyStatus || "Choose an edit to revisit it, or restore a saved version."}</small>}
                options={[
                  ...history.entries.map((entry, index) => ({ value: "edit:" + index, label: entry.label, hint: index === history.index ? "Current edit" : "Edit " + index, group: "This session" })).reverse(),
                  ...versions.map((version, index) => ({ value: "version:" + version.id, label: "Version " + (versions.length - index) + " · " + version.name + (version.note ? " · " + version.note : ""), hint: new Date(version.saved_at * 1000).toLocaleString() + " · " + version.node_count + " nodes", group: "Saved versions" })),
                ]}
                onChange={(value) => { if (value.startsWith("edit:")) goToEdit(Number(value.slice(5))); else void restoreVersion(value.slice(8)); }} />
              <ChoiceDropdown aria-label="Move or copy" trigger={<Icons.Share />} hideChevron minWidth={240} value=""
                header={<strong>Move or copy</strong>} footer={<small>Moving keeps its history on this PC. A copy gets a new id.</small>}
                options={[
                  ...(readOnly ? [] : ["", ...folderPaths(buildFolderTree(rows.filter((row) => (row.owner?.id || LOCAL_OWNER.id) === (draft.owner?.id || LOCAL_OWNER.id)), folderLists[draft.owner?.id || LOCAL_OWNER.id] || []))]
                    .filter((path) => path !== normalizeFolder(rows.find((row) => row.id === draft.id)?.folder ?? draft.folder)).map((path) => ({ value: "fold:" + path, label: path ? "Move to " + path : "Move out of folders", group: "Folder" }))),
                  ...(owners.owners || [LOCAL_OWNER]).filter((owner) => owner.id !== (draft.owner?.id || LOCAL_OWNER.id) && !owner.readOnly).flatMap((owner) => [
                    { value: "copy:" + owner.id, label: "Copy to " + ownerName(owner), group: ownerName(owner) },
                    { value: "move:" + owner.id, label: "Move to " + ownerName(owner), group: ownerName(owner), disabled: readOnly },
                  ]),
                ]}
                emptyLabel="Nowhere else to put it"
                onChange={(value) => void sendTo(value)} />
              <ChoiceDropdown aria-label="Duplicate" trigger={<Icons.Copy />} hideChevron minWidth={220} value=""
                header={<strong>Duplicate to</strong>}
                options={(owners.owners || [LOCAL_OWNER]).map((owner) => ({
                  value: owner.id,
                  label: ownerName(owner),
                  disabled: !!owner.readOnly,
                  hint: owner.readOnly ? owner.reason || "Read-only" : undefined,
                }))}
                emptyLabel="Nowhere to put a copy"
                onChange={async (ownerId) => {
                  if (!draft.id) return;
                  const copy = { ...draft, id: "", name: `${draft.name} copy`, owner: undefined };
                  await persist(copy, ownerId).catch((error: Error) => setActionError(error.message));
                }} />
              <button type="button" ref={targetRef("workflows.toolbar.save", { route: "workflows", label: "Save" })} aria-label="Save" disabled={readOnly} onClick={saveDraft}
                className={`aw-save is-${saveLook}`} data-save-state={saveLook}
                title={readOnly ? `Read-only: ${draft.owner?.reason || "it can't be saved here."}`
                  : saveLook === "saving" ? "Saving…"
                  : saveLook === "error" ? failedSave
                  : saveLook === "dirty" ? `Unsaved changes - ${draft.owner?.kind === "shared" ? "Save and update online" : "Save"} (Ctrl+S)`
                  : saveLook === "saved" ? "Saved"
                  : `${draft.owner?.kind === "shared" ? "Save and update online" : "Save"} (Ctrl+S)`}>
                {saveLook === "saving" ? <span className="aw-spin"><Icons.Spinner /></span> : saveLook === "saved" ? <Icons.Check /> : saveLook === "error" ? <Icons.AlertTriangle /> : <Icons.Save />}
                {saveLook === "dirty" ? <span className="aw-save-dot" aria-hidden="true" /> : null}
              </button>
              {draft.owner?.kind === "shared" && ["start.cron", ...catalog.filter((n) => n.role === "starter" && n.plugin_id).map((n) => n.type)].some((type) => draft.graph.nodes.some((node) => node.type === type)) ? (
                <button type="button" aria-label="Run on this PC" aria-pressed={!!draft.run_here}
                  title={draft.run_here ? "This PC runs its schedule and triggers. Click to stop." : "Its schedule and triggers run on other members' PCs only. Click to run them here too."}
                  onClick={async () => { const res = await getApi()?.set_workflow_run_here?.(draft.id, !draft.run_here); if (res?.workflow) { acknowledgeDraft((current) => current && current.id === draft.id ? { ...current, run_here: !!res.workflow?.run_here } : current); await refreshList(); } }}>
                  <Icons.Monitor />
                </button>
              ) : null}
              <button type="button" ref={targetRef("workflows.toolbar.onoff", { route: "workflows", label: "On / off" })} className="aw-onoff" aria-label="Enabled" aria-pressed={draft.enabled} disabled={readOnly}
                title={draft.enabled ? "On: it runs when started. Click to turn it off." : "Off: it won't run. Click to turn it on."}
                onClick={() => { const next = { ...draft, enabled: !draft.enabled }; setDraft(next); void persist(next); }}>
                <span className={`aw-light${draft.enabled ? " is-on" : ""}`} aria-hidden="true" />
              </button>
              {workflowRuns.length ? (
                <ChoiceDropdown aria-label="Workflow run" className="aw-run-picker" mode="radio" size="compact" placement="bottom"
                  trigger={<><Icons.Play /><Icons.ChevronDown /></>}
                  header={<strong>Workflow runs</strong>}
                  value={visibleRun?.run || ""} onChange={pickRun} onOpen={() => setLogOpen(true)}
                  footer={<button type="button" className="icon-btn" aria-label="Clear finished runs" title="Clear finished run history"
                    disabled={!canClearRuns || clearingRuns} onClick={() => void clearLog()}><Icons.Trash /></button>}
                  options={workflowRuns.map((run, index) => ({ value: run.run, label: runLabel(run, index) }))} />
              ) : null}
              {visibleRun?.state === "running" ? (
                <button type="button" ref={targetRef("workflows.toolbar.stop", { route: "workflows", label: "Stop the run" })} className="aw-stop" title={stopping ? "Stopping…" : "Stop: end this run now"} aria-label="Stop" disabled={stopping} onClick={() => void stopRun()}>
                  {stopping ? <span className="aw-spin"><Icons.Spinner /></span> : <Icons.Stop />}
                </button>
              ) : null}
              <button type="button" ref={targetRef("workflows.toolbar.run", { route: "workflows", label: "Test run" })} title={activeWorkflowRuns.length ? "Start another run" : "Test"} aria-label="Test" onClick={() => void runTest()} disabled={!draft.id}><Icons.Play /></button>
              </div>
          </div>
  );
}
