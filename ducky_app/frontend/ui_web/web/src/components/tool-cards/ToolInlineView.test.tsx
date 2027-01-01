// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const chatToolView = vi.hoisted(() =>
  vi.fn(async (tools: string[], paths: string[]) => ({
    tools: Object.fromEntries(tools.map((t) => [t, t.startsWith("browser_")
      ? { plugin_id: "browser", label: "Web Browser", panel_id: "browser", panel_title: "Browser" }
      : t.startsWith("imk_")
      ? { plugin_id: "island-media-kit", label: "Island Media Kit", panel_id: "main", panel_title: "Media Kit" }
      : {}])),
    media: paths.filter((p) => /\.(mp4|png)$/.test(p)).map((p) => {
      const name = p.split(/[\\/]/).pop() ?? p;
      return { path: p, asked: p, name, kind: p.endsWith(".mp4") ? "video" : "image", url: `http://127.0.0.1:4199/workflow-media/s/t/${name}` };
    }),
  })),
);
const openTab = vi.hoisted(() => vi.fn());
const openPage = vi.hoisted(() => vi.fn());
const worked = vi.hoisted(() => ({ tab: "" }));
const openRoute = vi.hoisted(() => vi.fn(() => ({ ok: true })));

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => ({ chat_tool_view: chatToolView }) }));
vi.mock("../../plugin-ui/openPluginUiTab", () => ({ requestOpenPluginUiTab: openTab, lastAgentsTab: () => worked.tab }));
vi.mock("../../plugin-ui/openPluginPage", async (real) => ({ ...(await real<object>()), openPluginPage: openPage }));
vi.mock("../../navigation/openPanelRoute", () => ({ openPanelRoute: openRoute }));
vi.mock("../../hooks/usePluginContributions", () => ({
  usePluginContributions: () => ({ ui_panels: [{ plugin_id: "island-media-kit", id: "main", title: "Media Kit", entry: "ui/index.html" }, { plugin_id: "browser", id: "browser", title: "Browser", entry: "ui/index.html" }] }),
}));

import type { ChatMessage } from "../../types/panel";
import type { ActivityItem } from "../../utils/chatMessageGroups";
import { resetToolViewCache } from "../../hooks/useToolView";
import { ToolViewStrip } from "./ToolInlineView";
import { toolPage, toolViewSpec } from "./toolView";

afterEach(() => {
  cleanup();
  resetToolViewCache();
  vi.clearAllMocks();
});

function call(id: string, name: string, args: Record<string, unknown>, result: unknown, status = "success"): ActivityItem {
  const tool = { id, name, arguments: args, status, result: typeof result === "string" ? result : JSON.stringify(result) };
  const msg = (role: string) => ({ id, role, content: "", tool }) as unknown as ChatMessage;
  return { kind: "tool", id, intent: msg("tool"), result: status === "running" ? null : msg("success") };
}

