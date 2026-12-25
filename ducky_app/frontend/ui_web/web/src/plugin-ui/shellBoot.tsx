/** Load enabled plugins' contributes.shell.boot scripts: all in the main window, in a focus
 *  window those of the plugins whose tabs it shows. */

import { useEffect, useMemo, useRef } from "react";
import { assetUrl } from "../remote/assetBase";
import { getApi } from "../hooks/usePanelApi";
import { patchPluginUiPrefs } from "../hooks/usePluginUiPrefs";
import { pluginPrefsKey } from "../hooks/pluginPrefsStorage";
import { usePluginContributions, type PluginShellBoot } from "../hooks/usePluginContributions";
import { PLUGIN_UI_ROUTE_PREFIX } from "../plugin-ui/constants";
import { parsePluginUiTabId } from "./types";
import { scrubPluginShellInterference, setBrowserUiCover } from "./bridge";
import {
  mountChoiceDropdown as mountHostChoiceDropdown,
  type MountChoiceDropdownOpts,
  type MountedChoiceDropdown,
} from "./mountChoiceDropdown";
import { mountModelPicker, type MountModelPickerOpts } from "./mountModelPicker";
import { pluginLlmCompleteAsync } from "./pluginLlmAsync";
import { pluginTranslateBatchAsync } from "./pluginTranslateAsync";
import { handlePluginFault } from "./pluginCrashGuard";

// Ensure shell.boot can hide native WebView2 panes under modals.
if (typeof window !== "undefined") {
  window.__duckySetBrowserUiCover = setBrowserUiCover;
}

const HOST_KEY = "__duckyPluginHost";

type PrefsBag = Record<string, Record<string, unknown>>;

function readAllPrefs(): PrefsBag {
  try {
    const raw = localStorage.getItem(pluginPrefsKey());
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    return parsed && typeof parsed === "object" ? (parsed as PrefsBag) : {};
  } catch {
    return {};
  }
}

function writePluginPrefs(pluginId: string, slot: Record<string, unknown>): void {
  const all = readAllPrefs();
  all[pluginId] = slot;
  localStorage.setItem(pluginPrefsKey(), JSON.stringify(all));
  const api = getApi();
  if (api?.plugin_prefs_set) {
    void api.plugin_prefs_set(pluginId, slot).catch(() => undefined);
  }
}

async function hydratePluginPrefsFromDisk(): Promise<void> {
  const api = getApi();
  if (!api?.plugin_prefs_get_all) return;
  try {
    const res = await api.plugin_prefs_get_all();
    if (!res?.ok || !res.prefs || typeof res.prefs !== "object") return;
    const local = readAllPrefs();
    const merged: PrefsBag = { ...local };
    for (const [pid, slot] of Object.entries(res.prefs)) {
      if (!pid || !slot || typeof slot !== "object") continue;
      merged[pid] = { ...(merged[pid] || {}), ...(slot as Record<string, unknown>) };
    }
    localStorage.setItem(pluginPrefsKey(), JSON.stringify(merged));
  } catch {
    /* ignore */
  }
}

