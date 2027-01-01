/** Paths and listings of the Files tree, without React. */
import type { ProjectFileEntry } from "../../types/panel";
import { parentDirPath, parseFileDragId } from "../../utils/fileTreeDrag";
import { contentRootPath, isWritableContentPath, WORKSPACE_ROOTS_PATH } from "../../verse-editor/utils/isVerseFile";

export function mutationParentPath(treePath: string, readOnly?: boolean): string {
  if (readOnly || !isWritableContentPath(treePath)) return treePath;
  if (treePath.toLowerCase().startsWith("ws:")) return contentRootPath();
  return treePath;
}

export type SelectMods = { ctrl: boolean; shift: boolean };
export type DirCache = Map<string, ProjectFileEntry[]>;
export type EditTarget = { path: string; value: string };
/** A move shown before the host has done it (see withPendingMoves). */
export type PendingMove = { from: string; to: string; entry: ProjectFileEntry };

export function joinTreePath(dir: string, name: string): string {
  return dir === "." || !dir ? name : `${dir}/${name}`;
}

function sortListing(entries: ProjectFileEntry[]): ProjectFileEntry[] {
  return [...entries].sort(
    (a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
  );
}

/** The selected paths without those inside another selected folder (deleting the folder
 *  already takes them; trying them again only fails). */
export function outermostPaths(paths: readonly string[]): string[] {
  return paths.filter((path) => !paths.some((other) => other !== path && path.startsWith(`${other.replace(/\/+$/, "")}/`)));
}

/** `remove(path)` for each path on its own: what reached the trash and what failed. */
export async function trashEach(
  paths: readonly string[],
  remove: (path: string) => Promise<{ trash_token?: string | null }>,
): Promise<{ trashed: { path: string; token: string | null }[]; failures: { path: string; error: string }[] }> {
  const trashed: { path: string; token: string | null }[] = [];
  const failures: { path: string; error: string }[] = [];
  for (const path of paths) {
    try {
      const result = await remove(path);
      trashed.push({ path, token: result.trash_token ?? null });
    } catch (e) {
      failures.push({ path, error: e instanceof Error ? e.message : String(e) });
    }
  }
  return { trashed, failures };
}

/**
 * The listing with moves that are still being saved already applied, so a moved file
 * shows in its new folder at once and a refresh that lands mid-move can't put it back.
 */
export function withPendingMoves(cache: DirCache, moves: readonly PendingMove[]): DirCache {
  if (!moves.length) return cache;
  const next = new Map(cache);
  for (const move of moves) {
    const from = normTreePath(move.from);
    const to = normTreePath(move.to);
    const fromParent = parentDirPath(from);
    const toParent = parentDirPath(to);
    if (fromParent !== null && next.has(fromParent)) {
      next.set(fromParent, (next.get(fromParent) ?? []).filter((entry) => normTreePath(entry.path) !== from));
    }
    if (toParent !== null && next.has(toParent)) {
      const listing = next.get(toParent) ?? [];
      if (!listing.some((entry) => normTreePath(entry.path) === to)) {
        next.set(toParent, sortListing([...listing, { ...move.entry, path: to, name: to.split("/").pop() || move.entry.name }]));
      }
    }
    if (move.entry.is_dir) {
      // A folder's loaded contents move with it.
      for (const [key, listing] of cache) {
        const normKey = normTreePath(key);
        if (normKey !== from && !normKey.startsWith(`${from}/`)) continue;
        const moved = to + normKey.slice(from.length);
        next.set(moved, listing.map((entry) => ({ ...entry, path: to + normTreePath(entry.path).slice(from.length) })));
      }
    }
  }
  return next;
}

export function normTreePath(path: string): string {
  return path.replace(/\\/g, "/");
}

/** True only for an OS/Explorer file drag — internal @dnd-kit drags are pointer-based
 * and never carry a "Files" data type, so this cleanly separates the two. */
export function externalDragHasFiles(dt: DataTransfer | null): boolean {
  if (!dt) return false;
  for (const t of dt.types) if (t === "Files") return true;
  return false;
}

/** Writable Content folder an external drag is over, or null if it isn't a valid drop
 * target (read-only workspace root, UEFN Core, etc.). Empty space → Content root. */
export function resolveExternalDropDir(target: EventTarget | null): string | null {
  const el = target instanceof HTMLElement ? target : null;
  const row = el?.closest<HTMLElement>("[data-file-id]") ?? null;
  if (!row) return contentRootPath();
  const parsed = parseFileDragId(row.getAttribute("data-file-id") || "");
  if (!parsed) return contentRootPath();
  const dir = parsed.kind === "dir" ? parsed.path : parentDirPath(parsed.path) ?? contentRootPath();
  return isWritableContentPath(dir) ? dir : null;
}

export function lookupCachedEntry(cache: DirCache, path: string): ProjectFileEntry | null {
  const norm = normTreePath(path);
  if (norm === WORKSPACE_ROOTS_PATH) return null;
  const walk = (dirPath: string): ProjectFileEntry | null => {
    const entries = cache.get(dirPath) ?? [];
    for (const entry of entries) {
      if (normTreePath(entry.path) === norm) return entry;
      if (entry.is_dir && norm.startsWith(`${normTreePath(entry.path)}/`)) {
        const nested = walk(entry.path);
        if (nested) return nested;
      }
    }
    return null;
  };
  return walk(WORKSPACE_ROOTS_PATH);
}
