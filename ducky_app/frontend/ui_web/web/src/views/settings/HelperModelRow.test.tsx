// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const fake = vi.hoisted(() => ({
  sections: [] as unknown[],
  api: { plugin_prefs_get_all: vi.fn(), plugin_prefs_set: vi.fn() },
}));

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => fake.api, isRemote: () => false }));
vi.mock("../../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({ settings_sections: fake.sections }) }));

const { HelperModelRow } = await import("./HelperModelRow");
const { patchPluginUiPrefs } = await import("../../hooks/usePluginUiPrefs");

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
      { id: "quickHelperModel", type: "select", default: "haiku", options: [
        { value: "haiku", label: "Haiku" }, { value: "sonnet", label: "Sonnet" }, { value: "opus", label: "Opus" },
      ] },
    ],
  }];
  fake.api.plugin_prefs_get_all.mockResolvedValue({ ok: true, prefs: {} });
  fake.api.plugin_prefs_set.mockResolvedValue({ ok: true });
});

afterEach(() => {
  cleanup();
  patchPluginUiPrefs("anthropic", { quickHelpers: true, quickHelperModel: "haiku" });
  vi.clearAllMocks();
});

it("saves the picked model where the plugin reads it, and keeps the plugin's other settings", () => {
  patchPluginUiPrefs("anthropic", { promptCaching: false });
  render(<HelperModelRow />);
  expect(button().textContent).toContain("Haiku");
  pick(/Sonnet/);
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

it("shows no row without the plugin's setting", () => {
  fake.sections = [];
  const { container } = render(<HelperModelRow />);
  expect(container.innerHTML).toBe("");
});