function makeHostApi(pluginId: string) {
  const pid = pluginId.trim().toLowerCase();
  return Object.freeze({
    pluginId: pid,
    prefs: {
      get(): Record<string, unknown> {
        return { ...(readAllPrefs()[pid] || {}) };
      },
      set(patch: Record<string, unknown>): void {
        const slot = { ...(readAllPrefs()[pid] || {}), ...patch };
        writePluginPrefs(pid, slot);
        window.dispatchEvent(
          new CustomEvent("uefn-plugin-prefs", { detail: { pluginId: pid } }),
        );
      },
      /** Load AppData prefs before shell.boot syncs language. */
      async hydrate(): Promise<void> {
        await hydratePluginPrefsFromDisk();
      },
    },
    llm: {
      async batchComplete(opts: {
        system?: string;
        user: string;
        model?: string;
      }): Promise<{ ok: boolean; text?: string; error?: string }> {
        // Legacy raw LLM — prefer translate.batch (MCP translate_ui_batch path).
        return pluginLlmCompleteAsync(pid, opts.system || "", opts.user, opts.model || "", 180_000);
      },
    },
    /** Same pipeline as MCP tool translate_ui_batch — Languages UI should use this. */
    translate: {
      async batch(opts: {
        language: string;
        strings: Record<string, string>;
        model?: string;
      }): Promise<{
        ok: boolean;
        map?: Record<string, string>;
        missing?: string[];
        error?: string;
        language?: string;
      }> {
        return pluginTranslateBatchAsync(
          pid,
          opts.language || "",
          opts.strings || {},
          opts.model || "",
          180_000,
        );
      },
    },
    cache: {
      async get(key: string): Promise<Record<string, unknown>> {
        const api = getApi();
        if (!api?.plugin_cache_get) return {};
        const res = await api.plugin_cache_get(pid, key);
        return res?.ok && res.data && typeof res.data === "object" ? (res.data as Record<string, unknown>) : {};
      },
      async set(key: string, data: Record<string, unknown>): Promise<void> {
        const api = getApi();
        if (api?.plugin_cache_set) await api.plugin_cache_set(pid, key, data);
      },
      async clear(key?: string): Promise<void> {
        const api = getApi();
        if (api?.plugin_cache_clear) await api.plugin_cache_clear(pid, key || "");
      },
    },
    jobs: {
      upsert(job: {
        id: string;
        title?: string;
        detail?: string;
        percent?: number | null;
        phase?: "working" | "done" | "error";
        cancelable?: boolean;
        source?: string;
      }): void {
        window.dispatchEvent(
          new CustomEvent("ducky:background-job", {
            detail: { ...job, source: job.source || pid },
          }),
        );
      },
    },
    /** Core ChoiceDropdown (radio/checkbox panel) for shell.boot UIs. */
    mountChoiceDropdown(
      container: HTMLElement,
      opts: MountChoiceDropdownOpts,
    ): MountedChoiceDropdown {
      return mountHostChoiceDropdown(container, opts);
    },
    /** The chat's own model picker (logins + Faster / Smarter with `logins: true`). */
    mountModelPicker(container: HTMLElement, opts: MountModelPickerOpts) {
      return mountModelPicker(container, opts);
    },
    /** This plugin's backend panel RPC (api.register_panel_rpc), same as a panel's bridge call. */
    async call(method: string, params: Record<string, unknown> = {}): Promise<unknown> {
      const api = getApi();
      if (!api?.plugin_call) throw new Error("Update the app to use this");
      return api.plugin_call(pid, method, params);
    },
  });
}

declare global {
  interface Window {
    [HOST_KEY]?: ReturnType<typeof makeHostApi> & {
      forPlugin?: (pluginId: string) => ReturnType<typeof makeHostApi>;
      mountChoiceDropdown?: (
        container: HTMLElement,
        opts: MountChoiceDropdownOpts,
      ) => MountedChoiceDropdown;
    };
    __duckyPluginBootCleanups?: Record<string, () => void>;
  }
}

/** `tabClosed`: the plugin stays on, only its last tab left this window. */
function runBootCleanup(pluginId: string, tabClosed = false): void {
  const pid = (pluginId || "").trim().toLowerCase();
  // Translation disable/uninstall: force default language even if boot cleanup throws
  // or the script never registered (keep-data must not leave UI stuck translated).
  if (pid === "translation" && !tabClosed) {
    try {
      patchPluginUiPrefs("translation", { language: "en" });
    } catch (err) {
      console.warn("[uefn shell.boot] translation default reset failed", err);
    }
  }
  const bag = window.__duckyPluginBootCleanups;
  const fn = bag?.[pid] ?? bag?.[pluginId];
  if (typeof fn === "function") {
    try {
      fn();
    } catch (err) {
      console.warn("[uefn shell.boot] cleanup failed", pluginId, err);
    }
    delete bag![pid];
    if (pluginId && bag && pluginId in bag) delete bag[pluginId];
  }
}

// Keyed by version too: an updated plugin unloads its old script and loads the new one.
const bootKey = (b: PluginShellBoot): string => `${b.plugin_id}::${b.entry}::${b.version ?? ""}`;

function bootUrl(boot: PluginShellBoot): string {
  const entry = boot.entry.replace(/^\/+/, "");
  return assetUrl(`${PLUGIN_UI_ROUTE_PREFIX}/${boot.plugin_id}/${entry}?t=${Date.now()}`);
}

