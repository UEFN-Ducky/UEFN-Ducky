// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const chrome = vi.hoisted(() => vi.fn());
vi.mock("../remote/ownWindow", () => ({ ownWindow: { chrome } }));

const { getZen, installZenKeys, setZen, subscribeZen } = await import("./zen");

const press = (key: string, target: EventTarget = document.body) => {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
  target.dispatchEvent(event);
  return event;
};

let stop: () => void = () => {};
beforeEach(() => {
  stop = installZenKeys();
});
afterEach(() => {
  stop();
  setZen(false);
  chrome.mockClear();
  document.body.innerHTML = "";
  document.documentElement.className = "";
});

describe("zen mode", () => {
  it("F11 covers the monitor and gives the window back", () => {
    const heard = vi.fn();
    const unsubscribe = subscribeZen(heard);
    expect(press("F11").defaultPrevented).toBe(true);
    expect(getZen()).toBe(true);
    press("F11");
    expect(getZen()).toBe(false);
    expect(chrome.mock.calls).toEqual([["fullscreen", true], ["fullscreen", false]]);
    expect(heard).toHaveBeenCalledTimes(2);
    unsubscribe();
  });

  it("Escape leaves zen, and does nothing outside it", () => {
    press("Escape");
    expect(chrome).not.toHaveBeenCalled();
    setZen(true);
    press("Escape");
    expect(getZen()).toBe(false);
  });

  it("Escape first closes a menu, even one that is gone when the key gets here", () => {
    setZen(true);
    document.body.innerHTML = '<div role="menu"></div>';
    const close = () => document.querySelector('[role="menu"]')?.remove();
    document.addEventListener("keydown", close);
    press("Escape");
    expect(getZen()).toBe(true);
    press("Escape");
    expect(getZen()).toBe(false);
    document.removeEventListener("keydown", close);
  });

  it("Escape in a text box or taken by something else stays there", () => {
    setZen(true);
    document.body.innerHTML = '<textarea></textarea><div id="taker"></div>';
    press("Escape", document.querySelector("textarea")!);
    expect(getZen()).toBe(true);
    const taker = document.querySelector("#taker")!;
    taker.addEventListener("keydown", (e) => e.preventDefault());
    press("Escape", taker);
    expect(getZen()).toBe(true);
  });

  it("a page's own full screen is not zen", async () => {
    document.documentElement.classList.add("window-fullscreen");
    await Promise.resolve();
    expect(getZen()).toBe(false);
    setZen(true);
    document.documentElement.classList.remove("window-fullscreen");
    await Promise.resolve();
    expect(getZen()).toBe(true);
  });
});
