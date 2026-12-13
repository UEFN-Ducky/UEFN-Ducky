// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SandboxRow } from "../types/panel";
import { SANDBOX_FIXTURES, fixtureRow } from "../types/sandboxFixtures";

const api = vi.hoisted(() => ({
  sandbox_overview: vi.fn(),
  sandbox_rows: vi.fn(),
  sandbox_apps: vi.fn(),
  sandbox_action: vi.fn(async () => ({ ok: true, generation: 7, job: {} })),
  sandbox_stop_program: vi.fn(async () => ({ ok: true })),
  sandbox_relaunch: vi.fn(async () => ({ ok: true })),
  sandbox_delete: vi.fn(async () => ({ ok: true })),
  sandbox_open_folder: vi.fn(async () => ({ ok: true })),
  plugin_call: vi.fn(),
}));
const confirm = vi.hoisted(() => vi.fn(async () => true));
const openChat = vi.hoisted(() => vi.fn(() => true));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../contexts/ConfirmModalContext", () => ({ confirmFromHost: confirm }));
vi.mock("../navigation/openChatReference", () => ({ requestOpenChatTab: openChat }));

import { SandboxView } from "./SandboxView";

const meter = (memory_mb: number, disk_mb?: number) => ({ memory_mb, cpu_percent: 1, at: 1, ...(disk_mb ? { disk_mb } : {}) });
const ROWS: SandboxRow[] = [
  fixtureRow({ id: "sb-1", kind: "sandbox", name: "Chat padding and bullets", conv_id: "c1", ports: [], image: undefined, meter: meter(0, 212) }),
  fixtureRow({ id: "app-1", kind: "app", name: "ducky-ui-dev", conv_id: "c1", budget: "apps", ports: [63466], image: undefined, meter: meter(212) }),
  fixtureRow({ id: "stack-1", kind: "stack", name: "shop", conv_id: "c1", ports: [] }),
  fixtureRow({ id: "svc-1", kind: "container", name: "shop-db", conv_id: "c1", parent_id: "stack-1" }),
  fixtureRow({ id: "vol-1", kind: "volume", name: "pgdata", conv_id: "c1", state: "stopped", ports: [], meter: null }),
  fixtureRow({ id: "net-1", kind: "network", name: "shopnet", conv_id: "c1" }),
  fixtureRow({ id: "sb-2", kind: "sandbox", name: "Empty chat", conv_id: "c2", ports: [] }),
];

beforeEach(() => {
  api.sandbox_overview.mockResolvedValue(SANDBOX_FIXTURES.success.overview);
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: ROWS, next_cursor: null });
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { conv_id: "c1", name: "ducky-ui-dev", running: true, pid: 42, ports: [63466], launched: 1, picture: "" },
  ] });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.useRealTimers();
});

it("lists a group per sandbox, also one without rows", async () => {
  render(<SandboxView />);
  const group = await screen.findByRole("region", { name: "Chat padding and bullets" });
  expect(within(group).getByText("Walled")).toBeTruthy();
  expect(within(group).getByText("212 MB")).toBeTruthy();
  expect(within(group).getByText("shared: shopnet")).toBeTruthy();
  expect(within(group).getByText("running · :63466 · 212 MB")).toBeTruthy();
  // A volume has no lifecycle or logs: only Remove.
  expect(screen.getByRole("button", { name: "Remove pgdata" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Stop pgdata" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Logs for pgdata" })).toBeNull();

  const empty = screen.getByRole("region", { name: "Empty chat" });
  expect(within(empty).getByText("Nothing runs here.")).toBeTruthy();

  fireEvent.click(within(group).getByRole("button", { name: "Chat padding and bullets" }));
  expect(openChat).toHaveBeenCalledWith("c1", "Chat padding and bullets");
});

it("stops an app and a stack with their own methods", async () => {
  render(<SandboxView />);
  fireEvent.click(await screen.findByRole("button", { name: "Stop ducky-ui-dev" }));
  expect(api.sandbox_stop_program).toHaveBeenCalledWith("c1", 42);
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop shop" })).toHaveProperty("disabled", false));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  expect(api.sandbox_action).toHaveBeenCalledWith("stack-1", "stop", 7);

  // A stack opens to its services.
  expect(screen.queryByText("shop-db")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Show services of shop" }));
  expect(screen.getByText("shop-db")).toBeTruthy();
});

it("filters and searches", async () => {
  render(<SandboxView />);
  await screen.findByText("ducky-ui-dev");
  expect(screen.getByRole("button", { name: "Running 2" })).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Stopped 1" }));
  expect(screen.getByText("pgdata")).toBeTruthy();
  expect(screen.queryByText("ducky-ui-dev")).toBeNull();
  expect(screen.queryByRole("region", { name: "Empty chat" })).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "All 3" }));
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "ducky" } });
  expect(screen.getByText("ducky-ui-dev")).toBeTruthy();
  expect(screen.queryByText("pgdata")).toBeNull();
  expect(screen.queryByRole("region", { name: "Empty chat" })).toBeNull();
});

it("clears selected sandboxes without removing named data", async () => {
  render(<SandboxView />);
  fireEvent.click(await screen.findByLabelText("Select Chat padding and bullets"));
  fireEvent.click(screen.getByLabelText("Select Empty chat"));
  fireEvent.click(screen.getByRole("button", { name: /Clear 2/ }));
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledTimes(2));
  expect(api.sandbox_delete).toHaveBeenCalledWith("c1");
  expect(api.sandbox_delete).toHaveBeenCalledWith("c2");
  const asked = (confirm.mock.calls[0] as unknown as [{ message: string }])[0];
  expect(asked.message).toContain("212 MB");
  expect(asked.message).toContain("Keeps 1 named volume: pgdata");
  expect(api.sandbox_action).not.toHaveBeenCalled();
});

it("shows a failed call with Retry", async () => {
  api.sandbox_rows.mockResolvedValueOnce({ ok: false, code: "disconnected", error: "Ducky-Backend is not answering.", fix: "Restart Ducky." });
  render(<SandboxView />);
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toContain("Ducky-Backend is not answering.");
  fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
  expect(await screen.findByText("ducky-ui-dev")).toBeTruthy();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("selects the row a target names", async () => {
  render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: "svc-1" }} />);
  const pane = await screen.findByRole("region", { name: "Details for shop-db" });
  expect(within(pane).getByRole("tab", { name: "Details" }).getAttribute("aria-selected")).toBe("true");
  // The stack it sits in opened, and the row is marked current.
  expect(screen.getByText("shop-db").closest("li")?.getAttribute("aria-current")).toBe("true");

  // Arrow keys move between the pane's tabs.
  fireEvent.keyDown(within(pane).getByRole("tab", { name: "Details" }), { key: "ArrowLeft" });
  expect(within(pane).getByRole("tab", { name: "Terminal" }).getAttribute("aria-selected")).toBe("true");
});

it("asks only while visible", async () => {
  vi.useFakeTimers();
  let hidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  render(<SandboxView />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(api.sandbox_overview).toHaveBeenCalledTimes(1);
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(api.sandbox_overview).toHaveBeenCalledTimes(2);

  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  await act(() => vi.advanceTimersByTimeAsync(20000));
  expect(api.sandbox_overview).toHaveBeenCalledTimes(2);

  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(api.sandbox_overview).toHaveBeenCalledTimes(3);
  delete (document as { hidden?: boolean }).hidden;
});