/** The plugins whose panels are open in these tabs, each once. */
export function openPluginIds(tabs: readonly { id: string }[]): string[] {
  const ids = tabs.map((tab) => parsePluginUiTabId(tab.id)?.pluginId).filter((id): id is string => !!id);
  return [...new Set(ids)].sort();
}

/** Mount shell.boot scripts for enabled plugins (`only` these ids, when given); unload when
 *  disabled or no longer in `only`. */
export function usePluginShellBoots(only?: readonly string[]): void {
  const contrib = usePluginContributions();
  // By content: a caller's new array with the same ids changes nothing.
  const onlyKey = only?.map((id) => id.trim().toLowerCase()).join("\0");
  const boots = useMemo(() => {
    if (onlyKey === undefined) return contrib.shell_boots;
    const ids = new Set(onlyKey.split("\0"));
    return contrib.shell_boots.filter((b) => ids.has(b.plugin_id.trim().toLowerCase()));
  }, [contrib.shell_boots, onlyKey]);
  const loaded = useRef(new Map<string, HTMLScriptElement>());

  // Escape hatch: stuck browser/settings overlays + native panes must not brick tabs.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const stuck =
        !!document.querySelector(".browser-settings-overlay") ||
        !!document.querySelector(".browser-header-menu");
      if (!stuck && !e.shiftKey) return;
      scrubPluginShellInterference();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, []);

  useEffect(() => {
    const first = boots[0];
    const defaultApi = first ? makeHostApi(first.plugin_id) : null;
    // One frozen root — never Object.assign onto a frozen makeHostApi() result.
    window[HOST_KEY] = Object.freeze({
      pluginId: defaultApi?.pluginId ?? "",
      prefs: defaultApi?.prefs ?? {
        get: () => ({}),
        set: () => undefined,
        hydrate: async () => undefined,
      },
      llm: defaultApi?.llm ?? {
        batchComplete: async () => ({ ok: false, error: "no shell.boot plugin" }),
      },
      cache: defaultApi?.cache ?? {
        get: async () => ({}),
        set: async () => undefined,
        clear: async () => undefined,
      },
      jobs: defaultApi?.jobs ?? {
        upsert: (job: { id: string }) => {
          window.dispatchEvent(new CustomEvent("ducky:background-job", { detail: job }));
        },
      },
      mountChoiceDropdown: (
        container: HTMLElement,
        opts: MountChoiceDropdownOpts,
      ): MountedChoiceDropdown => mountHostChoiceDropdown(container, opts),
      forPlugin: (pluginId: string) => makeHostApi(pluginId),
    }) as Window[typeof HOST_KEY];

    const wanted = new Set(boots.map(bootKey));
    const stillOn = new Set(contrib.shell_boots.map(bootKey));

    for (const [key, el] of [...loaded.current.entries()]) {
      if (!wanted.has(key)) {
        const pluginId = key.split("::")[0] || "";
        runBootCleanup(pluginId, stillOn.has(key));
        el.remove();
        loaded.current.delete(key);
      }
    }

    for (const boot of boots) {
      const key = bootKey(boot);
      if (loaded.current.has(key)) continue;
      const script = document.createElement("script");
      script.src = bootUrl(boot);
      script.async = true;
      script.dataset.uefnShellBoot = key;
      script.dataset.pluginId = boot.plugin_id;
      // Isolate load failures — never let one plugin's 404 break the shell.
      script.onerror = () => {
        console.warn("[uefn shell.boot] failed to load", boot.plugin_id, boot.entry);
        try {
          script.remove();
        } catch {
          /* ignore */
        }
        loaded.current.delete(key);
        void handlePluginFault({
          pluginId: boot.plugin_id,
          surface: "shell.boot",
          kind: "plugin",
          message: `Failed to load shell.boot: ${boot.entry}`,
        });
      };
      document.head.appendChild(script);
      loaded.current.set(key, script);
    }
  }, [boots, contrib.shell_boots, contrib.enabled_ids]);
}

export function PluginShellBootBridge({ only }: { only?: readonly string[] }) {
  usePluginShellBoots(only);
  return null;
}
