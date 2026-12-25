/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ComposeProject, {
  type ApplyResult,
  type ComposeApi,
  type ComposePreview,
  type ServiceState,
  type ActionResult,
} from "./ComposeProject";
import type { StackActionsApi } from "./StackActions";
import type { WatchAnswer, WatchBarApi, WatchEvent, WatchProject } from "./WatchBar";

// Its own seat tests what it does; here only that this page mounts it.
vi.mock("./StackActions", () => ({ default: ({ project }: { project: string }) => <div data-testid="stack-actions">{project}</div> }));

afterEach(cleanup);

const svc = (name: string, over: Partial<ServiceState> = {}): ServiceState => ({
  name,
  status: "ready",
  imageId: `sha256:${name}000000000001`,
  shell: true,
  ...over,
});

const PREVIEW: ComposePreview = {
  token: "t1",
  errors: [],
  services: [
    { name: "api", change: "replace", dependsOn: ["db"], image: { from: "api:1", to: "api:2" }, mounts: ["./src:/app"], retainedData: [], exposure: ["8080"] },
    { name: "db", change: "unchanged", dependsOn: [], image: { from: "postgres:16" }, mounts: [], retainedData: ["pgdata"], exposure: [] },
    { name: "web", change: "unchanged", dependsOn: ["api"], image: { from: "web:1" }, mounts: [], retainedData: [], exposure: ["3000"] },
  ],
  conflicts: [],
  capacity: { memoryMb: 1024, cpus: 2, fits: true },
};

function fakeApi(over: Partial<ComposeApi> = {}) {
  const api = {
    preview: vi.fn(async (): Promise<ComposePreview> => PREVIEW),
    apply: vi.fn(async (_t: string, onStage: Parameters<ComposeApi["apply"]>[1]): Promise<ApplyResult> => {
      onStage({ service: "api", step: "build", status: "done" });
      onStage({ service: "api", step: "start", status: "done" });
      return { ok: true };
    }),
    services: vi.fn(async (): Promise<ServiceState[]> => [svc("api"), svc("db"), svc("web")]),
    serviceAction: vi.fn(async (): Promise<ActionResult> => ({ ok: true })),
    ...over,
  };
  return api;
}

async function mount(api: ComposeApi, files = ["compose.yml", "compose.override.yml"]) {
  const onOpenSource = vi.fn();
  const onOpenView = vi.fn();
  render(<ComposeProject api={api} availableFiles={files} availableProfiles={["debug"]} onOpenSource={onOpenSource} onOpenView={onOpenView} />);
  await act(async () => {});
  return { onOpenSource, onOpenView };
}

const click = async (name: string | RegExp) => {
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name }));
  });
};

