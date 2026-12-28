import type { EditorDropZone, EditorTab } from "../types/panel";
import { lowerDragShield, raiseDragShield } from "./dragShield";
import {
  connectTabDragChannel,
  endRemoteTabDrag,
  onTabMoved,
  remoteDragTab,
  sendTabDragEnd,
  sendTabDragStart,
  sendTabMoved,
} from "./tabDragChannel";

/** Custom MIME so tab drags never paste tab ids into editors as plain text. */
export const EDITOR_TAB_DRAG_MIME = "application/x-ducky-editor-tab";
export const EDITOR_TAB_GROUP_DRAG_MIME = "application/x-ducky-editor-tab-group";
/** Settings → Plans nest drag — must not arm editor tab split overlays. */
export const PLAN_NEST_DRAG_MIME = "application/x-ducky-plan-nest";
/** Workflow list refiling. Must not look like a tab/window drag (text/plain alone does). */
export const WORKFLOW_LIST_DRAG_MIME = "application/x-ducky-workflow-list";
/** text/plain JSON marker — the ONLY payload WebView2 reliably carries BETWEEN windows. */
const CROSS_WINDOW_KEY = "duckyTab";

function dndLog(event: string, detail?: unknown): void {
  if (!import.meta.env.DEV) return;
  console.info(`[tab-dnd] ${event}`, detail ?? "");
}

type DragSession = {
  tabId: string;
  groupId: string;
  dropped: boolean;
  lastScreenX: number;
  lastScreenY: number;
  lastClientX: number;
  lastClientY: number;
};

/** WebView2 often omits custom MIME types from dataTransfer.types during dragover. */
let dragSession: DragSession | null = null;
/** Set on workflow dragstart. types are unreliable until drop, so the flag is the signal. */
let workflowListDrag = false;

function clearWorkflowListDrag(): void {
  workflowListDrag = false;
  lowerDragShield("tree");
  if (typeof window === "undefined") return;
  window.removeEventListener("dragend", clearWorkflowListDrag, true);
  window.removeEventListener("drop", clearWorkflowListDrag, true);
}

export function beginWorkflowListDrag(): void {
  workflowListDrag = true;
  raiseDragShield("tree");
  if (typeof window === "undefined") return;
  window.addEventListener("dragend", clearWorkflowListDrag, true);
  window.addEventListener("drop", clearWorkflowListDrag, true);
}

export function endWorkflowListDrag(): void {
  clearWorkflowListDrag();
}

/** Any sidebar tree drag (Duckies, Content, Workflows): never a tab or window drag. */
export const TREE_DRAG_MIME = WORKFLOW_LIST_DRAG_MIME;
export const beginTreeDrag = beginWorkflowListDrag;
export const endTreeDrag = endWorkflowListDrag;

export function beginEditorTabDrag(tabId: string, groupId: string): void {
  dragSession = {
    tabId,
    groupId,
    dropped: false,
    lastScreenX: 0,
    lastScreenY: 0,
    lastClientX: 0,
    lastClientY: 0,
  };
  raiseDragShield("tab");
}

export function endEditorTabDrag(): void {
  dragSession = null;
  lowerDragShield("tab");
  sendTabDragEnd();
}

// Another window took the dragged tab: its `dragend` (if one still comes) has nothing to hand over.
onTabMoved((tabId) => {
  if (dragSession?.tabId !== tabId) return;
  dragSession.dropped = true;
  lowerDragShield("tab");
  sendTabDragEnd();
});

export function markEditorTabDropped(): void {
  if (dragSession) dragSession.dropped = true;
}

export function wasEditorTabDropped(): boolean {
  return dragSession?.dropped ?? false;
}

export function trackEditorTabDragPointer(e: { screenX: number; screenY: number; clientX: number; clientY: number }): void {
  if (!dragSession) return;
  // WebView2 reports dragend at 0,0 whenever the drop landed outside this window.
  // Recording that erases where the tab was actually let go, which is the one thing
  // the tear-off needs — keep the last real position instead.
  if (!e.screenX && !e.screenY && !e.clientX && !e.clientY) return;
  dragSession.lastScreenX = e.screenX;
  dragSession.lastScreenY = e.screenY;
  dragSession.lastClientX = e.clientX;
  dragSession.lastClientY = e.clientY;
}

export function setEditorTabDragData(dataTransfer: DataTransfer, tab: EditorTab, groupId: string): void {
  beginEditorTabDrag(tab.id, groupId);
  dataTransfer.clearData();
  dataTransfer.setData(EDITOR_TAB_DRAG_MIME, tab.id);
  dataTransfer.setData(EDITOR_TAB_GROUP_DRAG_MIME, groupId);
  // Full tab as text/plain: custom MIMEs do NOT survive WebView2 window boundaries,
  // so cross-window drops reconstruct the tab from this instead.
  dataTransfer.setData("text/plain", JSON.stringify({ [CROSS_WINDOW_KEY]: tab }));
  dataTransfer.effectAllowed = "copyMove";
  sendTabDragStart(tab);
  dndLog("dragstart", { tabId: tab.id, groupId });
}

/** Where a tab from another window was let go: a square of a group, or beside a tab of its row. */
export type ExternalDropPlace = {
  groupId: string;
  zone?: EditorDropZone;
  beside?: { tabId: string; before: boolean };
};
type ExternalDropHandler = (tab: EditorTab, place?: ExternalDropPlace) => void;

