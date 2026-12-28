// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AskMenu } from "./AskMenu";
import type { Reply } from "./askHost";
import { noMotion } from "./fakeHost";

const answer = vi.fn<(reply: Reply) => void>();

const LINK = [
  { id: 1, name: "openLinkInNewTab", label: "Open in new tab", enabled: true },
  { id: 2, name: "copyLinkLocation", label: "Copy link", shortcut: "Ctrl+C", enabled: true },
  { separator: true },
  { id: 3, name: "other", label: "Correct spelling", enabled: true, items: [
    { id: 31, name: "", label: "duck", enabled: true },
    { id: 32, name: "", label: "dock", enabled: true },
  ] },
  { id: 4, name: "paste", label: "Paste", enabled: false },
  { separator: true },
  { separator: true },
  { id: 5, name: "inspectElement", label: "Inspect", enabled: true },
  { separator: true },
];

function show(fields: Record<string, unknown> = { items: LINK }) {
  render(<AskMenu ask={{ id: 1, kind: "menu", ...fields }} closing={false} answer={answer} />);
  return document.querySelector<HTMLElement>(".ask-menu")!;
}
const row = (label: string) => screen.getByText(label).closest("button")!;
const key = (name: string) => fireEvent.keyDown(document.activeElement!, { key: name });
const focused = () => (document.activeElement as HTMLElement).dataset.label;

beforeEach(() => {
  answer.mockClear();
  noMotion();
});
afterEach(cleanup);

it("answers a pick with its id", () => {
  show();
  fireEvent.click(row("Copy link"));
  expect(answer.mock.calls).toEqual([[{ button: "ok", pick: 2 }]]);
});

it("does nothing on a row that is off", () => {
  show();
  fireEvent.click(row("Paste"));
  expect(answer).not.toHaveBeenCalled();
});

it("Esc and losing the focus answer cancel", () => {
  show();
  key("Escape");
  fireEvent.blur(window);
  expect(answer.mock.calls).toEqual([[{ button: "cancel" }], [{ button: "cancel" }]]);
});

it("has an icon for the usual names and an empty place for others", () => {
  const usual = ["back", "forward", "reload", "copy", "cut", "paste", "openLinkInNewTab", "openLinkInNewWindow", "copyLinkLocation", "saveImageAs", "copyImage", "saveAs", "print", "inspectElement"];
  show({ items: [...usual, "somethingNew"].map((name, id) => ({ id, name, label: name, enabled: true })) });
  for (const name of usual) expect(row(name).querySelector(".context-menu-icon svg"), name).toBeTruthy();
  const place = row("somethingNew").querySelector(".context-menu-icon");
  expect(place).toBeTruthy();
  expect(place!.querySelector("svg")).toBeNull();
});

it("draws one line between groups and none at the ends", () => {
  show();
  expect(screen.getAllByRole("separator")).toHaveLength(2);
  cleanup();
  show({ items: LINK.filter((r) => !r.separator), separators: [0, 2] });
  expect(screen.getAllByRole("separator")).toHaveLength(1);
});

it("shows ticks and shortcuts", () => {
  show({ items: [{ id: 1, name: "", label: "Loop", enabled: true, checked: true, shortcut: "L" }, { id: 2, name: "", label: "Play", enabled: true }] });
  expect(screen.getByRole("menuitemcheckbox").getAttribute("aria-checked")).toBe("true");
  expect(row("Loop").textContent).toContain("L");
  expect(row("Play").querySelector(".context-menu-check")?.textContent).toBe("");
});

it("walks with the keyboard and skips a row that is off", () => {
  show();
  key("ArrowDown");
  expect(focused()).toBe("Open in new tab");
  key("ArrowUp");
  expect(focused()).toBe("Inspect");
  key("ArrowUp");
  expect(focused()).toBe("Correct spelling");
  key("Home");
  expect(focused()).toBe("Open in new tab");
  key("End");
  expect(focused()).toBe("Inspect");
  key("c");
  expect(focused()).toBe("Copy link");
  key("c");
  expect(focused()).toBe("Correct spelling");
});

it("folds a submenu out below its row when there is no room beside it", () => {
  const menu = show();
  fireEvent.click(row("Correct spelling"));
  expect(menu.className).not.toContain("is-split");
  expect(row("duck").closest(".ask-menu-fold")).toBeTruthy();
  expect(answer).not.toHaveBeenCalled();
  fireEvent.click(row("dock"));
  expect(answer).toHaveBeenCalledWith({ button: "ok", pick: 32 });
});

it("opens a submenu beside the list when there is room; right goes in, left comes back", () => {
  const menu = show({ items: LINK, room: [900, 500] });
  key("ArrowDown");
  key("ArrowDown");
  key("ArrowDown");
  key("ArrowRight");
  expect(menu.className).toContain("is-split");
  expect(focused()).toBe("duck");
  key("ArrowDown");
  key("ArrowDown");
  expect(focused()).toBe("duck");
  key("ArrowLeft");
  expect(focused()).toBe("Correct spelling");
  expect(menu.className).not.toContain("is-split");
});
