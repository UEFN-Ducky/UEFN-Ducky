// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { installFieldNames } from "./fieldNames";

describe("installFieldNames", () => {
  it("names every field that has neither an id nor a name, now and later", async () => {
    document.body.innerHTML = '<input id="kept"><input name="own"><textarea></textarea><input type="radio"><input type="radio">';
    const watch = installFieldNames();
    const late = document.createElement("div");
    late.innerHTML = "<select></select><input>";
    document.body.append(late);
    await Promise.resolve();

    const fields = [...document.querySelectorAll("input, textarea, select")];
    expect(fields.every((f) => f.id || f.getAttribute("name"))).toBe(true);
    expect(document.querySelector("#kept")!.hasAttribute("name")).toBe(false);
    expect(document.querySelector('[name="own"]')).not.toBeNull();
    const radios = [...document.querySelectorAll('input[type="radio"]')].map((r) => r.getAttribute("name"));
    expect(new Set(radios).size).toBe(2);
    watch.disconnect();
  });
});
