// @vitest-environment jsdom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ChatTurn } from "../utils/chatMessageGroups";
import { ConversationScrollPeek } from "./ConversationScrollPeek";

function stubScrollTo(el: HTMLElement, onJump?: (top: number) => void) {
  el.scrollTo = ((a?: ScrollToOptions | number, b?: number) => {
    const top = typeof a === "number" ? (b ?? 0) : Number(a?.top ?? 0);
    el.scrollTop = top;
    onJump?.(top);
  }) as typeof el.scrollTo;
}

function stubPeekRects() {
  const box = (top: number, height: number, width: number): DOMRect => ({
    x: 0,
    y: top,
    top,
    left: 0,
    bottom: top + height,
    right: width,
    width,
    height,
    toJSON() {
      return {};
    },
  });
  HTMLElement.prototype.getBoundingClientRect = function getBoundingClientRect() {
    if (this.hasAttribute("data-chat-scroll-peek-track")) return box(0, 400, 20);
    return box(0, 800, 400);
  };
  // jsdom performs no layout, so clientHeight is 0 for everything. The peek sizes
  // its tick stack from the rail's own height, and a zero-height rail has no ticks
  // to hover — without this the component renders but can never open.
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get(this: HTMLElement) {
      return this.hasAttribute("data-chat-scroll-peek") ? 400 : 0;
    },
  });
}

function turns(n: number): ChatTurn[] {
  return Array.from({ length: n }, (_, i) => ({
    id: `turn-${i}`,
    query: { kind: "bubble", id: `q${i}`, role: "user", text: `ask ${i} about the build` },
    responses: [{ kind: "bubble", id: `a${i}`, role: "assistant", text: `answer ${i} is ready` }],
  }));
}

function mountPeek(scroller: HTMLElement, onJump: (rowId: string) => void = () => {}, count = 20) {
  return render(
    <ConversationScrollPeek
      onJump={onJump}
      turns={turns(count)}
      chunkHeights={Array(3).fill(1000)}
      turnsPerChunk={8}
      scroller={scroller}
      heightsTick={1}
    />,
  );
}

const origGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;
const origClientHeight = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");

