// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const listed = vi.hoisted(() => ({ models: [] as { id: string; name: string }[], fail: false }));
const api = vi.hoisted(() => new Proxy({} as Record<string, unknown>, {
  get: (_t, key) => {
    if (key === "then") return undefined;
    if (key === "get_models_catalog") return async () => ({ models: [] });
    if (key === "list_coding_agents") {
      return async () => {
        if (listed.fail) throw new Error("timeout");
        return {
          agents: [{
            id: "claude_code", label: "Claude Code", plugin_id: "anthropic", enabled: true, available: true, status: "",
            models: listed.models,
          }],
        };
      };
    }
    return async () => (/^(list|load)_/.test(String(key)) ? [] : {});
  },
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false, requireApi: () => api }));
vi.mock("../hooks/usePluginContributions", () => {
  const contrib = {
    llm_providers: [{ id: "anthropic", label: "Anthropic", plugin_id: "anthropic" }],
    llm_coding_agents: [{ id: "claude_code", label: "Claude Code", plugin_id: "anthropic" }],
  };
  return { usePluginContributions: () => contrib };
});

import { ModelSelector } from "./ModelSelector";
import { loadModelsCatalog } from "../hooks/modelsCatalogCache";

const OLD = { id: "claude-opus-5-5", name: "Claude Opus 5.5" };
const NEW = { id: "claude-opus-5-6", name: "Claude Opus 5.6" };

beforeEach(async () => {
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  listed.models = [OLD];
  listed.fail = false;
  await loadModelsCatalog({ force: true });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

async function openChat() {
  const { container } = render(
    <ModelSelector selectedModel="claude-opus-5-5" setSelectedModel={() => undefined} codingAgent="claude_code"
      setCodingAgent={() => undefined} />,
  );
  await act(async () => {});
  return container.querySelector(".model-selector-btn")!;
}

// Dec 21 2026: a chat open since before Opus 5.6 did not list it; a new chat did.
it("opening the picker in an old chat lists a model that came out since", async () => {
  const button = await openChat();
  listed.models = [NEW, OLD];
  fireEvent.click(button);
  await act(async () => {});
  expect(screen.getByText("Claude Opus 5.6")).toBeTruthy();
});

it("a failed re-read on open keeps the models it had", async () => {
  const button = await openChat();
  listed.fail = true;
  fireEvent.click(button);
  await act(async () => {});
  expect(screen.getAllByText("Claude Opus 5.5").length).toBeGreaterThan(0);
});
