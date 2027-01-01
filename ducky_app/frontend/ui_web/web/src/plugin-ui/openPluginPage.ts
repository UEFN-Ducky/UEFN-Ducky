import { installPanelPushBus } from "../hooks/usePanelPushBus";
import { getApi } from "../hooks/usePanelApi";
import { requestOpenPluginUiTab } from "./openPluginUiTab";
import { parsePluginUiTabId } from "./types";

/** A page a tool worked on: its pane `plugin:<id>:<panel>[~<instance>][::<page tab>]` and address. */
export type PluginPage = { pane: string; url: string };

/** When the page tab is asked for, in ms after the click: a tab that only just opens has no page yet. */
const ASK_AT = [0, 400, 1200, 2500, 5000, 8000];
let asked = 0;

/** The editor tab a pane is in (`…::t3` is a page tab inside it). */
export function tabOfPane(pane: string): string {
  return pane.split("::")[0];
}

/** Bring up the very tab and page tab a tool worked on. There can be several Browser tabs, each
 * with page tabs of its own; a page closed since then opens again at its address. */
export function openPluginPage(page: PluginPage, title?: string): void {
  const tab = tabOfPane(page.pane);
  const parsed = parsePluginUiTabId(tab);
  if (!parsed) return;
  const instance = tab.split("~")[1];
  requestOpenPluginUiTab(parsed.pluginId, parsed.panelId, title, instance ? { instance } : undefined);
  const sub = page.pane.slice(tab.length + 2);
  if (sub) void showPage(tab, page.pane, sub, page.url, ++asked);
}

function tellPanel(event: { action: "switch" | "new"; pane_id: string; tab?: string; url?: string }): void {
  installPanelPushBus();
  (window.__uefnPanelPush as ((event: unknown) => void) | undefined)?.({ type: "browser_tab_command", ...event });
}

async function showPage(tab: string, pane: string, sub: string, url: string, ticket: number): Promise<void> {
  let since = 0;
  for (const at of ASK_AT) {
    if (at > since) await new Promise((resolve) => setTimeout(resolve, at - since));
    since = at;
    if (ticket !== asked) return; // the person pressed another one
    const list = await getApi()?.browser_pane_list?.().catch(() => null);
    const there = ((list?.panes ?? []) as { pane_id?: string }[]).some((p) => p.pane_id === pane);
    // Also while it isn't listed: a page tab saved from an earlier start wakes up by being shown.
    tellPanel({ action: "switch", pane_id: tab, tab: sub });
    if (there) return;
  }
  if (/^https?:\/\//i.test(url)) tellPanel({ action: "new", pane_id: tab, url });
}
