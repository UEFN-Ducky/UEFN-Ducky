import { useEffect, useSyncExternalStore } from "react";
import type { ChoiceOption } from "../components/ChoiceDropdown";
import { getCachedCodingAgents, setCachedCodingAgents, subscribeCodingAgents } from "./codingAgentsCache";
import { onApiReady } from "./onApiReady";
import { getApi } from "./usePanelApi";
import type { PluginSettingsProperty } from "./usePluginContributions";
import { installPanelPushBus, subscribePanelPush } from "./usePanelPushBus";

async function loadAgents(): Promise<void> {
  try {
    const res = await getApi()?.list_coding_agents?.();
    if (res) setCachedCodingAgents(res.agents);
  } catch {
    /* keep the last list */
  }
}

/**
 * The choices of a plugin's "select" setting. With `options_agent`, every model that coding agent
 * offers right now comes first (exact versions, new ones by themselves), then the plugin's own
 * choices. A saved model that is not in the list (still loading, or retired) stays visible.
 */
export function useSettingOptions(prop: PluginSettingsProperty | undefined, saved: unknown): ChoiceOption[] {
  const agents = useSyncExternalStore(subscribeCodingAgents, getCachedCodingAgents, getCachedCodingAgents);
  const agentId = prop?.options_agent || "";
  useEffect(() => {
    if (!agentId) return;
    installPanelPushBus();
    const stopReady = onApiReady(() => void loadAgents());
    const stopPush = subscribePanelPush((event) => {
      if (event.type === "coding_agents_updated" || event.type === "uefn_plugins_changed") void loadAgents();
    });
    return () => {
      stopReady();
      stopPush();
    };
  }, [agentId]);

  const own = (prop?.options || [])
    .filter((o) => o && typeof o.value === "string")
    .map((o) => ({ value: o.value, label: o.label || o.value }));
  if (!agentId) return own;
  const models = (agents.find((agent) => agent.id === agentId)?.models || []).map((m) => ({ value: m.id, label: m.name || m.id }));
  const all = [...models, ...own];
  if (typeof saved === "string" && saved && !all.some((o) => o.value === saved)) all.unshift({ value: saved, label: saved });
  return all;
}
