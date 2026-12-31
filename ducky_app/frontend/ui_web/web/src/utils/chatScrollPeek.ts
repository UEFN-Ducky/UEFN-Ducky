import type { ChatTurn } from "./chatMessageGroups";

const PEEK_CHARS = 72;

/** Collapse markdown/whitespace so the peek card stays one line per field. */
export function flattenPeekText(text: string, max = PEEK_CHARS): string {
  // A link or a colored word ("[published](ducky:green)") keeps only its words.
  const flat = (text || "")
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/[`*_#>\[\]()]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  if (flat.length <= max) return flat;
  return `${flat.slice(0, Math.max(1, max - 1))}…`;
}

export type ChatScrollPeekLines = {
  query: string;
  reply: string;
  more: string;
};

export function peekLinesForTurn(turn: ChatTurn): ChatScrollPeekLines {
  const query =
    turn.query?.kind === "bubble" && turn.query.role === "user"
      ? flattenPeekText(turn.query.text)
      : "";
  const texts: string[] = [];
  for (const row of turn.responses) {
    if (row.kind === "bubble" && row.text.trim()) {
      texts.push(flattenPeekText(row.text));
    } else if (row.kind === "bubble" && row.thinking?.trim()) {
      texts.push(flattenPeekText(row.thinking));
    } else if (row.kind === "tool") {
      texts.push(flattenPeekText(row.intent.tool?.name || "tool"));
    } else if (row.kind === "activity") {
      texts.push(row.items.length === 1 ? "1 tool" : `${row.items.length} tools`);
    }
    if (texts.length >= 2) break;
  }
  return { query, reply: texts[0] ?? "", more: texts[1] ?? "" };
}

/** Content Y of each turn, splitting measured chunk heights evenly across their turns. */
export function turnOffsetsFromChunkHeights(
  heights: readonly number[],
  turnsPerChunk: number,
  turnCount: number,
): number[] {
  const offsets: number[] = [];
  let y = 0;
  for (let t = 0; t < turnCount; t++) {
    offsets.push(y);
    const chunk = Math.floor(t / turnsPerChunk);
    const inChunk = Math.min(turnsPerChunk, turnCount - chunk * turnsPerChunk);
    const h = heights[chunk] ?? 0;
    y += inChunk > 0 ? h / inChunk : 0;
  }
  return offsets;
}

export function indexAtOffset(offsets: readonly number[], y: number): number {
  if (offsets.length === 0) return -1;
  let i = 0;
  while (i < offsets.length - 1 && offsets[i + 1] <= y) i++;
  return i;
}

export type PeekTickLayout = {
  /** Index of the first dot shown, and how many are. */
  first: number;
  shown: number;
  /** The highest `first` there is (0: they all fit). */
  maxFirst: number;
  /** Top of the first dot, and the height from the first to the last. */
  start: number;
  stackH: number;
};

/** Dots at a fixed pitch, centered. When they don't all fit, the run of them that starts at
 *  `first`: every message keeps its own dot, none is thinned out. */
export function peekTickLayout(count: number, trackPx: number, gapPx: number, first: number): PeekTickLayout {
  if (count <= 0 || trackPx <= 0) return { first: 0, shown: 0, maxFirst: 0, start: 0, stackH: 0 };
  const shown = Math.min(count, Math.floor(trackPx / gapPx) + 1);
  const maxFirst = count - shown;
  const stackH = (shown - 1) * gapPx;
  return { first: Math.min(maxFirst, Math.max(0, first)), shown, maxFirst, start: (trackPx - stackH) / 2, stackH };
}
