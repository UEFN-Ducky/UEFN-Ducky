import { expect, it, vi } from "vitest";
import { pluginUiInstance, registerOpenPluginUiTab, requestOpenPluginUiTab } from "./openPluginUiTab";

it("a Browser window opens by its own instance id; a bad id opens the panel's own tab", () => {
  expect(pluginUiInstance({ instance: "w1a2b3" })).toBe("w1a2b3");
  expect(pluginUiInstance({ instance: "W1" })).toBe("w1");
  expect(pluginUiInstance({ instance: "../plugin:discord" })).toBe("");
  expect(pluginUiInstance({ instance: "x".repeat(13) })).toBe("");
  expect(pluginUiInstance()).toBe("");
});

it("two windows of the same panel opened back to back are two opens, not one", () => {
  const opener = vi.fn();
  const unregister = registerOpenPluginUiTab(opener);
  requestOpenPluginUiTab("browser", "browser", undefined, { instance: "a1" });
  requestOpenPluginUiTab("browser", "browser", undefined, { instance: "b2" });
  requestOpenPluginUiTab("browser", "browser", undefined, { instance: "b2" }); // a double click
  expect(opener.mock.calls.map((c) => c[3]?.instance)).toEqual(["a1", "b2"]);
  unregister();
});
