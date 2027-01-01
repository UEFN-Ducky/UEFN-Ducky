import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
// Workflow-editor-only rules ride in this lazy chunk; shared ones are in automations-shared.css.
import "../theme/styles/automations.css";
import { createPortal } from "react-dom";
import { useWorkflowHistory, editableWorkflow } from "./useWorkflowHistory";
import { flushUnsavedWorkflow, flushWorkflowEdits, guardUnsavedWorkflow, registerWorkflowEditor, reloadUnsavedWorkflow, setUnsavedWorkflow, unsavedWorkflow, UnsavedWorkflowPrompt } from "./unsavedWorkflow";
import { AutomationTemplatePicker } from "./AutomationTemplatePicker";
import { readDetailsTab, WorkflowInspector, writeDetailsTab, type DetailsTab, type InspectorTab } from "./WorkflowInspector";
import { blankCodeConfig, CODE_TYPE, dropWires, isCodeNode, wiresDropped } from "./codeNode";
import { CanvasMenu } from "./CanvasMenu";
import { loadWorkflowNodes } from "./workflowNodeCatalog";
import type {
  AutomationDto,
  AutomationGraphDto,
  AutomationGraphEdgeDto,
  AutomationGraphNodeDto,
  AutomationNodeDto,
  AutomationRunStepDto,
  AutomationSummaryDto,
  AutomationTemplateDto,
  PinType,
  WorkflowOwnerDto,
  WorkflowOwnersDto,
} from "../types/panel";
import { getApi } from "../hooks/usePanelApi";
import { hydrateWorkflowRunHistory } from "../hooks/workflowRunsByChat";
import { useConfirmModal } from "../contexts/ConfirmModalContext";
import { installPanelPushBus, subscribePanelPush } from "../hooks/usePanelPushBus";
import { onApiReady } from "../hooks/onApiReady";
import { WINDOW_ID } from "../tabs/tabRegistryClient";
import { WorkflowOutline } from "./WorkflowOutline";
import { LOCAL_OWNER, WorkflowList, ownerName } from "./WorkflowList";
import { PanelResizeHandle } from "./PanelResizeHandle";
import { takePendingGraphFocusTarget, type GraphFocus } from "../hooks/graphActivity";
import { targetRef } from "../ui-targets/registry";
import { WORKFLOWS_EDITOR_TOUR_ID, WORKFLOWS_FIRST_BUILD_TOUR_ID, WORKFLOWS_INTRO_TOUR_ID } from "./workflowsTours";
import { Icons } from "../icons/Icons";
import { runLogHasContent } from "./runLog";
import { nodeLabel, useNodeFaces } from "./NodeVisuals";
import { cleanGroups, deleteNodes, groupBounds, groupDepth, groupLocked, groupMembers, groupNodes, nodeLocked, removeGroup, ungroupNodes, type GraphRect } from "./workflowGroups";
import { folderName, loadEmptyFolders, saveEmptyFolders } from "./workflowFolders";
import { describeSignature } from "./FunctionSettings";
import { planGroupExtraction } from "./extractGroup";
import { firstFit, nodeLayout, nodePins, type NodeLayout, type NodePins } from "./pins";
import { clampZoom, fitCamera, gridScale, groupTitleScale, zoomAt, NODE_HEIGHT, NODE_HEIGHT_COMPACT, NODE_WIDTH, OVERVIEW_ZOOM } from "./graphGeometry";
import { CanvasGraph } from "./editor/CanvasGraph";
import { cardExtra } from "./editor/cardParts";
import { EditorToolbar, type PhoneMenu, type WorkflowVersion } from "./editor/EditorToolbar";
import { fileActions } from "./editor/fileActions";
import { madeByNode } from "./editor/liveRun";
import { emptyGraph, END_TYPES, groupCatalog, nid, type PaletteTile, type SpawnAt } from "./editor/palette";
import { RunLogDock } from "./editor/RunLogDock";
import { CODE_WIDE_W, GRID_STYLES, INSPECTOR_W, LIST_W, LOG_H_DEFAULT, PANELS, PHONE_EDITOR_W, readView, writeView, ZOOM_STEPS, type GridStyle, type Tool } from "./editor/savedView";
import { SpawnMenu } from "./editor/SpawnMenu";
import { useCanvasGestures } from "./editor/useCanvasGestures";
import { useEditorPrefs } from "./editor/useEditorPrefs";
import { useEditorTours } from "./editor/useEditorTours";
import { useWorkflowRunner } from "./editor/useWorkflowRunner";

/** What an empty list offers to start from (shown only when their plugins are set up). */
const FEATURED_TEMPLATES = ["builtin:pipe-prompt-image", "builtin:pipe-prompt-3d-uefn", "builtin:pipe-character-full", "builtin:playtest-start", "builtin:pipe-title-card"];
/** Canvas units a group's title takes above its box at 100%; nested boxes leave this room.
 *  Zoomed out the title is drawn bigger (groupTitleScale) so it stays readable. */
const GROUP_TITLE_PX = 44;
/** How long the camera glides to a fit, and how long an agent's change stays lit. */
const GLIDE_MS = 320;
const FLASH_MS = 2400;

/** Empty folders that older builds kept in this browser only: hand them to the host once
 *  (a read-only shared owner's wait until it can take them). */
async function keepOldEmptyFolders(owners: WorkflowOwnerDto[]): Promise<void> {
  const left = loadEmptyFolders();
  if (!getApi()?.add_workflow_folder || !Object.keys(left).length) return;
  const handed = Object.entries(left).filter(([id]) => owners.some((owner) => owner.id === id && !owner.readOnly));
  if (!handed.length) return;
  saveEmptyFolders(Object.fromEntries(Object.entries(left).filter(([id]) => !handed.some(([done]) => done === id))));
  for (const [id, paths] of handed) for (const path of paths) await getApi()?.add_workflow_folder?.(id, path);
}

/** Shared workflows sync once when the view opens and then only after a save: saves
 *  close together go up as one round, a few seconds after the last. */
const SHARED_SYNC_DELAY_MS = 4000;
/** How the view reports itself on screen (as the workflow docs' panel): Ducky's background
 *  sync pulls shared workflows every minute while it is, every 15 minutes otherwise. */
const WORKFLOWS_VIEW_TAB = "plugin:ducky.automations:workflows";
/** The server turned a save down and said why (too much code, say): retrying won't help. */
class SaveRefused extends Error {}
/** How long the Save button shows its check after a save. */
const SAVED_MS = 1600;
type SaveState = { kind: "idle" | "saving" | "saved" } | { kind: "error"; error: string };

/** What a save would change: name, description, on/off and the graph (not the camera or
 *  what is selected). */
function unsavedEdits(doc: AutomationDto | null | undefined, saved: AutomationDto | null | undefined): boolean {
  return !!doc && !!saved && doc.id === saved.id && !doc.owner?.readOnly
    && JSON.stringify(editableWorkflow(doc)) !== JSON.stringify(editableWorkflow(saved));
}

/** Kept edits of this workflow (not saved before the editor closed or the app restarted). */
function keptEditsOf(row: AutomationDto): AutomationDto | null {
  const kept = reloadUnsavedWorkflow();
  return kept && !row.owner?.readOnly && kept.id === row.id && (kept.owner?.id || "local") === (row.owner?.id || "local") ? kept : null;
}

