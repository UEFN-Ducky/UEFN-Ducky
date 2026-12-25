/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import SettingsPage, { type SettingsPageApi, type SettingsValues } from "./SettingsPage";

afterEach(cleanup);

const flush = () => act(async () => {});

const values = (over: Partial<SettingsValues> = {}): SettingsValues => ({
  sandbox_memory_budget_gb: 0,
  sandbox_cpu_budget: 0,
  sandbox_cluster_memory_gb: 0,
  sandbox_cluster_cpu_budget: 0,
  sandbox_apps_memory_gb: 0,
  sandbox_apps_cpu_budget: 0,
  sandbox_idle_stop_minutes: 10,
  sandbox_project_budgets: {},
  sandbox_cleanup_days: 0,
  sandbox_cleanup_gb: 0,
  sandbox_autostart: [],
  sandbox_notices: {},
  sandbox_data_dir: "",
  sandbox_vm_disk_gb: 0,
  sandbox_slow_vm: false,
  sandbox_proxy: {},
  sandbox_certs: [],
  sandbox_mirrors: {},
  sandbox_home_ports: false,
  sandbox_own_kubectl: false,
  sandbox_engine_door: false,
  ...over,
});

const answer = (generation: number, over: Partial<SettingsValues> = {}) => ({
  ok: true as const,
  generation,
  settings: values(over),
  automatic: { sandbox_memory_budget_gb: 8, sandbox_cpu_budget: 8 },
  projects_use: { shop: 1126 },
});

function fakeApi(over: Partial<SettingsValues> = {}) {
  return {
    settings_get: vi.fn<SettingsPageApi["settings_get"]>(async () => answer(41, over)),
    settings_set: vi.fn<SettingsPageApi["settings_set"]>(async (settings) => answer(42, { ...over, ...settings })),
  };
}

const saveButton = () => screen.getByRole("button", { name: "Save" }) as HTMLButtonElement;
const idle = () => screen.getByLabelText("Idle minutes") as HTMLInputElement;

