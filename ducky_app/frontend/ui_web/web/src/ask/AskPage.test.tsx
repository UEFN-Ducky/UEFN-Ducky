// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AskPage } from "./AskPage";
import { listenForAsks } from "./askHost";
import { fakeHost, noMotion, type FakeHost } from "./fakeHost";

let host: FakeHost;
const button = (name: string) => screen.getByRole("button", { name });

beforeEach(() => {
  host = fakeHost();
  noMotion();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

it("draws the dialog of a message and answers one press once", () => {
  render(<AskPage />);
  host.ask({ id: 3, kind: "alert", site: "example.com", text: "Hi" });
  expect(screen.getByRole("alertdialog", { name: "example.com says" }).textContent).toContain("Hi");
  const ok = button("OK");
  fireEvent.click(ok);
  fireEvent.click(ok);
  expect(host.answers()).toEqual([{ id: 3, button: "ok" }]);
  expect(screen.queryByRole("alertdialog")).toBeNull();
});

it("answers cancel to a kind it doesn't know, and nothing to other talk on the channel", () => {
  render(<AskPage />);
  host.ask({ id: 1, kind: "alert", site: "a.com", text: "stays" });
  host.ask({ id: 2, kind: "toString" });
  host.ask({ t: "result", id: "js-1", ok: true });
  host.ask("no json");
  expect(host.answers()).toEqual([{ id: 2, button: "cancel" }]);
  expect(screen.getByText("stays")).toBeTruthy();
});

it("keeps a question that came before it had drawn", () => {
  listenForAsks();
  host.ask(JSON.stringify({ id: 4, kind: "leave" }));
  render(<AskPage />);
  expect(screen.getByRole("alertdialog", { name: "Leave site?" })).toBeTruthy();
});

it("answers cancel for a question a newer one takes the place of", () => {
  render(<AskPage />);
  host.ask({ id: 1, kind: "leave" });
  host.ask({ id: 2, kind: "alert", site: "b.com", text: "new" });
  expect(host.answers()).toEqual([{ id: 1, button: "cancel" }]);
  expect(screen.getByText("new")).toBeTruthy();
});

it("sends the answer when the card has zoomed out, and one more press changes nothing", () => {
  window.matchMedia = (() => ({ matches: false })) as unknown as typeof window.matchMedia;
  vi.useFakeTimers();
  render(<AskPage />);
  host.ask({ id: 5, kind: "leave" });
  fireEvent.click(button("Cancel"));
  expect(screen.getByRole("alertdialog").className).toContain("is-closing");
  fireEvent.click(button("Leave"));
  expect(host.answers()).toEqual([]);
  act(() => void vi.advanceTimersByTime(150));
  expect(host.answers()).toEqual([{ id: 5, button: "cancel" }]);
});

it("Enter presses the marked button, never while held down, and Esc is cancel", () => {
  render(<AskPage />);
  host.ask({ id: 6, kind: "permission", site: "a.com", permission: "camera" });
  expect(document.activeElement).toBe(button("Block"));
  const toggle = screen.getByRole("switch");
  fireEvent.keyDown(toggle, { key: "Enter", repeat: true });
  expect(host.answers()).toEqual([]);
  fireEvent.keyDown(toggle, { key: "Enter" });
  host.ask({ id: 7, kind: "leave" });
  expect(document.activeElement).toBe(button("Leave"));
  fireEvent.keyDown(document.activeElement!, { key: "Escape" });
  expect(host.answers()).toEqual([
    { id: 6, button: "cancel", remember: false },
    { id: 7, button: "cancel" },
  ]);
});

it("keeps Tab inside the card", () => {
  render(<AskPage />);
  host.ask({ id: 8, kind: "leave" });
  fireEvent.keyDown(button("Leave"), { key: "Tab" });
  expect(document.activeElement).toBe(button("Cancel"));
});

it("reports the card's size once per question, 480 px wide at most", () => {
  const width = vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(900);
  const height = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(210);
  try {
    render(<AskPage />);
    host.ask({ id: 9, kind: "leave" });
    host.ask({ id: 10, kind: "leave" });
    expect(host.sizes()).toEqual([[480, 210], [480, 210]]);
  } finally {
    width.mockRestore();
    height.mockRestore();
  }
});

it("scrolls only while its window is smaller than the card", () => {
  const height = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(210);
  const cut = () => document.body.classList.contains("is-cut");
  const grow = (to: number) => {
    window.innerHeight = to;
    fireEvent(window, new Event("resize"));
  };
  try {
    window.innerHeight = 100;
    render(<AskPage />);
    host.ask({ id: 11, kind: "leave" });
    expect(cut()).toBe(true);
    grow(210);
    expect(cut()).toBe(false);
    grow(209);
    expect(cut()).toBe(true);
  } finally {
    height.mockRestore();
    grow(768);
  }
});
