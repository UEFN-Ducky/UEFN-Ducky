// @vitest-environment jsdom
import { cleanup, createEvent, fireEvent, render } from "@testing-library/react";
import type { ComponentProps } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ChatTab, EditorLayoutState, EditorTab } from "../types/panel";
import { moveTabToGroup, reorderGroupTabs, splitGroupWithTab } from "../utils/editorLayoutOps";
import { beginEditorTabDrag, endEditorTabDrag } from "../utils/editorTabDrag";

const drawn = vi.hoisted(() => ({ chats: [] as string[] }));
const api = vi.hoisted(() => ({ set_import_drop_target: vi.fn().mockResolvedValue(undefined) }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
vi.mock("../plugin-ui/bridge", () => ({ hasOwnBrowserPane: () => false, pushOwnBrowserPanes: () => {} }));
vi.mock("../plugin-ui", () => ({
  PluginWebviewPane: ({ tabId, visible }: { tabId: string; visible: boolean }) =>
    <div data-testid={`body-${tabId}`}><iframe title={tabId} data-visible={visible} /></div>,
}));
vi.mock("./ChatPane", async () => {
  const { memo } = await import("react");
  return {
    ChatPane: memo(({ chat }: { chat: ChatTab }) => {
      drawn.chats.push(chat.id);
      return <section data-testid={chat.id} data-chat-attach-drop=""><input aria-label={chat.id} /></section>;
    }, (a, b) => a.chat.id === b.chat.id),
  };
});
vi.mock("./EditorTabs", () => ({ EditorTabs: () => null }));
vi.mock("./MobileTabSwitcher", () => ({ MobileTabSwitcher: () => null, useHeaderTabsSlot: () => null }));
vi.mock("./SplitCornerHandles", () => ({ SplitCornerHandles: () => null }));
vi.mock("../hooks/useNarrowLayout", () => ({ useNarrowLayout: () => false }));
vi.mock("../contexts/TerminalsSettingsContext", () => ({ useTerminalsSettings: () => ({ enabled: false }) }));
vi.mock("./FileEditorPane", () => ({ FileEditorPane: ({ relativePath }: { relativePath: string }) => <div data-testid="file">{relativePath}</div> }));
vi.mock("./usage/ProviderUsageReport", () => ({ ProviderUsageReport: () => null }));
vi.mock("../plugin-ui/DucktactoeChatShell", () => ({ DucktactoeChatShell: () => null }));
vi.mock("./VerseTranslatedPane", () => ({ VerseTranslatedPane: () => null }));
vi.mock("./ducky/DuckyProfileTabPane", () => ({ DuckyProfileTabPane: () => null }));

import { SplitEditorLayout } from "./SplitEditorLayout";

const tabs: EditorTab[] = [
  { id: "chat-a", kind: "chat", chatId: "a", name: "A" },
  { id: "plugin:browser:main", kind: "plugin", name: "Browser" },
  { id: "file", kind: "file", path: "a.verse", name: "a.verse", preview: true },
];
const allChats: ChatTab[] = [];
const running = new Set<string>();
const calls = {
  onLayoutChange: vi.fn(), onOpenChat: vi.fn(), onCloseTab: vi.fn(), onReorderTabs: vi.fn(),
  onDropTab: vi.fn(), onFocusGroup: vi.fn(), onActivateTab: vi.fn(), onPromoteTab: vi.fn(),
};
function props(layout: EditorLayoutState): ComponentProps<typeof SplitEditorLayout> {
  return {
    layout, openTabs: tabs, hiddenChatTabs: [], hiddenFileTabs: [], hiddenTerminalTabs: [],
    allChats, runningChatIds: running, ...calls,
  };
}
const one = (activeTabId: string): EditorLayoutState => ({
  root: { type: "group", groupId: "g1" },
  groups: { g1: { id: "g1", tabIds: tabs.map((t) => t.id), activeTabId } },
  focusedGroupId: "g1",
});

class FakeDragEvent extends MouseEvent {
  readonly dataTransfer: DataTransfer | null;
  constructor(type: string, init: DragEventInit = {}) {
    super(type, { ...init, view: null });
    this.dataTransfer = init.dataTransfer ?? null;
  }
}
const proto = Element.prototype as unknown as { moveBefore?: (node: Node, before: Node | null) => void };

beforeEach(() => {
  drawn.chats.length = 0;
  vi.clearAllMocks();
  vi.stubGlobal("DragEvent", FakeDragEvent);
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  proto.moveBefore = function (this: Element, node: Node, before: Node | null) {
    if (!this.isConnected || !node.isConnected) throw new DOMException("not on the page", "HierarchyRequestError");
    this.insertBefore(node, before);
  };
});
afterEach(() => {
  endEditorTabDrag();
  cleanup();
  delete proto.moveBefore;
  vi.unstubAllGlobals();
});

const BROWSER = "plugin:browser:main";

it("splitting, moving, reordering and joining groups keep each tab's page", () => {
  let layout = one(BROWSER);
  const view = render(<SplitEditorLayout {...props(layout)} />);
  const frame = view.getByTitle(BROWSER);
  const show = (next: EditorLayoutState) => {
    layout = next;
    view.rerender(<SplitEditorLayout {...props(layout)} />);
    expect(view.getByTitle(BROWSER)).toBe(frame);
    expect(frame.dataset.visible).toBe(String(Object.values(layout.groups).some((g) => g.activeTabId === BROWSER)));
  };

  show(splitGroupWithTab(layout, "g1", "chat-a", "g1", "right"));
  const chat = view.getByTestId("a");
  const right = layout.focusedGroupId;
  expect(view.container.querySelector(`[data-editor-group-id="${right}"]`)!.contains(chat)).toBe(true);
  show(reorderGroupTabs(layout, "g1", "file", BROWSER, true));
  show(moveTabToGroup(layout, BROWSER, "g1", right));
  expect(view.container.querySelector(`[data-editor-group-id="${right}"]`)!.contains(frame)).toBe(true);
  show(moveTabToGroup(layout, "file", "g1", right));
  expect(layout.root.type).toBe("group");
  expect(view.getByTestId("a")).toBe(chat);
  expect(drawn.chats).toEqual(["a"]);
});

it("a click or a key in a tab focuses its group and pins a preview", () => {
  const view = render(<SplitEditorLayout {...props(one("file"))} />);
  fireEvent.mouseDown(view.getByTestId("file"));
  expect(calls.onFocusGroup).toHaveBeenCalledWith("g1");
  expect(calls.onPromoteTab).toHaveBeenCalledWith("file");
  calls.onPromoteTab.mockClear();
  fireEvent.keyDown(view.getByTestId("file"), { key: "a" });
  expect(calls.onPromoteTab).toHaveBeenCalledWith("file");
});

function drag(type: "dragOver" | "drop", target: Element, types: string[]) {
  const dataTransfer = { types, files: [], dropEffect: "none", getData: () => "" };
  const event = createEvent[type](target, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
  fireEvent(target, event);
  return event;
}

it("a tab dragged over another tab shows the group's squares, and its drop arrives once", () => {
  const view = render(<SplitEditorLayout {...props(one(BROWSER))} />);
  const body = view.getByTestId(`body-${BROWSER}`);
  beginEditorTabDrag("chat-a", "g1");
  expect(drag("dragOver", body, []).defaultPrevented).toBe(true);
  expect(view.container.querySelector(".editor-group-body > .editor-drop-overlay")).not.toBeNull();
  drag("drop", body, []);
  expect(calls.onDropTab).toHaveBeenCalledTimes(1);
  expect(calls.onDropTab.mock.calls[0].slice(0, 3)).toEqual(["g1", "chat-a", "g1"]);
});

it("a file's editor never hears of a dragged tab, and still gets other text", () => {
  const view = render(<SplitEditorLayout {...props(one("file"))} />);
  const editor = view.getByTestId("file");
  const heard: string[] = [];
  for (const type of ["dragover", "drop"]) editor.addEventListener(type, () => heard.push(type));
  beginEditorTabDrag("chat-a", "g1");
  drag("dragOver", editor, ["text/plain"]);
  drag("drop", editor, ["text/plain"]);
  expect(heard).toEqual([]);
  expect(calls.onDropTab).toHaveBeenCalledTimes(1);
  endEditorTabDrag();
  drag("drop", editor, ["text/html"]);
  expect(heard).toEqual(["drop"]);
});

it("a file from Windows opens over a panel, and a chat keeps it for itself", () => {
  const onDocument = vi.fn();
  document.addEventListener("drop", onDocument);
  const view = render(<SplitEditorLayout {...props(one(BROWSER))} />);
  drag("dragOver", view.getByTestId(`body-${BROWSER}`), ["Files"]);
  expect(view.queryByText("Open file")).not.toBeNull();
  drag("drop", view.getByTestId(`body-${BROWSER}`), ["Files"]);
  expect(onDocument).toHaveBeenCalledTimes(1);
  expect(view.queryByText("Open file")).toBeNull();

  view.rerender(<SplitEditorLayout {...props(one("chat-a"))} />);
  drag("dragOver", view.getByTestId("a"), ["Files"]);
  expect(view.queryByText("Open file")).toBeNull();
  document.removeEventListener("drop", onDocument);
});

it("an empty group says so", () => {
  const layout = one("file");
  layout.groups.g1 = { id: "g1", tabIds: [], activeTabId: null };
  const view = render(<SplitEditorLayout {...props(layout)} />);
  expect(view.getByText("Drop a tab here")).toBeTruthy();
});
