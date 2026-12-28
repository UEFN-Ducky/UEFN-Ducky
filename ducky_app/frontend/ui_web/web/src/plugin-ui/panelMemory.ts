/**
 * What the plugin panels open in this window hold, and which may be unloaded while hidden.
 *
 * A panel's page is its own document: its 3D shapes and pictures count in the window's
 * memory but not in the window's script heap, so only the panel can say how big they are
 * (bridge `panel.memory`). Dec 27 2026: two hidden 3D panels held about 700 MB.
 */
type OpenPanel = { name: string; restorable: boolean; mb: number };

const open = new Map<string, OpenPanel>();

/** A panel tab's page is loaded (again): what the old page said no longer counts. */
export function panelLoaded(tabId: string, name: string): void {
  open.set(tabId, { name, restorable: false, mb: 0 });
}

/** The tab closed, or its hidden page was unloaded. */
export function panelGone(tabId: string): void {
  open.delete(tabId);
}

/** The page can open again where it was, so it may be unloaded while hidden (`panel.restorable`). */
export function setPanelRestorable(tabId: string, on: boolean): void {
  const panel = open.get(tabId);
  if (panel) panel.restorable = on;
}

export function isPanelRestorable(tabId: string): boolean {
  return open.get(tabId)?.restorable ?? false;
}

/** The page's own count of its shapes, pictures and buffers in MB (`panel.memory`). */
export function setPanelMemory(tabId: string, mb: number): void {
  const panel = open.get(tabId);
  if (panel) panel.mb = mb;
}

export type PanelMemoryStats = {
  open_panels: number;
  /** What the panels said they hold outside the script heap. */
  panels_mb: number;
  /** "plugin:panel" of the biggest one that said its size. */
  biggest_panel: string;
  biggest_panel_mb: number;
};

export function panelMemoryStats(): PanelMemoryStats {
  let total = 0;
  let biggest: OpenPanel | null = null;
  for (const panel of open.values()) {
    total += panel.mb;
    if (panel.mb > (biggest?.mb ?? 0)) biggest = panel;
  }
  return {
    open_panels: open.size,
    panels_mb: Math.round(total),
    biggest_panel: biggest?.name ?? "",
    biggest_panel_mb: Math.round(biggest?.mb ?? 0),
  };
}
