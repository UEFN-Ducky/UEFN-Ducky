// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { SandboxApp } from "../types/panel";

const api = vi.hoisted(() => ({
  sandbox_apps: vi.fn(),
  sandbox_relaunch: vi.fn(async () => ({ ok: true })),
  sandbox_stop_program: vi.fn(async () => ({ ok: true })),
  sandbox_stop_container: vi.fn(async () => ({ ok: true })),
  walls_enable_wsl: vi.fn(async () => ({ ok: true, restart_needed: true })),
  walls_allow_local: vi.fn(async () => ({ ok: true, local_servers: true, restart: [] as string[] })),
  sandbox_delete: vi.fn(async () => ({ ok: true })),
  plugin_call: vi.fn(),
  open_external_url: vi.fn(),
  open_focus_window: vi.fn(),
}));
const confirm = vi.hoisted(() => vi.fn(async () => true));
const remote = vi.hoisted(() => ({ on: false }));
const openTab = vi.hoisted(() => vi.fn());
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => remote.on }));
vi.mock("../contexts/ConfirmModalContext", () => ({ confirmFromHost: confirm }));
vi.mock("../navigation/openSandboxTab", () => ({ requestOpenSandboxTab: openTab }));

import { registerOpenSandboxAppTab } from "../navigation/openSandboxAppTab";
import { SandboxAppsDropdown, type SandboxApp as Row } from "./SandboxAppsDropdown";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  remote.on = false;
});

const app = (over: Partial<SandboxApp>): SandboxApp => ({
  conv_id: "c1", name: "web", chat: "Build a todo app", running: false, pid: 0, ports: [], launched: 1, picture: "", ...over,
});

it("always shows its button; with no apps the menu says so, and a press outside closes it", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [] });
  render(<SandboxAppsDropdown />);
  await waitFor(() => expect(api.sandbox_apps).toHaveBeenCalled());
  fireEvent.click(screen.getByRole("button", { name: "Apps" }));
  expect(screen.getByText("No apps yet")).toBeTruthy();
  expect(screen.queryByLabelText("Search apps")).toBeNull();
  fireEvent.pointerDown(document.body);
  expect(screen.queryByText("No apps yet")).toBeNull();
});

it("lists a service a chat created with its logs two clicks away, and draws an unknown kind as a box", async () => {
  // `chat_rows`' shape for a lone container `sandbox_container_create` made (S9.23).
  const service = { ...app({ name: "ducky-c1-web", running: true }), kind: "container", container: "ducky-c1-web", image: "nginx", services: [], networks: [], open_ports: [8080], ports: [8080] } as Row;
  const unknown = { ...app({ conv_id: "c2", name: "later" }), kind: "widget" } as unknown as Row;
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [service, unknown] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 1 running" }));
  expect(screen.getByText("later")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Logs of web" }));
  expect(openTab).toHaveBeenCalledWith({ conv_id: "c1", name: "ducky-c1-web", pane: "logs" });
});

it("runs a stopped app, stops, opens and deletes a running one", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ name: "web", running: true, pid: 42, ports: [5173], picture: "http://x/shot.png" }),
    app({ conv_id: "c2", name: "game" }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 1 running" }));

  fireEvent.click(screen.getByRole("button", { name: "Run game" }));
  expect(api.sandbox_relaunch).toHaveBeenCalledWith("c2", "game");
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop web" })).not.toHaveProperty("disabled", true));
  fireEvent.click(screen.getByRole("button", { name: "Stop web" }));
  expect(api.sandbox_stop_program).toHaveBeenCalledWith("c1", 42);

  // It can't be opened while it stops; this list still has it running afterwards.
  fireEvent.click(await screen.findByRole("button", { name: "Open web in your browser" }));
  expect(api.open_external_url).toHaveBeenCalledWith("http://localhost:5173");

  fireEvent.click(screen.getByRole("button", { name: "Delete web" }));
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledWith("c1"));
});

