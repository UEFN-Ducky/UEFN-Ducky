// @vitest-environment jsdom
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ChatTab, EditorTab } from "../types/panel";
import { createDefaultLayout, createEmptyLayout } from "../utils/editorLayoutOps";

const api = {
  save_editor_workspace: vi.fn(async (_workspace: { openTabs: EditorTab[]; origin?: string }) => {}),
  get_editor_workspace: vi.fn(),
  stat_project_file: vi.fn(async (path: string) => ({ path, mtime_ns: 1, size: 1, exists: true })),
  read_project_file: vi.fn(),
  close_all_focus_windows: vi.fn(async () => {}),
  restore_focus_windows: vi.fn(async () => {}),
};
vi.mock("./usePanelApi", () => ({ getApi: () => api }));

const { useEditorWorkspace } = await import("./useEditorWorkspace");

const chat: ChatTab = { id: "c1", name: "Ducky" } as ChatTab;
const savedTabs: EditorTab[] = [
  { id: "chat:c1", kind: "chat", chatId: "c1", name: "Ducky" },
  { id: "file:a.verse", kind: "file", path: "a.verse", name: "a.verse" },
];

function render(slug: string, foldersLoaded: boolean) {
  const initLayoutState = vi.fn();
  const hook = renderHook(
    (props: { foldersLoaded: boolean; openTabs: EditorTab[] }) =>
      useEditorWorkspace({
        projectSlug: slug,
        allChats: [chat],
        foldersLoaded: props.foldersLoaded,
        openTabs: props.openTabs,
        layout: props.openTabs.length ? createDefaultLayout(props.openTabs.map((t) => t.id)) : createEmptyLayout(),
        initLayoutState,
      }),
    { initialProps: { foldersLoaded, openTabs: [] as EditorTab[] } },
  );
  return { ...hook, initLayoutState };
}

