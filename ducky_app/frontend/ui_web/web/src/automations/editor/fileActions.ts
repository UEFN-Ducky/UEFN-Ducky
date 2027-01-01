import type { Dispatch, RefObject, SetStateAction } from "react";
import type { AutomationDto, AutomationSummaryDto, WorkflowOwnersDto } from "../../types/panel";
import type { useConfirmModal } from "../../contexts/ConfirmModalContext";
import { getApi } from "../../hooks/usePanelApi";
import { resetConfirm } from "../../plugin-ui/scopeBarText";
import type { WorkflowHistory } from "../useWorkflowHistory";
import { folderName, isInside, movedPath, normalizeFolder, parentFolder } from "../workflowFolders";
import { LOCAL_OWNER, ownerName } from "../WorkflowList";
import { writeView } from "./savedView";

/** What the list and the top bar do to whole workflows and folders: file, rename, copy, move, delete.
 *  Made again on each render, so every action sees the newest list and draft. */
export function fileActions({ rows, owners, draft, setDraft, acknowledgeDraft, saveQueue, loadGen, persist, refreshList, queueSharedSync, setEmptyFolders, setActionError, setSelectedId, confirm, loadOne, confirmLeave }: {
  rows: AutomationSummaryDto[];
  owners: WorkflowOwnersDto;
  draft: AutomationDto | null;
  setDraft: WorkflowHistory["setDraft"];
  acknowledgeDraft: WorkflowHistory["replace"];
  saveQueue: RefObject<Promise<unknown>>;
  loadGen: RefObject<number>;
  persist: (next: AutomationDto, owner?: string) => Promise<AutomationDto>;
  refreshList: () => Promise<void>;
  queueSharedSync: () => void;
  setEmptyFolders: Dispatch<SetStateAction<Record<string, string[]>>>;
  setActionError: (error: string) => void;
  setSelectedId: (id: string) => void;
  confirm: ReturnType<typeof useConfirmModal>["confirm"];
  loadOne: (id: string) => Promise<void>;
  confirmLeave: () => Promise<boolean>;
}) {
  /** Show a folder now; the host has it (or is making it) for the next refresh. */
  const showFolder = (ownerId: string, path: string) => {
    const clean = normalizeFolder(path);
    if (clean) setEmptyFolders((current) => (current[ownerId] || []).includes(clean) ? current : { ...current, [ownerId]: [...(current[ownerId] || []), clean] });
  };

  /** New folder: kept by the host, so it stays empty and a space's reaches every member. */
  const rememberFolder = async (ownerId: string, path: string) => {
    showFolder(ownerId, path);
    const res = await getApi()?.add_workflow_folder?.(ownerId, normalizeFolder(path));
    if (res?.ok === false) {
      setActionError(res.error || "Could not make folder");
      setEmptyFolders((current) => ({ ...current, [ownerId]: (current[ownerId] || []).filter((item) => item !== normalizeFolder(path)) }));
      return;
    }
    if (ownerId !== LOCAL_OWNER.id) queueSharedSync();
    if (res) await refreshList();
  };

  /** Drag in the list (or Move to folder): file one workflow. Its old folder stays put. */
  const moveWorkflow = async (id: string, ownerId: string, folder: string) => {
    const from = rows.find((row) => row.id === id)?.folder || "";
    await saveQueue.current;
    const res = await getApi()?.set_workflow_folder?.(id, folder);
    if (!res?.workflow) { setActionError(res?.error || "Could not move workflow"); return; }
    if (ownerId !== LOCAL_OWNER.id) queueSharedSync();
    setActionError("");
    showFolder(ownerId, from);  // the folder it left stays
    acknowledgeDraft((current) => current && current.id === id ? { ...current, folder: res.workflow?.folder ?? folder } : current);
    await refreshList();
  };

  /** Rename, move or remove (move into its parent) a folder with everything in it. */
  const moveFolder = async (ownerId: string, path: string, newPath: string) => {
    await saveQueue.current;
    const res = await getApi()?.move_workflow_folder?.(ownerId, path, newPath);
    if (!res || res.ok === false) { setActionError(res?.error || "Could not move folder"); return; }
    if (ownerId !== LOCAL_OWNER.id) queueSharedSync();
    setActionError("");
    setEmptyFolders((current) => ({ ...current, [ownerId]: [...new Set((current[ownerId] || []).map((item) => movedPath(item, path, newPath) ?? item).filter(Boolean))] }));
    acknowledgeDraft((current) => {
      if (!current || (current.owner?.id || LOCAL_OWNER.id) !== ownerId) return current;
      const moved = movedPath(current.folder || "", path, newPath);
      return moved === null ? current : { ...current, folder: moved };
    });
    await refreshList();
  };

  // Right-click actions in the list. The open workflow goes through the draft so the
  // canvas, undo and saves stay in step; any other one is loaded and saved as it is.
  const workflowDoc = async (id: string): Promise<AutomationDto | undefined> => draft?.id === id ? draft : (await getApi()?.get_workflow?.(id))?.workflow;

  /** Save a workflow that isn't the open one. It is never refiled from here. */
  const saveOther = async (doc: AutomationDto) => {
    const { folder: _folder, ...body } = doc;
    await saveQueue.current;
    const res = await getApi()?.save_workflow?.(body, doc.owner?.id || undefined);
    if (!res?.workflow) { setActionError(res?.error || "Could not save workflow"); return; }
    if (res.workflow.owner?.kind === "shared") queueSharedSync();
    setActionError("");
    await refreshList();
  };

  const updateWorkflow = async (id: string, patch: Partial<Pick<AutomationDto, "name" | "enabled">>) => {
    if (draft?.id === id) {
      const next = { ...draft, ...patch };
      setDraft(next);
      await persist(next).catch((error: Error) => setActionError(error.message));
      return;
    }
    const doc = await workflowDoc(id);
    if (doc) await saveOther({ ...doc, ...patch });
  };

  /** A copy beside it (same owner and folder); a read-only shared one is copied to Local. */
  const duplicateWorkflow = async (id: string) => {
    const doc = await workflowDoc(id);
    if (!doc) return;
    const shared = !doc.owner?.readOnly;
    await saveQueue.current;
    const res = await getApi()?.save_workflow?.({
      ...doc, id: "", name: `${doc.name || "Untitled"} copy`, owner: undefined,
      folder: shared ? rows.find((row) => row.id === id)?.folder ?? doc.folder ?? "" : "",
    }, shared ? doc.owner?.id || LOCAL_OWNER.id : LOCAL_OWNER.id);
    if (!res?.workflow) { setActionError(res?.error || "Could not duplicate workflow"); return; }
    if (res.workflow.owner?.kind === "shared") queueSharedSync();
    setActionError("");
    await refreshList();
  };

  /** Deleting always asks first, in the app's own dialog; several picked ones ask once.
   *  A shared workflow goes for everyone in its space, and the dialog says so. */
  const deleteWorkflows = async (ids: string[]) => {
    if (!ids.length) return;
    const owner = (id: string) => draft?.id === id ? draft.owner : rows.find((item) => item.id === id)?.owner;
    const name = (id: string) => (draft?.id === id ? draft.name : rows.find((item) => item.id === id)?.name) || "this workflow";
    const spaces = [...new Set(ids.map(owner).filter((item) => item?.kind === "shared").map((item) => item!.label))];
    const listed = ids.slice(0, 5).map((id) => `“${name(id)}”`).join(", ") + (ids.length > 5 ? ` and ${ids.length - 5} more` : "");
    const ok = await confirm(ids.length === 1 && spaces.length
      ? { title: `Delete for everyone in ${spaces[0]}?`, message: `Every member loses “${name(ids[0])}”. You can't undo this.`, confirmLabel: "Delete", danger: true }
      : ids.length === 1
        ? { title: `Delete “${name(ids[0])}”?`, message: "You can't undo this.", confirmLabel: "Delete", danger: true }
        : { title: `Delete ${ids.length} workflows?`, message: `${listed}. ${spaces.length ? `Members of ${spaces.join(", ")} lose theirs too. ` : ""}You can't undo this.`, confirmLabel: `Delete ${ids.length}`, danger: true });
    if (ok !== true) return;
    for (const id of ids) {
      const open = draft?.id === id;
      const gen = open ? ++loadGen.current : loadGen.current;
      const res = await getApi()?.delete_workflow?.(id);
      if (res?.ok === false) { setActionError(res.error || "Could not delete workflow"); continue; }
      if (open && gen === loadGen.current) { setDraft(null); setSelectedId(""); writeView({ open: "" }); }
    }
    if (spaces.length) queueSharedSync();
    await refreshList();
  };
  const deleteWorkflow = (id: string) => deleteWorkflows([id]);

  /** A space whose data was reset on the server: Upload my copy or Clear my copy. Either
   *  one is for this PC's whole copy of the space (plugins' data too), which the dialog names. */
  const resetChoice = async (ownerId: string, action: "upload" | "clear") => {
    const owner = (owners.owners || []).find((item) => item.id === ownerId);
    if (!owner) return;
    const ask = resetConfirm(action, owner.label, owner.resetContents ?? []);
    const ok = await confirm(action === "upload"
      ? { ...ask, confirmLabel: "Upload my copy" }
      : { ...ask, confirmLabel: "Yes, clear it", danger: true });
    if (ok !== true) return;
    const res = await getApi()?.space_reset_settle?.(ownerId, action);
    if (!res || res.ok === false) { setActionError(res?.error || "That didn't work. Try again."); return; }
    setActionError("");
    if (action === "clear" && draft?.owner?.id === ownerId) {
      // The open workflow was this PC's copy: it went with it.
      ++loadGen.current;
      setDraft(null); setSelectedId(""); writeView({ open: "" });
    }
    await refreshList();
  };

  /** Copy or move a whole folder tree to another owner: asks first, saying what goes. */
  const copyFolder = async (fromId: string, path: string, toId: string, move: boolean, counts: { workflows: number; folders: number }) => {
    const all = owners.owners || [LOCAL_OWNER];
    const from = all.find((owner) => owner.id === fromId) || LOCAL_OWNER;
    const to = all.find((owner) => owner.id === toId) || LOCAL_OWNER;
    const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
    const what = [plural(counts.workflows, "workflow"), ...(counts.folders ? [plural(counts.folders, "folder")] : [])].join(" and ");
    const lines = [
      `${what} go${counts.workflows + counts.folders === 1 ? "es" : ""} along, nested as they are. Run workflow steps between them keep working.`,
      ...(to.kind === "shared" ? [`Every member of ${to.label} gets ${move ? "them" : "the copy"}.`] : []),
      ...(move && from.kind === "shared" ? [`Members of ${from.label} lose them.`] : []),
    ];
    const ok = await confirm({ title: `${move ? "Move" : "Copy"} “${folderName(path)}” to ${ownerName(to)}?`, message: lines.join(" "), confirmLabel: move ? "Move" : "Copy" });
    if (ok !== true) return;
    await saveQueue.current;
    const res = await getApi()?.copy_workflow_folder?.(fromId, path, toId, "", move);
    if (!res || res.ok === false) { setActionError(res?.error || `Could not ${move ? "move" : "copy"} folder`); return; }
    if (from.kind === "shared" || to.kind === "shared") queueSharedSync();
    const outside = res.outside?.length || 0;
    setActionError(outside && to.kind === "shared"
      ? `${plural(outside, "Run workflow step")} in “${folderName(path)}” call${outside === 1 ? "s" : ""} workflows outside it, which members of ${to.label} may not have.`
      : "");
    if (move) {
      setEmptyFolders((current) => ({ ...current, [fromId]: (current[fromId] || []).filter((item) => !isInside(item, path)) }));
      // Same ids after a move: the open workflow now belongs to its new owner.
      if (draft?.id && res.workflows?.some((row) => row.id === draft.id)) await loadOne(draft.id);
    }
    await refreshList();
  };

  /** Remove a folder: asks, then its workflows move up a level. */
  const removeFolder = async (ownerId: string, path: string) => {
    const ok = await confirm({ title: `Remove folder “${folderName(path)}”?`, message: "Its workflows move up a level. Nothing is deleted.", confirmLabel: "Remove" });
    if (ok === true) await moveFolder(ownerId, path, parentFolder(path));
  };

  /** Copy (new id) or move a workflow to Local or a shared space. */
  const sendTo = async (value: string) => {
    if (!draft?.id) return;
    const [action, target] = [value.slice(0, 4), value.slice(5)];
    if (action === "fold") { await moveWorkflow(draft.id, draft.owner?.id || LOCAL_OWNER.id, target); return; }
    const from = draft.owner || LOCAL_OWNER;
    const to = owners.owners?.find((owner) => owner.id === target) || LOCAL_OWNER;
    if (action === "move" && from.kind === "shared") {
      const ok = await confirm({ title: `Move out of ${from.label}?`, message: `Members of ${from.label} will lose this workflow. It moves to ${ownerName(to)}.`, confirmLabel: "Move" });
      if (ok !== true) return;
    }
    // The copy is made from the saved workflow and opens in its place.
    if (!(await confirmLeave())) return;
    await saveQueue.current;
    const res = await getApi()?.copy_workflow?.(draft.id, target, action === "move");
    if (!res?.workflow) { setActionError(res?.error || "Could not copy workflow"); return; }
    setActionError("");
    await refreshList();
    await loadOne(res.workflow.id);
  };

  return { showFolder, rememberFolder, moveWorkflow, moveFolder, updateWorkflow, duplicateWorkflow, deleteWorkflows, deleteWorkflow, resetChoice, copyFolder, removeFolder, sendTo };
}
