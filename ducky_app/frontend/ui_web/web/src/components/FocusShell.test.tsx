// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../hooks/usePanelApi", () => ({ getApi: () => null, isRemote: () => false }));
vi.mock("../remote/ownWindow", () => ({ ownWindow: { chrome: vi.fn() } }));
vi.mock("./WindowDrag", () => ({ WindowDrag: () => null }));

const { FocusShell } = await import("./FocusShell");
const { setZen } = await import("../utils/zen");

const send = (el: Element, type: string) => act(() => void el.dispatchEvent(new Event(type, { bubbles: true })));
const wait = (ms: number) => act(() => void vi.advanceTimersByTime(ms));
const row = () => document.querySelector(".focus-row-slot")!;
const edge = () => document.querySelector(".focus-zen-edge")!;
const shown = () => row().classList.contains("is-shown");

beforeEach(() => {
  vi.useFakeTimers();
  render(<FocusShell header={<div>tabs</div>}>page</FocusShell>);
});
afterEach(() => {
  act(() => setZen(false));
  cleanup();
  document.body.innerHTML = "";
  vi.useRealTimers();
});

describe("a focus window's row in and out of zen", () => {
  it("is an ordinary row outside zen; in zen it lies over the page and the frame is gone", () => {
    expect(row().className).toBe("focus-row-slot");
    expect(edge()).toBeNull();
    expect(document.querySelectorAll(".window-resize-grip").length).toBeGreaterThan(0);

    act(() => setZen(true));
    expect(row().classList.contains("is-zen")).toBe(true);
    expect(shown()).toBe(false);
    expect(document.body.classList.contains("focus-zen")).toBe(true);
    expect(document.querySelectorAll(".window-resize-grip")).toHaveLength(0);

    act(() => setZen(false));
    expect(row().className).toBe("focus-row-slot");
    expect(document.body.classList.contains("focus-zen")).toBe(false);
  });

  it("slides down from the top edge, stays under the mouse, goes 300 ms after it left", () => {
    act(() => setZen(true));
    send(edge(), "pointerenter");
    expect(shown()).toBe(true);
    send(edge(), "pointerleave");
    send(row(), "pointerenter");
    wait(1000);
    expect(shown()).toBe(true);
    send(row(), "pointerleave");
    wait(299);
    expect(shown()).toBe(true);
    wait(1);
    expect(shown()).toBe(false);
  });

  it("an open menu and a dragged tab keep it", () => {
    act(() => setZen(true));
    send(edge(), "pointerenter");
    const menu = document.body.appendChild(document.createElement("div"));
    menu.setAttribute("role", "menu");
    send(edge(), "pointerleave");
    wait(1000);
    expect(shown()).toBe(true);
    menu.remove();
    wait(300);
    expect(shown()).toBe(false);

    send(edge(), "dragenter");
    wait(200);
    send(row(), "dragover");
    wait(200);
    expect(shown()).toBe(true);
    wait(100);
    expect(shown()).toBe(false);
  });
});
