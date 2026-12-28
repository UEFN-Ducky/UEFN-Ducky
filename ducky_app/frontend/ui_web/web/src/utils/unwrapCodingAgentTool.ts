/** Ducky's own server as agents write it before a tool's name: `uefn/`, `uefn.`, `uefn:`, `ducky-1a2b/`. */
const DUCKY_SERVER = /^(?:uefn(?:-ducky)?|ducky(?:-[\w-]+)?)[/.:](?=\w+$|web (?:search|fetch)$)/i;
/** Joined with one underscore (`uefn_web_search`, `mcp_uefn_web_search`). Only before a name that is
 *  a Ducky tool's: `uefn_popups` and `uefn_window_list` are whole names. */
const JOINED_SERVER = /^(?:mcp_)?(?:uefn(?:-ducky)?|ducky-[a-z0-9-]+)[_-](?=(?:web|workspace|ducky|sandbox|skill|project_memory)_)/i;
const SERVER_SUFFIX = /\s*\((?:uefn|ducky)[\w-]* mcp server\)$/i;

/** The bare tool name the cards match, whatever the agent calls it: Claude Code writes
 *  `mcp__uefn__web_search`, Codex `uefn/web_search`. An agent's own web tools (`WebSearch`,
 *  `WebFetch`) get the name of Ducky's, so they look the same. */
export function stripMcpServerPrefix(name: string): string {
  const bare = name.replace(SERVER_SUFFIX, "").replace(/^mcp__.+?__/i, "").replace(DUCKY_SERVER, "").replace(JOINED_SERVER, "");
  const web = /^web[ _-]?(search|fetch)$/i.exec(bare);
  return web ? `web_${web[1]!.toLowerCase()}` : bare;
}

/**
 * Cursor Composer / SDK often wraps MCP calls as CallMcpTool / mcp / tool
 * { toolName, args } instead of emitting the real tool name.
 * Ducky's embedded agent uses ducky_call_tool { name, arguments } the same way.
 * Unwrap so tool cards (Read, walkthrough Replay, verse, …) still match.
 */
export function unwrapCodingAgentTool(
  name: string,
  args: Record<string, unknown> | undefined | null,
): { name: string; arguments: Record<string, unknown> } {
  const n = stripMcpServerPrefix((name || "").trim() || "tool");
  const a =
    args && typeof args === "object" && !Array.isArray(args)
      ? (args as Record<string, unknown>)
      : {};
  const isDuckyWrap = n === "ducky_call_tool";
  const isCursorWrap =
    n === "CallMcpTool" || n === "call_mcp_tool" || n === "mcp" || n === "tool";
  if (!isCursorWrap && !isDuckyWrap) {
    return { name: n, arguments: a };
  }
  const inner = String(
    isDuckyWrap ? (a.name ?? "") : (a.toolName ?? a.tool_name ?? ""),
  ).trim();
  if (!inner) return { name: n, arguments: a };

  const nested = isDuckyWrap ? a.arguments : (a.args ?? a.arguments);
  let innerArgs: Record<string, unknown> = {};
  if (nested && typeof nested === "object" && !Array.isArray(nested)) {
    innerArgs = nested as Record<string, unknown>;
  } else if (typeof nested === "string" && nested.trim()) {
    try {
      const parsed = JSON.parse(nested) as unknown;
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        innerArgs = parsed as Record<string, unknown>;
      }
    } catch {
      /* keep empty */
    }
  }
  return { name: stripMcpServerPrefix(inner), arguments: innerArgs };
}
