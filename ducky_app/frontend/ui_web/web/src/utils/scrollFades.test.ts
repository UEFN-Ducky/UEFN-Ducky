// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { fadeState, watchScrollFades } from "./scrollFades";

describe("chat edge fades", () => {
  it("fades only the edge with text hidden past it", () => {
    // Dec 12 2026: text was cut hard under the tab bar with no hint more was there.
    expect(fadeState(0, 2000, 500)).toEqual({ above: false, below: true });
    expect(fadeState(700, 2000, 500)).toEqual({ above: true, below: true });
    expect(fadeState(1500, 2000, 500)).toEqual({ above: true, below: false });
    expect(fadeState(1499, 2000, 500)).toEqual({ above: true, below: false });
    expect(fadeState(0, 400, 500)).toEqual({ above: false, below: false });
  });

  it("marks the host and clears it when stopped", () => {
    const scroller = document.createElement("div");
    const host = document.createElement("div");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 2000, configurable: true },
      clientHeight: { value: 500, configurable: true },
      scrollTop: { value: 700, writable: true, configurable: true },
    });
    const stop = watchScrollFades(scroller, host);
    expect(host.hasAttribute("data-fade-top")).toBe(true);
    expect(host.hasAttribute("data-fade-bottom")).toBe(true);
    stop();
    expect(host.hasAttribute("data-fade-top")).toBe(false);
    expect(host.hasAttribute("data-fade-bottom")).toBe(false);
  });
});
