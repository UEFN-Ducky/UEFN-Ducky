// @vitest-environment node
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { Icons } from "../../icons/Icons";

/**
 * An infinite animation of `content` (or of layout like width/height/top/left) runs on the
 * page thread: the window recalculated style every frame for as long as an agent ran
 * (Nov 2026, ~100 recalcs/s at 10 agents). Infinite animations may move only transform,
 * opacity and the like, which the compositor runs.
 */
const SRC = join(__dirname, "..", "..");
const PAGE_THREAD = /(^|[;{\s])(content|width|height|top|left|right|bottom|margin[\w-]*|padding[\w-]*)\s*:/;

function cssFiles(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return name === "node_modules" ? [] : cssFiles(path);
    return name.endsWith(".css") ? [path] : [];
  });
}

/** keyframe name -> its body, and the names some rule runs forever. */
function scan(css: string): { frames: Map<string, string>; infinite: Set<string> } {
  const frames = new Map<string, string>();
  const re = /@keyframes\s+([\w-]+)\s*\{/g;
  for (let m = re.exec(css); m; m = re.exec(css)) {
    let depth = 1;
    let i = re.lastIndex;
    while (i < css.length && depth > 0) depth += css[i] === "{" ? 1 : css[i] === "}" ? -1 : 0, i += 1;
    frames.set(m[1], css.slice(re.lastIndex, i - 1));
  }
  const infinite = new Set<string>();
  for (const decl of css.match(/animation\s*:[^;}]*infinite[^;}]*/g) ?? []) {
    for (const word of decl.replace(/^animation\s*:/, "").split(/[\s,]+/)) infinite.add(word);
  }
  return { frames, infinite };
}

/** Each innermost rule: its selector and its declarations (comments removed). */
function rules(css: string): Array<{ selector: string; body: string }> {
  return [...css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(([, selector, body]) => ({
    selector: selector.trim().replace(/\s+/g, " "),
    body,
  }));
}

/** Icons that turn as themselves for a short while: a refresh arrow, the set-up scene. */
const SMOOTH_TURNS = [".verse-problems-refresh-btn.is-spinning svg", ".ds-tool.is-spinning svg", ".setup-scene-spin"];

describe("busy rings tick", () => {
  const style = (name: string) => readFileSync(join(SRC, "theme", "styles", name), "utf-8");

  it("a ring is the dash mask, turned an eighth every 100 ms", () => {
    const global = style("global.css");
    for (const mask of ["--tick-ring", "--tick-ring-bold"]) {
      expect(global, mask).toMatch(new RegExp(`${mask}:\\s*url\\("data:image/svg\\+xml,`));
    }
    const rings = [
      ["components-inline.css", ".sidebar-agent-spinner", "--tick-ring"],
      ["global.css", ".verse-problems-spinner", "--tick-ring-bold"],
      ["terminal.css", ".terminal-header-item-spinner", "--tick-ring-bold"],
    ];
    for (const [file, selector, mask] of rings) {
      const body = rules(style(file)).find((rule) => rule.selector === selector)?.body;
      expect(body, selector).toMatch(new RegExp(`[^-]mask:\\s*var\\(${mask}\\)`));
      expect(body, selector).toMatch(/animation:\s*[\w-]+ 0\.8s steps\(8\) infinite/);
    }
  });

  it("the busy glyph is the same eight dashes", () => {
    expect(renderToStaticMarkup(createElement(Icons.Spinner)).match(/<path /g)?.length).toBe(8);
  });

  it("every endless full turn hops, except icons that turn as themselves", () => {
    // A ring that glides is redrawn on every screen refresh, and its hop lands off the beat.
    const sheets = cssFiles(SRC).map((file) => ({ file, css: readFileSync(file, "utf-8") }));
    const frames = new Map<string, string>();
    for (const { css } of sheets) for (const [name, body] of scan(css).frames) frames.set(name, body);
    const gliding: string[] = [];
    const smooth = new Set<string>();
    for (const { file, css } of sheets) {
      for (const { selector, body } of rules(css)) {
        const decl = body.match(/animation\s*:([^;}]*infinite[^;}]*)/)?.[1];
        if (!decl || /steps\(/.test(decl)) continue;
        const turns = decl.split(/[\s,]+/).some((word) => /rotate\(360deg\)/.test(frames.get(word) ?? ""));
        const allowed = selector.split(",").every((one) => SMOOTH_TURNS.includes(one.trim()));
        if (turns && !allowed) gliding.push(`${selector} (${file.slice(SRC.length + 1)})`);
        if (turns && allowed) for (const one of selector.split(",")) smooth.add(one.trim());
      }
    }
    expect(gliding).toEqual([]);
    // The scan really finds full turns: each listed icon was seen gliding.
    expect([...smooth].sort()).toEqual([...SMOOTH_TURNS].sort());
  });
});

describe("infinite CSS animations", () => {
  it("never animate content or layout (the page thread)", () => {
    const frames = new Map<string, { body: string; file: string }>();
    const infinite = new Set<string>();
    for (const file of cssFiles(SRC)) {
      const found = scan(readFileSync(file, "utf-8"));
      for (const [name, body] of found.frames) frames.set(name, { body, file });
      for (const name of found.infinite) infinite.add(name);
    }
    const bad = [...infinite]
      .filter((name) => frames.has(name) && PAGE_THREAD.test(frames.get(name)!.body.replace(/\/\*[\s\S]*?\*\//g, "")))
      .map((name) => `${name} (${frames.get(name)!.file.slice(SRC.length + 1)})`);
    expect(bad).toEqual([]);
  });

  it("pause under :root.app-idle and :root.app-hidden (one global rule each)", () => {
    const anyInfinite = cssFiles(SRC).some((file) => scan(readFileSync(file, "utf-8")).infinite.size > 0);
    expect(anyInfinite).toBe(true);
    const global = readFileSync(join(SRC, "theme", "styles", "global.css"), "utf-8");
    for (const cls of ["app-idle", "app-hidden"]) {
      const rule = new RegExp(`:root\\.${cls} \\*,\\s*:root\\.${cls} \\*::before,\\s*:root\\.${cls} \\*::after\\s*\\{([^}]*)\\}`);
      expect(global.match(rule)?.[1], cls).toMatch(/animation-play-state:\s*paused\s*!important/);
    }
  });

  it("the composer flame flickers only while its chat runs", () => {
    const css = readFileSync(join(SRC, "theme", "styles", "components-inline.css"), "utf-8");
    expect(css).toMatch(/\.model-selector-btn-fire > span \{[^}]*animation-play-state:\s*paused/);
    expect(css).toMatch(/\.chat-pane-root--running \.model-selector-btn-fire > span \{[^}]*animation-play-state:\s*running/);
  });

  it("the guard sees a content keyframe", () => {
    const { frames, infinite } = scan("a::after{animation: dots 1s steps(4) infinite}@keyframes dots{0%{content:''}100%{content:'...'}}");
    expect(infinite.has("dots") && PAGE_THREAD.test(frames.get("dots")!)).toBe(true);
  });
});
