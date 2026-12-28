import { describe, expect, it } from "vitest";
import { isStandaloneToolCard } from "../components/tool-cards/toolCategories";
import { unwrapCodingAgentTool } from "./unwrapCodingAgentTool";

describe("unwrapCodingAgentTool", () => {
  it("passes through normal tools", () => {
    expect(unwrapCodingAgentTool("Read", { path: "a.verse" })).toEqual({
      name: "Read",
      arguments: { path: "a.verse" },
    });
  });

  it("unwraps CallMcpTool to the real MCP tool", () => {
    expect(
      unwrapCodingAgentTool("CallMcpTool", {
        providerIdentifier: "uefn",
        toolName: "workspace_list_verse_errors",
        args: {},
      }),
    ).toEqual({
      name: "workspace_list_verse_errors",
      arguments: {},
    });
  });

  it("unwraps walkthrough so Replay can match", () => {
    expect(
      unwrapCodingAgentTool("CallMcpTool", {
        toolName: "ducky_walkthrough_run",
        args: { tour_id: "app_shell" },
      }),
    ).toEqual({
      name: "ducky_walkthrough_run",
      arguments: { tour_id: "app_shell" },
    });
  });

  it("parses string args JSON", () => {
    expect(
      unwrapCodingAgentTool("call_mcp_tool", {
        tool_name: "workspace_read_file",
        arguments: '{"path":"x.verse"}',
      }),
    ).toEqual({
      name: "workspace_read_file",
      arguments: { path: "x.verse" },
    });
  });

  it("unwraps ducky_call_tool to the flat MCP tool", () => {
    expect(
      unwrapCodingAgentTool("ducky_call_tool", {
        name: "blender_status",
        arguments: { pretty: false },
        description: "check blender",
      }),
    ).toEqual({
      name: "blender_status",
      arguments: { pretty: false },
    });
  });

  it("unwraps Cursor SDK mcp discriminator", () => {
    expect(
      unwrapCodingAgentTool("mcp", {
        providerIdentifier: "uefn",
        toolName: "workspace_read_file",
        args: { path: "a.verse" },
      }),
    ).toEqual({
      name: "workspace_read_file",
      arguments: { path: "a.verse" },
    });
  });

  it("unwraps generic tool name when args carry toolName", () => {
    expect(
      unwrapCodingAgentTool("tool", {
        toolName: "find_devices",
        args: { label_filter: "Player" },
      }),
    ).toEqual({
      name: "find_devices",
      arguments: { label_filter: "Player" },
    });
  });

  it("strips the Claude Code mcp server prefix so web search stays a picture card", () => {
    const unwrapped = unwrapCodingAgentTool("mcp__uefn__web_search", {
      query: "brainrot tukut",
      images: true,
    });
    expect(unwrapped).toEqual({
      name: "web_search",
      arguments: { query: "brainrot tukut", images: true },
    });
    expect(isStandaloneToolCard(unwrapped.name, unwrapped.arguments)).toBe(true);
  });

  it.each([
    "mcp__uefn__web_search", "uefn/web_search", "uefn.web_search", "uefn:web_search", "uefn_web_search", "mcp_uefn_web_search",
    "ducky-1a2b_web_search", "mcp__ducky-1a2b__web_search", "uefn/web search", "web_search (uefn MCP Server)", "WebSearch", "web_search",
  ])("knows Ducky's search as %s", (name) => {
    expect(unwrapCodingAgentTool(name, { query: "x" })).toEqual({ name: "web_search", arguments: { query: "x" } });
    expect(unwrapCodingAgentTool("CallMcpTool", { toolName: name, args: {} }).name).toBe("web_search");
  });

  it.each([["uefn/workspace_read_file", "workspace_read_file"], ["WebFetch", "web_fetch"], ["uefn_popups", "uefn_popups"],
    ["uefn_window_list", "uefn_window_list"], ["uefn_skill", "uefn_skill"], ["ducky_health", "ducky_health"], ["github/search_code", "github/search_code"],
    ["ToolSearch", "ToolSearch"], ["workspace_search", "workspace_search"]])("%s is %s", (name, bare) => {
    expect(unwrapCodingAgentTool(name, {}).name).toBe(bare);
  });

  it("keeps generic tool when there is no inner MCP name", () => {
    expect(unwrapCodingAgentTool("tool", { path: "C:/proj/Content/Verse" })).toEqual({
      name: "tool",
      arguments: { path: "C:/proj/Content/Verse" },
    });
  });
});
