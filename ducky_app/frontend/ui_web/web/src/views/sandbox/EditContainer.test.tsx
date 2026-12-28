/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import EditContainer, { compare, failureText, summary, toForm, type EditContainerApi, type EditJob, type SavedSettings, type SettingsView } from "./EditContainer";

afterEach(cleanup);

const saved = (over: Partial<SavedSettings> = {}): SavedSettings => ({
  name: "api",
  image: "shop/api:dev",
  args: null,
  ports: [{ host_ip: "127.0.0.1", host_port: 8080, guest_port: 80 }],
  volumes: [{ name: "db-data", guest: "/data" }],
  env: { MODE: "test", API_TOKEN: "canary-value" },
  secrets: { DB_PASSWORD: "shop.DB_PASSWORD" },
  workdir: "",
  restart: "on-failure:5",
  options: { hostname: "api" },
  limits: { memory_mb: 512, cpus: 1 },
  ...over,
});
const view = (over: Partial<SettingsView> = {}): SettingsView => ({ name: "api", spec: saved(), folders: ["work/site -> /site (read-only)"], generation: 3, ...over });
const job = (state: EditJob["state"], more: Partial<EditJob> = {}): EditJob => ({ id: "j1", state, ...more });

const fake = (end: EditJob = job("done")) => ({
  load: vi.fn<EditContainerApi["load"]>(async () => ({ ok: true, ...view() })),
  apply: vi.fn<EditContainerApi["apply"]>(async () => ({ ok: true, job: job("running") })),
  job: vi.fn<EditContainerApi["job"]>(async () => ({ ok: true, job: end })),
});
const show = async (api: EditContainerApi, props: { onApplied?: () => void } = {}) => {
  render(<EditContainer api={api} pollMs={1} {...props} />);
  await act(async () => {});
};
const type = (label: RegExp, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } });
const applyButton = () => screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement;
const changeRows = () =>
  within(screen.getByRole("table", { name: "What changes" }))
    .getAllByRole("row")
    .slice(1)
    .map((r) => Array.from(r.children, (c) => c.textContent));

describe("EditContainer", () => {
  it("opens the saved settings in the fields, with nothing to apply", async () => {
    await show(fake());
    expect((screen.getByLabelText(/^Image/) as HTMLInputElement).value).toBe("shop/api:dev");
    expect((screen.getByLabelText(/^Ports/) as HTMLTextAreaElement).value).toBe("8080:80");
    expect((screen.getByLabelText(/^Environment/) as HTMLTextAreaElement).value).toBe("MODE=test");
    expect(applyButton().disabled).toBe(true);
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("lists only the changed fields and sends only those", async () => {
    const api = fake();
    const onApplied = vi.fn();
    await show(api, { onApplied });
    type(/^Ports/, "8081:80");
    type(/^Environment/, "MODE=test\nLOG_LEVEL=debug");
    expect(changeRows()).toEqual([
      ["Ports", "8080 → 80", "8081 → 80"],
      ["LOG_LEVEL", "none", "debug"],
    ]);
    expect(screen.getByText("Port 8080 → 8081, LOG_LEVEL added. Restarts api.")).toBeTruthy();

    fireEvent.click(applyButton());
    await waitFor(() => expect(onApplied).toHaveBeenCalledTimes(1));
    expect(api.apply).toHaveBeenCalledWith(
      {
        ports: [{ host_ip: "127.0.0.1", host_port: 8081, guest_port: 80 }],
        // The key it doesn't show is sent along, or the change would drop it.
        env: { MODE: "test", LOG_LEVEL: "debug", API_TOKEN: "canary-value" },
      },
      3,
    );
    await waitFor(() => expect(api.load).toHaveBeenCalledTimes(2));
    expect(await screen.findByText("Port 8080 → 8081, LOG_LEVEL added. api runs with it.")).toBeTruthy();
  });

  it("says the old one runs when a change fails, and keeps what was typed", async () => {
    const api = fake(job("failed", { error: "The new definition of api did not come up (unhealthy); the previous one is kept.", result: { old_runs: true } }));
    const onApplied = vi.fn();
    await show(api, { onApplied });
    type(/^Ports/, "8081:80");
    fireEvent.click(applyButton());
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("did not come up");
    expect(alert.textContent).toContain("The old one still runs.");
    expect(onApplied).not.toHaveBeenCalled();
    expect((screen.getByLabelText(/^Ports/) as HTMLTextAreaElement).value).toBe("8081:80");
    expect(applyButton().disabled).toBe(false);
  });

  it("names a free port and an old container that was stopped", () => {
    const taken = { old_runs: false, conflict: { field: "port", value: 8081, suggestion: 40000 } };
    expect(failureText("Port 8081 is in use on this PC.", taken)).toBe("Not changed: Port 8081 is in use on this PC. 40000 is free. The old one is kept, stopped.");
    expect(failureText("The engine isn't answering")).toBe("Not changed: The engine isn't answering. The old one is kept.");
  });

  it("offers to open the settings again when they changed meanwhile", async () => {
    const api = fake();
    api.apply.mockResolvedValueOnce({ ok: false, code: "stale_generation", error: "api was changed since you opened its settings; nothing was changed." });
    await show(api);
    type(/^Memory MB/, "1024");
    fireEvent.click(applyButton());
    fireEvent.click(await screen.findByRole("button", { name: "Open them again" }));
    await waitFor(() => expect(api.load).toHaveBeenCalledTimes(2));
  });

  it("shows keys by name only and can take one off", async () => {
    await show(fake());
    expect(document.body.innerHTML).not.toContain("canary");
    fireEvent.click(screen.getByRole("button", { name: "Remove API_TOKEN" }));
    expect(changeRows()).toEqual([["API_TOKEN", "••••", "none"]]);
    expect(document.body.innerHTML).not.toContain("canary");
  });

  it("holds Apply back while a field can't be read", async () => {
    await show(fake());
    type(/^Ports/, "web");
    expect(within(screen.getByRole("list", { name: "Fix before applying" })).getByText(/Port "web"/)).toBeTruthy();
    expect(applyButton().disabled).toBe(true);
  });

  it("hides itself where the feature comes later", async () => {
    const api = fake();
    api.load.mockResolvedValueOnce({ ok: false, code: "unsupported", error: "later", later: true } as never);
    await show(api);
    expect(screen.queryByRole("region")).toBeNull();
  });
});

describe("compare", () => {
  it("finds no change in untouched settings, also ones the fields can't show exactly", () => {
    const odd = toForm(saved({ args: ["sh", "-c", "a\nb"], options: { entrypoint: [], stop_timeout: 0, tmpfs: [{ path: "/tmp", size: 0 }] } }));
    expect(compare(odd, { ...odd })).toEqual({ changes: [], patch: {}, problems: [] });
  });

  it("leaves everything else out of what it sends", () => {
    const before = toForm(saved());
    const after = { ...before, options: { ...before.options!, restart: "", workdir: "/app", hostname: "" }, cpus: 2 };
    const { changes, patch } = compare(before, after);
    expect(patch).toEqual({ workdir: "/app", restart: "", options: {}, limits: { memory_mb: 512, cpus: 2 } });
    expect(changes.map((c) => c.label)).toEqual(["Work folder", "Start again", "hostname", "CPUs"]);
    expect(summary("api", before, after, changes)).toBe("Work folder changed, Start again changed, hostname changed, CPUs changed. Restarts api.");
  });
});
