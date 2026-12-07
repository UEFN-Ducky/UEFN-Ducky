import { runBridgeJob } from "../hooks/bridgeJobAsync";
import { onApiReady } from "../hooks/onApiReady";
import { getApi } from "../hooks/usePanelApi";
import { pluginTourId } from "./pluginWalkthroughs";
import { markTourCompleted } from "./WalkthroughService";

export const STARTER_LLM_SLUGS = ["account", "anthropic", "openai", "google", "cursor"] as const;

export function markStarterPluginToursCompleted(): void {
  for (const slug of STARTER_LLM_SLUGS) {
    markTourCompleted(pluginTourId(slug));
  }
}

export function selectLlmsProvider(id: string | null): void {
  window.dispatchEvent(new CustomEvent("ducky:llms-select-provider", { detail: { id } }));
}

/** What the bundle job reports: installed, already there, and per-plugin errors. */
export type StarterInstallResult = {
  ok?: boolean;
  installed?: string[];
  skipped?: string[];
  errors?: Array<{ slug: string; error: string; code?: string }>;
};

let popularInflight: Promise<StarterInstallResult> | null = null;

async function whenPanelApiReady(): Promise<void> {
  if (getApi()) return;
  await new Promise<void>((resolve, reject) => {
    let stop = () => {};
    const timer = window.setTimeout(() => {
      stop();
      reject(new Error("Panel API unavailable"));
    }, 8000);
    stop = onApiReady(() => {
      window.clearTimeout(timer);
      resolve();
    });
  });
}

/** One bundle job (only `ids` when given). A second call waits for the job already running. */
export function ensurePopularPlugins(force = false, ids?: string[]): Promise<StarterInstallResult> {
  if (popularInflight) return popularInflight;
  popularInflight = (async () => {
    await whenPanelApiReady();
    return runBridgeJob<StarterInstallResult>("ensure_starter_llm_gateways", ids ? [force, ids] : [force], 1_200_000);
  })().finally(() => {
    popularInflight = null;
  });
  return popularInflight;
}