let externalDropHandler: ExternalDropHandler | null = null;

/** Each window registers ONE handler that opens a tab dropped from another window. */
export function setExternalTabDropHandler(fn: ExternalDropHandler): () => void {
  connectTabDragChannel();
  externalDropHandler = fn;
  return () => {
    if (externalDropHandler === fn) externalDropHandler = null;
  };
}

type DropEditor = {
  openTab: (tab: EditorTab, options?: { activate?: boolean }) => void;
  openTabInZone: (tab: EditorTab, groupId: string, zone: EditorDropZone) => void;
  reorderTabsInGroup: (groupId: string, draggedId: string, targetId: string, insertBefore: boolean) => void;
};

/** Open a tab from another window where it was let go. */
export function openDroppedTab(editor: DropEditor, tab: EditorTab, place?: ExternalDropPlace): void {
  if (!place) {
    editor.openTab(tab, { activate: true });
    return;
  }
  editor.openTabInZone(tab, place.groupId, place.zone ?? "center");
  if (place.beside) editor.reorderTabsInGroup(place.groupId, tab.id, place.beside.tabId, place.beside.before);
}

/** How a focus window gives a tab away. `move` with the point it was let go at asks the launcher
 * where that is; without one the tab gets a window of its own. */
export type TabHandOver = {
  move: (tab: EditorTab, at?: { screenX: number; screenY: number }) => void;
  /** The window holds one tab: a window of its own is what it has. */
  alone: () => boolean;
};

let tabHandOver: TabHandOver | null = null;

export function setTabHandOver(next: TabHandOver): () => void {
  tabHandOver = next;
  return () => {
    if (tabHandOver === next) tabHandOver = null;
  };
}

export function getTabHandOver(): TabHandOver | null {
  return tabHandOver;
}

/** True when the drop came from ANOTHER window and was handled: the tab opened here, at `place`,
 * and the word `moved` closes the source window's copy (the tab-registry claim, if it is missed). */
export function handleExternalTabDrop(e: { dataTransfer: DataTransfer }, place?: ExternalDropPlace): boolean {
  const remote = remoteDragTab();
  // Local drag: the normal in-window path handles it. A drag another window announced proves
  // that a session still here lost its end.
  if (dragSession && !remote) return false;
  let tab: EditorTab | null = null;
  try {
    tab = JSON.parse(e.dataTransfer.getData("text/plain") || "{}")[CROSS_WINDOW_KEY] ?? null;
  } catch {
    tab = null;
  }
  tab ??= remote;
  if (!tab || typeof tab.id !== "string" || !tab.id) {
    dndLog("drop ignored — no cross-window tab payload", {
      types: Array.from(e.dataTransfer.types),
    });
    return false;
  }
  dndLog("cross-window drop", { tabId: tab.id, handler: !!externalDropHandler });
  endRemoteTabDrag();
  if (externalDropHandler) {
    externalDropHandler(tab, place);
    sendTabMoved(tab.id);
  }
  return true;
}

export function getEditorTabDragData(dataTransfer: DataTransfer): string {
  const fromTransfer = dataTransfer.getData(EDITOR_TAB_DRAG_MIME);
  if (fromTransfer) return fromTransfer;
  return dragSession?.tabId ?? "";
}

export function getEditorTabGroupDragData(dataTransfer: DataTransfer): string {
  const fromTransfer = dataTransfer.getData(EDITOR_TAB_GROUP_DRAG_MIME);
  if (fromTransfer) return fromTransfer;
  return dragSession?.groupId ?? "";
}

export function isEditorTabDrag(e?: { dataTransfer?: DataTransfer }): boolean {
  if (workflowListDrag) return false;
  if (dragSession || remoteDragTab()) return true;
  if (!e?.dataTransfer) return false;
  const types = Array.from(e.dataTransfer.types);
  // Plan nest (and similar) also set text/plain — never treat those as tab splits.
  if (types.includes(PLAN_NEST_DRAG_MIME) || types.includes(WORKFLOW_LIST_DRAG_MIME)) return false;
  if (types.includes(EDITOR_TAB_DRAG_MIME)) return true;
  // Cross-window tab drags surface only text/plain in WebView2.
  if (!types.includes("text/plain")) return false;
  try {
    const raw = e.dataTransfer.getData("text/plain");
    // During dragover, getData is often ""; allow text/plain-only for cross-window.
    if (!raw) return true;
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    return Boolean(parsed && typeof parsed === "object" && CROSS_WINDOW_KEY in parsed);
  } catch {
    return false;
  }
}

export function getLastDragScreenPoint(): { screenX: number; screenY: number } | null {
  if (!dragSession) return null;
  const { lastScreenX, lastScreenY, lastClientX, lastClientY } = dragSession;
  if (lastScreenX !== 0 || lastScreenY !== 0) {
    return { screenX: lastScreenX, screenY: lastScreenY };
  }
  if (lastClientX < 0 || lastClientY < 0 || lastClientX > window.innerWidth || lastClientY > window.innerHeight) {
    return {
      screenX: window.screenX + lastClientX,
      screenY: window.screenY + lastClientY,
    };
  }
  return null;
}

