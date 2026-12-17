import { expect, it } from "vitest";

import { pluginAssetPath } from "./constants";

it("a plugin asset URL is the same on every mount, so the file stays cached", () => {
  const first = pluginAssetPath("my-skin", "/skin.js");
  expect(first).toMatch(/^plugin-ui\/my-skin\/skin\.js\?t=\d+$/);
  expect(pluginAssetPath("my-skin", "skin.js")).toBe(first);
});
