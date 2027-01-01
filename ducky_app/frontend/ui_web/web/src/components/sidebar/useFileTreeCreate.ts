import { useCallback, type RefObject } from "react";
import { getApi } from "../../hooks/usePanelApi";
import type { ProjectFileEntry } from "../../types/panel";
import { numberedEntryName } from "../../utils/numberedEntryName";
import { contentRootPath, isWritableContentPath } from "../../verse-editor/utils/isVerseFile";
import { mutationParentPath, type DirCache, type EditTarget } from "./fileTreeEntries";

export interface VerseTemplatePackInput {
  folder?: string;
  files: Array<{ path: string; content: string }>;
}

/** New folder, Verse file, text file and template pack in the folder the Files tree is on. */
export function useFileTreeCreate({ cache, loadDir, parentPathRef, refreshAfterMutation, setEditing, setError, onFileSelect }: {
  cache: DirCache;
  loadDir: (path: string) => Promise<ProjectFileEntry[]>;
  parentPathRef: RefObject<string>;
  refreshAfterMutation: (expandPath?: string) => Promise<void>;
  setEditing: (target: EditTarget) => void;
  setError: (error: string) => void;
  onFileSelect: (path: string, name: string) => void;
}) {
    const listSiblingNames = useCallback(async (dirPath: string) => {
      const entries = cache.has(dirPath) ? (cache.get(dirPath) ?? []) : await loadDir(dirPath);
      return entries.map((e) => e.name);
    }, [cache, loadDir]);

    const createFolder = useCallback(async () => {
      const api = getApi();
      if (!api) return;
      const targetParent = mutationParentPath(parentPathRef.current || contentRootPath());
      if (!isWritableContentPath(targetParent)) return;
      try {
        const siblings = await listSiblingNames(targetParent);
        const name = numberedEntryName("NewFolder", siblings);
        const result = await api.create_project_folder(targetParent, name);
        await refreshAfterMutation(targetParent);
        setEditing({ path: result.path, value: name });
      } catch (e) {
        setError(e instanceof Error ? e.message : "Failed to create folder");
      }
    }, [listSiblingNames, refreshAfterMutation]);

    const createVerseFile = useCallback(async (content?: string) => {
      const api = getApi();
      if (!api) return;
      const targetParent = mutationParentPath(parentPathRef.current || contentRootPath());
      if (!isWritableContentPath(targetParent)) return;
      try {
        const siblings = await listSiblingNames(targetParent);
        const name = numberedEntryName("VerseClass", siblings, { ext: ".verse" });
        const result = await api.create_project_verse_file(targetParent, name, content ?? "");
        await refreshAfterMutation(targetParent);
        setEditing({ path: result.path, value: name });
        const fileName = result.path.split("/").pop() || name;
        onFileSelect(result.path, fileName);
      } catch (e) {
        setError(e instanceof Error ? e.message : "Failed to create Verse file");
      }
    }, [listSiblingNames, onFileSelect, refreshAfterMutation]);

    const createVerseTemplatePack = useCallback(
      async (pack: VerseTemplatePackInput) => {
        const api = getApi();
        if (!api) return;
        const files = (pack.files || []).filter(
          (f) => f && typeof f.path === "string" && typeof f.content === "string" && f.path.trim(),
        );
        if (!files.length) return;
        const targetParent = mutationParentPath(parentPathRef.current || contentRootPath());
        if (!isWritableContentPath(targetParent)) return;
        try {
          let packRoot = targetParent;
          const folderBase = (pack.folder || "").trim().replace(/\\/g, "/").replace(/^\/+|\/+$/g, "");
          if (folderBase && !folderBase.includes("..")) {
            const siblings = await listSiblingNames(targetParent);
            const folderName = numberedEntryName(folderBase, siblings);
            const folderResult = await api.create_project_folder(targetParent, folderName);
            packRoot = folderResult.path;
          }
          const createdDirs = new Set<string>([packRoot]);
          let firstFilePath = "";
          for (const file of files) {
            const rel = file.path.replace(/\\/g, "/").replace(/^\/+/, "");
            if (!rel || rel.includes("..")) continue;
            const parts = rel.split("/").filter(Boolean);
            if (!parts.length) continue;
            const fileName = parts[parts.length - 1];
            let dirPath = packRoot;
            for (let i = 0; i < parts.length - 1; i++) {
              const seg = parts[i];
              const next = `${dirPath}/${seg}`;
              if (!createdDirs.has(next)) {
                try {
                  const made = await api.create_project_folder(dirPath, seg);
                  createdDirs.add(made.path);
                  dirPath = made.path;
                } catch {
                  // Folder may already exist from a prior file in the pack.
                  createdDirs.add(next);
                  dirPath = next;
                }
              } else {
                dirPath = next;
              }
            }
            const result = await api.create_project_verse_file(dirPath, fileName, file.content);
            if (!firstFilePath) firstFilePath = result.path;
          }
          await refreshAfterMutation(targetParent);
          if (firstFilePath) {
            const fileName = firstFilePath.split("/").pop() || firstFilePath;
            onFileSelect(firstFilePath, fileName);
          }
        } catch (e) {
          setError(e instanceof Error ? e.message : "Failed to create Verse template pack");
        }
      },
      [listSiblingNames, onFileSelect, refreshAfterMutation],
    );

    const createTextFile = useCallback(async () => {
      const api = getApi();
      if (!api) return;
      const targetParent = mutationParentPath(parentPathRef.current || contentRootPath());
      if (!isWritableContentPath(targetParent)) return;
      try {
        const siblings = await listSiblingNames(targetParent);
        const name = numberedEntryName("NewFile", siblings, { ext: ".txt" });
        const result = await api.create_project_file(targetParent, name, "");
        await refreshAfterMutation(targetParent);
        setEditing({ path: result.path, value: name });
        const fileName = result.path.split("/").pop() || name;
        onFileSelect(result.path, fileName);
      } catch (e) {
        setError(e instanceof Error ? e.message : "Failed to create file");
      }
    }, [listSiblingNames, onFileSelect, refreshAfterMutation]);

    return { createFolder, createVerseFile, createVerseTemplatePack, createTextFile };
}
