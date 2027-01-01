import { isFolderProject, pathInOpenProject } from "../../verse-editor/utils/isVerseFile";
import { localFilePath } from "./isWorkspacePath";

export type RichRefKind =
  | "verse"
  | "file"
  | "asset"
  | "folder"
  | "actor"
  | "device"
  | "field"
  | "prefab"
  | "mesh"
  | "umg"
  | "keyword"
  | "tool"
  | "name";

export type RichRefOpen =
  | { type: "file"; path: string; line?: number }
  | { type: "asset"; path: string }
  | { type: "local"; path: string };

export type RichRef = {
  text: string;
  kind: RichRefKind;
  label: string;
  hint: string;
  open?: RichRefOpen;
};

const UMG_TYPES = /^(CanvasPanel|Image|TextBlock|Button|Overlay|StackBox|Border|SizeBox)$/;
const FILE_EXT = /\.(verse|versetest|vson|uasset|umap|py|json|md|txt|toml|cfg|blend|fbx|ts|tsx|js|jsx|mjs|css|html|yml|yaml)$/i;
/** `src/app.py:42` or `src/app.py:42:7`: the file, then the line. */
const PATH_LINE = /^(.+\.\w+):(\d+)(?::\d+)?$/;
const UEFN_PATH = /^\/[A-Za-z][\w]*(?:\/[\w./-]+)+$/;
const ACTORISH = /^[A-Z][A-Za-z0-9]*_[A-Za-z0-9]/;
const FIELDISH = /^[a-z][a-z0-9]*(?:_[a-z0-9]+)+$/;
const CALL_NAME = /^([A-Za-z][\w.]*)\(/;
const KNOWN_TOOL = /^(workspace_|ducky_|blender_|unreal__|execute_|search_assets|open_asset|spawn_actor|set_actor|get_actor|select_actor|wire_|listdevice)/i;

function toolFamily(name: string): RichRefKind {
  const n = name.toLowerCase();
  if (/^[a-z]+_device$/.test(n)) return "device";
  if (n.startsWith("unreal__") || n.startsWith("listdevice")) return "device";
  if (/blender/.test(n)) return "mesh";
  if (/umg|widget/.test(n)) return "umg";
  if (/search_assets|open_asset/.test(n)) return "asset";
  if (/spawn_actor|set_actor|get_actor|select_actor/.test(n)) return "actor";
  if (n.startsWith("workspace_write") || n.startsWith("workspace_read") || n.startsWith("workspace_list_dir")) {
    return "file";
  }
  if (n.startsWith("workspace_") || /verse|compile/.test(n)) return "verse";
  return "tool";
}

function fileOpen(text: string): RichRefOpen {
  const p = text.replace(/\\/g, "/").replace(/^\.\//, "");
  // A folder project's paths are plain root-relative; there is no Content/ to add.
  if (isFolderProject()) return { type: "file", path: p.replace(/^\//, "") };
  if (/^[^/]+\.verse$/i.test(p)) return { type: "file", path: `Content/Verse/${p}` };
  if (/^verse\//i.test(p)) return { type: "file", path: p.toLowerCase().startsWith("content/") ? p : `Content/${p}` };
  if (p.toLowerCase().startsWith("content/")) return { type: "file", path: p };
  if (FILE_EXT.test(p) && !p.includes("/")) {
    if (/\.verse/i.test(p)) return { type: "file", path: `Content/Verse/${p}` };
    return { type: "file", path: `Content/${p}` };
  }
  if (!p.toLowerCase().startsWith("content/")) return { type: "file", path: `Content/${p.replace(/^\//, "")}` };
  return { type: "file", path: p };
}

function uefnToContent(path: string): string {
  const m = path.match(/^\/[^/]+\/(.+)$/);
  return (m?.[1] ?? path.replace(/^\//, "")).replace(/\/$/, "");
}

function withOpen(base: Omit<RichRef, "hint">, open?: RichRefOpen): RichRef {
  if (open?.type === "file") return { ...base, open, hint: "Open in the editor" };
  if (open?.type === "asset") return { ...base, open, hint: "Reveal in UEFN" };
  if (open?.type === "local") return { ...base, open, hint: "Show in File Explorer" };
  // Nothing to open: the chip is only a name. Clicking it does nothing (it never copies).
  return { ...base, hint: "" };
}

/** Classify a chat code chip so hover/click know what that token is. */
export function classifyRichRef(raw: string): RichRef {
  const text = raw.trim();
  if (!text) {
    return { text: raw, kind: "name", label: "Name", hint: "" };
  }
  const lined = text.match(PATH_LINE);
  const target = lined ? lined[1] : text;
  // A full path inside the open project is that file; any other on this PC shows in File Explorer.
  const local = localFilePath(target);
  const inside = local && /\.\w+$/.test(local) ? pathInOpenProject(local) : null;
  if (inside) {
    const verse = /\.verse/i.test(inside);
    return withOpen(
      { text, kind: verse ? "verse" : "file", label: verse ? "Verse file" : "Project file" },
      { type: "file", path: inside, ...(lined ? { line: Number(lined[2]) } : {}) },
    );
  }
  if (local) return withOpen({ text, kind: "file", label: "File on this PC" }, { type: "local", path: local });
  if (text.startsWith("@") || text === "Props") {
    return withOpen({ text, kind: "keyword", label: text.startsWith("@") ? "Verse specifier" : "Editable field" });
  }
  if (UEFN_PATH.test(text)) {
    const rel = uefnToContent(text);
    const folder = !/\.\w+$/.test(rel);
    return withOpen(
      { text, kind: folder ? "folder" : "asset", label: folder ? "UEFN folder" : "UEFN asset" },
      { type: "asset", path: rel },
    );
  }
  if (text.startsWith("/") && /^\/[^\s]{1,79}$/.test(text)) {
    return withOpen({ text, kind: "folder", label: "UEFN path" });
  }
  const call = text.match(CALL_NAME);
  if (call || /^unreal__/.test(text) || KNOWN_TOOL.test(text)) {
    const name = call?.[1] ?? text;
    const kind = toolFamily(name);
    return withOpen({
      text,
      kind,
      label: kind === "tool" ? "Tool" : kind === "verse" ? "Verse tool" : kind === "device" ? "Editor tool" : "Tool",
    });
  }
  if (FILE_EXT.test(target) || /^(?:content\/|verse\/)/i.test(target)) {
    const verse = /\.verse/i.test(target);
    const open = fileOpen(target);
    return withOpen(
      { text, kind: verse ? "verse" : "file", label: verse ? "Verse file" : "Project file" },
      lined ? { type: "file", path: open.path, line: Number(lined[2]) } : open,
    );
  }
  if (/^COL_/i.test(text)) return withOpen({ text, kind: "folder", label: "Blender collection" });
  if (/^SM_/i.test(text)) return withOpen({ text, kind: "mesh", label: "Static mesh" });
  if (/^(?:UW_|WBP_)/i.test(text) || UMG_TYPES.test(text)) {
    return withOpen({ text, kind: "umg", label: UMG_TYPES.test(text) ? "UMG type" : "UMG widget" });
  }
  if (/^(?:BP_|P_|PF_)/i.test(text)) return withOpen({ text, kind: "prefab", label: "Prefab / blueprint" });
  if (/_device$/i.test(text)) return withOpen({ text, kind: "device", label: "Creative device type" });
  if (ACTORISH.test(text)) return withOpen({ text, kind: "actor", label: "Level actor" });
  if (FIELDISH.test(text) || /^[A-Z][A-Za-z0-9]+$/.test(text)) {
    return withOpen({ text, kind: "field", label: "Field / label" });
  }
  return withOpen({ text, kind: "name", label: "Name" });
}