it("filters by running state and searches names and chats", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ name: "web", running: true, pid: 1, ports: [5173] }),
    app({ conv_id: "c2", name: "game", chat: "Platformer" }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: /Stopped/ }));
  expect(screen.queryByText("web")).toBeNull();
  expect(screen.getByText("game")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /All/ }));
  fireEvent.change(screen.getByLabelText("Search apps"), { target: { value: "platf" } });
  expect(screen.queryByText("web")).toBeNull();
  expect(screen.getByText("game")).toBeTruthy();
  fireEvent.change(screen.getByLabelText("Search apps"), { target: { value: "zzz" } });
  expect(screen.getByText("No apps match.")).toBeTruthy();
});

it("ticks several apps (Shift for a range) and stops or deletes them together", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ conv_id: "c1", name: "web", running: true, pid: 7, ports: [5173] }),
    app({ conv_id: "c2", name: "game" }),
    app({ conv_id: "c3", name: "site" }),
    app({ conv_id: "c3", name: "site-2" }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByLabelText("Select web"));
  fireEvent.click(screen.getByLabelText("Select site"), { shiftKey: true });
  expect(screen.getByText("3 selected")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: /Stop$/ }));
  await waitFor(() => expect(api.sandbox_stop_program).toHaveBeenCalledWith("c1", 7));
  expect(api.sandbox_stop_program).toHaveBeenCalledTimes(1);

  // The bulk buttons stay disabled until the Stop round ends; a click before that is dropped.
  await waitFor(() => expect(screen.getByRole("button", { name: "Delete 3" })).not.toHaveProperty("disabled", true));
  fireEvent.click(screen.getByRole("button", { name: "Delete 3" }));
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledTimes(3));
  expect(api.sandbox_delete.mock.calls.map((c) => (c as unknown[])[0])).toEqual(["c1", "c2", "c3"]);
  // The confirm names the sandbox-mate that goes too.
  expect((confirm.mock.calls[0] as unknown[])[0]).toMatchObject({ message: expect.stringContaining("site-2") });
  await waitFor(() => expect(screen.queryByText(/selected$/)).toBeNull());
});

it("asks every ticked sandbox to go at once: a slow one never holds up the rest, a failed one never stops them", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ conv_id: "c1", name: "web" }),
    app({ conv_id: "c2", name: "game" }),
    app({ conv_id: "c3", name: "site" }),
  ] });
  let answer: (value: { ok: boolean }) => void = () => {};
  api.sandbox_delete
    .mockImplementationOnce(async () => { throw new Error("bridge dropped"); })
    .mockImplementationOnce(() => new Promise<{ ok: boolean }>((resolve) => { answer = resolve; }));
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByLabelText("Select web"));
  fireEvent.click(screen.getByLabelText("Select site"), { shiftKey: true });
  fireEvent.click(screen.getByRole("button", { name: "Delete 3" }));
  // The backend lists only what is left.
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [app({ conv_id: "c1", name: "web" })] });
  // c3 is asked while c2 still deletes, after c1 failed (Dec 12 2026: one at a time, and a failure ended the round).
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledTimes(3));
  // c3 is done: it leaves at once; c2 still deletes; c1 failed and stays ticked.
  await waitFor(() => expect(screen.getByText("2 selected")).toBeTruthy());
  expect(screen.queryByText("site")).toBeNull();
  answer({ ok: true });
  await waitFor(() => expect(screen.getByText("1 selected")).toBeTruthy());
  expect(screen.queryByText("game")).toBeNull();
  expect(screen.getByRole("alert").textContent).toContain("bridge dropped");
});

