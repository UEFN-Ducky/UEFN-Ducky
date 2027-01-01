import type { AutomationGraphNodeDto, FileRefDto } from "../../types/panel";
import { Icons } from "../../icons/Icons";
import { shortValue, type NodePins } from "../pins";

/** Room under a card's pin rows: a Preview's value, an Input's picked picture, or the
 *  picture a node made with Try again / Use this under it. */
const PREVIEW_EXTRA = 120;
const THUMB_EXTRA = 120;
const MADE_EXTRA = 210;
const PICTURE = /\.(png|jpe?g|webp|gif|bmp|svg)$/i;

/** A node that makes pictures (Text to Image, Edit image, a render…), not an Input. */
export function makesPictures(node: AutomationGraphNodeDto, pins: NodePins): boolean {
  return !node.type.startsWith("input.") && node.type !== "util.preview"
    && pins.outputs.some((pin) => pin.type === "image" || pin.type === "images");
}

export function cardExtra(node: AutomationGraphNodeDto, pins: NodePins): number {
  if (node.type === "util.preview") return PREVIEW_EXTRA;
  if (makesPictures(node, pins)) return MADE_EXTRA;
  return pins.outputs.some((pin) => pin.type === "image" || pin.type === "images") ? THUMB_EXTRA : 0;
}

/** The pictures in a value (a file ref, a list of them), at most four. */
export function picturesIn(value: unknown): FileRefDto[] {
  const list = Array.isArray(value) ? value : value ? [value] : [];
  return list.filter((item): item is FileRefDto => !!item && typeof item === "object" && "path" in (item as object)
    && ((item as FileRefDto).kind === "image" || PICTURE.test(String((item as FileRefDto).path)))).slice(0, 4);
}

/** Pictures a card shows: what its image outputs made last run (an Input its pick). */
export function cardPictures(node: AutomationGraphNodeDto, pins: NodePins, shown: Record<string, unknown>): FileRefDto[] {
  for (const pin of pins.outputs) {
    if (pin.type !== "image" && pin.type !== "images") continue;
    const found = picturesIn(shown[pin.id] ?? (node.type.startsWith("input.") ? node.config.value : undefined));
    if (found.length) return found;
  }
  return [];
}

export function Thumbs({ pictures, empty }: { pictures: FileRefDto[]; empty: string }) {
  if (!pictures.length) return <div className="aw-node-thumb is-empty">{empty}</div>;
  return <div className={`aw-node-thumb is-${Math.min(pictures.length, 4)}`}>
    {pictures.map((pic, index) => pic.url
      ? <img key={`${pic.path}-${index}`} src={pic.url} alt={pic.name} title={pic.name} draggable={false} loading="lazy" />
      : <span key={`${pic.path}-${index}`} className="aw-node-thumb-name" title={pic.path}>{pic.name}</span>)}
  </div>;
}

/** Under a picture on a card: make another from the same prompt, or keep this one (run
 *  the steps that take it, like Save to card). */
export function PictureActions({ nodeId, running, busy, canKeep = true, onRun }: { nodeId: string; running: string; busy: boolean; canKeep?: boolean; onRun: (id: string, how?: "run" | "keep") => void }) {
  return <div className="aw-preview-actions" onPointerDown={(event) => event.stopPropagation()}>
    <button type="button" disabled={!!running || busy} title="Make a new one from the same prompt" onClick={() => onRun(nodeId)}>
      {running === nodeId ? <Icons.Spinner /> : <Icons.Refresh />} Try again
    </button>
    <button type="button" className="is-primary" disabled={!!running || busy || !canKeep} title={canKeep ? "Keep this one: run the steps that take it (like Save to card)" : "Select the latest run to keep its output"} onClick={() => onRun(nodeId, "keep")}>
      <Icons.Check /> Use this
    </button>
  </div>;
}

/** Unreal's exec pin: hollow until a wire is attached. */
export const EXEC_PIN = <svg viewBox="0 0 14 14" aria-hidden="true"><path d="M2 2 H8 L12.5 7 L8 12 H2 Z" /></svg>;

/** A Preview node's content: text as is, data as JSON, a file by name. */
export function previewText(value: unknown): string {
  if (value === undefined) return "Run the workflow to see what arrives here.";
  if (value === null || value === "") return "(nothing)";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return shortValue(value);
  if (value && typeof value === "object" && "path" in (value as object)) return `${(value as { name?: string }).name || "file"}`;
  try { return JSON.stringify(value, null, 2); } catch { return String(value); }
}