beforeEach(() => {
  vi.useFakeTimers();
  api.save_editor_workspace.mockClear();
  api.stat_project_file.mockReset().mockImplementation(async (path: string) => ({ path, mtime_ns: 1, size: 1, exists: true }));
  api.close_all_focus_windows.mockClear();
  api.restore_focus_windows.mockClear();
  api.get_editor_workspace.mockReset().mockResolvedValue({
    version: 1,
    openTabs: savedTabs,
    layout: createDefaultLayout(savedTabs.map((t) => t.id)),
  });
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

it("never saves the empty pre-restore state, and saves once the snapshot is applied", async () => {
  const slug = `slow-folders-${Math.random()}`;
  const { rerender, initLayoutState } = render(slug, false);
  // The conversation list is still loading 300ms after mount: the debounced save
  // must not overwrite the stored workspace with the empty initial state.
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(api.save_editor_workspace).not.toHaveBeenCalled();

  rerender({ foldersLoaded: true, openTabs: [] });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(initLayoutState).toHaveBeenCalledWith(
    expect.arrayContaining([expect.objectContaining({ id: "chat:c1" }), expect.objectContaining({ id: "file:a.verse" })]),
    expect.anything(),
  );
  // Existence is checked with a stat, not a full content read.
  expect(api.stat_project_file).toHaveBeenCalledWith("a.verse");
  expect(api.read_project_file).not.toHaveBeenCalled();

  rerender({ foldersLoaded: true, openTabs: savedTabs });
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(api.save_editor_workspace).toHaveBeenCalledTimes(1);
  expect(api.save_editor_workspace.mock.calls[0]![0].openTabs).toHaveLength(2);
});

it("Settings that opened by itself joins the saved tabs; a tab the person opened keeps them away", async () => {
  // A signed-out start opens Settings on Ducky Account before the saved tabs are read.
  const { _resetWorkspaceSyncForTests } = await import("./useEditorWorkspace");
  const settings: EditorTab = { id: "settings:main", kind: "settings", name: "Settings" };
  _resetWorkspaceSyncForTests();
  const first = render(`signed-out-${Math.random()}`, false);
  first.rerender({ foldersLoaded: true, openTabs: [settings] });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  const [tabs, layout] = first.initLayoutState.mock.calls[0]!;
  expect(tabs.map((t: EditorTab) => t.id)).toEqual(["chat:c1", "file:a.verse", "settings:main"]);
  const group = layout.groups[layout.focusedGroupId];
  expect(group.tabIds).toEqual(["chat:c1", "file:a.verse", "settings:main"]);
  expect(group.activeTabId).toBe("settings:main");
  first.unmount();

  _resetWorkspaceSyncForTests();
  const second = render(`person-${Math.random()}`, false);
  second.rerender({ foldersLoaded: true, openTabs: [{ id: "file:b.verse", kind: "file", path: "b.verse", name: "b.verse" }, settings] });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(second.initLayoutState).not.toHaveBeenCalled();
});

it("says when the saved tabs are in, so a clicked notification's chat opens after them and keeps none away", async () => {
  const { _resetWorkspaceSyncForTests } = await import("./useEditorWorkspace");
  _resetWorkspaceSyncForTests();
  const { result, rerender, initLayoutState } = render(`by-click-${Math.random()}`, false);
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(result.current.restored).toBe(false);
  rerender({ foldersLoaded: true, openTabs: [] });
  expect(result.current.restored).toBe(false);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(initLayoutState).toHaveBeenCalledTimes(1);
  expect(result.current.restored).toBe(true);

  // Saved tabs that can't be read never lock the page.
  _resetWorkspaceSyncForTests();
  api.get_editor_workspace.mockRejectedValue(new Error("locked"));
  const quiet = vi.spyOn(console, "error").mockImplementation(() => {});
  const broken = render(`broken-${Math.random()}`, true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(broken.result.current.restored).toBe(true);
  quiet.mockRestore();
});

it("a saved Settings tab is not opened twice, and with nothing saved Settings stays alone", async () => {
  const { withOpenedTabs } = await import("./useEditorWorkspace");
  const settings: EditorTab = { id: "settings:main", kind: "settings", name: "Settings" };
  const saved = { openTabs: [settings, ...savedTabs], layout: createDefaultLayout(["settings:main", "chat:c1", "file:a.verse"]) };
  const joined = withOpenedTabs(saved, [settings]);
  expect(joined.openTabs.map((t) => t.id)).toEqual(["settings:main", "chat:c1", "file:a.verse"]);
  expect(Object.values(joined.layout.groups)[0]!.activeTabId).toBe("settings:main");
  const alone = withOpenedTabs({ openTabs: [], layout: createEmptyLayout() }, [settings]);
  expect(Object.values(alone.layout.groups).flatMap((g) => g.tabIds)).toEqual(["settings:main"]);
  expect(withOpenedTabs(saved, [])).toBe(saved);
});

it("retries a restore that was cancelled before the snapshot was applied", async () => {
  const slug = `flap-${Math.random()}`;
  let release!: (v: unknown) => void;
  api.get_editor_workspace.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
  const { rerender, initLayoutState } = render(slug, true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  // Sidebar refresh flaps foldersLoaded while the snapshot is still being read.
  rerender({ foldersLoaded: false, openTabs: [] });
  release({ version: 1, openTabs: savedTabs, layout: createDefaultLayout(savedTabs.map((t) => t.id)) });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(initLayoutState).not.toHaveBeenCalled();

  rerender({ foldersLoaded: true, openTabs: [] });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(initLayoutState).toHaveBeenCalledTimes(1);
});

it("validates restored files concurrently with a bounded request count", async () => {
  const files: EditorTab[] = Array.from({ length: 12 }, (_, i) => ({
    id: `file:${i}.verse`, kind: "file", path: `${i}.verse`, name: `${i}.verse`,
  }));
  api.get_editor_workspace.mockResolvedValue({ version: 1, openTabs: files, layout: createDefaultLayout(files.map((t) => t.id)) });
  const releases: (() => void)[] = [];
  api.stat_project_file.mockImplementation((path: string) => new Promise((resolve) => {
    releases.push(() => resolve({ path, mtime_ns: 1, size: 1, exists: true }));
  }));
  const { initLayoutState } = render(`parallel-${Math.random()}`, true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(api.stat_project_file).toHaveBeenCalledTimes(4);
  for (let batch = 0; batch < 3; batch++) {
    await act(async () => { releases.splice(0).forEach((release) => release()); });
  }
  expect(initLayoutState).toHaveBeenCalledWith(files, expect.anything());
});

it("stops queuing old file checks after a restore is cancelled", async () => {
  const files: EditorTab[] = Array.from({ length: 12 }, (_, i) => ({
    id: `file:${i}.verse`, kind: "file", path: `${i}.verse`, name: `${i}.verse`,
  }));
  api.get_editor_workspace.mockResolvedValue({ version: 1, openTabs: files, layout: createDefaultLayout(files.map((t) => t.id)) });
  const releases: (() => void)[] = [];
  api.stat_project_file.mockImplementation((path: string) => new Promise((resolve) => {
    releases.push(() => resolve({ path, mtime_ns: 1, size: 1, exists: true }));
  }));
  const { initLayoutState, unmount } = render(`cancel-checks-${Math.random()}`, true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  unmount();
  await act(async () => { releases.splice(0).forEach((release) => release()); });
  expect(api.stat_project_file).toHaveBeenCalledTimes(4);
  expect(initLayoutState).not.toHaveBeenCalled();
});

it("restores the old separate graph tabs as one Workflows tab", async () => {
  // Saved by builds before Workflows: kinds that no longer exist.
  const tabs = [{ id: "pipelines:main", kind: "pipelines", name: "Pipelines" }, { id: "automations:main", kind: "automations", name: "Automations" }] as unknown as EditorTab[];
  api.get_editor_workspace.mockResolvedValue({ version: 1, openTabs: tabs, layout: createDefaultLayout(tabs.map((tab) => tab.id)) });
  const { initLayoutState } = render("workflows-" + Math.random(), true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(initLayoutState).toHaveBeenCalledWith([{ id: "workflows:main", kind: "workflows", name: "Workflows" }], expect.anything());
  const layout = initLayoutState.mock.calls[0][1];
  expect(Object.values(layout.groups).flatMap((group: any) => group.tabIds)).toEqual(["workflows:main"]);
});

it("a tab closed on the phone closes here too, keeps this page's terminals, and saves no echo", async () => {
  // Nov 1 2026: phone and PC each kept their own tabs; closing one on the phone left it on the PC.
  const { pushLocalAgentEvent } = await import("./useAgentEventBus");
  const { WORKSPACE_ORIGIN, _resetWorkspaceSyncForTests } = await import("./useEditorWorkspace");
  _resetWorkspaceSyncForTests();
  const slug = `sync-${Math.random()}`;
  const { rerender, initLayoutState } = render(slug, true);
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  const term = { id: "terminal:t1", kind: "terminal", name: "bash" } as EditorTab;
  rerender({ foldersLoaded: true, openTabs: [...savedTabs, term] });
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(api.save_editor_workspace.mock.calls.at(-1)![0]).toMatchObject({ origin: WORKSPACE_ORIGIN });
  const saves = api.save_editor_workspace.mock.calls.length;
  initLayoutState.mockClear();
  api.get_editor_workspace.mockClear();

  // This page's own save comes back: nothing to do.
  act(() => pushLocalAgentEvent({ type: "editor_workspace_changed", origin: WORKSPACE_ORIGIN } as never));
  await act(async () => { await vi.advanceTimersByTimeAsync(50); });
  expect(api.get_editor_workspace).not.toHaveBeenCalled();

  // The phone closed a.verse.
  const phoneTabs = [savedTabs[0]!];
  api.get_editor_workspace.mockResolvedValue({ version: 1, openTabs: phoneTabs, layout: createDefaultLayout(["chat:c1"]) });
  act(() => pushLocalAgentEvent({ type: "editor_workspace_changed", origin: "phone" } as never));
  await act(async () => { await vi.advanceTimersByTimeAsync(50); });
  expect(initLayoutState).toHaveBeenCalledTimes(1);
  const [tabs, layout] = initLayoutState.mock.calls[0]!;
  expect(tabs.map((t: EditorTab) => t.id)).toEqual(["chat:c1", "terminal:t1"]);
  expect(Object.values(layout.groups).flatMap((g: any) => g.tabIds)).toEqual(["chat:c1", "terminal:t1"]);

  // Taking the phone's tabs is not a change of this page's own: no save bounces back.
  rerender({ foldersLoaded: true, openTabs: [savedTabs[0]!, term] });
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(api.save_editor_workspace.mock.calls.length).toBe(saves);
});