it("after two successful removals both rows disappear immediately", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ conv_id: "c1", name: "web" }),
    app({ conv_id: "c2", name: "game" }),
    app({ conv_id: "c3", name: "keep" }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  // From here the list never answers: only the delete results can take the rows away.
  api.sandbox_apps.mockImplementation(() => new Promise(() => {}));
  fireEvent.click(screen.getByLabelText("Select web"));
  fireEvent.click(screen.getByLabelText("Select game"));
  fireEvent.click(screen.getByRole("button", { name: "Delete 2" }));
  await waitFor(() => expect(screen.queryByText("web")).toBeNull());
  expect(screen.queryByText("game")).toBeNull();
  expect(screen.getByText("keep")).toBeTruthy();
  expect(screen.queryByText(/selected$/)).toBeNull();
  api.sandbox_apps.mockReset();
});

it("opens a relayed app on its open port and shows the app's own port", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { ...app({ name: "web", running: true, pid: 5, ports: [5173] }), open_ports: [61001] },
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.getByText(/running · :5173/)).toBeTruthy();
  expect((document.querySelector("img.sandbox-app-icon") as HTMLImageElement).getAttribute("src"))
    .toBe("http://localhost:61001/favicon.ico");
  fireEvent.click(screen.getByRole("button", { name: "Open web in your browser" }));
  expect(api.open_external_url).toHaveBeenCalledWith("http://localhost:61001");
  fireEvent.click(screen.getByTitle("Open localhost:61001 in the Browser tab"));
  expect(api.plugin_call).toHaveBeenCalledWith("browser", "open_page", { url: "localhost:61001", front: true });
});

it("opens an app in its own tab or window; the browser stays a choice", async () => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Chrome/143 Edg/143.0");
  const tabs = vi.fn();
  const stop = registerOpenSandboxAppTab(tabs);
  const stack = { ...app({ name: "omarchy", running: true, ports: [6080] }), kind: "stack", open_ports: [6080], services: [] } as Row;
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [stack] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 1 running" }));
  expect(screen.getByRole("button", { name: "Open omarchy in your browser" })).toBeTruthy();
  fireEvent.click(screen.getByTitle("Open in its own tab"));
  expect(tabs).toHaveBeenCalledWith({ id: "sandbox-app:c1:stack:omarchy", kind: "sandbox-app", name: "omarchy" });
  expect(api.plugin_call).not.toHaveBeenCalled();
  stop();
  fireEvent.click(screen.getByRole("button", { name: "Apps · 1 running" }));
  fireEvent.click(await screen.findByRole("button", { name: "Open omarchy in its own window" }));
  expect(api.open_focus_window).toHaveBeenCalledWith("sandbox-app:c1:stack:omarchy", "omarchy", true);
  vi.restoreAllMocks();
});

it("never opens a stale port: a stopped app or one with no way in", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ name: "old", running: false, ports: [5173] }),
    { ...app({ conv_id: "c2", name: "shut", running: true, pid: 2, ports: [3000] }), open_ports: [] },
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.getByTitle("Run it to open it")).toHaveProperty("disabled", true);
  expect(screen.getByTitle("Its port can't be reached from this PC")).toHaveProperty("disabled", true);
  expect(screen.queryByRole("button", { name: /in your browser/ })).toBeNull();
});

it("works with a backend that lacks the sandbox methods", async () => {
  const list = api.sandbox_apps;
  const stop = api.sandbox_stop_container;
  Reflect.deleteProperty(api, "sandbox_apps");
  render(<SandboxAppsDropdown />);
  fireEvent.click(screen.getByRole("button", { name: "Apps" }));
  expect(screen.getByText("No apps yet")).toBeTruthy();
  cleanup();
  Object.assign(api, { sandbox_apps: list });
  list.mockResolvedValue({ ok: true, apps: [shop()] });
  Reflect.deleteProperty(api, "sandbox_stop_container");
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop shop" })).toHaveProperty("disabled", false));
  Object.assign(api, { sandbox_stop_container: stop });
});

it("says what a failed stop could not do", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop()] });
  api.sandbox_stop_container.mockResolvedValueOnce({ ok: false, error: "Ducky's Linux VM is stopped." } as never);
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  expect((await screen.findByRole("alert")).textContent).toBe("Ducky's Linux VM is stopped.");
});

