import { describe, expect, it } from "vitest";

import type { ChatTurn } from "./chatMessageGroups";
import {
  flattenPeekText,
  indexAtOffset,
  peekLinesForTurn,
  turnOffsetsFromChunkHeights,
  peekTickLayout,
} from "./chatScrollPeek";

function turn(query: string, reply: string, more = ""): ChatTurn {
  return {
    id: `turn-${query}`,
    query: { kind: "bubble", id: query, role: "user", text: query },
    responses: [
      { kind: "bubble", id: `${query}-a`, role: "assistant", text: reply },
      ...(more ? [{ kind: "bubble" as const, id: `${query}-b`, role: "assistant" as const, text: more }] : []),
    ],
  };
}

describe("chatScrollPeek", () => {
  it("flattens markdown and truncates", () => {
    expect(flattenPeekText("**hello**   world", 20)).toBe("hello world");
    expect(flattenPeekText("a".repeat(80), 10)).toBe(`${"a".repeat(9)}…`);
  });

  it("keeps a link's or colored word's words, never its target", () => {
    expect(flattenPeekText("Higgsfield 1.0.2 is [**published**](ducky:green) on the Store", 80))
      .toBe("Higgsfield 1.0.2 is published on the Store");
    expect(flattenPeekText("see ![shot](a.png) and [docs](https://x.y/z)", 80)).toBe("see shot and docs");
  });

  it("pulls query + first two reply lines off a turn", () => {
    expect(peekLinesForTurn(turn("why css", "it leaked", "I traced paint"))).toEqual({
      query: "why css",
      reply: "it leaked",
      more: "I traced paint",
    });
  });

  it("splits chunk heights across the turns in that chunk", () => {
    expect(turnOffsetsFromChunkHeights([800, 400], 2, 3)).toEqual([0, 400, 800]);
  });

  it("maps a Y onto a turn index", () => {
    expect(indexAtOffset([0, 400, 800], 400)).toBe(1);
    expect(indexAtOffset([0, 400, 800], 799)).toBe(1);
  });

  it("packs ticks at a tight gap instead of stretching the stack", () => {
    expect(peekTickLayout(8, 800, 3, 0)).toEqual({ first: 0, shown: 8, maxFirst: 0, start: (800 - 21) / 2, stackH: 21 });
    expect(peekTickLayout(1, 800, 12, 0)).toEqual({ first: 0, shown: 1, maxFirst: 0, start: 400, stackH: 0 });
  });

  it("shows a run of the dots when they don't all fit, and every dot can be in it", () => {
    const top = peekTickLayout(100, 40, 5, -3);
    expect(top).toMatchObject({ first: 0, shown: 9, maxFirst: 91, stackH: 40 });
    expect(peekTickLayout(100, 40, 5, 500).first).toBe(91);
    expect(peekTickLayout(100, 40, 5, 50).first).toBe(50);
  });
});