export function AutomationsView() {
  const sectionId = useId();
  const { confirm } = useConfirmModal();
  const rootRef = useRef<HTMLDivElement>(null);
  // Select drags out a selection box, Hand moves around; both work on nodes and wires.
  // Holding Space is Hand for as long as it is held.
  const { listCollapsed, setListCollapsed, tool, setTool, snap, setSnap, gridStyle, setGridStyle, panelZoom, panelBadge, panelWidths, setPanelWidths, resizingPanel, setResizingPanel } = useEditorPrefs(rootRef);
  const [spaceHand, setSpaceHand] = useState(false);
  const activeTool: Tool = spaceHand ? "hand" : tool;
  useEffect(() => {
    if (!spaceHand) return;
    const up = (event: KeyboardEvent) => { if (event.key === " ") setSpaceHand(false); };
    const blur = () => setSpaceHand(false);
    window.addEventListener("keyup", up);
    window.addEventListener("blur", blur);
    return () => { window.removeEventListener("keyup", up); window.removeEventListener("blur", blur); };
  }, [spaceHand]);
  // A short note at the top (e.g. "Pause is locked"), gone after a few seconds.
  const [notice, setNotice] = useState<{ id: number; text: string; kind: "lock" | "note" } | null>(null);
  const noticeTimer = useRef(0);
  const notify = (text: string, kind: "lock" | "note" = "lock") => {
    setNotice((current) => ({ id: (current?.id || 0) + 1, text, kind }));
    window.clearTimeout(noticeTimer.current);
    noticeTimer.current = window.setTimeout(() => setNotice(null), kind === "note" ? 5000 : 2800);
  };
  useEffect(() => () => window.clearTimeout(noticeTimer.current), []);
  const [rows, setRows] = useState<AutomationSummaryDto[]>([]);
  const [owners, setOwners] = useState<WorkflowOwnersDto>({ owners: [LOCAL_OWNER] });
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [pickerOwner, setPickerOwner] = useState(LOCAL_OWNER.id);
  const [pickerFolder, setPickerFolder] = useState("");
  // Folders the host keeps per owner (empty ones too; a space's sync), plus ones made or
  // left here that the next list refresh has not brought back yet.
  const [emptyFolders, setEmptyFolders] = useState<Record<string, string[]>>({});
  const folderLists = useMemo(() => {
    const out: Record<string, string[]> = {};
    for (const owner of owners.owners || []) out[owner.id] = [...(owner.folders || [])];
    for (const [id, paths] of Object.entries(emptyFolders)) out[id] = [...new Set([...(out[id] || []), ...paths])];
    return out;
  }, [owners, emptyFolders]);
  const [actionError, setActionError] = useState("");
  const listRef = useRef<HTMLElement>(null);
  const toolbarRef = useRef<HTMLDivElement>(null);
  const [catalog, setCatalog] = useState<AutomationNodeDto[]>([]);
  const [selectedId, setSelectedId] = useState("");
  const history = useWorkflowHistory();
  const { draft, setDraft, replace: acknowledgeDraft, reset: resetDraft, begin: beginEdit, end: endEdit } = history;
  /** The draft as the server last had it (opened or saved) and saves not answered yet: a
   *  change made outside this canvas (an AI's save, another window) loads in only when
   *  nothing here is unsaved, and play never sends an old copy over it. */
  const synced = useRef<AutomationDto | null>(null);
  const [savedDoc, setSavedDoc] = useState<AutomationDto | null>(null);
  const markSynced = useCallback((row: AutomationDto) => { synced.current = row; setSavedDoc(row); }, []);
  /** The newest draft sent to be saved, until the server answers. */
  const sendingRef = useRef<AutomationDto | null>(null);
  const [sending, setSending] = useState<AutomationDto | null>(null);
  /** Edits on the canvas a save would send (the orange Save button); a draft on its way to
   *  the server isn't, unless that save fails. */
  const dirty = useMemo(() => draft !== sending && unsavedEdits(draft, savedDoc), [draft, savedDoc, sending]);
  /** The newest draft (a ref: handlers read it between renders). */
  const liveDraft = history.current;
  const unsavedNow = useCallback(() => liveDraft.current !== sendingRef.current && unsavedEdits(liveDraft.current, synced.current), [liveDraft]);
  const [saveState, setSaveState] = useState<SaveState>({ kind: "idle" });
  const savedTimer = useRef(0);
  useEffect(() => () => window.clearTimeout(savedTimer.current), []);
  const [versions, setVersions] = useState<WorkflowVersion[]>([]);
  const [historyStatus, setHistoryStatus] = useState("");
  const [selectedNodeIds, setSelectedNodeIds] = useState<string[]>([]);
  const [selectedEdge, setSelectedEdge] = useState<number | null>(null);
  /** The details panel tab last picked or clicked on the canvas ("node:<id>", "group:<id>", "edge:<i>"). */
  const [inspectorKey, setInspectorKey] = useState("");
  // A node's details show Settings or Code (kept on this PC); Pop out widens them for code.
  const [detailsTab, setDetailsTab] = useState<DetailsTab>(readDetailsTab);
  const pickDetailsTab = (tab: DetailsTab) => { setDetailsTab(tab); writeDetailsTab(tab); };
  const [codeWide, setCodeWide] = useState(false);
  const [codeFocus, setCodeFocus] = useState<{ nodeId: string; line: number; nonce: number } | null>(null);
  /** The custom code node being typed in: its wires to pins the code drops stay until typing ends. */
  const codeSession = useRef("");
  const [groupsCollapsed, setGroupsCollapsed] = useState(false);
  const [pan, setPan] = useState({ x: 280, y: 160 });
  const [zoom, setZoom] = useState(1);
  // Fit and agent focus glide the camera there instead of jumping.
  const [gliding, setGliding] = useState(false);
  const glideTimer = useRef(0);
  const glideTo = (camera: { x: number; y: number; zoom: number }) => {
    window.clearTimeout(glideTimer.current);
    setGliding(true);
    setZoom(camera.zoom);
    setPan({ x: camera.x, y: camera.y });
    glideTimer.current = window.setTimeout(() => setGliding(false), GLIDE_MS);
  };
  const stopGlide = () => { if (gliding) { window.clearTimeout(glideTimer.current); setGliding(false); } };
  // Nodes an agent just changed or is pointing at light up for a moment.
  const [flashIds, setFlashIds] = useState<string[]>([]);
  const flashTimer = useRef(0);
  const flash = (ids: string[]) => {
    window.clearTimeout(flashTimer.current);
    setFlashIds(ids);
    flashTimer.current = window.setTimeout(() => setFlashIds([]), FLASH_MS);
  };
  useEffect(() => () => { window.clearTimeout(glideTimer.current); window.clearTimeout(flashTimer.current); }, []);
  /** Where an agent asked to look, once that workflow has loaded. */
  const [pendingShow, setPendingShow] = useState<GraphFocus | null>(null);
  // Phones (narrow editor): the toolbar actions and the canvas tools each fold into one
  // button that opens them as a labeled list. Wide, both are always shown (CSS).
  const [phoneMenu, setPhoneMenu] = useState<PhoneMenu>("");
  useEffect(() => {
    if (!phoneMenu) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target as Element | null;
      // Inside the editor but outside the open list: close. Outside the editor (a menu
      // the list opened, portaled to the body) keeps it open.
      if (!target || !rootRef.current?.contains(target)) return;
      if (target.closest(".aw-toolbar-actions, .aw-more-toggle, .aw-canvas-controls, .aw-canvas-fab")) return;
      setPhoneMenu("");
    };
    const onKey = (event: KeyboardEvent) => { if (event.key === "Escape") setPhoneMenu(""); };
    document.addEventListener("pointerdown", onDown, true);
    document.addEventListener("keydown", onKey);
    return () => { document.removeEventListener("pointerdown", onDown, true); document.removeEventListener("keydown", onKey); };
  }, [phoneMenu]);
  /** A pick in an open phone list (a plain action, or an item of a menu it opened) closes it. */
  const closePhoneMenuAfterPick = (event: React.MouseEvent) => {
    const target = event.target as Element;
    if (target.closest("button:not([aria-haspopup]), input[type=radio], [role=option], [role=menuitem], [role=menuitemradio], [role=menuitemcheckbox]")) setPhoneMenu("");
  };
  const [logHeight, setLogHeight] = useState(LOG_H_DEFAULT);
  const [spawn, setSpawn] = useState<SpawnAt | null>(null);
  const [spawnFilter, setSpawnFilter] = useState("");
  const [pickerOpen, setPickerOpen] = useState(false);
  // Save folder as template: the picker opens on its form for this folder.
  const [saveFolder, setSaveFolder] = useState<{ ownerId: string; path: string } | null>(null);
  const boardRef = useRef<HTMLDivElement | null>(null);

  const byType = useMemo(() => {
    const m = new Map<string, AutomationNodeDto>();
    for (const n of catalog) m.set(n.type, n);
    return m;
  }, [catalog]);

  const refreshList = useCallback(async () => {
    const api = getApi();
    const [listed, folders] = await Promise.all([api?.list_workflows?.(), api?.workflow_owners?.()]);
    setRows(listed?.workflows || []);
    if (folders?.owners?.length) {
      setOwners(folders);
      if (folders.owners.some((owner) => Array.isArray(owner.folders))) setEmptyFolders({});
      void keepOldEmptyFolders(folders.owners);
    }
    setNowMs(Date.now());
  }, []);

  // A pop-out window has no bridge for its first moment: load once it answers.
  useEffect(() => onApiReady(() => { void refreshList(); }), [refreshList]);

  const [catalogState, setCatalogState] = useState<"loading" | "ready" | "failed">("loading");
  const catalogTry = useRef(0);
  const loadCatalog = useCallback(async () => {
    const attempt = ++catalogTry.current;
    setCatalogState("loading");
    let nodes: AutomationNodeDto[] = [];
    try { nodes = await loadWorkflowNodes(); } catch { /* tried again below */ }
    if (attempt !== catalogTry.current) return false;
    setCatalog(nodes);
    setCatalogState(nodes.length ? "ready" : "failed");
    return nodes.length > 0;
  }, []);
  // At startup or in a new window the bridge may not answer yet: try again a few times.
  useEffect(() => {
    let stopped = false;
    let timer = 0;
    const attempt = async (tries: number) => {
      const ok = await loadCatalog();
      if (!ok && !stopped && tries < 5) timer = window.setTimeout(() => void attempt(tries + 1), 1000 * 2 ** tries);
    };
    const stopWaiting = onApiReady(() => void attempt(0));
    return () => { stopWaiting(); stopped = true; window.clearTimeout(timer); catalogTry.current++; };
  }, [loadCatalog]);

  // Shared spaces: ask which spaces this account has once per open and sync them once
  // (others' changes come in); after that only a save sends a round (queueSharedSync).
  // Another chat's edits and finished rounds arrive as graphs_changed.
  const hasShared = !!owners.owners?.some((owner) => owner.kind === "shared");
  const draftIdRef = useRef("");
  draftIdRef.current = draft?.id || "";
  const loadGen = useRef(0);
  const runs = useWorkflowRunner({ draft, history, loadGen, saveBeforeRun: (doc) => saveBeforeRun(doc), setActionError });
  const { log, setLog, setMade, logOpen, setLogOpen, live, liveNodes, setSelectedRun, busy, runningNode, runNode } = runs;
  useEffect(() => {
    let cancelled = false;
    const stopWaiting = onApiReady(() => void (async () => {
      const folders = await getApi()?.workflow_owners?.(true);
      if (!cancelled && folders?.owners?.length) setOwners(folders);
    })());
    installPanelPushBus();
    const stop = subscribePanelPush((event) => {
      // A shared round started elsewhere (a plugin's scope bar) can bring workflow changes too.
      const workflowsSynced = event.type === "plugin_scope_changed" && !!event.plugins?.includes("ducky.automations");
      if (event.type === "graphs_changed" || event.type === "duckyos_account_changed" || workflowsSynced) void refreshList();
      // The open workflow running (Play, a schedule, a chat): light up where it is.
      // Run events are tracked across both buses, including when another workflow is open.
    });
    return () => { cancelled = true; stopWaiting(); stop(); };
  }, [refreshList]);
  useEffect(() => {
    if (!hasShared) return;
    return onApiReady(() => void getApi()?.workflow_sync?.(false));
  }, [hasShared]);
  useEffect(() => {
    const stopWaiting = onApiReady((api) => void api.report_plugin_panel?.(WINDOW_ID, WORKFLOWS_VIEW_TAB, true, true));
    return () => { stopWaiting(); void getApi()?.report_plugin_panel?.(WINDOW_ID, WORKFLOWS_VIEW_TAB, false, false); };
  }, []);
  const syncTimer = useRef(0);
  const queueSharedSync = () => {
    window.clearTimeout(syncTimer.current);
    syncTimer.current = window.setTimeout(() => { syncTimer.current = 0; void getApi()?.workflow_sync?.(true); }, SHARED_SYNC_DELAY_MS);
  };
  // Leaving with a save still queued: send it now.
  useEffect(() => () => { if (syncTimer.current) { window.clearTimeout(syncTimer.current); void getApi()?.workflow_sync?.(true); } }, []);
  // The details follow the step running now, unless something else was picked meanwhile.
  const selectionRef = useRef({ nodes: selectedNodeIds, edge: selectedEdge });
  selectionRef.current = { nodes: selectedNodeIds, edge: selectedEdge };
  const followedRef = useRef("");
  useEffect(() => {
    const active = live?.active || "";
    if (!active) return;
    const { nodes, edge } = selectionRef.current;
    if (edge === null && (!nodes.length || (nodes.length === 1 && nodes[0] === followedRef.current))) {
      setSelectedNodeIds([active]);
      setInspectorKey(`node:${active}`);
    }
    followedRef.current = active;
  }, [live?.active]);

  const loadOne = useCallback(async (id: string) => {
    const gen = ++loadGen.current;
    const res = await getApi()?.get_workflow?.(id);
    if (gen !== loadGen.current) return;
    const row = res?.workflow;
    if (row) {
      resetDraft(row);
      markSynced(row);
      // Edits not saved before the editor closed come back, one Undo away from the saved copy.
      const kept = keptEditsOf(row);
      if (kept) setDraft({ ...row, ...editableWorkflow(kept) }, "Unsaved changes");
      window.clearTimeout(savedTimer.current);
      setSaveState({ kind: "idle" });
      setVersions([]);
      setHistoryStatus("");
      setActionError("");
      setSelectedId(id);
      setSpawn(null);
      setSelectedNodeIds([]);
      setSelectedEdge(null);
      hydrateWorkflowRunHistory(id, row.name, row.runs || []);
      setLog((row.runs || []).slice(-1)[0] || null);
      setMade(madeByNode(row.runs || []));
      setSelectedRun("");
      writeView({ open: id });
      const camera = readView().cameras?.[id];
      if (camera && [camera.x, camera.y, camera.zoom].every(Number.isFinite)) {
        setPan({ x: camera.x, y: camera.y });
        setZoom(clampZoom(camera.zoom));
      }
    }
  }, [resetDraft, setDraft, markSynced]);

  // Unsaved edits are kept outside the editor too: switching tabs, a pop-out window or a
  // restart brings them back, and closing the Workflows tab asks about them first.
  const hadDraft = useRef(false);
  useEffect(() => {
    if (draft) { hadDraft.current = true; setUnsavedWorkflow(dirty ? draft : null); }
    else if (hadDraft.current) setUnsavedWorkflow(null);  // deleted
  }, [draft, dirty]);
  useEffect(() => () => flushUnsavedWorkflow(), []);

  /** Edits that would be lost leaving for `nextId` (another workflow, "" for a new one).
   *  Edits kept for `nextId` itself come back when it opens. */
  const leaveNeedsAsking = useCallback((nextId = "") => {
    const open = liveDraft.current;
    if (open) setUnsavedWorkflow(unsavedNow() ? open : null);
    const kept = unsavedWorkflow();
    return !!kept && kept.id !== nextId;
  }, [liveDraft, unsavedNow]);
  /** Before leaving the open workflow: unsaved edits ask Save, Don't save or Cancel. */
  const confirmLeave = useCallback((nextId = "") => leaveNeedsAsking(nextId) ? guardUnsavedWorkflow() : Promise.resolve(true), [leaveNeedsAsking]);

  /** Open a workflow from the list, a Run workflow node, an agent or a tour. The open one with
   *  unsaved edits stays as it is. */
  const openWorkflow = useCallback(async (id: string) => {
    if (!id) return false;
    if (id === liveDraft.current?.id && unsavedNow()) return true;
    if (!(await confirmLeave(id))) return false;
    await loadOne(id);
    return true;
  }, [confirmLeave, liveDraft, loadOne, unsavedNow]);

  // Each workflow keeps its own camera.
  const cameraId = draft?.id || "";
  useEffect(() => {
    if (!cameraId) return;
    const timer = window.setTimeout(() => {
      const cameras = { ...(readView().cameras || {}) };
      delete cameras[cameraId];
      cameras[cameraId] = { x: Math.round(pan.x), y: Math.round(pan.y), zoom: Math.round(zoom * 1000) / 1000 };
      const ids = Object.keys(cameras);
      for (const old of ids.slice(0, Math.max(0, ids.length - 40))) delete cameras[old];
      writeView({ cameras });
    }, 250);
    return () => window.clearTimeout(timer);
  }, [cameraId, pan, zoom]);

  useEffect(() => {
    // An agent saved, ran or is showing a workflow: open it, then bring what it touched into view.
    // An agent's (quiet) never moves the person off another workflow they have open.
    const open = (focus: GraphFocus) => {
      if (!focus.id) return;
      void refreshList();
      const current = liveDraft.current?.id;
      if (focus.quiet && current && current !== focus.id) return;
      void openWorkflow(focus.id);
      if (focus.nodes?.length || focus.note) setPendingShow(focus);
      else setLogOpen(true);
    };
    const pending = takePendingGraphFocusTarget();
    let stopWaiting = () => {};
    if (pending) open(pending);
    else if (readView().open) stopWaiting = onApiReady(() => void openWorkflow(readView().open!));
    const onFocus = (ev: Event) => {
      const detail = (ev as CustomEvent<GraphFocus>).detail;
      if (!detail?.id) return;
      takePendingGraphFocusTarget();
      open(detail);
    };
    const onDeleted = (ev: Event) => {
      const detail = (ev as CustomEvent<{ id?: string }>).detail;
      if (!detail?.id) return;
      loadGen.current += 1;
      void refreshList();
      if (readView().open === detail.id) writeView({ open: "" });
      setDraft((cur) => (cur?.id === detail.id ? null : cur));
    };
    window.addEventListener("ducky:focus-graph", onFocus);
    window.addEventListener("ducky:graph-deleted", onDeleted);
    return () => {
      stopWaiting();
      window.removeEventListener("ducky:focus-graph", onFocus);
      window.removeEventListener("ducky:graph-deleted", onDeleted);
    };
  }, [liveDraft, openWorkflow, refreshList, setDraft]);

  const saveQueue = useRef<Promise<unknown>>(Promise.resolve());
  const savesPending = useRef(0);
  const [textSaveError, setTextSaveError] = useState("");
  const saveError = (error: unknown) => error instanceof SaveRefused ? `Could not save changes. ${error.message}` : "Could not save changes. Use Save to retry.";
  /** The banner under the toolbar: the server's reason when it turned the save down. */
  const saveFailed = (error: unknown) => setTextSaveError(saveError(error));
  const readOnly = !!draft?.owner?.readOnly;
  const persist = useCallback((next: AutomationDto, owner = "") => {
    const api = getApi();
    const gen = loadGen.current;
    savesPending.current += 1;
    sendingRef.current = next;
    setSending(next);
    const operation = saveQueue.current.then(async () => {
    if (next.id && next.owner?.readOnly) return next;  // someone else's shared workflow: never pushed from here
    // The list files workflows (set_workflow_folder); an open canvas must not undo that.
    const { folder, ...body } = next;
    // The server copy this canvas is based on (read after the save before it answered):
    // a newer one there (an agent's save, another window) is never overwritten from here.
    const base = next.id && synced.current?.id === next.id ? synced.current.updated : undefined;
    // Always with its owner: while that space is locked here the save is refused, never
    // forked into Local under the same id.
    const res = await api?.save_workflow?.(next.id ? { ...body, base_updated: base } : { ...body, folder: folder || "" }, owner || next.owner?.id || undefined);
    const row = res?.workflow;
    if (res?.conflict && row) {
      // Changed elsewhere since this canvas loaded it: show the newer one, keep it.
      if (gen === loadGen.current) {
        acknowledgeDraft(() => { markSynced(row); return row; });
        setTextSaveError(`${res.error || "This workflow was changed somewhere else."} The newer version is open now.`);
      }
      await refreshList();
      return row;
    }
    if (row) {
      if (row.owner?.kind === "shared") queueSharedSync();
      if (gen === loadGen.current) {
        acknowledgeDraft((current) => {
          if (next.id && current !== next) {
            // Edited again meanwhile: those edits stay on the canvas, unsaved.
            if (current?.id === row.id) markSynced(row);
            return current;
          }
          markSynced(row);
          return row;
        });
        setSelectedId(row.id);
      }
      await refreshList();
      return row;
    }
    throw res?.error ? new SaveRefused(res.error) : new Error("Could not save workflow");
    }).finally(() => {
      savesPending.current -= 1;
      if (sendingRef.current === next) { sendingRef.current = null; setSending(null); }
    });
    saveQueue.current = operation.catch(() => undefined);
    return operation;
  }, [refreshList, acknowledgeDraft, markSynced]);
  /** Before a run: save what is only on this canvas, else just wait for saves on their way. */
  const saveBeforeRun = (doc: AutomationDto) => history.current.current === synced.current ? saveQueue.current : persist(doc);
  const listedUpdated = rows.find((row) => row.id === draft?.id)?.updated || 0;
  useEffect(() => {
    const seen = synced.current;
    if (!seen?.id || seen.owner?.readOnly || listedUpdated <= (seen.updated || 0) || savesPending.current) return;
    const gen = loadGen.current;
    void getApi()?.get_workflow?.(seen.id).then((res) => {
      const row = res?.workflow;
      if (!row || gen !== loadGen.current || savesPending.current) return;
      acknowledgeDraft((current) => {
        if (current !== seen) return current;  // edited here meanwhile: that edit's save wins
        markSynced(row);
        return row;
      });
    }).catch(() => undefined);
  }, [listedUpdated, acknowledgeDraft, markSynced]);

  // No workflows yet: a few ready-made pipelines to start from in one click.
  const [featured, setFeatured] = useState<AutomationTemplateDto[]>([]);
  const noWorkflows = !rows.length;
  useEffect(() => {
    if (!noWorkflows || featured.length) return;
    let alive = true;
    void Promise.resolve(getApi()?.list_workflow_templates?.()).then((res) => {
      const all = res?.templates || [];
      if (alive) setFeatured(FEATURED_TEMPLATES.map((id) => all.find((row) => row.id === id && row.ready !== false)).filter((row): row is AutomationTemplateDto => !!row));
    }).catch(() => undefined);
    return () => { alive = false; };
  }, [noWorkflows, featured.length]);

  const createNew = (ownerId: string, folder = "") => {
    const pick = () => {
      setPickerOwner(ownerId);
      setPickerFolder(folder);
      setPickerOpen(true);
    };
    if (!leaveNeedsAsking()) pick();
    else void guardUnsavedWorkflow().then((ok) => { if (ok) pick(); });
  };

  const files = fileActions({ rows, owners, draft, setDraft, acknowledgeDraft, saveQueue, loadGen, persist, refreshList, queueSharedSync, setEmptyFolders, setActionError, setSelectedId, confirm, loadOne, confirmLeave });

  /** Delete buttons in the details panel ask first; Delete on the canvas doesn't (Ctrl+Z undoes it). */
  const confirmDelete = async (title: string, confirmLabel: string, run: () => void) => {
    const ok = await confirm({ title, message: "Ctrl+Z brings it back.", confirmLabel });
    if (ok === true) run();
  };

  const createFromTemplate = useCallback(
    async (template: AutomationTemplateDto | null, at?: { owner: string; folder: string }) => {
      const gen = ++loadGen.current;
      let created: AutomationDto;
      try {
        created = await persist({
          id: "",
          name: template?.name || "Untitled",
          description: template?.description || "",
          enabled: true,
          folder: at ? at.folder : pickerFolder,
          graph: template?.graph || emptyGraph(),
        } as AutomationDto, at ? at.owner : pickerOwner);
      } catch (error) {
        setActionError(error instanceof Error ? error.message : "Could not create workflow");
        return;
      }
      if (gen !== loadGen.current) return;
      setSelectedNodeIds([]);
      setSelectedEdge(null);
      setSpawn(null);
      setLog(null);
      setMade({});
      setActionError("");
      if (created.id) setSelectedId(created.id);
    },
    [persist, pickerOwner, pickerFolder],
  );

  /** A folder template: its whole folder tree, made inside the chosen folder, then its main workflow opens. */
  const createFromFolderTemplate = async (template: AutomationTemplateDto, at?: { owner: string; folder: string }) => {
    const ownerId = at ? at.owner : pickerOwner;
    const parent = at ? at.folder : pickerFolder;
    const gen = ++loadGen.current;
    await saveQueue.current;
    const res = await getApi()?.use_workflow_template?.(template.id, ownerId, parent, "");
    if (!res || res.ok === false) { setActionError(res?.error || "Could not create the workflows"); return; }
    if (res.folder) files.showFolder(ownerId, res.folder);
    if ((owners.owners || []).find((owner) => owner.id === ownerId)?.kind === "shared") queueSharedSync();
    await refreshList();
    if (gen !== loadGen.current) return;
    if (res.main) await loadOne(res.main);
    const outside = res.outside?.length || 0;
    setActionError(outside
      ? `${outside} Run workflow step${outside === 1 ? "" : "s"} in “${folderName(res.folder || template.name)}” call${outside === 1 ? "s" : ""} workflows that are not in it.`
      : "");
  };
  const createFrom = (template: AutomationTemplateDto | null, at?: { owner: string; folder: string }) =>
    void (template?.shape === "bundle" ? createFromFolderTemplate(template, at) : createFromTemplate(template, at));

  const graph = draft?.graph || emptyGraph();
  const overview = zoom < OVERVIEW_ZOOM;
  const nodesById = useMemo(() => new Map(graph.nodes.map((n) => [n.id, n])), [graph.nodes]);
  const faces = useNodeFaces(graph.nodes.some((node) => node.type === "pipeline.agent"));

  const patchGraph = (fn: (g: AutomationGraphDto) => AutomationGraphDto) => {
    if (!draft || readOnly) return;
    setDraft((current) => current ? { ...current, graph: cleanGroups(fn(current.graph)) } : current);
  };

  const updateNodeText = (id: string, patch: { label?: string; description?: string }) => {
    const current = history.current.current;  // code typed a moment ago may be in it already
    if (!current || readOnly || nodeLocked(current.graph, id)) return;
    const next = { ...current, graph: { ...current.graph, nodes: current.graph.nodes.map((node) => node.id === id ? { ...node, ...patch } : node) } };
    setDraft(next);
    setTextSaveError("");
    void persist(next).catch(saveFailed);
  };

  const nameOf = (id: string) => { const node = nodesById.get(id); return node ? nodeLabel(node, byType.get(node.type)) : "It"; };
  const lockedNote = (ids: string[], verb: string) => ids.length === 1
    ? `${nameOf(ids[0])} is locked, so it can't be ${verb}. Unlock it in its details.`
    : `${ids.length} of them are locked, so they can't be ${verb}. Unlock them in their details.`;
  const lockedEdge = (edge: AutomationGraphEdgeDto | undefined) => edge ? [edge.source, edge.target].find((id) => nodeLocked(graph, id)) : undefined;
  const setLocked = (targets: { nodes?: string[]; groups?: string[] }, locked: boolean) => saveGraphChange((current) => {
    const lock = <T extends { locked?: boolean }>(item: T): T => {
      const { locked: _old, ...rest } = item;
      return (locked ? { ...rest, locked: true } : rest) as T;
    };
    return {
      ...current,
      nodes: current.nodes.map((node) => targets.nodes?.includes(node.id) ? lock(node) : node),
      ...(current.groups ? { groups: current.groups.map((group) => targets.groups?.includes(group.id) ? lock(group) : group) } : {}),
    };
  });

  const setNodeIcon = (id: string, icon: string) => !nodeLocked(graph, id) && saveGraphChange((current) => ({ ...current, nodes: current.nodes.map((node) => {
    if (node.id !== id) return node;
    const { icon: _old, ...rest } = node;
    return icon ? { ...rest, icon } : rest;
  }) }));

  const setNodeColor = (id: string, color: string) => !nodeLocked(graph, id) && saveGraphChange((current) => ({ ...current, nodes: current.nodes.map((node) => {
    if (node.id !== id) return node;
    const { color: _old, ...rest } = node;
    return color ? { ...rest, color } : rest;
  }) }));

  const openSpawn = (at: SpawnAt) => {
    setSpawn(at);
    setSpawnFilter("");
    if (!catalog.length) void loadCatalog();
  };

  const removeNodes = (ids: string[]) => {
    const locked = ids.filter((id) => nodeLocked(graph, id));
    if (locked.length) notify(lockedNote(locked, "deleted"));
    const free = ids.filter((id) => !locked.includes(id));
    if (!free.length) return;
    patchGraph((graph) => deleteNodes(graph, free));
    setSelectedNodeIds((current) => current.filter((id) => !free.includes(id)));
  };

  const disconnect = (index: number) => {
    const locked = lockedEdge(graph.edges[index]);
    if (locked) { notify(lockedNote([locked], "rewired")); return; }
    patchGraph((g) => ({ ...g, edges: g.edges.filter((_, i) => i !== index) }));
    setSelectedEdge(null);
  };

  const addNodeAt = (entry: PaletteTile, worldX: number, worldY: number) => {
    const wire = spawn?.wire;
    const draftNode: AutomationGraphNodeDto = {
      id: nid(),
      type: entry.type,
      x: 0,
      y: 0,
      config: entry.type === "pipeline.agent" ? { ducky: "__new__" } : entry.workflowId ? { workflow_id: entry.workflowId, args: {} } : entry.type === CODE_TYPE ? blankCodeConfig() : {},
      label: entry.label,
      description: entry.description || "",
    };
    const pins = nodePins(draftNode, entry, rows);
    const fit = wire?.pin ? firstFit(wire.dir === "out" ? pins.inputs : pins.outputs, wire.pinType || "any", wire.dir === "out") : undefined;
    const layout = nodeLayout(pins, overview, cardExtra(draftNode, pins));
    const anchorY = fit ? (wire!.dir === "out" ? layout.inputY[fit.id] : layout.outputY[fit.id]) ?? layout.execY : layout.execY;
    const node = { ...draftNode, x: onGrid(wire?.dir === "in" ? worldX - NODE_WIDTH : worldX), y: onGrid(wire ? worldY - anchorY : worldY) };
    const newEdge: AutomationGraphEdgeDto | null = !wire ? null
      : wire.pin ? (fit ? (wire.dir === "out" ? { source: wire.sourceId, target: node.id, kind: "data", source_pin: wire.pin, target_pin: fit.id } : { source: node.id, target: wire.sourceId, kind: "data", source_pin: fit.id, target_pin: wire.pin }) : null)
      : wire.dir === "out" ? { source: wire.sourceId, target: node.id, kind: "main" } : { source: node.id, target: wire.sourceId, kind: "main" };
    patchGraph((g) => ({
      ...g,
      nodes: [...g.nodes, node],
      edges: !newEdge ? g.edges : [...g.edges.filter((edge) => !(newEdge.kind === "data" && edge.kind === "data" && edge.target === newEdge.target && edge.target_pin === newEdge.target_pin)), newEdge],
    }));
    setSelectedNodeIds([node.id]);
    setSelectedEdge(null);
    setInspectorKey(`node:${node.id}`);
    setSpawn(null);
    setSpawnFilter("");
  };

  /** Save, Ctrl+S, leaving the name field and Save in the Save changes? dialog: the newest
   *  draft (typing held back a moment goes in first), shown on the Save button. Throws with
   *  the reason when the save fails. */
  const saveNow = async () => {
    flushWorkflowEdits();
    const doc = history.current.current;
    if (!doc || doc.owner?.readOnly) return;
    const spaceId = doc.owner?.kind === "shared" ? doc.owner.id : "";
    window.clearTimeout(savedTimer.current);
    setSaveState({ kind: "saving" });
    try {
      await persist(doc);
    } catch (error) {
      const reason = saveError(error);
      setTextSaveError(reason);
      setSaveState({ kind: "error", error: reason });
      throw new Error(reason);
    }
    setTextSaveError("");
    setSaveState({ kind: "saved" });
    savedTimer.current = window.setTimeout(() => setSaveState({ kind: "idle" }), SAVED_MS);
    if (!spaceId) return;
    window.clearTimeout(syncTimer.current);
    syncTimer.current = 0;
    await getApi()?.workflow_sync?.(true, spaceId, true);
  };
  const saveDraft = () => { void saveNow().catch(() => undefined); };

  /** Ctrl+S (Cmd+S) anywhere in the editor, the code editor too. */
  const saveShortcut = () => {
    const doc = history.current.current;
    if (!doc) return;
    if (doc.owner?.readOnly) { notify(`Can't save: ${doc.owner.reason || "this workflow is read-only here."} Duplicate it to change a Local copy.`); return; }
    saveDraft();
  };

  /** Don't save in the Save changes? dialog: back to the saved workflow. */
  const discardEdits = () => {
    const saved = synced.current;
    setUnsavedWorkflow(null);
    if (!saved || saved.id !== history.current.current?.id) return;
    resetDraft(saved);
    setSelectedNodeIds([]);
    setSelectedEdge(null);
    setTextSaveError("");
    window.clearTimeout(savedTimer.current);
    setSaveState({ kind: "idle" });
  };

  const editorHandle = useRef({ saveNow, discardEdits, saveShortcut });
  editorHandle.current = { saveNow, discardEdits, saveShortcut };
  useEffect(() => registerWorkflowEditor({
    id: () => liveDraft.current?.id || "",
    save: () => editorHandle.current.saveNow(),
    discard: () => editorHandle.current.discardEdits(),
  }), [liveDraft]);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey || event.key.toLowerCase() !== "s") return;
      const root = rootRef.current;
      const target = event.target;
      // In this view, or nowhere in particular (the page itself has focus).
      if (!root || !(target instanceof Node && (root.contains(target) || target === document.body || target === document.documentElement))) return;
      event.preventDefault();  // never the WebView's own Save page dialog
      event.stopPropagation();
      if (!event.repeat) editorHandle.current.saveShortcut();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, []);

  // Reusable workflows are nodes too: one tile per workflow with an Inputs node.
  const functionTiles = useMemo<PaletteTile[]>(() => rows.filter((row) => row.trigger?.kind === "function" && row.id !== draft?.id).map((row) => ({
    type: "workflow.call", label: row.name || "Untitled", group: "Functions", role: "action", workflowId: row.id,
    description: row.signature ? describeSignature(row.signature) : "",
  })), [rows, draft?.id]);
  // A node added from a dropped wire must be able to take it: no start after an output,
  // no Return before an input.
  const spawnDir = spawn?.wire?.dir;
  const spawnPin = spawn?.wire?.pin ? spawn.wire.pinType || "any" : "";
  const sharedWorkflow = draft?.owner?.kind === "shared";
  const spawnGroups = useMemo(() => groupCatalog([...catalog, ...functionTiles].filter((tile) => {
    if (tile.type === CODE_TYPE && sharedWorkflow) return false;  // custom code runs in Local workflows only for now
    if (spawnPin) {
      const config = (tile as PaletteTile).workflowId ? { workflow_id: (tile as PaletteTile).workflowId } : tile.type === CODE_TYPE ? blankCodeConfig() : {};
      const pins = nodePins({ id: "", type: tile.type, x: 0, y: 0, config }, tile, rows);
      return !!firstFit(spawnDir === "out" ? pins.inputs : pins.outputs, spawnPin as PinType, spawnDir === "out");
    }
    if (tile.exec === false && spawnDir) return false;  // a white wire can't reach a data node
    return spawnDir === "out" ? !(tile.role === "starter" || tile.type.startsWith("start.") || tile.type === "flow.input")
      : spawnDir === "in" ? !END_TYPES.has(tile.type) : true;
  }), spawnFilter), [catalog, functionTiles, spawnFilter, spawnDir, spawnPin, rows, sharedWorkflow]);

  // Typed pins: a card grows a row per pin; zoomed far out it is only its title bar.
  const pinsById = useMemo(() => new Map(graph.nodes.map((node) => [node.id, nodePins(node, byType.get(node.type), rows)])), [graph.nodes, byType, rows]);
  const pinsOf = (node: AutomationGraphNodeDto): NodePins => pinsById.get(node.id) || nodePins(node, byType.get(node.type), rows);
  const layoutOf = (node: AutomationGraphNodeDto, compact = overview): NodeLayout => nodeLayout(pinsOf(node), compact, cardExtra(node, pinsOf(node)) + (live && (live.outputs[node.id] || live.logs[node.id]) ? 144 : 0));
  const nodeSize = (node?: AutomationGraphNodeDto) => ({ width: NODE_WIDTH, height: node ? layoutOf(node).height : overview ? NODE_HEIGHT_COMPACT : NODE_HEIGHT });
  const lastOutputs = log?.node_outputs || {};
  const groups = graph.groups || [];
  const titleScale = groupTitleScale(zoom);
  const groupBoxes = groups.map((group) => ({ group, depth: groupDepth(groups, group.id), members: groupMembers(groups, group.id), bounds: groupBounds(group, graph.nodes, nodeSize, groups, GROUP_TITLE_PX * titleScale) }))
    .filter((entry) => entry.bounds !== null).sort((a, b) => a.depth - b.depth);  // inner boxes paint (and click) above outer ones
  const selectionGroupable = !!draft && !readOnly && selectedNodeIds.length >= 2 && groupNodes(graph, selectedNodeIds, "probe") !== graph;

  // The details panel: a connection on its own, else every whole group in the selection
  // (outer first), then the selected nodes in the order they were picked.
  const inspectorTabs = ((): InspectorTab[] => {
    if (!draft) return [];
    const edge = selectedEdge === null ? undefined : graph.edges[selectedEdge];
    if (edge) return [{ key: `edge:${selectedEdge}`, kind: "edge", index: selectedEdge!, edge }];
    const picked = new Set(selectedNodeIds);
    return [
      ...groupBoxes.filter(({ members }) => members.length && members.every((id) => picked.has(id))).map(({ group }): InspectorTab => ({ key: `group:${group.id}`, kind: "group", group })),
      ...selectedNodeIds.flatMap((id): InspectorTab[] => { const node = nodesById.get(id); return node ? [{ key: `node:${id}`, kind: "node", node }] : []; }),
    ];
  })();

  const groupSelection = () => {
    const id = nid();
    saveGraphChange((current) => groupNodes(current, selectedNodeIds, id));
    setInspectorKey(`group:${id}`);
  };
  const isStarterNode = (node: AutomationGraphNodeDto) => byType.get(node.type)?.role === "starter" || node.type.startsWith("start.") || node.type === "flow.input";

  /** Move a group's nodes into a new reusable workflow and run it from where the group was. */
  const makeReusable = async (groupId: string) => {
    if (!draft || readOnly) return;
    if (groupLocked(draft.graph.groups || [], groupId) || groupMembers(draft.graph.groups || [], groupId).some((id) => nodeLocked(draft.graph, id))) {
      notify("Something in this group is locked, so it can't move into its own workflow. Unlock it first.");
      return;
    }
    const group = draft.graph.groups?.find((item) => item.id === groupId);
    const plan = planGroupExtraction(draft.graph, groupId, isStarterNode);
    if (!group || !plan.ok) { setActionError(plan.ok ? "That group no longer exists." : plan.error); return; }
    const gen = loadGen.current;
    const name = /^Group( \d+)?$/.test(group.name) ? `${draft.name} · ${group.name}` : group.name;
    await saveQueue.current;
    const res = await getApi()?.save_workflow?.({
      id: "", name, description: `Made from a group in ${draft.name}.`, enabled: true,
      folder: rows.find((row) => row.id === draft.id)?.folder ?? draft.folder ?? "", graph: plan.child,
    }, draft.owner?.id || LOCAL_OWNER.id);
    const created = res?.workflow;
    if (!created) { setActionError(res?.error || "Could not make the workflow"); return; }
    if (gen !== loadGen.current) return;
    const callId = nid();
    saveGraphChange((current) => {
      const again = planGroupExtraction(current, groupId, isStarterNode);
      return again.ok ? again.parent(created.id, callId, created.name || name) : current;
    });
    setSelectedNodeIds([callId]);
    setInspectorKey(`node:${callId}`);
    setActionError("");
    await refreshList();
  };

  const saveGraphChange = (fn: (current: AutomationGraphDto) => AutomationGraphDto, label?: string) => {
    if (!draft || readOnly) return;
    const nextGraph = fn(draft.graph);
    if (nextGraph === draft.graph) return;
    const next = { ...draft, graph: nextGraph };
    setDraft(next, label);
    setTextSaveError("");
    void persist(next).catch(saveFailed);
  };

  const goToEdit = (index: number) => {
    if (readOnly) return;
    const next = history.go(index);
    if (!next) return;
    setSelectedNodeIds([]); setSelectedEdge(null); setSpawn(null);
    void persist(next).then(() => setTextSaveError("")).catch(saveFailed);
  };

  const loadVersions = async () => {
    if (!draft?.id) return;
    const gen = loadGen.current;
    setVersions([]); setHistoryStatus("Loading saved versions…");
    try {
      await saveQueue.current;
      const result = await getApi()?.list_workflow_versions?.(draft.id);
      if (gen !== loadGen.current) return;
      if (!result || result.ok === false) throw new Error("Could not load versions");
      setVersions(result.versions || []); setHistoryStatus("");
    } catch { if (gen === loadGen.current) setHistoryStatus("Could not load saved versions. Reopen History to retry."); }
  };

  const restoreVersion = async (versionId: string) => {
    const current = history.current.current;
    if (!current) return;
    const gen = loadGen.current;
    try {
      const result = await getApi()?.get_workflow_version?.(current.id, versionId);
      if (gen !== loadGen.current) return;
      if (!result?.workflow || result.ok === false) throw new Error("Version not found");
      // Keep any in-flight edits in the journal and retain the current identity and run log.
      const next = { ...history.current.current!, ...editableWorkflow(result.workflow) };
      endEdit(); setDraft(next, "Restore saved version");
      setSelectedNodeIds([]); setSelectedEdge(null);
      await persist(next); setTextSaveError(""); setHistoryStatus("");
    } catch (error) { if (gen === loadGen.current) { saveFailed(error); setHistoryStatus("Could not restore version."); } }
  };

  /** A node's settings or code changed in its details: into the draft. A data wire whose pin
   *  is gone goes too, except while code is typed (a half-typed pin name must not cut wires;
   *  they go when typing ends). */
  const changeNode = (next: AutomationGraphNodeDto, label?: string) => {
    if (nodeLocked(graph, next.id) || !draft || readOnly) return;
    const typing = label === "Edit code" && codeSession.current === next.id;
    setDraft((current) => {
      if (!current) return current;
      const g = { ...current.graph, nodes: current.graph.nodes.map((n) => (n.id === next.id ? next : n)) };
      const pins = nodePins(next, byType.get(next.type), rows);
      return { ...current, graph: cleanGroups(typing ? g : dropWires(g, wiresDropped(g, next.id, pins))) };
    }, label);
  };

  /** Edit as custom code / Revert to built-in: one undo step, saved at once. */
  const replaceNode = (next: AutomationGraphNodeDto, label: string) => {
    if (nodeLocked(graph, next.id)) { notify(lockedNote([next.id], "changed")); return; }
    endEdit();
    saveGraphChange((current) => {
      const g = { ...current, nodes: current.nodes.map((n) => (n.id === next.id ? next : n)) };
      return dropWires(g, wiresDropped(g, next.id, nodePins(next, byType.get(next.type), rows)));
    }, label);
  };

  /** Typing in a node's code is one undo step from focus to blur (the editor is left out of
   *  the focused-field steps below); then wires to pins it no longer has are disconnected,
   *  in the same step. */
  const codeTyping = (phase: "begin" | "end", nodeId: string) => {
    if (phase === "begin") { codeSession.current = nodeId; beginEdit(); return; }
    if (codeSession.current !== nodeId) return;
    codeSession.current = "";
    const current = history.current.current;
    const node = current?.graph.nodes.find((item) => item.id === nodeId);
    if (current && node && isCodeNode(node) && !readOnly) {
      const dropped = wiresDropped(current.graph, nodeId, nodePins(node, byType.get(node.type), rows));
      if (dropped.length) setDraft({ ...current, graph: dropWires(current.graph, dropped) }, "Edit code");
    }
    endEdit();
  };

  /** A failed custom code step in the run log: select it and open its code at that line. */
  const openCodeAt = (step: AutomationRunStepDto) => {
    if (!step.id || !nodesById.has(step.id)) return;
    setSelectedEdge(null);
    setSelectedNodeIds([step.id]);
    setInspectorKey(`node:${step.id}`);
    setDetailsTab("code");
    setCodeFocus((current) => ({ nodeId: step.id!, line: step.code_error?.line || 1, nonce: (current?.nonce || 0) + 1 }));
    fitView([step.id], true);
  };

  /** Each node's newest step in the shown run: its inputs, log and code error. */
  const lastSteps = useMemo(() => {
    const out: Record<string, AutomationRunStepDto> = {};
    for (const step of log?.steps || []) if (step.id) out[step.id] = step;  // a loop's later pass wins
    return out;
  }, [log]);

  const onGraphKeyDown = (event: React.KeyboardEvent) => {
    // Typing fields and the code editor keep their own keys (Ctrl+Z undoes text there, not the graph).
    if (event.target instanceof Element && event.target.closest("input, textarea, select, [contenteditable]:not([contenteditable='false']), .monaco-editor")) return;
    const key = event.key.toLowerCase();
    // The Workflows list has its own history (moves): Ctrl+Z there never undoes the canvas.
    const inListHistory = event.target instanceof Element && !!event.target.closest("[data-undo-scope]");
    if ((event.ctrlKey || event.metaKey) && !event.altKey && (key === "z" || key === "y") && inListHistory) return;
    if ((event.ctrlKey || event.metaKey) && !event.altKey && (key === "z" || key === "y") && draft) {
      event.preventDefault(); event.stopPropagation();
      goToEdit(history.index + (key === "y" || event.shiftKey ? 1 : -1));
      return;
    }
    if ((event.ctrlKey || event.metaKey) && !event.altKey && key === "g" && draft) {
      event.preventDefault();
      event.stopPropagation();
      if (event.repeat) return;
      const locked = selectedNodeIds.filter((id) => nodeLocked(graph, id));
      if (event.shiftKey && locked.length) notify(lockedNote(locked, "taken out of a group"));
      else if (event.shiftKey) saveGraphChange((current) => ungroupNodes(current, selectedNodeIds));
      else groupSelection();
    } else if ((event.key === "Delete" || event.key === "Backspace") && draft && event.target instanceof Node && boardRef.current?.contains(event.target)) {
      event.preventDefault();
      if (selectedEdge !== null) disconnect(selectedEdge);
      else if (selectedNodeIds.length) removeNodes(selectedNodeIds);
    } else if (!event.ctrlKey && !event.metaKey && !event.altKey && (key === "v" || key === "h")) {
      setTool(key === "v" ? "select" : "hand");
    } else if (!event.ctrlKey && !event.metaKey && !event.altKey && key === "f" && draft) {
      event.preventDefault();
      fitView();
    } else if (event.key === " " && event.target === boardRef.current) {
      event.preventDefault();
      if (!event.repeat) setSpaceHand(true);
    } else if (event.key === "Escape") {
      endEdit();
      setSelectedEdge(null);
      gestures.escapeSelection();
    }
  };

  const gestures = useCanvasGestures({
    boardRef, draft, graph, nodesById, byType, activeTool, snap, overview, pan, setPan, zoom, setZoom, stopGlide,
    selectedNodeIds, setSelectedNodeIds, setSelectedEdge, setInspectorKey, beginEdit, endEdit, patchGraph, notify, lockedNote, nameOf,
    pinsOf, layoutOf, nodeSize, setSpawn, openSpawn,
  });
  const { onGrid, openAddMenu } = gestures;

  const zoomTo = (value: string) => {
    if (value === "fit") { fitView(); return; }
    stopGlide();
    const next = clampZoom(value === "in" ? zoom * 1.2 : value === "out" ? zoom / 1.2 : Number(value));
    const box = boardRef.current?.getBoundingClientRect();
    if (box?.width && box.height) setPan(zoomAt(pan, zoom, next, { x: box.width / 2, y: box.height / 2 }));
    setZoom(next);
  };

  /** The part of the board no panel covers (screen px from the board's corner). */
  const visibleArea = (inspectorOpen: boolean) => {
    const box = boardRef.current;
    if (!box || box.clientWidth < 120 || box.clientHeight < 120) return null;  // hidden, or still being shown
    const board = box.getBoundingClientRect();
    const sidebar = listRef.current?.getBoundingClientRect();
    const toolbar = toolbarRef.current?.getBoundingClientRect();
    const left = listCollapsed ? 24 : Math.max(24, (sidebar?.right || board.left) - board.left + 24);
    const top = Math.max(24, (toolbar?.bottom || board.top) - board.top + 24, listCollapsed ? (sidebar?.bottom || board.top) - board.top + 24 : 0);
    let right = box.clientWidth - 24;
    let bottom = box.clientHeight - (logOpen ? logHeight + 88 : 72);
    // Layout position, not the slide-in transform: the panel may still be on its way in.
    const panel = box.parentElement?.querySelector<HTMLElement>(".aw-inspector");
    if (inspectorOpen && panel?.offsetWidth) {
      if (panel.offsetLeft > box.clientWidth / 2) right = Math.min(right, panel.offsetLeft - 24);
      else bottom = Math.min(bottom, panel.offsetTop - 24);  // narrow: it is a sheet at the bottom
    }
    return { x: left, y: top, width: Math.max(80, right - left), height: Math.max(80, bottom - top) };
  };

  /** What fitting `ids` frames at a given zoom: those nodes, plus the frame and title of any
   *  group they fill. No ids: everything. */
  const frameOf = (ids: string[], atZoom: number) => {
    const compact = atZoom < OVERVIEW_ZOOM;
    const size = (node: AutomationGraphNodeDto) => ({ width: NODE_WIDTH, height: layoutOf(node, compact).height });
    const title = GROUP_TITLE_PX * groupTitleScale(atZoom);
    const all = !ids.length;
    const rects: GraphRect[] = graph.nodes.filter((node) => all || ids.includes(node.id)).map((node) => ({ x: node.x, y: node.y, ...size(node) }));
    for (const group of groups) {
      const members = groupMembers(groups, group.id);
      if (!members.length || !(all || members.every((id) => ids.includes(id)))) continue;
      const frame = groupBounds(group, graph.nodes, size, groups, title);
      if (frame) rects.push({ x: frame.x, y: frame.y - title, width: frame.width, height: frame.height + title });
    }
    if (!rects.length) return null;
    const x = Math.min(...rects.map((rect) => rect.x));
    const y = Math.min(...rects.map((rect) => rect.y));
    return { x, y, width: Math.max(...rects.map((rect) => rect.x + rect.width)) - x, height: Math.max(...rects.map((rect) => rect.y + rect.height)) - y };
  };

  /** F, the Fit button and Zoom to fit: the selection (one node zooms in on it, a group comes
   *  with its frame), or the whole workflow when nothing is selected. */
  const fitView = (ids: string[] = selectedNodeIds, inspectorOpen = inspectorTabs.length > 0, tries = 0): void => {
    const view = visibleArea(inspectorOpen);
    // The tab may be on its way in (an agent opened it): try again once it has a size.
    if (!view) { if (tries < 20) window.requestAnimationFrame(() => fitView(ids, inspectorOpen, tries + 1)); return; }
    let camera: { x: number; y: number; zoom: number } | null = null;
    let at = zoom;
    for (let pass = 0; pass < 2; pass++) {  // thin cards and smaller titles change the frame once zoomed out
      const frame = frameOf(ids, at);
      if (!frame) return;
      camera = fitCamera(frame, view, ids.length ? 1.5 : 1);
      at = camera.zoom;
    }
    if (camera) glideTo(camera);
  };

  // An agent's change or walkthrough: select what it points at (if asked), light it up,
  // glide there and show its caption.
  useEffect(() => {
    if (!pendingShow || !draft || draft.id !== pendingShow.id) return;
    setPendingShow(null);
    const ids = (pendingShow.nodes || []).filter((id) => draft.graph.nodes.some((node) => node.id === id));
    if (pendingShow.select && ids.length) {
      const whole = groupBoxes.find(({ members }) => members.length === ids.length && members.every((id) => ids.includes(id)));
      setSelectedEdge(null);
      setSelectedNodeIds(ids);
      setInspectorKey(whole ? `group:${whole.group.id}` : `node:${ids[0]}`);
    }
    if (ids.length) {
      flash(ids);
      fitView(ids, !!pendingShow.select || inspectorTabs.length > 0);
    }
    if (pendingShow.note) notify(pendingShow.note, "note");
  }, [pendingShow, draft]);

  const { startHelp } = useEditorTours({
    draft, byType, toolbarRef, listRef, openWorkflow, fitView, openAddMenu, createNew, groups,
    setSpawn, setSpawnFilter, setPickerOpen, setLogOpen, setSelectedNodeIds, setInspectorKey, setSelectedEdge, owners,
  });

  const logCount = log?.steps?.length || (runLogHasContent(log) ? 1 : 0);
  /** The Save button: saving, failed (until those edits are saved after all), orange with
   *  unsaved edits, a check just after a save. */
  const failedSave = saveState.kind === "error" && dirty ? saveState.error : "";
  const saveLook = saveState.kind === "saving" ? "saving" : failedSave ? "error" : dirty ? "dirty" : saveState.kind === "saved" ? "saved" : "idle";
  const activeTab = inspectorTabs.find((tab) => tab.key === inspectorKey) || inspectorTabs[0];
  const codeWideOn = codeWide && detailsTab === "code" && activeTab?.kind === "node";

  return (
    <div ref={rootRef} className={`aw-root${listCollapsed ? " is-list-collapsed" : ""}${draft ? " has-workflow" : ""}${inspectorTabs.length ? " has-inspector" : ""}${resizingPanel ? " is-resizing" : ""}`} onKeyDown={onGraphKeyDown}
      style={{ "--aw-list-w": `${panelWidths.list}px`, "--aw-insp-w": `${codeWideOn ? Math.max(panelWidths.inspector, CODE_WIDE_W) : panelWidths.inspector}px`, ...Object.fromEntries(PANELS.map((name) => [`--aw-z-${name}`, String(panelZoom[name])])) } as React.CSSProperties}
      onFocusCapture={(event) => { if (event.target.matches("input:not(.aw-spawn-search), textarea") && !event.target.closest(".aw-code-editor")) beginEdit(); }}
      onBlurCapture={(event) => { if (event.target.matches("input, textarea") && !event.target.closest(".aw-code-editor")) endEdit(); }}>
      <WorkflowList listId={sectionId + "-list"} listRef={listRef} owners={owners} rows={rows} activeId={draft ? selectedId : ""}
        collapsed={listCollapsed} nowMs={nowMs} onToggleCollapsed={() => setListCollapsed((collapsed) => !collapsed)}
        onOpen={(id) => { void openWorkflow(id); const width = rootRef.current?.clientWidth || 0; if (width > 0 && width <= PHONE_EDITOR_W) setListCollapsed(true); }} onCreate={createNew}
        onImportLocal={() => void getApi()?.import_local_workflows?.().then(() => refreshList())}
        onResetChoice={(ownerId, action) => void files.resetChoice(ownerId, action)}
        emptyFolders={folderLists} onAddFolder={(ownerId, path) => void files.rememberFolder(ownerId, path)}
        onMoveWorkflow={(id, ownerId, folder) => files.moveWorkflow(id, ownerId, folder)}
        onMoveFolder={(ownerId, path, newPath) => files.moveFolder(ownerId, path, newPath)}
        onRenameWorkflow={(id, name) => void files.updateWorkflow(id, { name })}
        onSetEnabled={(id, enabled) => void files.updateWorkflow(id, { enabled })}
        onDuplicateWorkflow={(id) => void files.duplicateWorkflow(id)}
        onDeleteWorkflow={(id) => void files.deleteWorkflow(id)}
        onDeleteWorkflows={(ids) => void files.deleteWorkflows(ids)}
        onRemoveFolder={(ownerId, path) => void files.removeFolder(ownerId, path)}
        onCopyFolder={(fromId, path, toId, move, counts) => void files.copyFolder(fromId, path, toId, move, counts)}
        onSaveFolderTemplate={(ownerId, path) => { setSaveFolder({ ownerId, path }); setPickerOpen(true); }}
        featured={rows.length ? [] : featured} showNew={!draft}
        onCreateFrom={(template) => createFrom(template, { owner: (owners.owners || []).find((owner) => !owner.readOnly)?.id || LOCAL_OWNER.id, folder: "" })} />
      {draft && !listCollapsed ? <PanelResizeHandle label="Resize workflow list" className="aw-resize--list" value={panelWidths.list} min={LIST_W.min} max={LIST_W.max} edge="right"
        onResize={(list) => setPanelWidths((current) => ({ ...current, list }))} onActive={setResizingPanel} /> : null}
      <div className="aw-main">
        {draft ? <EditorToolbar toolbarRef={toolbarRef} draft={draft} setDraft={setDraft} acknowledgeDraft={acknowledgeDraft} history={history} readOnly={readOnly}
          dirty={dirty} unsavedNow={unsavedNow} saveDraft={saveDraft} saveLook={saveLook} failedSave={failedSave} persist={persist} setActionError={setActionError}
          phoneMenu={phoneMenu} setPhoneMenu={setPhoneMenu} closePhoneMenuAfterPick={closePhoneMenuAfterPick}
          goToEdit={goToEdit} versions={versions} historyStatus={historyStatus} loadVersions={loadVersions} restoreVersion={restoreVersion}
          rows={rows} owners={owners} folderLists={folderLists} refreshList={refreshList} catalog={catalog} deleteWorkflow={files.deleteWorkflow} sendTo={files.sendTo} runs={runs} /> : null}
        <div
          ref={(el) => { boardRef.current = el; targetRef("workflows.canvas", { route: "workflows", label: "Workflow canvas" })(el); }}
          tabIndex={-1}
          aria-label="Workflow canvas"
          className={`aw-board is-tool-${activeTool} is-grid-${gridStyle}${overview ? " is-overview" : ""}${gliding ? " is-gliding" : ""}`}
          style={{ "--aw-grid": `calc(var(--wf-grid-size) * ${gridScale(zoom)})`, "--aw-pan-x": `${pan.x}px`, "--aw-pan-y": `${pan.y}px` } as React.CSSProperties}
          onWheel={gestures.onBoardWheel}
          onPointerDown={gestures.onBoardPointerDown}
          onPointerDownCapture={gestures.onBoardPointerCapture}
          onPointerMove={gestures.onBoardPointerMove}
          onPointerUp={gestures.endPointer}
          onPointerCancel={gestures.endPointer}
          onContextMenu={gestures.onBoardContextMenu}
        >
          <div className="aw-world" style={{ transform: `translate(${pan.x}px, ${pan.y}px) scale(${zoom})` }}>
            <CanvasGraph boardRef={boardRef} draft={draft} graph={graph} groups={groups} groupBoxes={groupBoxes} titleScale={titleScale} nodesById={nodesById} byType={byType} faces={faces}
              pinsOf={pinsOf} layoutOf={layoutOf} overview={overview} readOnly={readOnly} runs={runs} flashIds={flashIds} openWorkflow={openWorkflow}
              selectedNodeIds={selectedNodeIds} setSelectedNodeIds={setSelectedNodeIds} selectedEdge={selectedEdge} setSelectedEdge={setSelectedEdge} setInspectorKey={setInspectorKey} gestures={gestures} />
          </div>
        </div>
        {textSaveError ? <p className="aw-text-save-error" role="alert">{textSaveError}</p> : null}
        {actionError ? <p className="aw-text-save-error" role="alert">{actionError}</p> : null}
        {draft && readOnly ? <p className="aw-readonly-note" role="note"><Icons.Lock /> {draft.owner?.reason || "Read-only here."} Duplicate it to change a Local copy.</p> : null}
        {panelBadge ? createPortal(<div className="aw-panel-zoom" aria-live="polite" style={{ left: panelBadge.left, top: panelBadge.top }}>{Math.round(panelBadge.value * 100)}%</div>, document.body) : null}
        {notice ? <p key={notice.id} className={`aw-toast aw-toast--${notice.kind}`} role="status">{notice.kind === "note" ? <Icons.Sparkles /> : <Icons.Lock />} {notice.text}</p> : null}
        <button type="button" className="aw-canvas-fab" aria-label="Canvas tools" title="Canvas tools" aria-expanded={phoneMenu === "canvas"}
          onClick={() => setPhoneMenu((open) => (open === "canvas" ? "" : "canvas"))}>
          {phoneMenu === "canvas" ? <Icons.Close /> : <Icons.Grid />}
        </button>
        <div className={`aw-canvas-controls${phoneMenu === "canvas" ? " is-open" : ""}`} role="toolbar" aria-label="Canvas" data-aw-zoom="controls" onClick={closePhoneMenuAfterPick}>
          <button type="button" ref={targetRef("workflows.tool.select", { route: "workflows", label: "Select tool" })} className="aw-tool" aria-label="Select tool" aria-pressed={activeTool === "select"} title="Select (V): drag on empty canvas to select a box of nodes" onClick={() => setTool("select")}><Icons.Cursor /></button>
          <button type="button" ref={targetRef("workflows.tool.hand", { route: "workflows", label: "Hand tool" })} className="aw-tool" aria-label="Hand tool" aria-pressed={activeTool === "hand"} title="Hand (H, or hold Space): drag the canvas to move around" onClick={() => setTool("hand")}><Icons.Hand /></button>
          <span className="aw-controls-sep" aria-hidden="true" />
          <button type="button" ref={targetRef("workflows.log", { route: "workflows", label: "Run log" })} className={`aw-log-toggle${logOpen ? " is-open" : ""}`} title={logOpen ? "Hide run log" : "Run log"} aria-label="Run log" aria-expanded={logOpen} onClick={() => setLogOpen((v) => !v)}>
            <Icons.Sliders />
            {busy || runningNode ? <span className="aw-log-badge is-live" aria-label="Running"><Icons.Spinner /></span> : logCount ? <span className="aw-log-badge">{logCount}</span> : null}
          </button>
          <button type="button" ref={targetRef("workflows.add", { route: "workflows", label: "Add nodes" })} title="Add nodes (or right-click the canvas)" aria-label="Add nodes" onClick={(event) => openAddMenu(event.currentTarget)} disabled={!draft}><Icons.Plus /></button>
          <span className="aw-controls-sep" aria-hidden="true" />
          <button type="button" ref={targetRef("workflows.fit", { route: "workflows", label: "Fit view" })} title={selectedNodeIds.length === 1 ? "Zoom to the selected node (F)" : selectedNodeIds.length ? "Fit the selection (F)" : "Fit the whole workflow (F)"} aria-label="Fit view" onClick={() => fitView()} disabled={!draft}><Icons.FitView /></button>
          <CanvasMenu label="Zoom" title="Zoom, grid and snapping" className="aw-zoom" buttonRef={targetRef("workflows.zoom", { route: "workflows", label: "Zoom and grid" })}
            trigger={<span className="aw-zoom-label">{Math.round(zoom * 100)}%</span>}
            onPick={(value) => { if (value === "snap") setSnap((on) => !on); else if (value.startsWith("grid:")) setGridStyle(value.slice(5) as GridStyle); else zoomTo(value); }}
            items={[
              { value: "in", label: "Zoom in" },
              { value: "out", label: "Zoom out" },
              { value: "fit", label: "Zoom to fit", hint: "F" },
              ...ZOOM_STEPS.map((step, index) => ({ value: String(step), label: `${step * 100}%`, checked: Math.abs(zoom - step) < 0.005, separatorBefore: index === 0 })),
              ...GRID_STYLES.map((item, index) => ({ value: `grid:${item.value}`, label: item.label, checked: item.value === gridStyle, separatorBefore: index === 0, heading: index === 0 ? "Grid" : undefined })),
              { value: "snap", label: "Snap to grid", toggle: true, checked: snap },
            ]} />
          <WorkflowOutline graph={graph} byType={byType} faces={faces} selectedIds={selectedNodeIds} buttonRef={targetRef("workflows.outline", { route: "workflows", label: "Outline" })}
            onPick={(ids, key) => { setSelectedEdge(null); setSelectedNodeIds(ids); setInspectorKey(key); fitView(ids, true); }} />
          <CanvasMenu label="Help" title="Tours: learn Workflows, build your first one, or walk through this workflow" className="aw-help"
            buttonRef={targetRef("workflows.help", { route: "workflows", label: "Help and tours" })}
            trigger={<Icons.Help />}
            onPick={(value) => void startHelp(value)}
            items={[
              { value: WORKFLOWS_INTRO_TOUR_ID, label: "Tour of Workflows" },
              { value: WORKFLOWS_FIRST_BUILD_TOUR_ID, label: "Build your first workflow" },
              { value: WORKFLOWS_EDITOR_TOUR_ID, label: "Editor basics" },
              ...(draft?.graph.nodes.length ? [{ value: "this", label: "Tour this workflow", separatorBefore: true }] : []),
            ]} />
        </div>
        {draft ? <WorkflowInspector
          tabs={inspectorTabs}
          activeKey={inspectorKey}
          graph={graph}
          byType={byType}
          faces={faces}
          readOnly={readOnly}
          workflows={rows}
          currentId={draft.id}
          onActivate={setInspectorKey}
          onClose={() => { setSelectedNodeIds([]); setSelectedEdge(null); }}
          onOpenWorkflow={(id) => void openWorkflow(id)}
          onNodeChange={changeNode}
          onNodeReplace={replaceNode}
          onCodeSession={codeTyping}
          shared={sharedWorkflow}
          detailsTab={detailsTab}
          onDetailsTab={pickDetailsTab}
          codeWide={codeWide}
          onCodeWide={setCodeWide}
          codeFocus={codeFocus}
          savedAt={draft.updated}
          lastSteps={lastSteps}
          pinsOf={pinsOf}
          nodeOutputs={lastOutputs}
          liveNodes={liveNodes}
          onRunNode={readOnly ? undefined : (id) => void runNode(id)}
          runningNode={runningNode}
          onNodeText={updateNodeText}
          onNodeColor={setNodeColor}
          onNodeIcon={setNodeIcon}
          onDeleteNodes={(ids) => void confirmDelete(ids.length === 1 ? `Delete “${nameOf(ids[0])}”?` : `Delete ${ids.filter((id) => !nodeLocked(graph, id)).length} nodes?`, "Delete", () => removeNodes(ids))}
          onTakeOut={(id) => nodeLocked(graph, id) ? notify(lockedNote([id], "taken out of a group")) : saveGraphChange((current) => ungroupNodes(current, [id]))}
          onLock={setLocked}
          onSelectNodes={(ids) => { setSelectedEdge(null); setSelectedNodeIds(ids); setInspectorKey(ids.length === 1 ? `node:${ids[0]}` : ""); }}
          onGroupChange={(id, patch) => !groupLocked(groups, id) && saveGraphChange((current) => ({ ...current, groups: current.groups?.map((item) => {
            if (item.id !== id) return item;
            const { color, icon, ...rest } = { ...item, ...patch };
            return { ...rest, ...(color ? { color } : {}), ...(icon ? { icon } : {}) };
          }) }))}
          onUngroup={(id) => groupLocked(groups, id) ? notify("This group is locked. Unlock it to ungroup it.") : saveGraphChange((current) => removeGroup(current, id))}
          onMakeReusable={(id) => void makeReusable(id)}
          onDeleteGroup={(id) => {
            const members = groupMembers(graph.groups || [], id);
            const name = graph.groups?.find((group) => group.id === id)?.name || "this group";
            void confirmDelete(`Delete ${name} and its ${members.length} node${members.length === 1 ? "" : "s"}?`, "Delete", () => removeNodes(members));
          }}
          onEdgeRoute={(index, kind) => lockedEdge(graph.edges[index]) ? notify(lockedNote([lockedEdge(graph.edges[index])!], "rewired")) : patchGraph((g) => ({ ...g, edges: g.edges.map((edge, i) => (i === index ? { ...edge, kind } : edge)) }))}
          onDisconnect={(index) => void confirmDelete("Remove this connection?", "Remove", () => disconnect(index))}
          onGroupSelection={selectionGroupable ? groupSelection : undefined}
        /> : null}
        {draft && inspectorTabs.length && !codeWideOn ? <PanelResizeHandle label="Resize details panel" className="aw-resize--inspector" value={panelWidths.inspector} min={INSPECTOR_W.min} max={INSPECTOR_W.max} edge="left"
          onResize={(inspector) => setPanelWidths((current) => ({ ...current, inspector }))} onActive={setResizingPanel} /> : null}
        <RunLogDock boardRef={boardRef} name={draft?.name} logHeight={logHeight} setLogHeight={setLogHeight} openCodeAt={openCodeAt} runs={runs} />
      </div>
      {spawn ? <SpawnMenu spawn={spawn} setSpawn={setSpawn} spawnFilter={spawnFilter} setSpawnFilter={setSpawnFilter} spawnGroups={spawnGroups}
        groupsCollapsed={groupsCollapsed} setGroupsCollapsed={setGroupsCollapsed} catalog={catalog} catalogState={catalogState} loadCatalog={loadCatalog} addNodeAt={addNodeAt} /> : null}
      <AutomationTemplatePicker
        open={pickerOpen}
        onClose={() => { setPickerOpen(false); setSaveFolder(null); }}
        onSelect={(t) => createFrom(t)}
        currentGraph={draft?.graph || null}
        ownerLabel={ownerName((owners.owners || []).find((owner) => owner.id === pickerOwner) || LOCAL_OWNER)}
        owners={owners.owners || [LOCAL_OWNER]}
        ownerId={pickerOwner}
        onOwnerChange={(id) => { setPickerOwner(id); setPickerFolder(""); }}
        folders={folderLists}
        folder={pickerFolder}
        onFolderChange={setPickerFolder}
        saveFolder={saveFolder}
      />
      <UnsavedWorkflowPrompt />
    </div>
  );
}
