// @vitest-environment jsdom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getZen, setZen } from "../utils/zen";
import { ZenHeader } from "./ZenHeader";

beforeEach(() => vi.useFakeTimers());
afterEach(() => {
  act(() => setZen(false));
  cleanup();
  document.body.innerHTML = "";
  vi.useRealTimers();
});

const bars = () => document.body.classList.contains("app-zen-bars");

it("F11 puts the bars away; the top edge calls them, and the row of tabs keeps them", () => {
  render(
    <>
      <ZenHeader><header>Ducky</header></ZenHeader>
      <div className="editor-group-tab-bar"><span data-testid="tab" /></div>
      <iframe title="app" />
    </>,
  );
  const over = (selector: string) => fireEvent.pointerOver(document.querySelector(selector)!);
  const later = () => act(() => void vi.advanceTimersByTime(400));
  expect(document.querySelector(".focus-zen-edge")).toBeNull();

  fireEvent.keyDown(window, { key: "F11" });
  expect(getZen()).toBe(true);
  expect(document.body.classList.contains("app-zen")).toBe(true);
  expect(bars()).toBe(false);

  over(".focus-zen-edge");
  expect(bars()).toBe(true);
  over("[data-testid=tab]");
  later();
  expect(bars()).toBe(true);
  over("iframe");
  later();
  expect(bars()).toBe(false);

  fireEvent.keyDown(window, { key: "Escape" });
  expect(getZen()).toBe(false);
  expect(document.body.className).toBe("");
});

it("an open menu keeps the bars until it closes", () => {
  render(<><ZenHeader><header>Ducky</header></ZenHeader><main /></>);
  act(() => setZen(true));
  fireEvent.pointerOver(document.querySelector(".focus-zen-edge")!);
  const menu = document.body.appendChild(document.createElement("div"));
  menu.setAttribute("role", "menu");
  fireEvent.pointerOver(document.querySelector("main")!);
  act(() => void vi.advanceTimersByTime(900));
  expect(bars()).toBe(true);
  menu.remove();
  act(() => void vi.advanceTimersByTime(400));
  expect(bars()).toBe(false);
});
