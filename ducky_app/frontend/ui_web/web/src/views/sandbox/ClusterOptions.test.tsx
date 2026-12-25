// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import ClusterOptions, { type ClusterChoice, type ClusterOptionsApi, type ClusterPort, type ClusterThing } from "./ClusterOptions";
import { SETTING_UP_TEXT, STARTING_TEXT, START_POLL_MS } from "./clusterStart";

afterEach(cleanup);

const CHOICE: ClusterChoice = {
  version: "1.37.0", nodes: 1, versions: ["1.37.0", "1.36.4", "1.35.8"], max_nodes: 4,
  need_mb: [2048, 3072, 4096, 5120], budget_mb: 4096, cluster: "ducky-shop", running: true,
};
const THINGS: ClusterThing[] = [
  { id: "default/Deployment/web", kind: "Deployment", namespace: "default", name: "web", copies: 1, ready: 1 },
  { id: "default/Service/web", kind: "Service", namespace: "default", name: "web", ports: [80] },
];
const PORT: ClusterPort = { target: "default/service/web:80", name: "web", port: 80, local: 52110, url: "http://127.0.0.1:52110" };

function fake(choice: Partial<ClusterChoice> = {}) {
  return {
    get: vi.fn<ClusterOptionsApi["get"]>(async () => ({ ok: true, ...CHOICE, ...choice })),
    things: vi.fn<ClusterOptionsApi["things"]>(async () => ({ ok: true, things: THINGS })),
    change: vi.fn<ClusterOptionsApi["change"]>(async () => ({ ok: true })),
    logs: vi.fn<ClusterOptionsApi["logs"]>(async () => ({ ok: true, lines: ["listening on 8080"] })),
    yaml: vi.fn<ClusterOptionsApi["yaml"]>(async () => ({ ok: true, yaml: "kind: Deployment\nspec:\n  hostNetwork: true\n" })),
    forward: vi.fn<ClusterOptionsApi["forward"]>(async (action) => ({ ok: true, ports: action === "open" ? [PORT] : [] })),
    kubeconfig: vi.fn<ClusterOptionsApi["kubeconfig"]>(async (action) => ({ ok: true, context: action === "add" ? "ducky-shop" : null })),
  };
}

it("too many nodes for the budget is said, and nothing starts", async () => {
  const api = fake({ cluster: null, running: false });
  render(<ClusterOptions api={api} />);
  const start = (await screen.findByRole("button", { name: "Start cluster" })) as HTMLButtonElement;
  fireEvent.change(screen.getByLabelText("Nodes"), { target: { value: "3" } });
  expect(screen.getByTestId("cluster-need").textContent).toBe("3 nodes: 1 control, 2 workers, 4 GB together");
  expect(screen.queryByRole("alert")).toBeNull();
  fireEvent.change(screen.getByLabelText("Nodes"), { target: { value: "4" } });
  expect(screen.getByRole("alert").textContent).toContain("4 nodes need 5 GB; the clusters may use 4 GB");
  expect(start.disabled).toBe(true);
  expect(api.things).not.toHaveBeenCalled();
});

it("a start sends the chosen version and nodes", async () => {
  const api = fake({ cluster: null, running: false });
  render(<ClusterOptions api={api} />);
  fireEvent.change(await screen.findByLabelText("Kubernetes"), { target: { value: "1.36.4" } });
  fireEvent.click(screen.getByRole("button", { name: "Start cluster" }));
  await waitFor(() => expect(api.change).toHaveBeenCalledWith("start", { version: "1.36.4", nodes: 1 }));
});

it("a new version on an existing cluster lists what goes before it is confirmed", async () => {
  const api = fake();
  api.change.mockResolvedValueOnce({ ok: false, code: "confirm", error: "made again", loses: ["Workloads: default/web"] });
  render(<ClusterOptions api={api} />);
  fireEvent.change(await screen.findByLabelText("Kubernetes"), { target: { value: "1.35.8" } });
  fireEvent.click(screen.getByRole("button", { name: "Change…" }));
  const dialog = await screen.findByRole("dialog", { name: "Make the cluster again?" });
  expect(within(dialog).getByRole("listitem").textContent).toBe("Workloads: default/web");
  expect(api.change).toHaveBeenCalledTimes(1);
  fireEvent.click(within(dialog).getByRole("button", { name: "Delete and make again" }));
  await waitFor(() => expect(api.change).toHaveBeenLastCalledWith("set", { version: "1.35.8", nodes: 1, confirmed: true }));
});

