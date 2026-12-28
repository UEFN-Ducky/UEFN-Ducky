import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { contrastRatio } from "./colorUtils";
import { CHAT_COLOR_TOKENS } from "./chatAppearanceTokens";
import { defaultFoundation } from "./defaultTokens";
import { ALL_TOKEN_IDS, computeCssVars } from "./tokenEngine";

const vars = (overrides: Record<string, string> = {}) =>
  computeCssVars({ foundation: defaultFoundation(), overrides, statusOverrides: {} });

describe("the color of the answer to the person's message", () => {
  it("is the full text color while other replies stay soft", () => {
    expect(vars()["chat-answer-color"]).toBe(vars().fg);
    expect(vars()["chat-body-color"]).toBe(vars()["fg-dim"]);
  });

  it("stays apart from the softer replies on a light theme, and both are easy to read", () => {
    const foundation = { ...defaultFoundation(), bg: "#ffffff", surface: "#f4f4f5", text: "#18181b" };
    const light = computeCssVars({ foundation, overrides: {}, statusOverrides: {} });
    expect(light["chat-answer-color"]).toBe("#18181b");
    const [answer, reply, muted] = ["chat-answer-color", "chat-body-color", "muted"].map((id) => contrastRatio(light[id]!, "#ffffff"));
    expect(answer).toBeGreaterThan(reply! * 1.8);
    expect(reply).toBeGreaterThan(muted!);
    expect(muted).toBeGreaterThan(4.5);
  });

  it("is marked by color and room only: no line, box or ground", () => {
    const css = readFileSync("src/theme/styles/chat.css", "utf8"); // vitest runs in the web folder
    const rule = /\.is-answer \{([^}]*)\}/.exec(css)?.[1] ?? "";
    expect(rule).toContain("--chat-body-color");
    expect(rule).toMatch(/margin: \d+px 0 \d+px/);
    expect(rule).not.toMatch(/border|shadow|background|outline|padding/);
  });

  it("follows the person's own response text, unless they set it too", () => {
    expect(vars({ "chat-body-color": "#112233" })["chat-answer-color"]).toBe("#112233");
    const both = vars({ "chat-body-color": "#112233", "chat-answer-color": "#445566" });
    expect(both["chat-answer-color"]).toBe("#445566");
    expect(both["chat-body-color"]).toBe("#112233");
  });

  it("is an Appearance entry beside Response text", () => {
    const names = CHAT_COLOR_TOKENS.filter((token) => token.group === "text").map((token) => token.name);
    expect(names.slice(0, 2)).toEqual(["Response text", "Answer to your message"]);
    expect(ALL_TOKEN_IDS).toContain("chat-answer-color");
  });
});
