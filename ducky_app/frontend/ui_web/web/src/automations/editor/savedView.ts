/** What the workflow editor remembers on this PC: the open workflow, cameras, tool, grid, panel sizes. */
const LOG_H_MIN = 140;
const LOG_H_MAX = 560;
export const LOG_H_DEFAULT = 220;

/** Where you were (open workflow, folded list, each workflow's camera), kept on this PC so a
 *  hidden tab, a pop-out window or a restart comes back to the same place. */
const VIEW_KEY = "ducky.workflows.view.v1";
type Camera = { x: number; y: number; zoom: number };
export type Tool = "select" | "hand";
export type GridStyle = "squares" | "dots" | "none";
type SavedView = { open?: string; collapsed?: boolean; tool?: Tool; cameras?: Record<string, Camera>; snap?: boolean; grid?: GridStyle };

export function readView(): SavedView {
  try {
    const saved = JSON.parse(window.localStorage.getItem(VIEW_KEY) || "{}");
    return saved && typeof saved === "object" ? saved as SavedView : {};
  } catch {
    return {};
  }
}

export function writeView(patch: Partial<SavedView>) {
  try { window.localStorage.setItem(VIEW_KEY, JSON.stringify({ ...readView(), ...patch })); } catch { /* private mode */ }
}

export const ZOOM_STEPS = [0.1, 0.25, 0.5, 1, 2];
export const GRID_STYLES: { value: GridStyle; label: string }[] = [{ value: "squares", label: "Squares" }, { value: "dots", label: "Dots" }, { value: "none", label: "Nothing" }];

/** Ctrl + scroll over a panel (list, top bar, details, bottom toolbar, run log) zooms that
 *  panel only, like the Duckies panels; each keeps its own size on this PC. */
export const PANEL_ZOOM_KEY = "ducky.workflows.panelZoom.v1";
export const PANELS = ["list", "toolbar", "details", "controls", "log"] as const;
export type PanelName = (typeof PANELS)[number];
export type PanelZoom = Record<PanelName, number>;
export const clampPanelZoom = (value: number) => Math.round(Math.min(2, Math.max(0.5, value)) * 100) / 100;

export function loadPanelZoom(): PanelZoom {
  let saved: Partial<PanelZoom> = {};
  try { saved = JSON.parse(window.localStorage.getItem(PANEL_ZOOM_KEY) || "{}") || {}; } catch { /* private mode */ }
  return Object.fromEntries(PANELS.map((name) => [name, typeof saved[name] === "number" && Number.isFinite(saved[name]) ? clampPanelZoom(saved[name]!) : 1])) as PanelZoom;
}

/** Side panel widths (drag their inner edge), kept on this PC. */
export const PANEL_WIDTHS_KEY = "ducky.workflows.panelWidths.v1";
export const LIST_W = { min: 180, max: 480, initial: 220 };
/** Editor width at or below which it uses the phone layout (matches @container 680px in the CSS). */
export const PHONE_EDITOR_W = 680;
export const INSPECTOR_W = { min: 280, max: 640, initial: 340 };
/** The details panel's width while Pop out is on in a node's Code tab (the CSS caps it to the editor). */
export const CODE_WIDE_W = 760;
export type PanelWidths = { list: number; inspector: number };

export function fitWidth(value: unknown, limits: { min: number; max: number; initial: number }): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.min(limits.max, Math.max(limits.min, Math.round(value))) : limits.initial;
}

export function loadPanelWidths(): PanelWidths {
  try {
    const saved = JSON.parse(window.localStorage.getItem(PANEL_WIDTHS_KEY) || "{}") as Partial<PanelWidths>;
    return { list: fitWidth(saved.list, LIST_W), inspector: fitWidth(saved.inspector, INSPECTOR_W) };
  } catch {
    return { list: LIST_W.initial, inspector: INSPECTOR_W.initial };
  }
}

export function clampLogHeight(h: number, boardH = 0): number {
  const cap = boardH > 0 ? Math.max(LOG_H_MIN, boardH - 24) : LOG_H_MAX;
  return Math.min(LOG_H_MAX, cap, Math.max(LOG_H_MIN, h));
}
