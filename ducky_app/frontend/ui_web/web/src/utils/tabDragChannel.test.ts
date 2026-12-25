// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { EditorTab } from "../types/panel";
import { useEditorLayout } from "../hooks/useEditorLayout";
import { openDroppedTab } from "./editorTabDrag";

/** Every window's end of the channel; a word reaches all but the one that said it. */
let ends: FakeChannel[] = [];
class FakeChannel {
  onmessage: ((e: { data: unknown }) => void) | null = null;
  constructor(readonly name: string) {
    ends.push(this);
  }
  postMessage(data: unknown): void {
    for (const end of ends) if (end !== this && end.name === this.name) end.onmessage?.({ data });
  }
}

const tab: EditorTab = { id: "plugin:browser:browser", kind: "plugin", name: "Browser", path: "browser/browser" };

/** One window's own copy of the modules. */
async function openWindow() {
  vi.resetModules();
  const drag = await import("./editorTabDrag");
  const shield = await import("./dragShield");
  const channel = await import("./tabDragChannel");
  const dropped = vi.fn();
  drag.setExternalTabDropHandler(dropped);
  return { ...drag, ...shield, ...channel, dropped };
}

function transfer(text = "") {
  const data = new Map<string, string>(text ? [["text/plain", text]] : []);
  return {
    types: ["text/plain"],
    effectAllowed: "",
    clearData: () => data.clear(),
    setData: (type: string, value: string) => data.set(type, value),
    getData: (type: string) => data.get(type) ?? "",
  } as unknown as DataTransfer;
}

beforeEach(() => {
  ends = [];
  vi.useFakeTimers();
  vi.stubGlobal("BroadcastChannel", FakeChannel);
});
afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("a drag in one window raises the other one's shield until it ends", async () => {
  const a = await openWindow();
  const b = await openWindow();
  a.setEditorTabDragData(transfer(), tab, "g");
  expect(b.dragShieldRaised()).toBe(true);
  expect(b.remoteDragTab()).toEqual(tab);
  expect(b.isEditorTabDrag({ dataTransfer: { types: [] } as unknown as DataTransfer })).toBe(true);

  vi.advanceTimersByTime(10_000); // a long drag: the source goes on saying so
  expect(b.dragShieldRaised()).toBe(true);
  a.endEditorTabDrag();
  expect(b.dragShieldRaised()).toBe(false);
  expect(b.remoteDragTab()).toBeNull();
});

it("silence ends it: the window the drag began in is gone", async () => {
  const a = await openWindow();
  const b = await openWindow();
  a.setEditorTabDragData(transfer(), tab, "g");
  ends = ends.slice(1); // its page went away: no more words from it
  vi.spyOn(FakeChannel.prototype, "postMessage").mockImplementation(() => {});
  vi.advanceTimersByTime(2900);
  expect(b.dragShieldRaised()).toBe(true);
  vi.advanceTimersByTime(200);
  expect(b.dragShieldRaised()).toBe(false);
  vi.restoreAllMocks();
});

it("a drop hands over the tab with its place and tells the window it came from", async () => {
  const a = await openWindow();
  const b = await openWindow();
  const left = vi.fn();
  a.onTabMoved(left);
  const data = transfer();
  a.setEditorTabDragData(data, tab, "g");
  const place = { groupId: "main", zone: "right" as const };
  expect(b.handleExternalTabDrop({ dataTransfer: data }, place)).toBe(true);
  expect(b.dropped).toHaveBeenCalledWith(tab, place);
  expect(b.dragShieldRaised()).toBe(false);
  expect(left).toHaveBeenCalledWith(tab.id);
  // Its dragend has nothing left to hand over, and nothing is repeated any more.
  expect(a.wasEditorTabDropped()).toBe(true);
  expect(a.dragShieldRaised()).toBe(false);
  vi.advanceTimersByTime(5000);
  expect(b.dragShieldRaised()).toBe(false);
});

it("a drop whose text didn't come along still brings the announced tab", async () => {
  const a = await openWindow();
  const b = await openWindow();
  a.setEditorTabDragData(transfer(), tab, "g");
  expect(b.handleExternalTabDrop({ dataTransfer: transfer() })).toBe(true);
  expect(b.dropped).toHaveBeenCalledWith(tab, undefined);
});

it("this window's own drag is no drop from outside", async () => {
  const a = await openWindow();
  const data = transfer();
  a.setEditorTabDragData(data, tab, "g");
  expect(a.handleExternalTabDrop({ dataTransfer: data })).toBe(false);
  expect(a.dropped).not.toHaveBeenCalled();
});

it("a dropped tab splits on a side square, joins in the middle and lands between two tabs", () => {
  const chat = (id: string): EditorTab => ({ id: `chat:${id}`, kind: "chat", name: id, chatId: id });
  const open = () => renderHook(() => useEditorLayout([chat("a"), chat("b")])).result;
  const groupOf = (r: ReturnType<typeof open>) => Object.values(r.current.layout.groups);

  const split = open();
  act(() => openDroppedTab(split.current, tab, { groupId: groupOf(split)[0].id, zone: "right" }));
  expect(split.current.layout.root.type).toBe("split");
  expect(groupOf(split).map((g) => g.tabIds)).toEqual([["chat:a", "chat:b"], [tab.id]]);

  const joined = open();
  act(() => openDroppedTab(joined.current, tab, { groupId: groupOf(joined)[0].id, zone: "center" }));
  expect(groupOf(joined).map((g) => g.tabIds)).toEqual([["chat:a", "chat:b", tab.id]]);

  const between = open();
  act(() => openDroppedTab(between.current, tab, {
    groupId: groupOf(between)[0].id, beside: { tabId: "chat:b", before: true },
  }));
  expect(groupOf(between).map((g) => g.tabIds)).toEqual([["chat:a", tab.id, "chat:b"]]);
  expect(groupOf(between)[0].activeTabId).toBe(tab.id);
});