it("a reset that is cancelled deletes nothing", async () => {
  const api = fake();
  api.change.mockResolvedValueOnce({ ok: false, code: "confirm", error: "reset", loses: ["Services: default/web"] });
  render(<ClusterOptions api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Reset…" }));
  fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Cancel" }));
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(api.change).toHaveBeenCalledTimes(1);
});

// ── A start that takes longer than the page's call: `set`, `start` and `reset` answer what `tab_kube_action` does ──

const SETTING_UP = { ok: true as const, state: "setting_up", note: "Ducky's Linux VM is being set up first. Call sandbox_k8s_start again in a few minutes." };
const ON_ITS_WAY = {
  ok: true as const, state: "starting", fallback: null, note: "The cluster is still starting. sandbox_job_status(id=7) follows it.",
  job: { id: 7, resource: "ducky-shop", state: "running", detail: "", progress: [], exit_code: null, stdout: null, stderr: null },
};
const startJob = (state: string, over = {}) => ({ ok: true as const, job: { id: "7", job_id: 7, action: "cluster-start", state, error: null, lines: [] as string[], ...over } });

async function slowly(work: (wait: (ms: number) => Promise<void>) => Promise<void>) {
  vi.useFakeTimers();
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    await work((ms) => act(async () => void (await vi.advanceTimersByTimeAsync(ms))));
  } finally {
    hidden.mockRestore();
    vi.useRealTimers();
  }
}

it("a reset is followed through the VM's set-up and the start's job to the running cluster", () =>
  slowly(async (wait) => {
    const job = vi.fn<NonNullable<ClusterOptionsApi["job"]>>(async () => startJob("running", { lines: ["Creating cluster", "Ensuring node image "] }));
    const api = { ...fake(), job };
    api.change
      .mockResolvedValueOnce({ ok: false, code: "confirm", error: "reset", loses: ["Services: default/web"] })
      .mockResolvedValueOnce(SETTING_UP)
      .mockResolvedValue(ON_ITS_WAY);
    const onChanged = vi.fn();
    render(<ClusterOptions api={api} onChanged={onChanged} />);
    await wait(0);
    fireEvent.click(screen.getByRole("button", { name: "Reset…" }));
    await wait(0);
    fireEvent.click(screen.getByRole("button", { name: "Delete and make again" }));
    await wait(0);
    expect(screen.getByRole("status").textContent).toBe(SETTING_UP_TEXT);
    expect((screen.getByRole("button", { name: "Reset…" }) as HTMLButtonElement).disabled).toBe(true);

    // Asked again as a plain start: a second reset would delete the new cluster.
    await wait(START_POLL_MS);
    expect(api.change.mock.calls).toEqual([["reset", {}], ["reset", { confirmed: true }], ["start", {}]]);
    expect(screen.getByRole("status").textContent).toBe(STARTING_TEXT);
    await wait(START_POLL_MS);
    expect(job).toHaveBeenLastCalledWith("7");
    expect(screen.getByRole("status").textContent).toBe(`${STARTING_TEXT} Now: Ensuring node image`);
    expect(onChanged).not.toHaveBeenCalled();

    job.mockResolvedValue(startJob("done"));
    await wait(START_POLL_MS);
    await wait(0);
    expect(screen.getByRole("status").textContent).toBe("The cluster is empty again.");
    expect((screen.getByRole("button", { name: "Reset…" }) as HTMLButtonElement).disabled).toBe(false);
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(api.change).toHaveBeenCalledTimes(3);
  }));