describe("ConversationScrollPeek", () => {
  afterEach(() => {
    HTMLElement.prototype.getBoundingClientRect = origGetBoundingClientRect;
    if (origClientHeight) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClientHeight);
    cleanup();
  });

  it("does not open the card while scrolling", () => {
    const scroller = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 4000, configurable: true },
      clientHeight: { value: 800, configurable: true },
      scrollTop: { value: 2000, writable: true, configurable: true },
    });
    stubScrollTo(scroller);
    mountPeek(scroller);

    act(() => {
      scroller.dispatchEvent(new Event("scroll"));
    });

    expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeNull();
  });

  it("shows the hovered turn and hides when the pointer leaves", () => {
    const scroller = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 4000, configurable: true },
      clientHeight: { value: 800, configurable: true },
      scrollTop: { value: 0, writable: true, configurable: true },
    });
    stubScrollTo(scroller);
    stubPeekRects();
    mountPeek(scroller);

    const track = document.querySelector("[data-chat-scroll-peek-track]")!;
    fireEvent.pointerEnter(track, { clientY: 200 });

    const card = document.querySelector("[data-chat-scroll-peek-card]");
    expect(card).toBeTruthy();
    expect(card?.textContent).toMatch(/ask \d+/);
    expect(card?.textContent).toMatch(/answer \d+/);

    fireEvent.pointerMove(track, { clientY: 360 });
    const moved = document.querySelector("[data-chat-scroll-peek-card]");
    expect(moved).toBeTruthy();
    expect(moved?.getAttribute("style") ?? "").toMatch(/--peek-y/);

    vi.useFakeTimers();
    try {
      fireEvent.pointerLeave(track);
      expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeTruthy();
      act(() => {
        vi.advanceTimersByTime(300);
      });
      expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the card open while the pointer moves onto it, and jumps on click", () => {
    // Dec 12 2026: the card closed the moment the pointer left the dots, so it could not be reached.
    const scroller = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 4000, configurable: true },
      clientHeight: { value: 800, configurable: true },
      scrollTop: { value: 0, writable: true, configurable: true },
    });
    const jumped = vi.fn();
    stubPeekRects();
    mountPeek(scroller, jumped);
    const track = document.querySelector("[data-chat-scroll-peek-track]")!;

    vi.useFakeTimers();
    try {
      fireEvent.pointerEnter(track, { clientY: 360 });
      fireEvent.pointerLeave(track);
      const card = document.querySelector(".chat-scroll-peek-card")!;
      fireEvent.pointerEnter(card);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeTruthy();

      fireEvent.pointerDown(card);
      expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeTruthy();
      fireEvent.click(card);
      expect(jumped).toHaveBeenCalledWith(expect.stringMatching(/^q1\d$/));

      fireEvent.pointerLeave(card);
      act(() => {
        vi.advanceTimersByTime(300);
      });
      expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("closes the card on a press anywhere outside the ticks, or Escape", () => {
    // Oct 31 2026: a card opened by clicking a tick stayed up until the pointer crossed the strip.
    const scroller = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 4000, configurable: true },
      clientHeight: { value: 800, configurable: true },
      scrollTop: { value: 0, writable: true, configurable: true },
    });
    stubScrollTo(scroller);
    stubPeekRects();
    mountPeek(scroller);
    const track = document.querySelector("[data-chat-scroll-peek-track]")!;

    fireEvent.click(track, { clientY: 200 });
    expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeTruthy();
    fireEvent.pointerDown(track, { clientY: 220 });
    expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeTruthy();
    fireEvent.pointerDown(document.body);
    expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeNull();

    fireEvent.click(track, { clientY: 200 });
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(document.querySelector("[data-chat-scroll-peek-card]")).toBeNull();
  });

  it("is there from the first message on, also in a chat too short to scroll", () => {
    stubPeekRects();
    mountPeek(document.createElement("div"), undefined, 1);
    expect(document.querySelectorAll(".chat-scroll-peek-tick")).toHaveLength(1);
  });

  it("gives every message its own dot: the wheel moves a strip that is too long", () => {
    stubPeekRects(); // 400 px high: 29 dots fit
    const jumped = vi.fn();
    mountPeek(document.createElement("div"), jumped, 200);
    const track = document.querySelector("[data-chat-scroll-peek-track]")!;
    expect(document.querySelectorAll(".chat-scroll-peek-tick")).toHaveLength(29);
    fireEvent.click(track, { clientY: 0 });
    expect(jumped).toHaveBeenLastCalledWith("q0");
    fireEvent.wheel(track, { deltaY: 24 * 50, clientY: 0 });
    fireEvent.click(track, { clientY: 0 });
    expect(jumped).toHaveBeenLastCalledWith("q50");
    fireEvent.wheel(track, { deltaY: 24 * 500, clientY: 400 });
    fireEvent.click(track, { clientY: 400 });
    expect(jumped).toHaveBeenLastCalledWith("q199");
  });

  it("goes to the message when the timeline is clicked", () => {
    const scroller = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 4000, configurable: true },
      clientHeight: { value: 800, configurable: true },
      scrollTop: { value: 0, writable: true, configurable: true },
    });
    const jumped = vi.fn();
    stubPeekRects();

    render(
      <ConversationScrollPeek
        onJump={jumped}
        turns={turns(10)}
        chunkHeights={[2000]}
        turnsPerChunk={8}
        scroller={scroller}
        heightsTick={1}
      />,
    );

    const track = document.querySelector("[data-chat-scroll-peek-track]")!;
    fireEvent.click(track, { clientY: 400 });
    expect(jumped).toHaveBeenCalledWith("q9");
  });
});