it("gives focus back to the Apps button when the menu closes", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [app({ name: "web" })] });
  render(<SandboxAppsDropdown />);
  const trigger = await screen.findByRole("button", { name: /Apps/ });
  fireEvent.click(trigger);
  expect(document.activeElement).toBe(screen.getByLabelText("Search apps"));
  fireEvent.keyDown(document, { key: "Escape" });
  await waitFor(() => expect(document.activeElement).toBe(trigger));
});

it("puts focus in the menu with no apps too, and Tab goes round it instead of the page behind", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [] });
  render(<SandboxAppsDropdown />);
  const trigger = await screen.findByRole("button", { name: /Apps/ });
  fireEvent.click(trigger);
  const menu = screen.getByRole("dialog", { name: "Apps you built" });
  await waitFor(() => expect(menu.contains(document.activeElement)).toBe(true));
  const open = screen.getByRole("button", { name: "Open Sandbox" });
  open.focus();
  // The only control: Tab and Shift+Tab stay on it.
  expect(fireEvent.keyDown(open, { key: "Tab" })).toBe(false);
  expect(document.activeElement).toBe(open);
  expect(fireEvent.keyDown(open, { key: "Tab", shiftKey: true })).toBe(false);
  expect(document.activeElement).toBe(open);
  fireEvent.keyDown(document, { key: "Escape" });
  await waitFor(() => expect(document.activeElement).toBe(trigger));
});

it("offers Turn on WSL when an app's sandbox needs it", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { ...app({ name: "web" }), walls: false, walls_why: "This PC needs WSL for sandboxes. Press Turn on WSL (it asks for admin, then a restart)." },
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Turn on WSL" }));
  await waitFor(() => expect(api.walls_enable_wsl).toHaveBeenCalledTimes(1));
  expect(await screen.findByText("Restart Windows to finish.")).toBeTruthy();
});

it("an unreachable row offers the switch", async () => {
  const windows = { walls: "native" as const, walls_backend: "processcontainer" };
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { ...app({ name: "shut", running: true, pid: 2, ports: [5173] }), ...windows, open_ports: [] },
    { ...app({ conv_id: "c2", name: "open", running: true, pid: 3, ports: [3000] }), ...windows, open_ports: [3000] },
    { ...app({ conv_id: "c3", name: "mac", running: true, pid: 4, ports: [8000] }), walls: "native" as const, walls_backend: "seatbelt", open_ports: [] },
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  const toggles = screen.getAllByRole("switch", { name: "Allow local servers" });
  expect(toggles).toHaveLength(1);
  // The macOS row can't be reached either, but its walls have no such switch.
  expect(screen.getAllByTitle("Its port can't be reached from this PC")).toHaveLength(2);
  fireEvent.click(toggles[0]);
  await waitFor(() => expect(api.walls_allow_local).toHaveBeenCalledWith("c1", true));
  expect(confirm).toHaveBeenCalledTimes(1);
});

it("a refused allow from a row shows in the menu's alert line and stays off", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { ...app({ name: "shut", running: true, pid: 2, ports: [5173] }), walls: "native", walls_backend: "processcontainer", open_ports: [] },
  ] });
  api.walls_allow_local.mockResolvedValueOnce({ ok: false, error: "Only you can allow local servers." } as never);
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  const toggle = screen.getByRole("switch", { name: "Allow local servers" });
  fireEvent.click(toggle);
  expect((await screen.findByRole("alert")).textContent).toBe("Only you can allow local servers.");
  expect(toggle).toHaveProperty("checked", false);
});

