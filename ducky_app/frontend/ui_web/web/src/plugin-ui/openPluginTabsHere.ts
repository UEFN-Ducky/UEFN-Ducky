import { useCallback, useEffect } from "react";
import { usePluginContributions } from "../hooks/usePluginContributions";
import { openInBackground, openOrFocusTab } from "../tabs/tabRegistryClient";
import type { EditorTab } from "../types/panel";
import { markBackgroundMount, pluginUiInstance, registerOpenPluginUiTab, type OpenPluginUiTabOptions } from "./openPluginUiTab";
import { pluginUiTabId } from "./types";

/** Plugin tabs asked for in a focus window open in it, or come to the front where they are open. */
export function useOpenPluginTabsHere(openTab: (tab: EditorTab, options?: { activate?: boolean }) => void): void {
  const { ui_panels: panels } = usePluginContributions();
  const open = useCallback(
    (pluginId: string, panelId: string, title?: string, options?: OpenPluginUiTabOptions) => {
      const instance = pluginUiInstance(options);
      const id = `${pluginUiTabId(pluginId, panelId)}${instance ? `~${instance}` : ""}`;
      const panel = panels.find((p) => p.plugin_id === pluginId && p.id === panelId);
      const tab: EditorTab = { id, kind: "plugin", name: title || panel?.title || panelId };
      if (options?.background) {
        markBackgroundMount(id);
        void openInBackground(id, () => openTab(tab, { activate: false }));
        return;
      }
      void openOrFocusTab(id, () => openTab(tab, { activate: true }));
    },
    [openTab, panels],
  );
  useEffect(() => registerOpenPluginUiTab(open), [open]);
}
