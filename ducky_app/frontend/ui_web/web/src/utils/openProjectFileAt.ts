import type { EditorTab } from "../types/panel";
import { alertFromHost } from "../contexts/ConfirmModalContext";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { ABS_PATH_PREFIX, basename, isAbsEncodedPath, isVerseFile, projectRelativePath } from "../verse-editor/utils/isVerseFile";

export interface OpenProjectFileOptions {
  line?: number;
  column?: number;
  activate?: boolean;
}

type OpenFileTab = (path: string, name: string, options?: { activate?: boolean }) => void;

type RevealFile = (path: string, line: number, column: number) => void;

/** Open a project file tab and reveal a line when the editor is ready. */
export function openProjectFileAt(
  path: string,
  name: string,
  openFileTab: OpenFileTab,
  reveal: RevealFile | undefined,
  options?: OpenProjectFileOptions,
): void {
  const norm = projectRelativePath(path);
  const tabName = isVerseFile(norm) ? basename(norm) : name;
  const go = () => {
    openFileTab(norm, tabName, { activate: options?.activate ?? true });
    reveal?.(norm, options?.line ?? 1, options?.column ?? 1);
  };
  if (!isAbsEncodedPath(norm)) return go();
  void canOpenOutside(norm).then((ok) => {
    if (ok) go();
  });
}

/** A file outside the open project can be gone (a cleared sandbox) or in a folder Ducky doesn't
 * open. Asked first, so the click never ends on an empty tab: a folder it doesn't open shows the
 * file in File Explorer, and a file that is gone is said. */
async function canOpenOutside(treePath: string): Promise<boolean> {
  const api = getApi();
  if (!api?.stat_project_file) return true;
  let gone = false;
  try {
    gone = !(await api.stat_project_file(treePath)).exists;
  } catch {
    if (!isRemote() && api.open_path_in_explorer) {
      void api.open_path_in_explorer(treePath.slice(ABS_PATH_PREFIX.length));
      return false;
    }
    return true;
  }
  if (gone) {
    await alertFromHost({ title: "This file is gone", message: treePath.slice(ABS_PATH_PREFIX.length) }).catch(() => undefined);
  }
  return !gone;
}

export function focusActivatedEditorTab(
  tab: EditorTab,
  reveal: RevealFile | undefined,
): void {
  if (tab.kind === "file" && tab.path) {
    reveal?.(projectRelativePath(tab.path), 1, 1);
  }
}
