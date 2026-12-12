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

/** What stays gliding, by keyframes name, and why: a fast glide would hop visibly at 20
 *  steps a second, and the rest are on screen briefly or in one rare view. An animation that
 *  runs while agents work does not belong here: give it steps in ticking.css. */
const GLIDING: Record<string, string> = {
  "aw-edge-travel": "an arrow travelling a workflow wire, a fast glide",
  "verse-tr-slide": "an indeterminate progress bar, a fast glide",
  "update-lock-indeterminate": "an indeterminate progress bar, a fast glide",
  "effort-flame-slide": "the open model menu only",
  "effort-fire-glow": "the open model menu only",
  "ducky-parade-march": "the ducky parade",
  "ducky-parade-bounce": "the ducky parade",
  "ducky-waddle": "the ducky profile window",
  "voice-orb-ripple": "the voice overlay's orb: large, and the thing being watched",
  "voice-orb-breathe": "the voice overlay's orb",
  "voice-orb-ping": "the voice overlay's orb",
  "ds-skel-shimmer": "Store placeholders, for seconds",
  "showme-pulse": "the walkthrough ring",
  "setup-wizard-bob": "the first-run wizard",
  "setup-scene-waddle": "the first-run wizard",
  "setup-scene-flow": "the first-run wizard",
  "setup-scene-lit": "the first-run wizard",
  "setup-scene-halo": "the first-run wizard",
  "setup-scene-bob": "the first-run wizard",
  "setup-scene-walk": "the first-run wizard",
  "setup-duck-sway": "the first-run wizard",
};

/** What the compositor animates by itself; anything else in an endless animation is
 *  repainted on the page thread at every screen refresh. */
const COMPOSITED = new Set(["transform", "opacity", "translate", "rotate", "scale", "animation-timing-function"]);

/** The properties a keyframes block sets that the compositor cannot animate. */
function paintedProperties(keyframes: string): string[] {
  const names = [...keyframes.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/(?:^|[;{\s])([a-z-]+)\s*:/g)].map(([, name]) => name);
  return [...new Set(names)].filter((name) => !COMPOSITED.has(name));
}

/** Endless animations that still paint, and why each may: on screen briefly or in one rare
 *  view. One that stays on while the window is in use gets fixed instead. */
const PAINTED: Record<string, string> = {
  "ds-skel-shimmer": "Store placeholders, for seconds",
  "setup-scene-flow": "the first-run wizard",
  "setup-scene-halo": "the first-run wizard",
  "effort-fire-glow": "the open model menu only",
  "showme-pulse": "the walkthrough ring",
  "aw-edge-travel": "workflow wire arrows: 27% of a core with ten wires in view, still to fix",
};

describe("endless indicators step on the beat", () => {
  const styles = join(SRC, "theme", "styles");

  it("ticking.css is the last stylesheet", () => {
    expect(readFileSync(join(styles, "index.css"), "utf-8").trim().endsWith('@import "./ticking.css";')).toBe(true);
  });

  it("every endless animation steps, or is on the list of what stays gliding", () => {
    const tickingFile = join(styles, "ticking.css");
    const stepsFor = new Set<string>();
    for (const { selector, body } of rules(readFileSync(tickingFile, "utf-8"))) {
      if (!/animation-timing-function:\s*steps\(\d+\)/.test(body)) continue;
      for (const one of selector.split(",")) stepsFor.add(one.trim().replace(/^:root /, ""));
    }
    const sheets = cssFiles(SRC).filter((file) => file !== tickingFile).map((file) => ({ file, css: readFileSync(file, "utf-8") }));
    const frames = new Map<string, string>();
    for (const { css } of sheets) for (const [name, body] of scan(css).frames) frames.set(name, body);

    const gliding: string[] = [];
    const stepped = new Set<string>();
    const listed = new Set<string>();
    for (const { file, css } of sheets) {
      for (const { selector, body } of rules(css)) {
        const decl = body.match(/animation\s*:([^;}]*infinite[^;}]*)/)?.[1];
        if (!decl) continue;
        const selectors = selector.split(",").map((one) => one.trim());
        if (selectors.every((one) => SMOOTH_TURNS.includes(one))) continue;
        // Only the endless ones of a list of animations (a comma inside cubic-bezier() is not a list comma).
        const endless = decl.split(/,(?![^()]*\))/).filter((part) => /\binfinite\b/.test(part));
        const names = endless.flatMap((part) => part.split(/\s+/).filter((word) => frames.has(word)));
        const steppedHere = endless.every((part) => /steps\(|step-(start|end)/.test(part));
        const steppedInKeyframes = names.length > 0 && names.every((name) => /animation-timing-function:\s*steps\(/.test(frames.get(name)!));
        for (const one of selectors) {
          if (stepsFor.has(one)) stepped.add(one);
          if (steppedHere || steppedInKeyframes || stepsFor.has(one)) continue;
          if (names.length && names.every((name) => name in GLIDING)) {
            for (const name of names) listed.add(name);
            continue;
          }
          gliding.push(`${one} (${file.slice(SRC.length + 1)}): ${names.join(", ")}`);
        }
      }
    }
    expect(gliding).toEqual([]);
    // Nothing stale: each selector in ticking.css is an endless animation (or a variant of one,
    // like the flame's nth-child), and each listed name still glides somewhere.
    expect([...stepsFor].filter((one) => !stepped.has(one) && ![...stepped].some((base) => one.startsWith(base)))).toEqual([]);
    expect(Object.keys(GLIDING).filter((name) => !listed.has(name))).toEqual([]);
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

  it("move only what the compositor draws: transform and opacity", () => {
    // A glow animated as box-shadow or filter passed the guard above and was repainted on
    // the page thread at every screen refresh: one finished chat's glow cost a fifth of a
    // core (Dec 2026). A glow is two still layers that cross-fade; a growing ring is a disc
    // that scales (components-inline.css `glow-layer-rest`, `live-chat-pulse`).
    const frames = new Map<string, { body: string; file: string }>();
    const infinite = new Set<string>();
    for (const file of cssFiles(SRC)) {
      const found = scan(readFileSync(file, "utf-8"));
      for (const [name, body] of found.frames) frames.set(name, { body, file });
      for (const name of found.infinite) infinite.add(name);
    }
    const painted = [...infinite]
      .filter((name) => frames.has(name) && !(name in PAINTED))
      .map((name) => ({ name, props: paintedProperties(frames.get(name)!.body), file: frames.get(name)!.file }))
      .filter(({ props }) => props.length > 0)
      .map(({ name, props, file }) => `${name} (${file.slice(SRC.length + 1)}): ${props.join(", ")}`);
    expect(painted).toEqual([]);
    // Nothing stale on the list: each name still runs forever and still paints.
    expect(Object.keys(PAINTED).filter((name) => !infinite.has(name) || !frames.has(name) || paintedProperties(frames.get(name)!.body).length === 0)).toEqual([]);
  });

  it("the guard sees a box-shadow keyframe", () => {
    expect(paintedProperties("0% { box-shadow: 0 0 0 0 red; } 70% { box-shadow: 0 0 0 5px transparent; }")).toEqual(["box-shadow"]);
    expect(paintedProperties("0% { transform: scale(1); opacity: 0.5; animation-timing-function: steps(20); }")).toEqual([]);
  });

  it("the guard sees a content keyframe", () => {
    const { frames, infinite } = scan("a::after{animation: dots 1s steps(4) infinite}@keyframes dots{0%{content:''}100%{content:'...'}}");
    expect(infinite.has("dots") && PAGE_THREAD.test(frames.get("dots")!)).toBe(true);
  });
});