it("opens a stack's project dashboard", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop(), app({ name: "web" })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.queryByRole("button", { name: "Open project web" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Open project shop" }));
  expect(openTab).toHaveBeenCalledWith({ conv_id: "c9", name: "shop", pane: "stacks" });
  await waitFor(() => expect(screen.queryByText("Apps you built")).toBeNull());
});

it("Select all ticks every shown app and the X clears it", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [app({ name: "a" }), app({ conv_id: "c2", name: "b" })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByLabelText("Select a"));
  fireEvent.click(screen.getByRole("button", { name: "Select all" }));
  expect(screen.getByText("2 selected")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Clear selection" }));
  expect(screen.queryByText(/selected$/)).toBeNull();
});

const shop = (over: Partial<Row> = {}): Row => ({
  conv_id: "c9", name: "shop", chat: "Shop", running: true, pid: 0, ports: [8080], open_ports: [8080], launched: 2,
  picture: "", kind: "stack",
  services: [{ name: "web" }, { name: "api" }, { name: "db" }],
  ...over,
});

it("shows a stack by the name its chat gave it", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop({ name: "ducky-7d4f8670-shop" })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 1 running" }));
  expect(await screen.findByRole("button", { name: "Stop shop" })).toBeTruthy();
  expect(document.body.textContent).not.toContain("ducky-7d4f8670");
});

it("renders a stack row with its services", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop()] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 1 running" }));
  expect(screen.getByText(/stack · 3 services · running · :8080/)).toBeTruthy();
  expect(document.querySelector(".sandbox-app-icon--stack")).toBeTruthy();
  // A stack has no favicon or screenshot: its own icon only.
  expect(document.querySelector("img.sandbox-app-icon")).toBeNull();
  fireEvent.click(screen.getByTitle("Open localhost:8080 in the Browser tab"));
  expect(api.plugin_call).toHaveBeenCalledWith("browser", "open_page", { url: "localhost:8080", front: true });
});

it("stops a stack with sandbox_stop_container", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop()] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  await waitFor(() => expect(api.sandbox_stop_container).toHaveBeenCalledWith("c9", "shop"));
  expect(api.sandbox_stop_program).not.toHaveBeenCalled();
});

it("says a slow stop is under way from the click until the list has it stopped, and takes no second click", async () => {
  let ended: (value: { ok: boolean }) => void = () => {};
  api.sandbox_stop_container.mockImplementationOnce(() => new Promise<{ ok: boolean }>((resolve) => { ended = resolve; }));
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop({ name: "ducky-7d4f8670-shop" }), app({ name: "web", running: true, pid: 3, ports: [5173] })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  expect(screen.getByRole("status").textContent).toBe("stopping…");
  // Another row's action ends meanwhile: the first one still says so.
  fireEvent.click(screen.getByRole("button", { name: "Stop web" }));
  await waitFor(() => expect(screen.getAllByRole("status")).toHaveLength(1));
  const button = screen.getByRole("button", { name: "Stop shop" });
  expect(button).toHaveProperty("disabled", true);
  fireEvent.click(button);
  expect(api.sandbox_stop_container).toHaveBeenCalledTimes(1);
  expect(screen.queryByRole("button", { name: "Open shop in your browser" })).toBeNull();
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop({ name: "ducky-7d4f8670-shop", running: false })] });
  ended({ ok: true });
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(screen.getByText(/services · stopped/)).toBeTruthy();
});

it("Logs opens the Sandbox tab on that row", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop()] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Logs of shop" }));
  expect(openTab).toHaveBeenCalledWith({ conv_id: "c9", name: "shop", pane: "logs" });
  await waitFor(() => expect(screen.queryByText("Apps you built")).toBeNull());
});

it("Open Sandbox asks for the tab and closes the menu; a remote window has no button", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps" }));
  fireEvent.click(screen.getByRole("button", { name: "Open Sandbox" }));
  expect(openTab).toHaveBeenCalledWith();
  await waitFor(() => expect(screen.queryByText("Apps you built")).toBeNull());
  remote.on = true;
  fireEvent.click(screen.getByRole("button", { name: "Apps" }));
  expect(screen.getByText("Apps you built")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Open Sandbox" })).toBeNull();
});

it("tags a shared sandbox", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop({ networks: ["team-net"] }), app({ name: "solo" })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.getAllByText("shared: team-net")).toHaveLength(1);
});

