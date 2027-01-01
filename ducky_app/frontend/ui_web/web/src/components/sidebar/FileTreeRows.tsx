import { createContext, memo, useContext, useMemo, type Dispatch, type RefObject, type SetStateAction } from "react";
import type { EditorTabHoverCardPlacement } from "../../hooks/useEditorTabHoverCard";
import { useLongPressSelect } from "../../hooks/useLongPressSelect";
import { pluginContributesSettingsTab, usePluginContributions } from "../../hooks/usePluginContributions";
import { usePluginUiPrefs } from "../../hooks/usePluginUiPrefs";
import { Icons } from "../../icons/Icons";
import { openVerseTranslatedTab } from "../../navigation/openVerseTranslatedTab";
import { canVisualTranslateFile } from "../../navigation/tabTranslatePrefs";
import type { ProjectFileEntry } from "../../types/panel";
import { fileDragId, parentDirPath } from "../../utils/fileTreeDrag";
import { entryNameMatches, shouldShowFileEntry } from "../../utils/fileTreeFilter";
import {
  contextMenuSeparator,
  fileTreeClipboardItems,
  fileTreeCreateItems,
  fileTreeRevealItems,
  showHiddenProjectFilesItem,
} from "../../utils/sidebarContextMenuItems";
import { FileTypeIcon } from "../../verse-editor/components/FileTypeIcon";
import { contentRootPath, isPanelReadOnlyFile, isSystemWorkspaceRootName, isVerseFile, isWritableContentPath, registryKey, WORKSPACE_ROOTS_PATH } from "../../verse-editor/utils/isVerseFile";
import { isEnglishLang } from "../../views/settings/translationLanguages";
import { ContextMenu, useContextMenuState } from "../ContextMenu";
import { FileTabHoverCard } from "../editor/FileTabHoverCard";
import type { DirCache, EditTarget, SelectMods } from "./fileTreeEntries";
import { SidebarTreeChildren } from "./SidebarTreeChildren";
import { SidebarTreeRow } from "./SidebarTreeRow";
import { FileRenameInput } from "./sidebarTreeShared";

/** Sidebar hover cards open away from the rail (right dock → left of the row). */
export const FileTreeHoverPlacementContext = createContext<EditorTabHoverCardPlacement>("right");

/** Touch selection mode (started by a long-press): a plain tap toggles a row. */
export const FileTouchSelectContext = createContext<{ touchSelecting: boolean; start: () => void }>({
  touchSelecting: false,
  start: () => {},
});