describe("SettingsPage", () => {
  it("saves only what changed, once, with the generation it read", async () => {
    const api = fakeApi();
    render(<SettingsPage api={api} />);
    await flush();
    expect(saveButton().disabled).toBe(true);
    fireEvent.change(idle(), { target: { value: "30" } });
    expect(saveButton().disabled).toBe(false);
    fireEvent.click(saveButton());
    await flush();
    expect(api.settings_set).toHaveBeenCalledTimes(1);
    expect(api.settings_set).toHaveBeenCalledWith({ sandbox_idle_stop_minutes: 30 }, 41);
    expect(screen.getByRole("status").textContent).toBe("Saved");
    expect(saveButton().disabled).toBe(true);
    // The next save carries the new generation.
    fireEvent.change(idle(), { target: { value: "20" } });
    fireEvent.click(saveButton());
    await flush();
    expect(api.settings_set).toHaveBeenLastCalledWith({ sandbox_idle_stop_minutes: 20 }, 42);
  });

  it("a value set back to the saved one turns Save off", async () => {
    render(<SettingsPage api={fakeApi()} />);
    await flush();
    fireEvent.change(idle(), { target: { value: "30" } });
    fireEvent.change(idle(), { target: { value: "10" } });
    expect(saveButton().disabled).toBe(true);
  });

  it("a stale save offers Load again, which reads the new values", async () => {
    const api = fakeApi();
    api.settings_set.mockResolvedValueOnce({ ok: false, code: "stale_generation", error: "Settings changed; load again. Nothing was saved.", generation: 50 });
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.queryByRole("button", { name: "Load again" })).toBeNull();
    fireEvent.change(idle(), { target: { value: "30" } });
    fireEvent.click(saveButton());
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("Settings changed; load again.");
    expect(idle().value).toBe("30"); // what was typed stays until the person loads again
    expect(saveButton().disabled).toBe(true);
    api.settings_get.mockResolvedValueOnce(answer(50, { sandbox_idle_stop_minutes: 15 }));
    fireEvent.click(screen.getByRole("button", { name: "Load again" }));
    await flush();
    expect(idle().value).toBe("15");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("a refused save says why and keeps the change", async () => {
    const api = fakeApi();
    api.settings_set.mockResolvedValueOnce({ ok: false, code: "invalid", error: "sandbox_cpu_budget: must be 0–64" });
    render(<SettingsPage api={api} />);
    await flush();
    fireEvent.change(screen.getByLabelText("Containers cores"), { target: { value: "99" } });
    fireEvent.click(saveButton());
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("sandbox_cpu_budget: must be 0–64");
    expect(screen.queryByRole("button", { name: "Load again" })).toBeNull();
    expect(saveButton().disabled).toBe(false);
  });

  it("shows what automatic means and saves a project's budget as the full map", async () => {
    const api = fakeApi({ sandbox_project_budgets: { api: { memory_gb: 1, cores: 0 } } });
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.getByRole("region", { name: "Budgets" }).textContent).toContain("Automatic: 8 GB, 8 cores");
    fireEvent.change(screen.getByLabelText("Project"), { target: { value: "shop" } });
    fireEvent.click(screen.getByRole("button", { name: "Add project" }));
    fireEvent.click(saveButton());
    await flush();
    expect(api.settings_set).toHaveBeenCalledWith({ sandbox_project_budgets: { api: { memory_gb: 1, cores: 0 }, shop: { memory_gb: 2, cores: 0 } } }, 41);
  });

  it("says once that new features come later on this system", async () => {
    const line = "New sandbox features come to Windows and Linux first, and later for Mac.";
    const api = { ...fakeApi(), settings_get: vi.fn<SettingsPageApi["settings_get"]>(async () => ({ ...answer(41), later_line: line })) };
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.getAllByText(line)).toHaveLength(1);
  });

  it("lists what starts with Ducky and removes one", async () => {
    const api = fakeApi({ sandbox_autostart: ["shop", { project: "blog" }] });
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.getByRole("region", { name: "Start with Ducky" }).textContent).toContain("blog");
    fireEvent.click(screen.getByLabelText("Don't start shop"));
    fireEvent.click(saveButton());
    await flush();
    expect(api.settings_set).toHaveBeenCalledWith({ sandbox_autostart: [{ project: "blog" }] }, 41);
  });

  it("opens another dialog for what it doesn't save, then reads again", async () => {
    const open_dialog = vi.fn(async () => {});
    const api = { ...fakeApi({ sandbox_home_ports: true }), open_dialog };
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.getByRole("region", { name: "Data" }).textContent).toContain("Ducky's own folder");
    fireEvent.click(screen.getByRole("button", { name: "Change location" }));
    await flush();
    expect(open_dialog).toHaveBeenCalledWith("sandbox_data_dir");
    expect(api.settings_get).toHaveBeenCalledTimes(2);
    // Unsaved changes would be lost by that read: the buttons wait.
    fireEvent.change(idle(), { target: { value: "30" } });
    expect((screen.getByRole("button", { name: "Change location" }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();
    render(<SettingsPage api={fakeApi()} />);
    await flush();
    expect(screen.queryByRole("button", { name: "Change location" })).toBeNull(); // no dialog, no dead button
  });

  it("a failed read says so and offers Load again", async () => {
    const api = fakeApi();
    api.settings_get.mockResolvedValueOnce({ ok: false, code: "disconnected", error: "Ducky is not answering." });
    render(<SettingsPage api={api} />);
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("Ducky is not answering.");
    fireEvent.click(screen.getByRole("button", { name: "Load again" }));
    await flush();
    expect(idle().value).toBe("10");
  });

  it("stacks its cards at 360 px", async () => {
    const { container } = render(<SettingsPage api={fakeApi()} narrow />);
    await flush();
    expect(container.firstElementChild!.getAttribute("data-narrow")).toBe("true");
    expect(screen.getAllByRole("region").map((r) => r.getAttribute("aria-label"))).toEqual(["Budgets", "VM", "Data", "Cleanup", "Start with Ducky", "Network"]);
  });
});
