// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  sandbox_status: vi.fn(),
  walls_enable_wsl: vi.fn(async () => ({ ok: true, restart_needed: true })),
  walls_allow_apparmor: vi.fn(async () => ({ ok: true })),
  walls_allow_local: vi.fn(async (_conv: string, on: boolean) => ({ ok: true, local_servers: on, restart: [] as string[] })),
}));
const askFirst = vi.hoisted(() => vi.fn(async () => true));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../contexts/ConfirmModalContext", () => ({
  useConfirmModal: () => ({ confirm: vi.fn(async () => true) }),
  confirmFromHost: askFirst,
}));

import { SandboxSection } from "./SandboxSection";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const WSL_WHY = "This PC needs WSL for sandboxes. Press Turn on WSL (it asks for admin, then a restart).";
const APPARMOR_WHY = "Ubuntu's AppArmor blocks bubblewrap. Allow Ducky's sandbox rule (it asks for admin).";
const status = (over: Record<string, unknown>) => ({ ok: true, exists: true, size_mb: 3, programs: [], ...over });

it("shows Walled for native walls", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: "native", walls_backend: "mxc" }));
  render(<SandboxSection convId="c1" />);
  expect(await screen.findByLabelText("Walled")).toBeTruthy();
  expect(screen.queryByText("Not walled")).toBeNull();
});

it("shows Walled · Linux VM", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: "vm", walls_backend: "podman" }));
  render(<SandboxSection convId="c1" />);
  expect((await screen.findByLabelText("Walled · Linux VM")).textContent).toContain("Walled · Linux VM");
});

it("shows Walls off when the person turned them off", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: "off" }));
  render(<SandboxSection convId="c1" />);
  expect(await screen.findByLabelText("Walls off")).toBeTruthy();
});

it("shows Not walled with the reason", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: false, walls_why: "Turn on virtualization in the PC's BIOS, or move to Windows 11." }));
  render(<SandboxSection convId="c1" />);
  expect(await screen.findByLabelText("Not walled")).toBeTruthy();
  expect(screen.getByText("Turn on virtualization in the PC's BIOS, or move to Windows 11.")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Turn on WSL" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Allow Ducky's sandbox rule" })).toBeNull();
});

it("offers Turn on WSL for the WSL reason and calls it", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: false, walls_why: WSL_WHY }));
  render(<SandboxSection convId="c1" />);
  fireEvent.click(await screen.findByRole("button", { name: "Turn on WSL" }));
  await waitFor(() => expect(api.walls_enable_wsl).toHaveBeenCalledTimes(1));
  // the button calls walls_enable_wsl and shows the restart note, then reads the status again.
  expect(await screen.findByText("Restart Windows to finish.")).toBeTruthy();
  await waitFor(() => expect(api.sandbox_status).toHaveBeenCalledTimes(2));
  expect(api.walls_allow_apparmor).not.toHaveBeenCalled();
});

it("shows why a declined WSL prompt did nothing", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: false, walls_why: WSL_WHY }));
  api.walls_enable_wsl.mockResolvedValueOnce({ ok: false, error: "Windows didn't get permission." } as never);
  render(<SandboxSection convId="c1" />);
  fireEvent.click(await screen.findByRole("button", { name: "Turn on WSL" }));
  expect(await screen.findByText("Windows didn't get permission.")).toBeTruthy();
});

it("offers the AppArmor button for its reason", async () => {
  api.sandbox_status.mockResolvedValue(status({ walls: false, walls_why: APPARMOR_WHY }));
  render(<SandboxSection convId="c1" />);
  fireEvent.click(await screen.findByRole("button", { name: "Allow Ducky's sandbox rule" }));
  await waitFor(() => expect(api.walls_allow_apparmor).toHaveBeenCalledTimes(1));
  await waitFor(() => expect(api.sandbox_status).toHaveBeenCalledTimes(2));
  expect(screen.queryByRole("button", { name: "Turn on WSL" })).toBeNull();
});

it("opens a program on its open ports when the backend sends them", async () => {
  api.sandbox_status.mockResolvedValue(status({
    programs: [{ pid: 1, name: "web", started: 1, listening: [5173], open_ports: [61001] }],
  }));
  render(<SandboxSection convId="c1" />);
  fireEvent.click(await screen.findByText("Sandbox"));
  expect(screen.getByRole("button", { name: ":61001" }).getAttribute("title")).toBe("Open localhost:61001 in the Browser tab");
  expect(screen.queryByRole("button", { name: ":5173" })).toBeNull();
});

const WINDOWS = { walls: "native", walls_backend: "processcontainer" };

it("the switch asks before it allows", async () => {
  api.sandbox_status.mockResolvedValue(status(WINDOWS));
  render(<SandboxSection convId="c1" />);
  const toggle = await screen.findByRole("switch", { name: "Allow local servers" });
  expect(toggle).toHaveProperty("checked", false);
  askFirst.mockResolvedValueOnce(false);
  fireEvent.click(toggle);
  await waitFor(() => expect(askFirst).toHaveBeenCalledTimes(1));
  expect((askFirst.mock.calls[0] as unknown[])[0]).toMatchObject({
    message: "Programs in this sandbox will be able to reach every local port on this PC. Allow?",
  });
  expect(api.walls_allow_local).not.toHaveBeenCalled();
  fireEvent.click(toggle);
  await waitFor(() => expect(api.walls_allow_local).toHaveBeenCalledWith("c1", true));
  await waitFor(() => expect(toggle).toHaveProperty("checked", true));
});