export const FileRow = memo(function FileRow({
  entry,
  loading,
  isActive,
  isFocused,
  isEditing,
  editing,
  setEditing,
  editInputRef,
  draggable,
  onToggle,
  onOpen,
  onOpenPermanent,
  onSelectOnly,
  onModSelect,
  onCopy,
  onCut,
  onPasteInto,
  clipboardHasItems,
  onSelectParent,
  onFocus,
  onRename,
  onDelete,
  deleteLabel = "Delete",
  onCommitRename,
  onCancelRename,
  onPrepareContext,
  onCreateFolder,
  onNewVerseClass,
  onNewFile,
  onRevealInSidebar,
  onRevealInFileExplorer,
  showHiddenFiles,
  onToggleHiddenFiles,
  diagnosticErrors = 0,
  diagnosticWarnings = 0,
  displayName,
}: {
  entry: ProjectFileEntry;
  loading: boolean;
  isActive: boolean;
  isFocused: boolean;
  isEditing: boolean;
  editing: EditTarget | null;
  setEditing: Dispatch<SetStateAction<EditTarget | null>>;
  editInputRef: RefObject<HTMLInputElement | null>;
  draggable: boolean;
  onToggle: () => void;
  onOpen: () => void;
  onOpenPermanent: () => void;
  onSelectOnly: () => void;
  onModSelect: (mods: SelectMods) => void;
  onCopy: () => void;
  onCut: () => void;
  onPasteInto: () => void;
  clipboardHasItems: boolean;
  onSelectParent: () => void;
  onFocus?: () => void;
  onRename?: () => void;
  onDelete?: () => void;
  deleteLabel?: string;
  onCommitRename: () => void;
  onCancelRename: () => void;
  onPrepareContext: () => void;
  onCreateFolder: () => void;
  onNewVerseClass: () => void;
  onNewFile: () => void;
  onRevealInSidebar: () => void;
  onRevealInFileExplorer: () => void;
  showHiddenFiles?: boolean;
  onToggleHiddenFiles?: (value: boolean) => void | Promise<void>;
  diagnosticErrors?: number;
  diagnosticWarnings?: number;
  displayName?: string;
}) {
  const hoverPlacement = useContext(FileTreeHoverPlacementContext);
  const id = fileDragId(entry);
  const isDir = entry.is_dir;
  const locked = isPanelReadOnlyFile(entry.path) || entry.read_only === true;
  const systemRoot = isDir && isSystemWorkspaceRootName(entry.name);
  const { menu, open, close } = useContextMenuState<void>();
  const pluginContrib = usePluginContributions();
  const { prefs: translationPrefs } = usePluginUiPrefs("translation");
  const uiLang =
    typeof translationPrefs.language === "string" && translationPrefs.language.trim()
      ? translationPrefs.language.trim()
      : "en";
  // Only when a non-English UI language is active — never show (or route to Settings) on English.
  const showFileTranslate =
    !isDir &&
    canVisualTranslateFile(entry.path) &&
    pluginContributesSettingsTab(pluginContrib, "Languages") &&
    !isEnglishLang(uiLang);

  const touchSelect = useContext(FileTouchSelectContext);
  const longPress = useLongPressSelect(() => {
    touchSelect.start();
    onModSelect({ ctrl: true, shift: false });
  });

  const handleClick = (e: React.MouseEvent) => {
    if (isEditing) return;
    // Ctrl/Meta toggles, Shift range-selects — neither opens or expands (VS Code).
    if (e.ctrlKey || e.metaKey || e.shiftKey || touchSelect.touchSelecting) {
      onModSelect({ ctrl: e.ctrlKey || e.metaKey || touchSelect.touchSelecting, shift: e.shiftKey });
      return;
    }
    onSelectOnly();
    if (isDir) {
      onSelectParent();
      onToggle();
    } else {
      onOpen();
    }
  };

  // Double-clicking a file pins it (VS Code: preview → permanent). Folders ignore it.
  const handleDoubleClick = () => {
    if (isEditing || isDir) return;
    onOpenPermanent();
  };

  const label = loading ? `${displayName ?? entry.name} …` : (displayName ?? entry.name);

  const contextItems = useMemo(() => {
    const canMutate = isWritableContentPath(entry.path) && entry.read_only !== true;
    const pasteTarget = isDir ? entry.path : parentDirPath(entry.path) ?? contentRootPath();
    const canPasteHere = clipboardHasItems && isWritableContentPath(pasteTarget);
    const items = canMutate
      ? [
          ...fileTreeCreateItems(onCreateFolder, onNewVerseClass, onNewFile),
          contextMenuSeparator("sep-create"),
        ]
      : [];
    items.push(
      ...fileTreeClipboardItems(onCopy, onCut, onPasteInto, canMutate, canPasteHere),
      contextMenuSeparator("sep-clip"),
      ...fileTreeRevealItems(onRevealInSidebar, onRevealInFileExplorer),
      contextMenuSeparator("sep-reveal"),
      ...(isDir || !onFocus ? [] : [{ id: "focus", label: "Focus", onClick: () => onFocus?.() }]),
      ...(onRename && canMutate ? [{ id: "rename", label: "Rename", onClick: onRename }] : []),
      ...(onDelete && canMutate
        ? [{ id: "delete", label: deleteLabel, danger: true, onClick: onDelete }]
        : []),
    );
    if (onToggleHiddenFiles) {
      items.push(
        contextMenuSeparator("sep-hidden"),
        showHiddenProjectFilesItem(showHiddenFiles ?? false, onToggleHiddenFiles),
      );
    }
    return items;
  }, [
    isDir,
    locked,
    entry.path,
    entry.read_only,
    clipboardHasItems,
    onCopy,
    onCut,
    onPasteInto,
    onCreateFolder,
    onDelete,
    deleteLabel,
    onFocus,
    onNewFile,
    onNewVerseClass,
    onRevealInSidebar,
    onRevealInFileExplorer,
    onRename,
    onToggleHiddenFiles,
    showHiddenFiles,
  ]);

  const row = (
    <SidebarTreeRow
      leading={
        isDir ? (
          <span className="sidebar-folder-leading">
            <span className="chevron-icon">
              <Icons.ChevronDown />
            </span>
            <span className="sidebar-tree-row-icon" aria-hidden>
              <Icons.Folder />
            </span>
          </span>
        ) : (
          <span className="sidebar-tree-row-icon">
            <FileTypeIcon
              path={entry.path}
              size={15}
              diagnosticErrors={diagnosticErrors}
              diagnosticWarnings={diagnosticWarnings}
            />
          </span>
        )
      }
      label={label}
      title={isDir ? (displayName ?? entry.name) : entry.path}
      labelClassName={
        [
          systemRoot ? "file-tree-system-root" : "",
          diagnosticErrors > 0
            ? "file-tree-diagnostic-error"
            : diagnosticWarnings > 0
              ? "file-tree-diagnostic-warning"
              : "",
        ]
          .filter(Boolean)
          .join(" ") || undefined
      }
      isEditing={isEditing}
      renameInput={
        <FileRenameInput
          editing={editing}
          setEditing={setEditing}
          editInputRef={editInputRef}
          onCommitRename={onCommitRename}
          onCancelRename={onCancelRename}
          splitExtension={!isDir && isVerseFile(entry.path)}
        />
      }
      contextMenu={
        menu ? (
          <ContextMenu
            x={menu.x}
            y={menu.y}
            onClose={close}
            items={
              showFileTranslate
                ? [
                    {
                      id: "translate",
                      label: "Translate",
                      onClick: () => openVerseTranslatedTab(entry.path),
                    },
                    contextMenuSeparator("sep-translate"),
                    ...contextItems,
                  ]
                : contextItems
            }
          />
        ) : null
      }
      isActive={isActive}
      isFocused={isFocused}
      dataAttr="data-file-id"
      dataId={id}
      draggable={draggable && !locked}
      rowProps={longPress}
      onClick={handleClick}
      onDoubleClick={handleDoubleClick}
      onContextMenu={(e) => {
        if (entry.path === WORKSPACE_ROOTS_PATH) return;
        onPrepareContext();
        open(e, undefined);
      }}
    />
  );

  // Hover card owns Visual translate — never auto-translate on open, and no
  // row-level globe that steals clicks when opening a file.
  if (isDir || isEditing) return row;

  return (
    <FileTabHoverCard
      tab={{
        id,
        kind: "file",
        name: displayName ?? entry.name,
        path: entry.path,
      }}
      diagnosticErrors={diagnosticErrors}
      diagnosticWarnings={diagnosticWarnings}
      placement={hoverPlacement}
      showVisualTranslate={showFileTranslate}
    >
      {row}
    </FileTabHoverCard>
  );
});

