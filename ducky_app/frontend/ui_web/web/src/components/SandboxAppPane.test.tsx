// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  sandbox_apps: vi.fn(),
  sandbox_relaunch: vi.fn(async () => ({ ok: true })),
  open_external_url: vi.fn(),
  open_focus_window: vi.fn(),
}));
const remote = vi.hoisted(() => ({ on: false }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => remote.on }));

import { focusIdToEditorTab } from "../hooks/useFocusWindow";
import { validateSnapshot } from "../hooks/useEditorWorkspace";
import {
  canShowSandboxApp, parseSandboxAppTabId, registerOpenSandboxAppTab, requestOpenSandboxAppTab, sandboxAppTab, sandboxAppTabId,
} from "../navigation/openSandboxAppTab";
import { createDefaultLayout } from "../utils/editorLayoutOps";
import { stopKey, whileStopping } from "../utils/sandboxStopping";
import { getZen, setZen } from "../utils/zen";
import { SandboxAppPane } from "./SandboxAppPane";

const APP = { conv_id: "c1", kind: "stack", name: "omarchy" };
const ID = sandboxAppTabId(APP);
const row = (over: object) => ({ ...APP, running: true, pid: 0, ports: [6080], open_ports: [6080], launched: 1, picture: "", ...over });
const userAgent = (value: string) => vi.spyOn(navigator, "userAgent", "get").mockReturnValue(value);
const frame = () => document.querySelector("iframe");

beforeEach(() => userAgent("Chrome/143 Safari/537.36 Edg/143.0"));
afterEach(() => {
  cleanup();
  act(() => setZen(false));
  vi.restoreAllMocks();
  vi.clearAllMocks();
  remote.on = false;
});

describe("the tab's id", () => {
  it("names the app and survives a window of its own and a restart", () => {
    expect(parseSandboxAppTabId(ID)).toEqual(APP);
    expect(parseSandboxAppTabId(sandboxAppTabId({ ...APP, name: "a:b" }))?.name).toBe("a:b");
    expect(parseSandboxAppTabId("sandbox:main")).toBeNull();
    const tab = sandboxAppTab(APP, "Omarchy");
    expect(focusIdToEditorTab(ID, "Omarchy")).toEqual(tab);
    const saved = validateSnapshot({ version: 1, openTabs: [tab], layout: createDefaultLayout([ID]) }, [], new Set());
    expect(saved.openTabs).toEqual([tab]);
  });
});

describe("where it may be shown", () => {
  it("only in WebView2, whose bridge never hears a frame", () => {
    const open = vi.fn();
    const stop = registerOpenSandboxAppTab(open);
    expect(requestOpenSandboxAppTab(APP, "Omarchy")).toBe(true);
    userAgent("AppleWebKit/605.1.15 Safari/605.1.15");
    expect(canShowSandboxApp()).toBe(false);
    expect(requestOpenSandboxAppTab(APP, "Omarchy")).toBe(false);
    userAgent("Edg/143.0");
    remote.on = true;
    expect(canShowSandboxApp()).toBe(false);
    stop();
    expect(open).toHaveBeenCalledTimes(1);
  });
});

describe("the pane", () => {
  it("shows the running app, and never lets it move or cover Ducky", async () => {
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [row({ conv_id: "c2", ports: [1], open_ports: [1] }), row({})] });
    render(<SandboxAppPane tabId={ID} title="Omarchy" visible ownWindow={false} />);
    await waitFor(() => expect(frame()?.getAttribute("src")).toBe("http://localhost:6080/"));
    const allowed = frame()!.getAttribute("sandbox")!.split(" ");
    expect(allowed).toContain("allow-scripts");
    for (const never of ["allow-top-navigation", "allow-top-navigation-by-user-activation", "allow-popups", "allow-modals", "allow-downloads"]) {
      expect(allowed).not.toContain(never);
    }
    fireEvent.click(screen.getByRole("button", { name: /^Open in your browser/ }));
    expect(api.open_external_url).toHaveBeenCalledWith("http://localhost:6080");
    fireEvent.click(screen.getByRole("button", { name: "Open in its own window" }));
    expect(api.open_focus_window).toHaveBeenCalledWith(ID, "Omarchy", true);
  });

  it("its zen button gives it the screen alone until zen ends", async () => {
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [row({})] });
    const { container } = render(<SandboxAppPane tabId={ID} title="Omarchy" visible ownWindow={false} />);
    fireEvent.click(await screen.findByRole("button", { name: /^Zen mode/ }));
    expect(getZen()).toBe(true);
    expect(container.querySelector(".is-alone")).toBeTruthy();
    act(() => setZen(false));
    expect(container.querySelector(".is-alone")).toBeNull();
  });

  it("says it is stopping while a Stop from the menu or the Sandbox tab is under way", async () => {
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [row({})] });
    render(<SandboxAppPane tabId={ID} title="Omarchy" visible ownWindow={false} />);
    await waitFor(() => expect(frame()).toBeTruthy());
    let ended = () => {};
    act(() => void whileStopping([stopKey("c1", "omarchy")], () => new Promise<void>((done) => { ended = done; })));
    expect(screen.getByText("Omarchy is stopping…")).toBeTruthy();
    expect(frame()).toBeNull();
    await act(async () => ended());
    expect(frame()).toBeTruthy();
  });

  it("a stopped app can be run; a stack is started in the Sandbox tab; a gone one says so", async () => {
    const app = { conv_id: "c1", kind: "app", name: "web" };
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [{ ...row({ running: false }), ...app, kind: undefined }] });
    render(<SandboxAppPane tabId={sandboxAppTabId(app)} title="web" visible ownWindow={false} />);
    fireEvent.click(await screen.findByRole("button", { name: "Run" }));
    expect(api.sandbox_relaunch).toHaveBeenCalledWith("c1", "web");
    cleanup();
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [row({ running: false })] });
    render(<SandboxAppPane tabId={ID} title="Omarchy" visible ownWindow={false} />);
    await screen.findByText("Omarchy is stopped.");
    expect(screen.queryByRole("button", { name: "Run" })).toBeNull();
    expect(screen.getByRole("button", { name: "Show in Sandbox" })).toBeTruthy();
    cleanup();
    api.sandbox_apps.mockResolvedValue({ ok: true, apps: [] });
    render(<SandboxAppPane tabId={ID} title="Omarchy" visible ownWindow={false} />);
    await screen.findByText("This app's sandbox is gone.");
  });
});