it("the badge says local ports are open", async () => {
  const why = "Local ports open: programs in this sandbox can reach every local port on this PC.";
  api.sandbox_status.mockResolvedValue(status({ ...WINDOWS, local_servers: true, walls_why: why }));
  render(<SandboxSection convId="c1" />);
  const badge = await screen.findByLabelText("Walls: local ports open");
  expect(badge.getAttribute("title")).toBe(why);
  expect(document.querySelector(".sandbox-walls--local.is-warning")).toBeTruthy();
  expect(screen.queryByLabelText("Walled")).toBeNull();
  // Turning it off asks nothing.
  fireEvent.click(screen.getByRole("switch", { name: "Allow local servers" }));
  await waitFor(() => expect(api.walls_allow_local).toHaveBeenCalledWith("c1", false));
  expect(askFirst).not.toHaveBeenCalled();
});

it("restart names are listed", async () => {
  api.sandbox_status.mockResolvedValue(status(WINDOWS));
  api.walls_allow_local.mockResolvedValueOnce({ ok: true, local_servers: true, restart: ["vite", "api"] });
  render(<SandboxSection convId="c1" />);
  fireEvent.click(await screen.findByRole("switch", { name: "Allow local servers" }));
  expect(await screen.findByText("Restart vite, api to use it")).toBeTruthy();
});

it("a refused allow leaves it off", async () => {
  api.sandbox_status.mockResolvedValue(status(WINDOWS));
  api.walls_allow_local.mockResolvedValueOnce({ ok: false, error: "The local secret guard could not start." } as never);
  render(<SandboxSection convId="c1" />);
  const toggle = await screen.findByRole("switch", { name: "Allow local servers" });
  fireEvent.click(toggle);
  expect((await screen.findByRole("alert")).textContent).toBe("The local secret guard could not start.");
  expect(toggle).toHaveProperty("checked", false);
  expect(screen.getByLabelText("Walled")).toBeTruthy();
});

it("has no local servers switch on macOS, Linux or VM sandboxes", async () => {
  for (const walls of [{ walls: "native", walls_backend: "seatbelt" }, { walls: "native", walls_backend: "bubblewrap" }, { walls: "vm", walls_backend: "vm" }]) {
    api.sandbox_status.mockResolvedValue(status(walls));
    render(<SandboxSection convId="c1" />);
    await screen.findByText("Sandbox");
    await waitFor(() => expect(document.querySelector(".sandbox-walls")).toBeTruthy());
    expect(screen.queryByRole("switch")).toBeNull();
    cleanup();
  }
});

it("every walls class the components render has a stylesheet rule", async () => {
  const { readFileSync } = await import("node:fs");
  const { resolve } = await import("node:path");
  // From the web folder vitest runs in (Vite rewrites `new URL(..., import.meta.url)` as an asset).
  const css = (name: string) => readFileSync(resolve("src/theme/styles", name), "utf8");
  const chat = css("chat.css");
  const terminal = css("terminal.css");
  // Selectors here hold only letters, dashes and dots: escaping the dots is enough.
  const rule = (sheet: string, selector: string) => new RegExp(selector.split(".").join("\\.") + "[\\s,:{.]").test(sheet);
  // SandboxSection: the badge, each state WallsBadge names, its reason, fix, notes and switch.
  for (const selector of [
    ".sandbox-walls", ".sandbox-walls-badge", ".sandbox-walls--native", ".sandbox-walls--vm", ".sandbox-walls--off",
    ".sandbox-walls--none", ".sandbox-walls--local.is-warning", ".sandbox-walls-why", ".sandbox-walls-fix",
    ".sandbox-walls-note", ".sandbox-walls-note.is-error", ".sandbox-local-servers", ".sandbox-local-servers-switch",
  ]) expect(rule(chat, selector), `chat.css has no rule for ${selector}`).toBe(true);
  // SandboxAppsDropdown: row tags, the WSL prompt and the alert line.
  for (const selector of [".sandbox-app-tag", ".sandbox-app-tag.is-warning", ".sandbox-apps-walls", ".sandbox-apps-problem"]) {
    expect(rule(terminal, selector), `terminal.css has no rule for ${selector}`).toBe(true);
  }
  // Local ports open is amber, from the theme, and still (no endless animation).
  const local = chat.slice(chat.indexOf(".sandbox-walls--local.is-warning"));
  const block = local.slice(0, local.indexOf("}"));
  expect(block).toContain("color: var(--amber)");
  expect(block).toContain("color-mix(in srgb, var(--amber) 45%, var(--border))");
  const walls = chat.slice(chat.indexOf(".sandbox-walls {"), chat.indexOf(".sandbox-local-servers-switch input"));
  expect(walls).not.toMatch(/animation|#[0-9a-f]{3,8}\b/i);
});

it("shows no badge when the backend does not report walls yet", async () => {
  api.sandbox_status.mockResolvedValue(status({}));
  render(<SandboxSection convId="c1" />);
  expect(await screen.findByText("Sandbox")).toBeTruthy();
  expect(document.querySelector(".sandbox-walls")).toBeNull();
});
