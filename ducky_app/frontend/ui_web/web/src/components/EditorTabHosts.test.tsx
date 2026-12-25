// @vitest-environment jsdom
import { cleanup, fireEvent, render } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { EditorGroup, EditorTab } from "../types/panel";

const pane = vi.hoisted(() => ({ push: vi.fn(), open: true }));
vi.mock("../plugin-ui/bridge", () => ({ hasOwnBrowserPane: () => pane.open, pushOwnBrowserPanes: pane.push }));

import { EditorTabHosts, EditorTabSlot, useEditorTabHosts } from "./EditorTabHosts";

const chat: EditorTab = { id: "chat", kind: "chat", chatId: "c", name: "Chat" };
const browser: EditorTab = { id: "browser", kind: "plugin", name: "Browser" };
const fileA: EditorTab = { id: "file-a", kind: "file", path: "a.verse", name: "a.verse" };
const fileB: EditorTab = { id: "file-b", kind: "file", path: "b.verse", name: "b.verse" };
const settings: EditorTab = { id: "settings", kind: "settings", name: "Settings" };
const tabs = [chat, browser, fileA, fileB, settings];

const seen: string[] = [];

function Shown({ tab, visible }: { tab: EditorTab; visible: boolean }) {
  const [text, setText] = useState("");
  seen.push(`${tab.id}:${visible}`);
  return (
    <section data-testid={tab.id}>
      {tab.kind === "plugin" ? <iframe className="plugin-ui-iframe" title={tab.id} /> : null}
      <input aria-label={tab.id} value={text} onChange={(e) => setText(e.target.value)} />
      <div data-testid={`${tab.id}-scroller`}><p>words</p></div>
    </section>
  );
}

function Group({ group, tabs: open }: { group: EditorGroup; tabs: EditorTab[] }) {
  const { keys } = useEditorTabHosts()!;
  return (
    <div data-testid={`group-${group.id}`}>
      {open.filter((tab) => group.tabIds.includes(tab.id) && keys.has(tab.id)).map((tab) => (
        <EditorTabSlot
          key={keys.get(tab.id)} hostKey={keys.get(tab.id)!} tab={tab} groupId={group.id}
          active={group.activeTabId === tab.id}
        />
      ))}
    </div>
  );
}

const group = (id: string, activeTabId: string, ...others: string[]): EditorGroup =>
  ({ id, activeTabId, tabIds: [activeTabId, ...others] });

/** Alone a group is at the root, in a split inside a box of its own: React builds it anew. */
function Editor({ groups, open = tabs }: { groups: EditorGroup[]; open?: EditorTab[] }) {
  return (
    <EditorTabHosts groups={groups} tabs={open} apart renderTab={(tab, visible) => <Shown tab={tab} visible={visible} />}>
      {groups.length === 1
        ? <Group group={groups[0]} tabs={open} />
        : <div>{groups.map((g) => <div key={g.id}><Group group={g} tabs={open} /></div>)}</div>}
    </EditorTabHosts>
  );
}

const proto = Element.prototype as unknown as { moveBefore?: (node: Node, before: Node | null) => void };
let moves = 0;

beforeEach(() => {
  seen.length = 0;
  pane.push.mockClear();
  pane.open = true;
  moves = 0;
  proto.moveBefore = function (this: Element, node: Node, before: Node | null) {
    if (!this.isConnected || !node.isConnected) throw new DOMException("not on the page", "HierarchyRequestError");
    moves += 1;
    const active = document.activeElement as HTMLElement | null;
    this.insertBefore(node, before);
    if (active && node.contains(active)) active.focus();
  };
});
afterEach(() => {
  cleanup();
  delete proto.moveBefore;
});

it("a split, a move to the other group and the way back keep the same page", () => {
  const view = render(<Editor groups={[group("g1", "browser", "chat")]} />);
  const frame = view.getByTitle("browser");
  // Only by moveBefore: taking a frame off the page would load it again.
  let loads = 0;
  const append = Element.prototype.appendChild;
  const spy = vi.spyOn(Element.prototype, "appendChild").mockImplementation(function (this: Element, node) {
    if (node.contains(frame)) loads += 1;
    return append.call(this, node) as typeof node;
  });

  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(view.getByTestId("group-g1").contains(frame)).toBe(true);
  view.rerender(<Editor groups={[group("g1", "file-a"), group("g2", "browser", "chat")]} />);
  expect(view.getByTitle("browser")).toBe(frame);
  expect(view.getByTestId("group-g2").contains(frame)).toBe(true);
  view.rerender(<Editor groups={[group("g2", "browser", "chat")]} />);
  expect(view.getByTitle("browser")).toBe(frame);
  expect(view.getByTestId("group-g2").contains(frame)).toBe(true);

  spy.mockRestore();
  expect(moves).toBeGreaterThanOrEqual(6);
  expect(loads).toBe(0);
});

