// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const fake = vi.hoisted(() => ({
  sections: [] as unknown[],
  api: { plugin_prefs_get_all: vi.fn(), plugin_prefs_set: vi.fn(), list_coding_agents: vi.fn() },
  push: (_event: { type: string }) => {},
}));

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => fake.api, isRemote: () => false }));
vi.mock("../../hooks/onApiReady", () => ({ onApiReady: (cb: () => void) => (cb(), () => {}) }));
vi.mock("../../hooks/usePanelPushBus", () => ({
  installPanelPushBus: () => {},
  subscribePanelPush: (cb: typeof fake.push) => ((fake.push = cb), () => {}),
}));
vi.mock("../../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({ settings_sections: fake.sections }) }));

const { HelperModelRow } = await import("./HelperModelRow");
const { patchPluginUiPrefs } = await import("../../hooks/usePluginUiPrefs");
const { clearCachedCodingAgents } = await import("../../hooks/codingAgentsCache");

const claude = (...models: [string, string][]) => ({
  agents: [
    { id: "codex", label: "Codex", models: [{ id: "gpt-x", name: "GPT X" }] },
    { id: "claude_code", label: "Claude Code", models: models.map(([id, name]) => ({ id, name })) },
  ],
});

const NAME = "Sub-agents (quick helpers)";
const button = () => screen.getByRole("button", { name: NAME });
const pick = (name: RegExp) => {
  fireEvent.click(button());
  fireEvent.click(screen.getByRole("radio", { name }));
};

beforeEach(() => {
  fake.sections = [{
    id: "quick-helpers", tab: "LLMs", plugin_id: "anthropic",
    properties: [
      { id: "quickHelpers", type: "boolean", default: true },
      { id: "quickHelperModel", type: "select", default: "haiku", options_agent: "claude_code", options: [
        { value: "haiku", label: "Newest Haiku" }, { value: "sonnet", label: "Newest Sonnet" }, { value: "opus", label: "Newest Opus" },
      ] },
    ],
  }];
  fake.api.plugin_prefs_get_all.mockResolvedValue({ ok: true, prefs: {} });
  fake.api.plugin_prefs_set.mockResolvedValue({ ok: true });
  fake.api.list_coding_agents.mockResolvedValue(claude(["claude-sonnet-5-6", "Claude Sonnet 5.6"], ["claude-sonnet-5-5", "Claude Sonnet 5.5"]));
});

afterEach(() => {
  cleanup();
  clearCachedCodingAgents();
  patchPluginUiPrefs("anthropic", { quickHelpers: true, quickHelperModel: "haiku" });
  vi.clearAllMocks();
});

it("saves the picked model where the plugin reads it, and keeps the plugin's other settings", () => {
  patchPluginUiPrefs("anthropic", { promptCaching: false });
  render(<HelperModelRow />);
  expect(button().textContent).toContain("Haiku");
  pick(/Newest Sonnet/);
  expect(fake.api.plugin_prefs_set).toHaveBeenLastCalledWith("anthropic", expect.objectContaining({ promptCaching: false, quickHelpers: true, quickHelperModel: "sonnet" }));
  expect(button().textContent).toContain("Sonnet");
});

it("turns helpers off and, with a model picked, on again", () => {
  render(<HelperModelRow />);
  pick(/^Off/);
  expect(fake.api.plugin_prefs_set).toHaveBeenLastCalledWith("anthropic", expect.objectContaining({ quickHelpers: false }));
  expect(button().textContent).toContain("Off");
  pick(/Opus/);
  expect(fake.api.plugin_prefs_set).toHaveBeenLastCalledWith("anthropic", expect.objectContaining({ quickHelpers: true, quickHelperModel: "opus" }));
});

it("lists every Claude model by exact version, saves its id, and follows the live list", async () => {
  render(<HelperModelRow />);
  fireEvent.click(button());
  await screen.findByRole("radio", { name: /Claude Sonnet 5\.6/ });
  expect(screen.queryByRole("radio", { name: /GPT X/ })).toBeNull();
  fireEvent.click(screen.getByRole("radio", { name: /Claude Sonnet 5\.5/ }));
  expect(fake.api.plugin_prefs_set).toHaveBeenLastCalledWith("anthropic", expect.objectContaining({ quickHelperModel: "claude-sonnet-5-5" }));
  expect(button().textContent).toContain("Claude Sonnet 5.5");
  // A new version comes out and the picked one leaves the list: the pick stays what it was.
  fake.api.list_coding_agents.mockResolvedValue(claude(["claude-sonnet-6", "Claude Sonnet 6"]));
  await act(async () => fake.push({ type: "coding_agents_updated" }));
  expect(button().textContent).toContain("claude-sonnet-5-5");
  if (!screen.queryByRole("radio", { name: /Newest Opus/ })) fireEvent.click(button());
  expect(screen.getByRole("radio", { name: /Claude Sonnet 6/ })).toBeTruthy();
});

it("shows no row without the plugin's setting", () => {
  fake.sections = [];
  const { container } = render(<HelperModelRow />);
  expect(container.innerHTML).toBe("");
});
