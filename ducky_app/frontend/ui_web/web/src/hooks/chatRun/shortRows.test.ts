import { describe, expect, it } from "vitest";

import type { AgentEvent, ChatMessage } from "../../types/panel";
import { unwrapCodingAgentTool } from "../../utils/unwrapCodingAgentTool";
import { chatRunReducer, initialRunState, TRIM_KEEP_ROWS, type RunState } from "./chatRunReducer";
import { LONG_TEXT, shortRows, shortTool } from "./shortRows";

const BIG = `first line\n${"x".repeat(200_000)}`;
const event = (e: object) => ({ type: "agentEvent", event: { run_id: "r", ...e } as AgentEvent }) as const;
const tool = (id: string, args: Record<string, unknown> = {}, result?: string) => ({ id, name: "workspace_write_file", arguments: args, status: "success", result });

describe("a tool call's long texts", () => {
  it("keep their first lines and say so", () => {
    const short = shortTool(tool("a", { path: "a.ts", content: BIG }, BIG));
    expect(short.arguments.path).toBe("a.ts");
    expect(String(short.arguments.content)).toMatch(/^first line\nx+\n… \(193 KB more\)$/);
    expect(short).toMatchObject({ argumentsCut: true, resultTruncated: true, resultBytes: BIG.length });
    expect(short.result!.length).toBeLessThan(3000);
    expect(shortTool(short)).toBe(short);
  });

  it("are left alone, the same objects, when none is long", () => {
    const rows: ChatMessage[] = [{ id: 1, role: "tool", text: "", tool: tool("a", { content: "x".repeat(LONG_TEXT) }, "ok") }];
    expect(shortRows(rows)).toBe(rows);
  });

  it("inside a wrapped call are found, and the call can still be read", () => {
    const nested = shortTool({ name: "ducky_call_tool", arguments: { name: "x", arguments: { list: [{ body: BIG }] } } });
    expect(JSON.stringify(nested).length).toBeLessThan(3000);
    const asText = shortTool({ name: "CallMcpTool", arguments: { toolName: "x", args: JSON.stringify({ path: "a.ts", content: BIG }) } });
    expect(unwrapCodingAgentTool(asText.name, asText.arguments).arguments.path).toBe("a.ts");
  });

  it("a result the app cut on the way is marked, so its card offers the rest", () => {
    expect(shortTool(tool("a", {}, "abc\n… [truncated — ducky_read_tool_spill]"))).toMatchObject({ resultTruncated: true });
  });

  it("come in short from live events and from saved rows", () => {
    let s = chatRunReducer(initialRunState, event({ type: "tool", text: "", tool: tool("a", { content: BIG }) }));
    s = chatRunReducer(s, event({ type: "tool_done", success: true, text: "", tool: tool("a", { content: BIG }, BIG) }));
    expect(JSON.stringify(s.messages).length).toBeLessThan(8000);
    const loaded = chatRunReducer(initialRunState, { type: "loaded", rows: [{ id: 9, role: "success", text: "", tool: tool("b", { content: BIG }) }] });
    expect(loaded.messages[0].tool?.argumentsCut).toBe(true);
    const older = chatRunReducer(loaded, { type: "older", rows: [{ id: 1, role: "success", text: "", tool: tool("c", { content: BIG }) }] });
    expect(older.messages[0].tool?.argumentsCut).toBe(true);
  });
});

/** A turn of `n` steps: a line of text, the call and its result, as the saved chat holds it. */
const savedTurn = (n: number): ChatMessage[] => [
  { id: 0, role: "user", text: "build it" },
  ...Array.from({ length: n }, (_, i): ChatMessage[] => [
    { id: 100 + i * 3, role: "assistant", text: `Step ${i}` },
    { id: 101 + i * 3, role: "tool", text: "", tool: tool(`t${i}`) },
    { id: 102 + i * 3, role: "success", text: "", tool: tool(`t${i}`, {}, "ok") },
  ]).flat(),
];
function live(s: RunState, from: number, to: number): RunState {
  for (let i = from; i < to; i++) {
    s = chatRunReducer(s, event({ type: "text_delta", text: `Step ${i}` }));
    s = chatRunReducer(s, event({ type: "tool", text: "", tool: tool(`t${i}`) }));
    s = chatRunReducer(s, event({ type: "tool_done", success: true, text: "", tool: tool(`t${i}`, {}, "ok") }));
  }
  return s;
}
const shown = (s: RunState) => s.messages.map((m) => (m.tool ? `${m.role}:${m.tool.id}` : m.text));

describe("a hidden pane with a turn running", () => {
  const running = () => live(chatRunReducer(chatRunReducer(initialRunState, { type: "send", text: "build it" }), { type: "sendAccepted", runId: "r" }), 0, 100);

  it("keeps its newest rows, and the saved ones come back above them once", () => {
    const trimmed = chatRunReducer(running(), { type: "trim" });
    expect(trimmed.messages).toHaveLength(TRIM_KEEP_ROWS);
    // The saved copy lags two steps behind; two more ran meanwhile.
    const back = chatRunReducer(live(trimmed, 100, 102), { type: "loaded", rows: savedTurn(98) });
    expect(shown(back)).toEqual(shown({ ...back, messages: savedTurn(102) }));
    expect(back.trimmed).toBe(false);
    expect(back.status).toBe("running");
  });

  it("keeps what it has when the saved copy shares no call with it yet", () => {
    const trimmed = chatRunReducer(running(), { type: "trim" });
    const back = chatRunReducer(trimmed, { type: "loaded", rows: savedTurn(3) });
    expect(back.trimmed).toBe(true);
    expect(shown(back).slice(-3)).toEqual(["Step 99", "tool:t99", "success:t99"]);
    expect(shown(chatRunReducer(back, { type: "loaded", rows: savedTurn(100) }))).toEqual(shown({ ...back, messages: savedTurn(100) }));
  });

  it("is left alone when idle, short, or its reader scrolled up", () => {
    const s = running();
    const up = chatRunReducer(s, { type: "atBottom", atBottom: false });
    expect(chatRunReducer(up, { type: "trim" })).toBe(up);
    const few = live(initialRunState, 0, 3);
    expect(chatRunReducer(few, { type: "trim" })).toBe(few);
    const idle = { ...s, status: "idle" as const };
    expect(chatRunReducer(idle, { type: "trim" })).toBe(idle);
  });
});
