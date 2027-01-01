import { useEffect, useRef, useState, type RefObject } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { onApiReady } from "../../hooks/onApiReady";
import {
  clampPanelZoom, fitWidth, GRID_STYLES, INSPECTOR_W, LIST_W, loadPanelWidths, loadPanelZoom, PANEL_WIDTHS_KEY, PANEL_ZOOM_KEY, PANELS, readView, writeView,
  type GridStyle, type PanelName, type PanelWidths, type PanelZoom, type Tool,
} from "./savedView";

/** The editor's look, kept on this PC: folded list, tool, grid, snapping, panel sizes and zoom. */
export function useEditorPrefs(rootRef: RefObject<HTMLDivElement | null>) {
  const [listCollapsed, setListCollapsed] = useState(() => !!readView().collapsed);
  useEffect(() => writeView({ collapsed: listCollapsed }), [listCollapsed]);
  // Select drags out a selection box, Hand moves around; both work on nodes and wires.
  // Holding Space is Hand for as long as it is held.
  const [tool, setTool] = useState<Tool>(() => readView().tool === "select" ? "select" : "hand");
  useEffect(() => writeView({ tool }), [tool]);
  // Dragged and new nodes land on the grid unless snapping is off (bottom toolbar).
  const [snap, setSnap] = useState(() => readView().snap !== false);
  useEffect(() => writeView({ snap }), [snap]);
  const [gridStyle, setGridStyle] = useState<GridStyle>(() => GRID_STYLES.some((item) => item.value === readView().grid) ? readView().grid! : "squares");
  useEffect(() => writeView({ grid: gridStyle }), [gridStyle]);
  const [panelZoom, setPanelZoom] = useState(loadPanelZoom);
  useEffect(() => { try { window.localStorage.setItem(PANEL_ZOOM_KEY, JSON.stringify(panelZoom)); } catch { /* private mode */ } }, [panelZoom]);
  const [panelBadge, setPanelBadge] = useState<{ value: number; left: number; top: number } | null>(null);
  const badgeTimer = useRef(0);
  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const onWheel = (event: WheelEvent) => {
      if (!event.ctrlKey) return;
      const panel = event.target instanceof Element ? event.target.closest<HTMLElement>("[data-aw-zoom]") : null;
      const name = panel?.dataset.awZoom as PanelName | undefined;
      if (!panel || !name || !PANELS.includes(name)) return;
      event.preventDefault();
      event.stopPropagation();
      setPanelZoom((current) => {
        const value = clampPanelZoom(current[name] - event.deltaY * 0.001);
        const rect = panel.getBoundingClientRect();
        setPanelBadge({ value, left: rect.right - 10, top: rect.top + 10 });
        return value === current[name] ? current : { ...current, [name]: value };
      });
      window.clearTimeout(badgeTimer.current);
      badgeTimer.current = window.setTimeout(() => setPanelBadge(null), 1200);
    };
    root.addEventListener("wheel", onWheel, { passive: false, capture: true });
    return () => { root.removeEventListener("wheel", onWheel, { capture: true }); window.clearTimeout(badgeTimer.current); };
  }, []);
  const [panelWidths, setPanelWidths] = useState(loadPanelWidths);
  const [resizingPanel, setResizingPanel] = useState(false);
  useEffect(() => {
    if (resizingPanel) return;  // saved once the drag ends
    try { window.localStorage.setItem(PANEL_WIDTHS_KEY, JSON.stringify(panelWidths)); } catch { /* private mode */ }
  }, [panelWidths, resizingPanel]);
  // Grid, snap, tool, panel sizes and zoom, folded list: also kept on disk (AppData), so a
  // WebView storage wipe or another window doesn't lose them. Saved only after they are read.
  const prefsRead = useRef(false);
  useEffect(() => onApiReady(() => void (async () => {
    try {
      const saved = (await getApi()?.workflow_editor_prefs?.())?.prefs || {};
      if (saved.grid === "squares" || saved.grid === "dots" || saved.grid === "none") setGridStyle(saved.grid);
      if (typeof saved.snap === "boolean") setSnap(saved.snap);
      if (saved.tool === "select" || saved.tool === "hand") setTool(saved.tool);
      if (typeof saved.collapsed === "boolean") setListCollapsed(saved.collapsed);
      if (saved.panelWidths && typeof saved.panelWidths === "object") {
        const widths = saved.panelWidths as Partial<PanelWidths>;
        setPanelWidths({ list: fitWidth(widths.list, LIST_W), inspector: fitWidth(widths.inspector, INSPECTOR_W) });
      }
      if (saved.panelZoom && typeof saved.panelZoom === "object") {
        const zooms = saved.panelZoom as Partial<PanelZoom>;
        setPanelZoom((current) => Object.fromEntries(PANELS.map((name) => [name, typeof zooms[name] === "number" ? clampPanelZoom(zooms[name]!) : current[name]])) as PanelZoom);
      }
    } finally {
      prefsRead.current = true;
    }
  })()), []);
  useEffect(() => {
    if (!prefsRead.current || resizingPanel) return;
    const timer = window.setTimeout(() => void getApi()?.set_workflow_editor_prefs?.({ grid: gridStyle, snap, tool, collapsed: listCollapsed, panelWidths, panelZoom }), 400);
    return () => window.clearTimeout(timer);
  }, [gridStyle, snap, tool, listCollapsed, panelWidths, panelZoom, resizingPanel]);
  return { listCollapsed, setListCollapsed, tool, setTool, snap, setSnap, gridStyle, setGridStyle, panelZoom, panelBadge, panelWidths, setPanelWidths, resizingPanel, setResizingPanel };
}