it("counts container rows in the filters", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    shop(),
    shop({ conv_id: "c8", name: "redis", kind: "container", running: false, services: undefined }),
    app({ name: "web", running: true, pid: 3, ports: [5173] }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: "Apps · 2 running" }));
  expect(screen.getByRole("button", { name: /All/ }).textContent).toContain("3");
  expect(screen.getByRole("button", { name: /^Running/ }).textContent).toContain("2");
  fireEvent.click(screen.getByRole("button", { name: /Stopped/ }));
  expect(screen.getByText("redis")).toBeTruthy();
  expect(screen.getByText(/^container · stopped/)).toBeTruthy();
  expect(screen.queryByText("shop")).toBeNull();
});

it("bulk stop uses each row's own method", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ name: "web", running: true, pid: 11, ports: [5173] }),
    shop(),
    shop({ conv_id: "c7", name: "kind-ducky", kind: "cluster", services: undefined }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByLabelText("Select web"));
  fireEvent.click(screen.getByRole("button", { name: "Select all" }));
  fireEvent.click(screen.getByRole("button", { name: /Stop$/ }));
  await waitFor(() => expect(api.sandbox_stop_container).toHaveBeenCalledWith("c9", "shop"));
  expect(api.sandbox_stop_program).toHaveBeenCalledWith("c1", 11);
  // A cluster can only be removed: never asked to stop, its own Stop is off and says why.
  expect(api.sandbox_stop_container).toHaveBeenCalledTimes(1);
  const clusterStop = screen.getByRole("button", { name: "Stop kind-ducky" });
  expect(clusterStop).toHaveProperty("disabled", true);
  expect(clusterStop.getAttribute("title")).toBe("Stop or remove a cluster on its Kubernetes page.");
});

it("Run shows only for apps", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    app({ name: "game" }),
    shop({ running: false }),
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.getByRole("button", { name: "Run game" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Run shop" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Stop shop" })).toBeNull();
});

it("deleting a container row's sandbox says its named volumes stay", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [shop()] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  fireEvent.click(screen.getByRole("button", { name: "Delete shop" }));
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledWith("c9"));
  expect((confirm.mock.calls[0] as unknown[])[0]).toMatchObject({
    message: expect.stringContaining("Named volumes stay"),
  });
});

it("tags a VM app", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { ...app({ name: "web" }), walls: "vm" },
    { ...app({ conv_id: "c2", name: "game" }), walls: false, walls_why: "This PC needs WSL for sandboxes." },
    { ...app({ conv_id: "c3", name: "site" }), walls: "native" },
  ] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  expect(screen.getAllByLabelText("Linux VM")).toHaveLength(1);
  expect(screen.getAllByLabelText("Not walled")).toHaveLength(1);
  expect(screen.getByLabelText("Not walled").getAttribute("title")).toBe("This PC needs WSL for sandboxes.");
});

it("shows the app's favicon, then its screenshot when there is none", async () => {
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [app({ running: true, pid: 1, ports: [8000], picture: "http://x/shot.png" })] });
  render(<SandboxAppsDropdown />);
  fireEvent.click(await screen.findByRole("button", { name: /Apps/ }));
  const img = document.querySelector("img.sandbox-app-icon") as HTMLImageElement;
  expect(img.getAttribute("src")).toBe("http://localhost:8000/favicon.ico");
  fireEvent.error(img);
  expect((document.querySelector("img.sandbox-app-icon") as HTMLImageElement).getAttribute("src")).toBe("http://x/shot.png");
  fireEvent.click(screen.getByTitle("Open localhost:8000 in the Browser tab"));
  // The person's click shows the page: the Browser tab comes to the front (Dec 10 2026: it opened
  // behind the tab they were on, as an agent's page does, so the click seemed to do nothing).
  expect(api.plugin_call).toHaveBeenCalledWith("browser", "open_page", { url: "localhost:8000", front: true });
});