it("a start that fails later says why, and a closed card asks no more", () =>
  slowly(async (wait) => {
    const job = vi.fn<NonNullable<ClusterOptionsApi["job"]>>(async () => startJob("failed", { error: "kind create cluster: no space left on device" }));
    const api = { ...fake({ cluster: null, running: false }), job };
    api.change.mockResolvedValue(ON_ITS_WAY);
    const { unmount } = render(<ClusterOptions api={api} />);
    await wait(0);
    fireEvent.click(screen.getByRole("button", { name: "Start cluster" }));
    await wait(START_POLL_MS);
    expect(screen.getByRole("alert").textContent).toBe("kind create cluster: no space left on device");
    expect(screen.queryByRole("status")).toBeNull();

    job.mockResolvedValue(startJob("running"));
    fireEvent.click(screen.getByRole("button", { name: "Start cluster" }));
    await wait(START_POLL_MS);
    const asked = job.mock.calls.length;
    unmount();
    await wait(START_POLL_MS * 3);
    expect(job).toHaveBeenCalledTimes(asked);
  }));

it("a deployment is scaled, restarted and its log read", async () => {
  const api = fake();
  render(<ClusterOptions api={api} />);
  const row = within(await screen.findByTestId("thing-default/Deployment/web"));
  fireEvent.click(row.getByRole("button", { name: "Logs of web" }));
  expect(await screen.findByText("listening on 8080")).toBeTruthy();
  await waitFor(() => expect((row.getByRole("button", { name: "Restart web" }) as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(row.getByRole("button", { name: "Restart web" }));
  await waitFor(() => expect(api.change).toHaveBeenCalledWith("restart", { target: "default/Deployment/web" }));
  await screen.findByText("web restarts, one copy after the other.");
  fireEvent.change(screen.getByLabelText("Copies of web"), { target: { value: "3" } });
  fireEvent.click(screen.getByRole("button", { name: "1 → 3 copies" }));
  await waitFor(() => expect(api.change).toHaveBeenLastCalledWith("scale", { target: "default/Deployment/web", copies: 3 }));
  expect(await screen.findByText("web: 1 → 3 copies")).toBeTruthy();
});

it("a refused YAML shows the line and is never applied", async () => {
  const api = fake();
  api.change.mockResolvedValue({ ok: false, code: "invalid", error: "hostNetwork is not allowed", line: 3 });
  render(<ClusterOptions api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "YAML of web" }));
  const dialog = await screen.findByRole("dialog", { name: "YAML of default/Deployment/web" });
  await waitFor(() => expect((within(dialog).getByRole("button", { name: "Check and apply" }) as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(within(dialog).getByRole("button", { name: "Check and apply" }));
  expect((await within(dialog).findByRole("alert")).textContent).toBe("Line 3: hostNetwork is not allowed");
  expect(within(dialog).getByTestId("yaml-line").textContent).toBe("3:   hostNetwork: true");
  expect(api.change.mock.calls.map(([action]) => action)).toEqual(["yaml_check"]);
});

it("a service's port opens on this PC and shows its address", async () => {
  const api = fake();
  render(<ClusterOptions api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Open port 80 of Service web" }));
  expect((await screen.findByRole("link")).getAttribute("href")).toBe("http://127.0.0.1:52110");
  expect(api.forward).toHaveBeenLastCalledWith("open", "default/Service/web:80");
  await waitFor(() => expect((screen.getByRole("button", { name: "Close default/service/web:80" }) as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(screen.getByRole("button", { name: "Close default/service/web:80" }));
  await waitFor(() => expect(screen.queryByRole("link")).toBeNull());
});

it("the person's kubectl gets the cluster only on a click", async () => {
  const api = fake();
  render(<ClusterOptions api={api} />);
  const add = await screen.findByRole("button", { name: "Add to my kubectl" });
  await waitFor(() => expect((add as HTMLButtonElement).disabled).toBe(false));
  expect(api.kubeconfig.mock.calls).toEqual([["status"]]);
  fireEvent.click(add);
  expect(await screen.findByText("kubectl --context ducky-shop get pods")).toBeTruthy();
  expect(screen.getByText("Any program of yours can use this cluster now.")).toBeTruthy();
});
