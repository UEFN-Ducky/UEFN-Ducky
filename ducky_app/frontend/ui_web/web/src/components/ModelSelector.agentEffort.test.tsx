// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

// The same model id is listed twice: Anthropic's API row stops at High (a token budget per
// level), Claude Code's own row goes on to Max.
const api = vi.hoisted(() => new Proxy({} as Record<string, unknown>, {
  get: (_t, key) => {
    if (key === "then") return undefined;
    if (key === "get_models_catalog") {
      return async () => ({
        models: [{
          id: "claude-fable-5-2", name: "Claude Fable 5.2", provider: "Anthropic", provider_key: "anthropic",
          thinking_menu: { levels: [{ id: "off", label: "Off", thinking_tokens: 0 }, { id: "high", label: "High", thinking_tokens: 16384 }] },
        }],
      });
    }
    if (key === "list_coding_agents") {
      return async () => ({
        agents: [{
          id: "claude_code", label: "Claude Code", plugin_id: "anthropic", enabled: true, available: true, status: "",
          models: [{
            id: "claude-fable-5-2", name: "Claude Fable 5.2",
            thinking_menu: { levels: [{ id: "off", label: "Off", thinking_tokens: 0 }, { id: "high", label: "High", thinking_tokens: null }, { id: "max", label: "Max", thinking_tokens: null }] },
          }],
        }],
      });
    }
    return async () => (/^(list|load)_/.test(String(key)) ? [] : {});
  },
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false, requireApi: () => api }));
vi.mock("../hooks/usePluginContributions", () => ({
  usePluginContributions: () => ({
    llm_providers: [{ id: "anthropic", label: "Anthropic", plugin_id: "anthropic" }],
    llm_coding_agents: [{ id: "claude_code", label: "Claude Code", plugin_id: "anthropic" }],
  }),
}));

import { ModelSelector } from "./ModelSelector";
import { loadModelsCatalog } from "../hooks/modelsCatalogCache";

beforeEach(async () => {
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  await loadModelsCatalog({ force: true });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// Dec 9 2026: the picker on Claude Code stopped at High while Claude's own offered Extra and Max.
it("a coding agent's own effort levels win over the same model's API row", async () => {
  const snapped = vi.fn();
  const { container } = render(
    <ModelSelector selectedModel="claude-fable-5-2" setSelectedModel={() => undefined} codingAgent="claude_code"
      setCodingAgent={() => undefined} thinkingEffort="max" onEffortChange={snapped} />,
  );
  await act(async () => {});
  await act(async () => {});
  expect(container.querySelector(".model-selector-btn")!.getAttribute("title")).toBe("Claude Code · Claude Fable 5.2 · Max");
  expect(snapped).not.toHaveBeenCalled(); // Max is in the menu: never snapped back to Off
});
