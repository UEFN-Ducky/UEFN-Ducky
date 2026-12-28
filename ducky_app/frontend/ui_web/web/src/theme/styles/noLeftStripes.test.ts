import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const SRC = join(process.cwd(), "src"); // vitest runs in the web folder

/** Thin lines that may stay: they part two panels, columns or groups of buttons, or are a resize handle. */
const DIVIDERS = [
  ".ask-menu-col + .ask-menu-col",
  ".plugin-chat-dock--right",
  ".catalog-slide-row-actions",
  ".chat-column-resize-handle--right",
  ".editor-tab + .editor-tab",
  ".focus-row-group + .focus-row-group",
  ".sidebar-search-replace-actions",
  ".sidebar-search-toggles",
  ".usage-metric + .usage-metric",
  ".sandbox-tab__pane",
  ".plan-detail-aside",
  ".settings-view-header-tabs-actions",
  ".plans-tab-row-actions",
];

/** Every rule that draws a line only at the left of something, as `selector: declaration`. */
function leftStripes(css: string): string[] {
  const found: string[] = [];
  for (const [, selector, body] of css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    const name = selector!.trim().replace(/\s+/g, " ");
    for (const declaration of body!.split(";").map((d) => d.trim())) {
      const line = /^border-(?:left|inline-start)(?:-width)?\s*:\s*([\d.]+)(px|r?em)/.exec(declaration);
      const thin = line?.[2] === "px" && Number(line[1]) < 2;
      if (line && Number(line[1]) > 0 && !(thin && DIVIDERS.includes(name))) found.push(`${name}: ${declaration}`);
      if (/^box-shadow\s*:.*inset\s+(?!0(?:px)?\s)[\d.]+(?:px|r?em)\s+0(?:px)?\s+0(?:px)?(?:\s|$)/.test(declaration)) found.push(`${name}: ${declaration}`);
    }
  }
  return found;
}

describe("no line only at the left of anything", () => {
  it("finds a stripe however it is written, and lets a named divider and a plain ring be", () => {
    expect(leftStripes(".a { border-left: 2px solid red; }")).toHaveLength(1);
    expect(leftStripes(".a { border-inline-start: 3px dashed red; }")).toHaveLength(1);
    expect(leftStripes(".a { box-shadow: inset 2px 0 0 var(--accent); }")).toHaveLength(1);
    expect(leftStripes("@media (x) { .a { border-left-width: 0.2em } }")).toHaveLength(1);
    expect(leftStripes(".new { border-left: 1px solid red; }")).toHaveLength(1);
    expect(leftStripes(".sandbox-tab__pane { border-left: 1px solid red; }")).toEqual([]);
    expect(leftStripes(".a { border-left: 0; box-shadow: inset 0 0 0 1px red; } /* .b { border-left: 2px } */")).toEqual([]);
  });

  it("holds for every style sheet of Ducky", () => {
    const sheets = readdirSync(SRC, { recursive: true, encoding: "utf8" }).filter((file) => file.endsWith(".css"));
    expect(sheets.length).toBeGreaterThan(50);
    const found = sheets.flatMap((file) => leftStripes(readFileSync(join(SRC, file), "utf8")).map((stripe) => `${file} ${stripe}`));
    expect(found, "mark it with weight, color, a background for the selected row, or room").toEqual([]);
  });
});
