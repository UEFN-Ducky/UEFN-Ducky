// @vitest-environment jsdom
import { cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { EditorTab } from "../types/panel";

const page = vi.hoisted(() => ({
  remote: false,
  wid: "focus-1",
  prepare: vi.fn(async () => undefined),
  ready: vi.fn(async (_wid: string, _stage: string) => undefined),
}));

vi.mock("../hooks/usePanelApi", () => ({
  isRemote: () => page.remote,
  getApi: () => ({ prepare_focus_window: page.prepare, focus_window_ready: page.ready }),
}));
vi.mock("../tabs/tabRegistryClient", () => ({
  get WINDOW_ID() {
    return page.wid;
  },
}));

const tab = (id: string): EditorTab => ({ id, kind: "chat", name: `Tab ${id}` }) as EditorTab;
const said = () => page.ready.mock.calls.map(([wid, stage]) => `${wid} ${stage}`);

let frames: FrameRequestCallback[] = [];
const nextFrame = () => {
  const now = frames;
  frames = [];
  for (const run of now) run(0);
};

let spare: typeof import("./spareWindow");

beforeEach(async () => {
  vi.useFakeTimers();
  vi.resetModules();
  page.remote = false;
  page.wid = "focus-1";
  page.prepare.mockClear();
  page.ready.mockClear();
  frames = [];
  vi.stubGlobal("requestAnimationFrame", (run: FrameRequestCallback) => frames.push(run));
  vi.stubGlobal("cancelAnimationFrame", () => {
    frames = [];
  });
  window.history.replaceState(null, "", "/?focus=chat%3Aa&title=A&wid=focus-1");
  spare = await import("./spareWindow");
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("prepareFocusWindow", () => {
  it("asks once for the drags of five seconds", () => {
    spare.prepareFocusWindow();
    spare.prepareFocusWindow();
    vi.advanceTimersByTime(4999);
    spare.prepareFocusWindow();
    expect(page.prepare).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(1);
    spare.prepareFocusWindow();
    expect(page.prepare).toHaveBeenCalledTimes(2);
  });

  it("asks nothing from a phone", () => {
    page.remote = true;
    spare.prepareFocusWindow();
    expect(page.prepare).not.toHaveBeenCalled();
  });
});

describe("useSpareWindow", () => {
  it("takes tabs at once, and is shown two frames after its first tab", () => {
    const { rerender } = renderHook(({ tabs }) => spare.useSpareWindow(tabs), { initialProps: { tabs: [] as EditorTab[] } });
    vi.advanceTimersByTime(10_000);
    expect(said()).toEqual(["focus-1 hooks"]);
    rerender({ tabs: [tab("chat:a")] });
    nextFrame();
    expect(said()).toEqual(["focus-1 hooks"]);
    nextFrame();
    expect(said()).toEqual(["focus-1 hooks", "focus-1 shown"]);
    // More tabs, and the time for a window without frames: said once.
    rerender({ tabs: [tab("chat:a"), tab("chat:b")] });
    vi.advanceTimersByTime(1000);
    expect(said()).toHaveLength(2);
  });

  it("does not wait for frames that never come", () => {
    renderHook(() => spare.useSpareWindow([tab("chat:a")]));
    vi.advanceTimersByTime(249);
    expect(said()).toEqual(["focus-1 hooks"]);
    vi.advanceTimersByTime(1);
    expect(said()).toEqual(["focus-1 hooks", "focus-1 shown"]);
  });

  it("names a window loaded ahead after its first tab, and no other window", () => {
    window.history.replaceState(null, "", "/?focus=spare%3Awindow&title=&wid=focus-1");
    const { rerender } = renderHook(({ tabs }) => spare.useSpareWindow(tabs), { initialProps: { tabs: [] as EditorTab[] } });
    expect(new URLSearchParams(window.location.search).get("focus")).toBe("spare:window");
    rerender({ tabs: [tab("chat:b")] });
    const named = new URLSearchParams(window.location.search);
    expect([named.get("focus"), named.get("title"), named.get("wid")]).toEqual(["chat:b", "Tab chat:b", "focus-1"]);
    rerender({ tabs: [tab("chat:c")] });
    expect(new URLSearchParams(window.location.search).get("focus")).toBe("chat:b");
  });

  it("says nothing in the main window", () => {
    page.wid = "main";
    renderHook(() => spare.useSpareWindow([tab("chat:a")]));
    nextFrame();
    nextFrame();
    vi.advanceTimersByTime(1000);
    expect(said()).toEqual([]);
  });
});