describe("tool results in the chat", () => {
  it("finds the media a result names, a plugin's chat_view, and navigate's place", () => {
    const nested = JSON.stringify({ ok: true, data: { job: { output_path: "C:\\Videos\\Trailer 2.mp4" }, frames: ["C:/f/1.png", "not a path.png"] } });
    expect(toolViewSpec("mcp__uefn__imk_render_get", {}, nested)?.media).toEqual(["C:\\Videos\\Trailer 2.mp4", "C:/f/1.png"]);
    expect(toolViewSpec("imk_x", {}, JSON.stringify(nested))?.media).toHaveLength(2); // JSON inside a string
    const view = toolViewSpec("imk_x", {}, {
      chat_view: { title: "Trailer 2", media: ["C:\\a\\cover.png"], blocks: [{ type: "paragraph", text: "12 clips" }, { type: "script" }], open: { panel: "main", label: "Open in Media Kit" } },
      path: "C:\\a\\t.mp4",
    });
    expect(view).toMatchObject({ title: "Trailer 2", media: ["C:\\a\\cover.png", "C:\\a\\t.mp4"], openPanel: "main", openLabel: "Open in Media Kit" });
    expect(view?.blocks).toEqual([{ type: "paragraph", text: "12 clips" }]);
    expect(toolViewSpec("imk_project_list", {}, '{"ok":true,"projects":[]}')).toBeNull();
    expect(toolViewSpec("mcp__uefn__view_image", {}, '{"path":"C:/a/shot.png","media_url":"http://x/shot.png"}')).toBeNull(); // stays in its row
    expect(toolViewSpec("mcp__uefn__workspace_find", {}, '{"files":["C:/repo/assets/mark-1.svg","C:/repo/icon.png"]}')).toBeNull(); // a listing is no gallery
    expect(toolViewSpec("ducky_ui_navigate", { route: "workflows" }, '{"ok":true,"route":"workflows","in_chat":true}')?.navigate)
      .toEqual({ route: "workflows", itemId: "", label: "Workflows" });
    expect(toolViewSpec("ducky_ui_navigate", { route: "workflows" }, '{"ok":true,"route":"workflows"}')).toBeNull(); // an older app moved the tab itself
  });

  it("a folded group shows the plugin's Open button but no pictures or videos outside the list", async () => {
    const items = [
      call("1", "mcp__uefn__imk_timeline_get", {}, { ok: true }),
      call("2", "ducky_call_tool", { name: "imk_export_sequence", arguments: {} }, { ok: true, path: "C:\\Videos\\Trailer 2.mp4", cover: "C:\\Videos\\cover.png" }),
    ];
    render(<ToolViewStrip items={items} />);
    const open = await screen.findByRole("button", { name: /Open Island Media Kit/ });
    fireEvent.click(open);
    expect(openTab).toHaveBeenCalledWith("island-media-kit", "main", "Media Kit");
    expect(document.querySelector("video")).toBeNull();
    expect(document.querySelector("img")).toBeNull();
  });

  it("Open Web Browser goes to the page the agent used last, not to the first Browser tab", async () => {
    const page = (id: string, url: string) => ({ ok: true, url, pane_id: `plugin:browser:browser~a1::${id}`, chat_view: { title: "UT", open: { panel: "browser" } } });
    render(<ToolViewStrip items={[
      call("1", "mcp__uefn__browser_open", { url: "localhost:1" }, page("t1", "http://localhost:1")),
      call("2", "mcp__uefn__browser_open", { url: "localhost:2" }, page("t2", "http://localhost:2")),
      call("3", "mcp__uefn__browser_read", {}, { ok: true, text: "hi" }),
    ]} />);
    fireEvent.click(await screen.findByRole("button", { name: /Open Web Browser/ }));
    expect(openPage).toHaveBeenCalledWith({ pane: "plugin:browser:browser~a1::t2", url: "http://localhost:2" }, "Browser");
    expect(openTab).not.toHaveBeenCalled();
  });

  it("while the Browser still works, Open goes to the tab an agent last worked in", async () => {
    worked.tab = "plugin:browser:browser~a1";
    render(<ToolViewStrip items={[call("1", "browser_open", { url: "localhost:1" }, "", "running")]} />);
    fireEvent.click(await screen.findByText("Web Browser · working…"));
    expect(openPage).toHaveBeenCalledWith({ pane: "plugin:browser:browser~a1", url: "" }, "Browser");
    worked.tab = "";
  });

  it("reads the page from a cut result, a chat_view or the arguments, and takes no other text for one", () => {
    expect(toolPage({}, '{"ok": true, "pane_id": "plugin:browser:browser::t1", "text": "cut off he')?.pane).toBe("plugin:browser:browser::t1");
    expect(toolPage({}, { chat_view: { open: { panel: "browser", pane_id: "plugin:browser:browser~b2" } } })?.pane).toBe("plugin:browser:browser~b2");
    expect(toolPage({ pane_id: "plugin:browser:browser::t4" }, "")?.pane).toBe("plugin:browser:browser::t4");
    expect(toolPage({ pane_id: "main" }, { pane_id: 7 })).toBeNull();
  });

  it("an agent that read a picture shows that picture, and reading text shows none", () => {
    expect(toolViewSpec("view_file", { AbsolutePath: "C:/a/browser_page_1.png" }, "ok")?.media).toEqual(["C:/a/browser_page_1.png"]);
    expect(toolViewSpec("Read", { file_path: "C:/a/notes.md" }, "see C:/a/x.png")).toBeNull();
  });

  it("says the plugin is working while its call runs, and Open goes to navigate's place", async () => {
    render(<ToolViewStrip items={[
      call("1", "imk_render_create", {}, "", "running"),
      call("2", "ducky_ui_navigate", { route: "workflows" }, { ok: true, route: "workflows", item_id: "", in_chat: true }),
    ]} />);
    expect(await screen.findByText("Island Media Kit · working…")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Open Workflows/ }));
    expect(openRoute).toHaveBeenCalledWith("workflows", "");
  });
});