describe("preview", () => {
  it("shows one replacement and two unchanged services, with exposure and kept data", async () => {
    const api = fakeApi();
    await mount(api);
    fireEvent.click(screen.getByLabelText("compose.override.yml"));
    fireEvent.click(screen.getByLabelText("debug"));
    await click("Preview changes");
    expect(api.preview).toHaveBeenCalledWith({ files: ["compose.yml", "compose.override.yml"], profiles: ["debug"] }, expect.any(AbortSignal));
    expect(screen.getByTestId("preview-api").dataset.change).toBe("replace");
    expect(screen.getByTestId("preview-db").dataset.change).toBe("unchanged");
    expect(screen.getByTestId("preview-web").dataset.change).toBe("unchanged");
    expect(screen.getByTestId("preview-api").textContent).toContain("api:1 → api:2");
    expect(screen.getByTestId("preview-db").textContent).toContain("pgdata");
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("says what runs differently, which profiles count and where a setting comes from", async () => {
    const api = fakeApi({
      preview: vi.fn(async () => ({ ...PREVIEW, notes: ["db: container_name not used"], profiles: ["dev"], origins: ["web.ports from compose.override.yml"] })),
    });
    await mount(api);
    await click("Preview changes");
    expect(screen.getByRole("list", { name: "Notes" }).textContent).toBe("db: container_name not used");
    expect(screen.getByText("Profiles: dev")).toBeTruthy();
    expect(screen.getByText("web.ports from compose.override.yml")).toBeTruthy();
  });

  it("orders overrides", async () => {
    const api = fakeApi();
    await mount(api);
    fireEvent.click(screen.getByLabelText("compose.override.yml"));
    fireEvent.click(screen.getByLabelText("Move compose.override.yml up"));
    await click("Preview changes");
    expect(vi.mocked(api.preview).mock.calls[0][0].files).toEqual(["compose.override.yml", "compose.yml"]);
  });

  it("links an invalid field to its source and blocks apply", async () => {
    const api = fakeApi({
      preview: vi.fn(async () => ({ ...PREVIEW, errors: [{ file: "compose.yml", line: 12, field: "services.api.ports", message: "must be a list" }] })),
    });
    const { onOpenSource } = await mount(api);
    await click("Preview changes");
    fireEvent.click(screen.getByRole("button", { name: "compose.yml:12" }));
    expect(onOpenSource).toHaveBeenCalledWith("compose.yml", 12);
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("blocks apply on conflicts or over-budget capacity", async () => {
    const api = fakeApi({ preview: vi.fn(async () => ({ ...PREVIEW, capacity: { memoryMb: 9000, cpus: 8, fits: false } })) });
    await mount(api);
    await click("Preview changes");
    expect(screen.getByText(/over the container budget/)).toBeTruthy();
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("an input change makes the preview stale and apply needs a new one", async () => {
    const api = fakeApi();
    await mount(api);
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(true);
    await click("Preview changes");
    fireEvent.click(screen.getByLabelText("debug"));
    expect(screen.getByRole("status").textContent).toMatch(/Preview again/);
    expect(screen.queryByTestId("preview-api")).toBeNull();
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("drops the preview when the backend says the diff is stale", async () => {
    const api = fakeApi({ apply: vi.fn(async (): Promise<ApplyResult> => ({ ok: false, stale: true })) });
    await mount(api);
    await click("Preview changes");
    await click("Apply");
    expect(api.apply).toHaveBeenCalledWith("t1", expect.any(Function));
    expect(screen.queryByTestId("preview-api")).toBeNull();
    expect((screen.getByRole("button", { name: "Apply" }) as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("apply", () => {
  it("shows staged progress", async () => {
    const api = fakeApi();
    await mount(api);
    await click("Preview changes");
    await click("Apply");
    const progress = screen.getByRole("list", { name: "Progress" });
    expect(progress.textContent).toContain("api: build — done");
    expect(progress.textContent).toContain("api: start — done");
  });

  it("a failed update shows both image ids, what can't be undone, retry and rollback", async () => {
    let attempt = 0;
    const api = fakeApi({
      apply: vi.fn(async (): Promise<ApplyResult> =>
        ++attempt === 1
          ? { ok: false, failure: { service: "api", message: "health check failed", previousImageId: "sha256:aaaaaaaaaaaa1111", currentImageId: "sha256:bbbbbbbbbbbb2222", irreversible: ["Rows the new version wrote to pgdata"] } }
          : { ok: true },
      ),
    });
    await mount(api);
    await click("Preview changes");
    await click("Apply");
    const alert = screen.getByRole("alert", { name: "Update failed" });
    expect(alert.textContent).toContain("aaaaaaaaaaaa");
    expect(alert.textContent).toContain("bbbbbbbbbbbb");
    expect(alert.textContent).toContain("Rows the new version wrote to pgdata");

    await click("Roll back to aaaaaaaaaaaa");
    expect(api.serviceAction).toHaveBeenCalledWith("api", "rollback");
    expect(screen.queryByRole("alert", { name: "Update failed" })).toBeNull();
  });

  it("retry re-applies the same current preview", async () => {
    let attempt = 0;
    const api = fakeApi({
      apply: vi.fn(async (): Promise<ApplyResult> =>
        ++attempt === 1 ? { ok: false, failure: { service: "api", message: "pull timed out", irreversible: [] } } : { ok: true },
      ),
    });
    await mount(api);
    await click("Preview changes");
    await click("Apply");
    await click("Retry");
    expect(api.apply).toHaveBeenCalledTimes(2);
    expect(vi.mocked(api.apply).mock.calls[1][0]).toBe("t1");
    expect(screen.queryByRole("alert", { name: "Update failed" })).toBeNull();
  });
});

describe("watch", () => {
  const project = (over: Partial<WatchProject> = {}): WatchProject => ({
    project: "shop",
    on: true,
    rules: [
      { service: "web", action: "sync", path: "work/web", target: "/src/web" },
      { service: "web", action: "rebuild", path: "work/web/package.json", target: "" },
    ],
    actions: [],
    problem: "",
    ...over,
  });
  const event = (over: Partial<WatchEvent> = {}): WatchEvent => ({ at: Date.now() - 2000, service: "web", action: "sync", files: ["src/App.jsx"], count: 1, ok: true, error: "", ...over });
  const watching = (...projects: WatchProject[]) => ({
    status: vi.fn(async (): Promise<WatchAnswer> => ({ ok: true, projects })),
    set: vi.fn(async (name: string, on: boolean): Promise<WatchAnswer> => ({ ok: true, projects: projects.filter((p) => p.project === name).map((p) => ({ ...p, on })) })),
  }) satisfies WatchBarApi;

  it("shows the rules, the last five actions and turns off", async () => {
    const actions = [event(), ...[1, 2, 3, 4, 5].map((n) => event({ at: n, files: [`old${n}.js`] }))];
    const watch = watching(project({ actions }));
    await mount(fakeApi({ watch }));
    const list = screen.getByRole("list", { name: "Last actions of shop" });
    expect(within(list).getAllByRole("listitem")).toHaveLength(5);
    expect(within(list).getAllByRole("listitem")[0].textContent).toMatch(/^web · synced App\.jsx · \d s ago$/);
    expect(screen.getByRole("list", { name: "Watch rules of shop" }).textContent).toContain("web: rebuild on work/web/package.json");
    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "Watch shop" }));
    });
    expect(watch.set).toHaveBeenCalledWith("shop", false);
    expect((screen.getByRole("switch", { name: "Watch shop" }) as HTMLInputElement).checked).toBe(false);
  });

  it("has no switch without rules, but an example to copy", async () => {
    await mount(fakeApi({ watch: watching(project({ on: false, rules: [] })) }));
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.getByText(/develop:/).textContent).toContain("action: rebuild");
    expect(screen.getByText("Copy the example")).toBeTruthy();
  });

  it("shows a failed rebuild in red with its error", async () => {
    await mount(fakeApi({ watch: watching(project({ actions: [event({ action: "rebuild", files: ["package.json"], ok: false, error: "npm ERR! missing script" })] })) }));
    const failed = within(screen.getByRole("list", { name: "Last actions of shop" })).getByRole("listitem");
    expect(failed.textContent).toMatch(/^web · rebuild of package\.json failed · \d s ago: npm ERR! missing script$/);
    expect(failed.className).toMatch(/error/);
  });

  it("says why watching wasn't turned on", async () => {
    const watch = { ...watching(project({ on: false })), set: vi.fn(async (): Promise<WatchAnswer> => ({ ok: false, code: "invalid", error: "No sandbox for this chat." })) };
    await mount(fakeApi({ watch }));
    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "Watch shop" }));
    });
    expect(screen.getByRole("alert").textContent).toBe("No sandbox for this chat.");
  });

  it("mounts the stack actions once per started project, each with its name, and nothing of both on an older backend", async () => {
    await mount(fakeApi({ watch: watching(project(), project({ project: "blog", rules: [] })), stackActions: {} as StackActionsApi }));
    expect(screen.getAllByTestId("stack-actions").map((e) => e.textContent)).toEqual(["shop", "blog"]);
    cleanup();
    await mount(fakeApi());
    expect(screen.queryByTestId("stack-actions")).toBeNull();
    expect(screen.queryByRole("region", { name: "Watch" })).toBeNull();
  });
});

describe("services", () => {
  it("rebuild targets only the selected one of three services", async () => {
    const api = fakeApi();
    await mount(api);
    fireEvent.click(screen.getByTestId("service-web"));
    const controls = screen.getByRole("group", { name: "Controls for web" });
    await act(async () => {
      fireEvent.click(within(controls).getByRole("button", { name: "Rebuild" }));
    });
    expect(api.serviceAction).toHaveBeenCalledTimes(1);
    expect(api.serviceAction).toHaveBeenCalledWith("web", "rebuild");
  });

  it("a slow database shows the api waiting on it, distinct from running and unhealthy", async () => {
    const api = fakeApi({
      services: vi.fn(async () => [svc("api", { status: "waiting", waitingOn: "db" }), svc("db", { status: "running" }), svc("web", { status: "unhealthy" })]),
    });
    await mount(api);
    expect(screen.getByTestId("service-api").textContent).toBe("api — Waiting on db (Running (not ready yet))");
    expect(screen.getByTestId("service-db").textContent).toContain("Running (not ready yet)");
    expect(screen.getByTestId("service-web").textContent).toContain("Unhealthy");
  });

  it("explains a missing shell and opens other views for the selected service", async () => {
    const api = fakeApi({ services: vi.fn(async () => [svc("api", { shell: false, shellReason: "distroless image has no shell", previousImageId: "sha256:prev00000000" })]) });
    const { onOpenView } = await mount(api);
    const terminal = screen.getByRole("button", { name: "Terminal" }) as HTMLButtonElement;
    expect(terminal.disabled).toBe(true);
    expect(screen.getByText(/No terminal: distroless image has no shell/)).toBeTruthy();
    expect(screen.getByText("prev00000000")).toBeTruthy();
    for (const v of ["Logs", "Stats", "Limits"]) fireEvent.click(screen.getByRole("button", { name: v }));
    expect(onOpenView.mock.calls).toEqual([
      ["logs", "api"],
      ["stats", "api"],
      ["limits", "api"],
    ]);
  });
});
