import { describe, expect, it } from "vitest";
import { activityPanelTitle, buildActivityLines, formatToolDuration, humanToolLabel, shellActivityText, shortPathName } from "./agentActivity";
import type { ChatMessage } from "../types/panel";

it("uses completion action details in the activity feed", () => {
  const intent = { id: 1, role: "tool", tool: { name: "web_search", arguments: {}, status: "pending" } } as ChatMessage;
  const done = { id: 2, role: "success", tool: { name: "web_search", arguments: { action: { type: "find_in_page" } }, status: "success" } } as unknown as ChatMessage;
  expect(buildActivityLines([intent, done], "")[0].text).toBe("Find in page");
  expect(buildActivityLines([intent], "")[0].text).toBe("Web lookup");
});

describe("humanToolLabel / formatToolDuration", () => {
  it("uses friendly names from the tool-card prototype", () => {
    expect(humanToolLabel("get_all_actors")).toBe("Query Actors");
    expect(humanToolLabel("mcp__uefn__execute_python")).toBe("Editor Python Script");
    expect(humanToolLabel("Skill")).toBe("Agent Knowledge Retrieval");
    expect(humanToolLabel("take_high_res_screenshot")).toBe("Capture Screenshot");
    expect(humanToolLabel("workspace_list_dir")).toBe("List Directories");
    expect(humanToolLabel("ls")).toBe("List Directories");
    expect(humanToolLabel("grep")).toBe("Search File Content");
    expect(humanToolLabel("read")).toBe("Read file");
  });

  it("formats durations like the prototype", () => {
    expect(formatToolDuration(11)).toBe("11ms");
    expect(formatToolDuration(4250)).toBe("4.3s");
  });
});

describe("shell commands in the running status", () => {
  const ps = String.raw`"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -Command ".\.venv\Scripts\python.exe -m pytest tests/test_x.py -q"`;

  it("says what a command does, never the command", () => {
    expect(shellActivityText(ps)).toBe("Running tests");
    expect(shellActivityText("git status --short")).toBe("Checking git");
    expect(shellActivityText("git commit -m wip")).toBe("Committing");
    expect(shellActivityText(`bash -lc 'rg -n "foo" src'`)).toBe("Searching files");
    expect(shellActivityText("Get-Content src/app.ts | Select-Object -First 40")).toBe("Reading files");
    expect(shellActivityText("Get-ChildItem -Recurse src")).toBe("Listing files");
    expect(shellActivityText("npm ci")).toBe("Installing packages");
    expect(shellActivityText("npx tsc --noEmit")).toBe("Building");
    expect(shellActivityText("python tools/gen.py")).toBe("Running a script");
    expect(shellActivityText("whoami")).toBe("Running a command");
  });

  it("prefers the agent's own description", () => {
    expect(shellActivityText("pytest -q", "Run the store tests")).toBe("Run the store tests");
  });

  it("keeps the raw command out of the live title", () => {
    const tool = {
      id: 1,
      role: "tool",
      text: "",
      tool: { name: "PowerShell", arguments: { command: ps }, status: "pending" },
    } as unknown as ChatMessage;
    const title = activityPanelTitle(buildActivityLines([tool], ""), false, 0);
    expect(title).toBe("Running tests");
    expect(title).not.toContain("powershell.exe");
  });

  it("names a file by its short name, never its full path", () => {
    // Oct 22 2026: the live line showed "Look at picture · C:/Users/.../attachments/1792…jpg".
    const path = "C:/Users/someone/AppData/Local/UEFN-Ducky/chats/projects/x/attachments/1792723505876_0_1000008873.jpg";
    const pending = { id: 1, role: "tool", text: "", tool: { name: "mcp__uefn__view_image", arguments: { path }, status: "pending" } } as unknown as ChatMessage;
    const done = { id: 2, role: "success", text: "" } as unknown as ChatMessage;
    expect(activityPanelTitle(buildActivityLines([pending], ""), false, 0)).toBe("Looking at 1792723505876_0_1000008873.jpg");
    expect(buildActivityLines([pending, done], "")[0].text).toBe("Look at picture · 1792723505876_0_1000008873.jpg");
    const read = { ...pending, tool: { name: "workspace_read_file", arguments: { relative_path: "src/components/ChatPane.tsx" }, status: "pending" } } as unknown as ChatMessage;
    expect(buildActivityLines([read], "")[0].text).toBe("Reading ChatPane.tsx");
    expect(shortPathName("a/" + "x".repeat(80) + ".tsx").length).toBeLessThanOrEqual(36);
  });

  it("says what a sandbox tool does to which container, stack or image", () => {
    const line = (name: string, args: Record<string, unknown>, done = false) => {
      const call = { id: 1, role: "tool", text: "", tool: { name, arguments: args, status: "pending" } } as unknown as ChatMessage;
      const result = { id: 2, role: "success", text: "" } as unknown as ChatMessage;
      return buildActivityLines(done ? [call, result] : [call], "")[0].text;
    };
    expect(line("mcp__uefn__sandbox_stack_watch", { name: "web", on: true })).toBe("Watching web");
    expect(line("sandbox_stack_watch", { name: "web", on: false })).toBe("Stack watch · web");
    expect(line("sandbox_stack_watch", { name: "web" }, true)).toBe("Stack watch · web");
    expect(line("sandbox_debug", { name: "shop/api", command: "ps aux" })).toBe("Debugging shop/api");
    expect(line("sandbox_copy_in", { name: "web", path: "work/app.conf", target: "/etc/app.conf" })).toBe("Copying app.conf");
    expect(line("sandbox_publish", { name: "web", port: 8080 })).toBe("Opening a port of web");
    expect(line("sandbox_image_search", { query: "postgres" })).toBe("Search Docker Hub · postgres");
    expect(line("sandbox_image_report", { image: "alpine:3.10", kind: "sbom" })).toBe("Checking alpine:3.10");
    expect(line("sandbox_revisions", { service: "shop/api" })).toBe("Reading revisions of shop/api");
    expect(line("sandbox_models", { action: "list" })).toBe("Local AI models");
    expect(line("sandbox_stack_job", { stack: "shop", service: "api", command: "npm run migrate" })).toBe("Running a job in shop");
    expect(line("sandbox_template", {})).toBe("Sandbox templates");
  });

  it("names the tools an agent picks in plain words, never their code names", () => {
    const pick = (query: string) => buildActivityLines([{ id: 1, role: "tool", text: "", tool: { name: "ToolSearch", arguments: { query }, status: "pending" } } as unknown as ChatMessage], "")[0].text;
    expect(pick("select:mcp__uefn__web_search,mcp__uefn__web_fetch")).toBe("Tool Registry Search · web search, web fetch");
    expect(pick("+slack send")).toBe("Tool Registry Search · +slack send");
  });

  it("names the new file tools", () => {
    expect(humanToolLabel("mcp__uefn__workspace_search")).toBe("Search File Content");
    expect(humanToolLabel("workspace_replace_lines")).toBe("Edit file");
    expect(humanToolLabel("workspace_file_outline")).toBe("File outline");
  });
});