export const FileBranch = memo(function FileBranchImpl({
  entry,
  cache,
  expandedPaths,
  loadingPaths,
  activeFilePath,
  selectedPaths,
  focusPath,
  clipboardHasItems,
  editing,
  setEditing,
  editInputRef,
  onToggle,
  onOpen,
  onOpenPermanent,
  onSelectEntryOnly,
  onSelectEntryMod,
  onCopyEntry,
  onCutEntry,
  onPasteIntoEntry,
  onSelectParent,
  onFocusFile,
  onRenameEntry,
  onDeleteEntry,
  deletePathsForEntry,
  onCommitRename,
  onCancelRename,
  getFileDiagnosticSummary,
  getFolderDiagnosticSummary,
  onPrepareContextForEntry,
  onCreateFolder,
  onNewVerseClass,
  onNewFile,
  onRevealInSidebar,
  onRevealInFileExplorer,
  showHiddenFiles,
  onToggleHiddenFiles,
  filterQuery = "",
  visiblePaths,
  displayName,
}: {
  entry: ProjectFileEntry;
  cache: DirCache;
  expandedPaths: Set<string>;
  loadingPaths: Set<string>;
  activeFilePath?: string;
  selectedPaths: Set<string>;
  focusPath: string | null;
  clipboardHasItems: boolean;
  editing: EditTarget | null;
  setEditing: Dispatch<SetStateAction<EditTarget | null>>;
  editInputRef: RefObject<HTMLInputElement | null>;
  onToggle: (path: string) => void;
  onOpen: (path: string, name: string) => void;
  onOpenPermanent: (path: string, name: string) => void;
  onSelectEntryOnly: (entry: ProjectFileEntry) => void;
  onSelectEntryMod: (entry: ProjectFileEntry, mods: SelectMods) => void;
  onCopyEntry: (entry: ProjectFileEntry) => void;
  onCutEntry: (entry: ProjectFileEntry) => void;
  onPasteIntoEntry: (entry: ProjectFileEntry) => void;
  onSelectParent: (path: string) => void;
  onFocusFile?: (path: string, name: string) => void;
  onRenameEntry: (path: string, name: string) => void;
  onDeleteEntry: (entry: ProjectFileEntry) => void;
  deletePathsForEntry: (entry: ProjectFileEntry) => string[];
  onCommitRename: () => void;
  onCancelRename: () => void;
  getFileDiagnosticSummary?: (path: string) => { errors: number; warnings: number } | undefined;
  getFolderDiagnosticSummary?: (path: string) => { errors: number; warnings: number };
  onPrepareContextForEntry: (entry: ProjectFileEntry) => void;
  onCreateFolder: () => void;
  onNewVerseClass: () => void;
  onNewFile: () => void;
  onRevealInSidebar: (path: string, isDir: boolean) => void;
  onRevealInFileExplorer: (path: string) => void;
  showHiddenFiles?: boolean;
  onToggleHiddenFiles?: (value: boolean) => void | Promise<void>;
  filterQuery?: string;
  visiblePaths: Set<string>;
  displayName?: string;
}) {
  const filtering = Boolean(filterQuery.trim());
  const expanded = filtering || expandedPaths.has(entry.path);
  const showAllChildren =
    filtering && entry.is_dir && visiblePaths.has(entry.path) && entryNameMatches(filterQuery, entry.name);
  const children = (cache.get(entry.path) ?? []).filter(
    (child) => showAllChildren || shouldShowFileEntry(child, filterQuery, visiblePaths, cache),
  );
  const loading = loadingPaths.has(entry.path);
  // Highlight (is-active bg) covers both multi-selected rows and the open editor file.
  // registryKey: tab paths may omit Content/ or use different casing than the tree.
  const isSelected = selectedPaths.has(entry.path);
  const isActiveFile =
    !entry.is_dir && !!activeFilePath && registryKey(entry.path) === registryKey(activeFilePath);
  const isActive = isSelected || isActiveFile;
  const isFocused = focusPath === entry.path;
  const isEditing = editing?.path === entry.path;
  const draggable = isWritableContentPath(entry.path) && entry.read_only !== true;
  const diag = entry.is_dir
    ? getFolderDiagnosticSummary?.(entry.path)
    : getFileDiagnosticSummary?.(entry.path);
  const deleteCount = deletePathsForEntry(entry).length;

  return (
    <div
      className={`sidebar-tree-branch ${entry.is_dir && !expanded ? "sidebar-tree-branch-collapsed" : ""}`}
      data-tree-node={fileDragId(entry)}
    >
      <FileRow
        entry={entry}
        loading={loading}
        isActive={isActive}
        isFocused={isFocused}
        isEditing={isEditing}
        editing={editing}
        setEditing={setEditing}
        editInputRef={editInputRef}
        draggable={draggable}
        onToggle={() => onToggle(entry.path)}
        onOpen={() => onOpen(entry.path, entry.name)}
        onOpenPermanent={() => onOpenPermanent(entry.path, entry.name)}
        onSelectOnly={() => onSelectEntryOnly(entry)}
        onModSelect={(mods) => onSelectEntryMod(entry, mods)}
        onCopy={() => onCopyEntry(entry)}
        onCut={() => onCutEntry(entry)}
        onPasteInto={() => onPasteIntoEntry(entry)}
        clipboardHasItems={clipboardHasItems}
        onSelectParent={() => onSelectParent(entry.path)}
        onFocus={!entry.is_dir && onFocusFile ? () => onFocusFile(entry.path, entry.name) : undefined}
        onRename={() => onRenameEntry(entry.path, entry.name)}
        onDelete={() => onDeleteEntry(entry)}
        deleteLabel={deleteCount > 1 ? "Delete ALL" : "Delete"}
        onCommitRename={onCommitRename}
        onCancelRename={onCancelRename}
        onPrepareContext={() => onPrepareContextForEntry(entry)}
        onCreateFolder={onCreateFolder}
        onNewVerseClass={onNewVerseClass}
        onNewFile={onNewFile}
        onRevealInSidebar={() => onRevealInSidebar(entry.path, entry.is_dir)}
        onRevealInFileExplorer={() => onRevealInFileExplorer(entry.path)}
        showHiddenFiles={showHiddenFiles}
        onToggleHiddenFiles={onToggleHiddenFiles}
        diagnosticErrors={diag?.errors ?? 0}
        diagnosticWarnings={diag?.warnings ?? 0}
        displayName={displayName}
      />
      {entry.is_dir ? (
        <SidebarTreeChildren>
            {children.map((child) => (
              <FileBranch
                key={child.path}
                entry={child}
                cache={cache}
                expandedPaths={expandedPaths}
                loadingPaths={loadingPaths}
                activeFilePath={activeFilePath}
                selectedPaths={selectedPaths}
                focusPath={focusPath}
                clipboardHasItems={clipboardHasItems}
                editing={editing}
                setEditing={setEditing}
                editInputRef={editInputRef}
                onToggle={onToggle}
                onOpen={onOpen}
                onOpenPermanent={onOpenPermanent}
                onSelectEntryOnly={onSelectEntryOnly}
                onSelectEntryMod={onSelectEntryMod}
                onCopyEntry={onCopyEntry}
                onCutEntry={onCutEntry}
                onPasteIntoEntry={onPasteIntoEntry}
                onSelectParent={onSelectParent}
                onFocusFile={onFocusFile}
                onRenameEntry={onRenameEntry}
                onDeleteEntry={onDeleteEntry}
                deletePathsForEntry={deletePathsForEntry}
                onCommitRename={onCommitRename}
                onCancelRename={onCancelRename}
                getFileDiagnosticSummary={getFileDiagnosticSummary}
                getFolderDiagnosticSummary={getFolderDiagnosticSummary}
                onPrepareContextForEntry={onPrepareContextForEntry}
                onCreateFolder={onCreateFolder}
                onNewVerseClass={onNewVerseClass}
                onNewFile={onNewFile}
                onRevealInSidebar={onRevealInSidebar}
                onRevealInFileExplorer={onRevealInFileExplorer}
                showHiddenFiles={showHiddenFiles}
                onToggleHiddenFiles={onToggleHiddenFiles}
                filterQuery={filterQuery}
                visiblePaths={visiblePaths}
              />
            ))}
        </SidebarTreeChildren>
      ) : null}
    </div>
  );
});
