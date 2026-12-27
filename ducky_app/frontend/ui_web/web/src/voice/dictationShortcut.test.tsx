// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import {
  getDictationShortcut,
  setDictationShortcut,
  useDictationShortcut,
  useDictationShortcutLabel,
} from "./dictationShortcut";

const pressed = vi.fn<(chat: string) => void>();

function Chat({ id, hidden = false, off = false }: { id: string; hidden?: boolean; off?: boolean }) {
  const box = useRef<HTMLDivElement | null>(null);
  const [recording, setRecording] = useState(false);
  useDictationShortcut(box, {
    recording,
    press: off ? null : () => { pressed(id); setRecording((on) => !on); },
  });
  return (
    <div className={`chat-pane-root${hidden ? " chat-pane-root--hidden" : ""}`}>
      <p data-testid={`text-${id}`}>words</p>
      <textarea data-testid={`box-${id}`} />
      <div ref={box} />
    </div>
  );
}

const key = (target: Element | Window, more: Record<string, unknown> = {}) =>
  fireEvent.keyDown(target, { key: " ", code: "Space", ctrlKey: true, ...more });
const chatsPressed = () => pressed.mock.calls.map(([id]) => id);
const languages = (list: string[]) => vi.spyOn(navigator, "languages", "get").mockReturnValue(list);

beforeEach(() => {
  localStorage.clear();
  pressed.mockClear();
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const five = (
  <>
    <Chat id="a" hidden />
    <Chat id="b" />
    <Chat id="c" hidden />
    <Chat id="d" />
    <Chat id="e" hidden />
  </>
);

it("five open chats, two on screen: only the one used last starts, and the next press stops it", () => {
  render(five);
  fireEvent.pointerDown(screen.getByTestId("text-b"));
  fireEvent.pointerDown(screen.getByTestId("text-d"));
  key(document.body);
  expect(chatsPressed()).toEqual(["d"]);
  // It records now: a press from the other chat stops it and starts no second mic.
  fireEvent.pointerDown(screen.getByTestId("text-b"));
  key(screen.getByTestId("box-b"));
  expect(chatsPressed()).toEqual(["d", "d"]);
  key(screen.getByTestId("box-b"));
  expect(chatsPressed()).toEqual(["d", "d", "b"]);
});

it("the chat used last is in a hidden tab now: the one on screen takes the key", () => {
  const { rerender } = render(<><Chat id="a" /><Chat id="b" /></>);
  fireEvent.focusIn(screen.getByTestId("box-b"));
  fireEvent.focusIn(screen.getByTestId("box-a"));
  rerender(<><Chat id="a" hidden /><Chat id="b" /></>);
  key(document.body);
  expect(chatsPressed()).toEqual(["b"]);
});

it("nothing used yet: a lone chat takes the key, of two none is guessed", () => {
  const { unmount } = render(<Chat id="only" />);
  expect(key(document.body)).toBe(false); // the page's own space is stopped
  expect(chatsPressed()).toEqual(["only"]);
  unmount();
  render(five);
  expect(key(document.body)).toBe(true);
  expect(chatsPressed()).toEqual(["only"]);
});

it("an input method that composes keeps its key", () => {
  render(<Chat id="a" />);
  key(screen.getByTestId("box-a"), { isComposing: true });
  key(screen.getByTestId("box-a"), { keyCode: 229 });
  expect(pressed).not.toHaveBeenCalled();
});

it("terminals, code editors, dialogs and fields outside the chats keep it too", () => {
  render(
    <>
      <Chat id="a" />
      <div className="xterm"><textarea data-testid="terminal" /></div>
      <div className="monaco-editor"><textarea data-testid="editor" /></div>
      <div role="dialog" aria-modal="true"><button type="button" data-testid="dialog">OK</button></div>
      <input data-testid="search" />
    </>,
  );
  fireEvent.pointerDown(screen.getByTestId("text-a"));
  for (const id of ["terminal", "editor", "dialog", "search"]) expect(key(screen.getByTestId(id)), id).toBe(true);
  expect(pressed).not.toHaveBeenCalled();
});

it("a held key presses once, other keys never, and a chat whose mic is off starts no other", () => {
  render(<><Chat id="a" off /><Chat id="b" /></>);
  fireEvent.pointerDown(screen.getByTestId("text-b"));
  key(screen.getByTestId("box-a"));
  key(document.body, { ctrlKey: false });
  key(document.body, { altKey: true });
  key(document.body, { shiftKey: true });
  key(document.body, { code: "KeyA", key: "a" });
  expect(pressed).not.toHaveBeenCalled();
  key(document.body);
  key(document.body, { repeat: true });
  key(document.body, { repeat: true });
  expect(chatsPressed()).toEqual(["b"]);
});

it("it can be changed and switched off, and its name follows", () => {
  const Name = () => <output>{useDictationShortcutLabel()}</output>;
  render(<><Chat id="a" /><Name /></>);
  expect(screen.getByRole("status").textContent).toBe("Ctrl+Space");
  act(() => setDictationShortcut("ctrl+shift+space"));
  expect(screen.getByRole("status").textContent).toBe("Ctrl+Shift+Space");
  key(document.body);
  expect(pressed).not.toHaveBeenCalled();
  key(document.body, { shiftKey: true });
  expect(chatsPressed()).toEqual(["a"]);
  act(() => setDictationShortcut("off"));
  expect(screen.getByRole("status").textContent).toBe("");
  key(document.body);
  key(document.body, { shiftKey: true });
  expect(chatsPressed()).toEqual(["a"]);
});

it("Chinese input switches with Ctrl+Space, so there the default is another key", () => {
  languages(["en-US", "zh-CN"]);
  expect(getDictationShortcut()).toBe("ctrl+shift+space");
  languages(["de-DE", "en"]);
  expect(getDictationShortcut()).toBe("ctrl+space");
  setDictationShortcut("ctrl+space");
  languages(["zh-TW"]);
  expect(getDictationShortcut()).toBe("ctrl+space"); // the person's own choice wins
});
