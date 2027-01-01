import type { AutomationGraphDto, AutomationNodeDto, PinType } from "../../types/panel";

const GROUP_ORDER = ["Starting", "Triggers", "Inputs", "Functions", "Agents", "Duckies", "Text & AI", "Images", "Image tools", "3D", "3D tools", "Characters",
  "Blender", "UEFN", "Play test", "Lists", "Documents", "Tools", "Logic", "Code", "Utility", "End"];

export const END_TYPES = new Set(["pipeline.finish", "flow.end", "flow.output"]);

/** A wire being drawn: white (exec) when it has no pin, else a data wire from that pin. */
export type WireStart = { sourceId: string; dir: "in" | "out"; pin?: string; pinType?: PinType };
/** The add-node menu: at the pointer (it grows out of it) or above the + button (it slides up). */
export type SpawnAt = { x: number; y?: number; bottom?: number; origin?: string; worldX: number; worldY: number; wire?: WireStart };

export function spawnAtPoint(clientX: number, clientY: number, world: { x: number; y: number }, wire?: SpawnAt["wire"]): SpawnAt {
  const x = Math.max(8, Math.min(clientX, window.innerWidth - 328));
  const y = Math.max(8, Math.min(clientY, window.innerHeight - 520));
  return { x, y, worldX: world.x, worldY: world.y, wire, origin: `${clientX - x}px ${clientY - y}px` };
}

/** A palette tile; function tiles add a Run workflow node already pointed at a workflow. */
export type PaletteTile = AutomationNodeDto & { workflowId?: string };

export function emptyGraph(): AutomationGraphDto {
  return { nodes: [], edges: [] };
}

export function nid(): string {
  return `n${Math.random().toString(36).slice(2, 10)}`;
}

/** Search: every word typed must appear in the node's name, description, group or type. */
export function groupCatalog(catalog: PaletteTile[], query: string) {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const map = new Map<string, PaletteTile[]>();
  for (const n of catalog) {
    const text = `${n.label} ${n.description || ""} ${n.group} ${n.type}`.toLowerCase();
    if (!words.every((word) => text.includes(word))) continue;
    const g = n.group || "Nodes";
    const list = map.get(g) || [];
    list.push(n);
    map.set(g, list);
  }
  const keys = [...map.keys()].sort((a, b) => {
    const ia = GROUP_ORDER.indexOf(a);
    const ib = GROUP_ORDER.indexOf(b);
    return (ia < 0 ? 99 : ia) - (ib < 0 ? 99 : ib) || a.localeCompare(b);
  });
  return keys.map((k) => [k, map.get(k) || []] as const);
}
