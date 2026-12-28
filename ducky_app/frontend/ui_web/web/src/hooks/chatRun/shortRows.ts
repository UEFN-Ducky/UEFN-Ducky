import type { ChatMessage, ToolCallData } from "../../types/panel";

/**
 * A tool call's long texts stay in the page as their first lines only.
 *
 * A 600-step run kept 54 MB of script heap: a written file's whole text sat on the call's
 * row and again on its result's row, although a card shows neither until it is opened
 * (and a file edit's card never does). The card's "Show full…" button reads the saved call.
 */

/** A text longer than this (characters) is shortened. */
export const LONG_TEXT = 20 * 1024;
const HEAD = 2_000;
/** How the app ends a live result it cut (agent/turn/push.rs). */
const LIVE_CUT = "[truncated — ducky_read_tool_spill]";

/** The first lines of `text`. A plain slice keeps the whole text in memory behind it, so
 *  this is a copy of its own. */
function headOf(text: string): string {
  const head = JSON.parse(JSON.stringify(text.slice(0, HEAD))) as string;
  return `${head}\n… (${Math.round((text.length - HEAD) / 1024)} KB more)`;
}

/** `value` with its long texts shortened; the same object when it has none. */
function shortValue(value: unknown, key = "", depth = 0): unknown {
  if (typeof value === "string") {
    if (value.length <= LONG_TEXT) return value;
    if ((key === "args" || key === "arguments") && /^\s*\{/.test(value)) {
      // A wrapped call's arguments as JSON text: cut in the middle, its card could not read them.
      try {
        return shortValue(JSON.parse(value), "", depth + 1);
      } catch {
        // not JSON after all
      }
    }
    return headOf(value);
  }
  if (!value || typeof value !== "object" || depth > 8) return value;
  let copy: Record<string, unknown> | unknown[] | null = null;
  for (const [k, one] of Object.entries(value)) {
    const short = shortValue(one, k, depth + 1);
    if (short === one) continue;
    copy ??= Array.isArray(value) ? [...value] : { ...value };
    (copy as Record<string, unknown>)[k] = short;
  }
  return copy ?? value;
}

export function shortTool<T extends ToolCallData | undefined>(tool: T): T {
  if (!tool) return tool;
  const next: Partial<ToolCallData> = {};
  const args = shortValue(tool.arguments) as ToolCallData["arguments"];
  if (args !== tool.arguments) {
    next.arguments = args;
    next.argumentsCut = true;
  }
  const { result } = tool;
  if (typeof result === "string" && !tool.resultTruncated) {
    if (result.length > LONG_TEXT) {
      next.result = headOf(result);
      next.resultTruncated = true;
      next.resultBytes = result.length;
    } else if (result.endsWith(LIVE_CUT)) {
      next.resultTruncated = true;
    }
  }
  return Object.keys(next).length ? { ...tool, ...next } : tool;
}

/** The rows with every tool's long texts shortened; the same array when none is long. */
export function shortRows(rows: ChatMessage[]): ChatMessage[] {
  let copy: ChatMessage[] | null = null;
  rows.forEach((row, i) => {
    const tool = shortTool(row.tool);
    if (tool === row.tool) return;
    copy ??= [...rows];
    copy[i] = { ...row, tool };
  });
  return copy ?? rows;
}