it("without moveBefore the tab still moves and is not built anew", () => {
  delete proto.moveBefore;
  const view = render(<Editor groups={[group("g1", "chat", "browser")]} />);
  const input = view.getByLabelText("chat");
  fireEvent.change(input, { target: { value: "half a sentence" } });
  input.focus();
  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(view.getByLabelText("chat")).toBe(input);
  expect((input as HTMLInputElement).value).toBe("half a sentence");
  expect(document.activeElement).toBe(input);
});

it("closing a tab removes its page, and opening it again makes a new one", () => {
  const view = render(<Editor groups={[group("g1", "browser", "chat")]} />);
  const frame = view.getByTitle("browser");
  view.rerender(<Editor groups={[group("g1", "chat")]} open={[chat]} />);
  expect(view.queryByTitle("browser")).toBeNull();
  expect(frame.isConnected).toBe(false);
  view.rerender(<Editor groups={[group("g1", "browser", "chat")]} />);
  expect(view.getByTitle("browser")).not.toBe(frame);
});

it("a move draws no tab again and tells none that it was hidden", () => {
  const view = render(<Editor groups={[group("g1", "browser")]} />);
  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(seen).not.toContain("browser:false");
  expect(seen).not.toContain("chat:false");
});

it("a native page gets its new place once, right with the move", () => {
  const view = render(<Editor groups={[group("g1", "browser")]} />);
  expect(pane.push).not.toHaveBeenCalled();
  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(pane.push.mock.calls).toEqual([["browser", view.getByTitle("browser")]]);
  pane.push.mockClear();
  // Nothing moved: nothing to say.
  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(pane.push).not.toHaveBeenCalled();
});

it("a panel without a native page places none", () => {
  pane.open = false;
  const view = render(<Editor groups={[group("g1", "browser")]} />);
  view.rerender(<Editor groups={[group("g1", "browser"), group("g2", "chat")]} />);
  expect(pane.push).not.toHaveBeenCalled();
});

it("the keyboard and the selected text stay where they were", () => {
  const view = render(<Editor groups={[group("g1", "chat")]} />);
  const input = view.getByLabelText("chat");
  const words = view.getByText("words").firstChild!;
  input.focus();
  document.getSelection()!.setBaseAndExtent(words, 1, words, 4);
  view.rerender(<Editor groups={[group("g1", "chat"), group("g2", "browser")]} />);
  expect(document.activeElement).toBe(input);
  const sel = document.getSelection()!;
  expect([sel.anchorNode, sel.anchorOffset, sel.focusOffset]).toEqual([words, 1, 4]);
});

it("the scroll holds, also in a tab that was hidden while it moved", () => {
  const view = render(<Editor groups={[group("g1", "chat", "browser")]} />);
  const scroller = view.getByTestId("chat-scroller");
  scroller.scrollTop = 375;
  fireEvent.scroll(scroller);

  // Off the page a box forgets its scroll; jsdom keeps it.
  const forget = () => { scroller.scrollTop = 0; };
  const move = proto.moveBefore!;
  proto.moveBefore = function (this: Element, node: Node, before: Node | null) {
    move.call(this, node, before);
    if (node.contains(scroller)) forget();
  };
  view.rerender(<Editor groups={[group("g1", "chat", "browser"), group("g2", "file-a")]} />);
  expect(scroller.scrollTop).toBe(375);

  view.rerender(<Editor groups={[group("g1", "browser", "chat"), group("g2", "file-a")]} />);
  view.rerender(<Editor groups={[group("g1", "browser", "chat")]} />);
  forget();
  view.rerender(<Editor groups={[group("g1", "chat", "browser")]} />);
  expect(scroller.scrollTop).toBe(375);
});

it("settings with a half-typed value survives a split and a move, and goes when another tab is active", () => {
  const view = render(<Editor groups={[group("g1", "settings", "file-a")]} />);
  const input = view.getByLabelText("settings") as HTMLInputElement;
  fireEvent.change(input, { target: { value: "half" } });
  view.rerender(<Editor groups={[group("g1", "file-a"), group("g2", "settings")]} />);
  expect(view.getByLabelText("settings")).toBe(input);
  expect(input.value).toBe("half");
  expect(view.getByTestId("group-g2").contains(input)).toBe(true);
  view.rerender(<Editor groups={[group("g1", "file-a"), group("g2", "chat", "settings")]} />);
  expect(view.queryByLabelText("settings")).toBeNull();
});

it("a file keeps its editor on a move, and the next file of the group takes it over", () => {
  const view = render(<Editor groups={[group("g1", "file-a", "file-b")]} />);
  const editor = view.getByTestId("file-a");
  view.rerender(<Editor groups={[group("g1", "file-b", "file-a")]} />);
  expect(view.getByTestId("file-b")).toBe(editor);
  // Split: file-b goes to the new group with its editor, file-a gets one of its own.
  view.rerender(<Editor groups={[group("g1", "file-a"), group("g2", "file-b")]} />);
  expect(view.getByTestId("file-b")).toBe(editor);
  expect(view.getByTestId("group-g2").contains(editor)).toBe(true);
  expect(view.getByTestId("file-a")).not.toBe(editor);
});
