// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { KubernetesPane, MAX_LOG_LINES, budgetShortfall, fromKubeWire, panelKubeApi, type KubeApi, type KubeOverview, type KubeWire } from "./KubernetesPane";

const panel = vi.hoisted(() => ({ sandbox_kube_overview: vi.fn(), sandbox_kube_action: vi.fn() }));
vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => panel }));

afterEach(cleanup);

// ── The overview as the backend serves it (`sandbox_kube_overview`) ──

const RUNNING: KubeWire = {
  ok: true,
  state: "running",
  cluster: "ducky-c1",
  workloads: [{
    name: "web", namespace: "default", kind: "Deployment",
    pods: [{
      name: "web-7d9f-abc", state: "CrashLoopBackOff", restarts: 4,
      containers: [{ name: "app", state: "waiting", reason: "CrashLoopBackOff", restarts: 4 }, { name: "sidecar", state: "running", restarts: 0 }],
      events: [{ type: "Warning", reason: "BackOff", message: "restarting failed container" }, { type: "Normal", reason: "Pulled", message: "image pulled" }],
    }],
  }],
};

const wireApi = (w: KubeWire): KubeApi => ({ overview: async () => fromKubeWire(w), action: vi.fn() });

it("a running cluster shows workloads, pods and each pod's containers", async () => {
  render(<KubernetesPane api={wireApi(RUNNING)} />);
  const pod = await screen.findByTestId("pod-default/web-7d9f-abc");
  expect(pod.textContent).toContain("web-7d9f-abc: crashloop");
  expect(pod.textContent).toContain("4 restarts");
  expect(pod.textContent).toContain("BackOff: restarting failed container"); // the newest event
  const containers = within(pod).getByRole("list", { name: "Containers of web-7d9f-abc" });
  expect(within(containers).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
    "app: waiting (CrashLoopBackOff) · 4 restarts", "sidecar: running",
  ]);
  expect(screen.getByText("ducky-c1: running")).toBeTruthy();
  expect(screen.getByText("Deployment/web")).toBeTruthy();
});

it("no cluster shows the Start state; a refusal or an unsupported PC says why", async () => {
  render(<KubernetesPane api={wireApi({ ok: true, state: "none", cluster: null, workloads: [] })} />);
  const start = (await screen.findByRole("button", { name: "Start a real cluster…" })) as HTMLButtonElement;
  expect(start.disabled).toBe(false);
  expect(screen.getByText("No workloads yet.")).toBeTruthy();
  cleanup();
  render(<KubernetesPane api={wireApi({ ok: true, state: "unsupported", reason: "Containers are not on Linux.", cluster: null, workloads: [] })} />);
  expect((await screen.findByTestId("kube-start-block")).textContent).toBe("Containers are not on Linux.");
  cleanup();
  render(<KubernetesPane api={wireApi({ ok: false, state: "unreachable", error: "kubectl failed" })} />);
  expect((await screen.findByRole("alert")).textContent).toContain("kubectl failed");
});

it("the panel call names the chat and the project", async () => {
  panel.sandbox_kube_overview.mockResolvedValue(RUNNING);
  const r = await panelKubeApi("c1").overview("shop");
  // By position, chat last: one object would bind whole to `project` and send no chat.
  expect(panel.sandbox_kube_overview).toHaveBeenCalledWith("shop", "c1");
  expect(r.ok && r.overview.workloads[0].pods[0].containers?.length).toBe(2);
});

const base = (over: Partial<KubeOverview> = {}): KubeOverview => ({
  mode: "files",
  machine: "ready",
  cluster: null,
  required: { memory_mb: 4096, cpus: 2 },
  budget: { kind: "clusters", auto: true, memory_mb: 4096, cpus: 2 },
  supports: ["cluster_start", "cluster_stop", "cluster_remove", "apply", "workload_stop", "image_load", "logs"],
  unsupported: [{ feature: "LoadBalancer services", reason: "no external load balancer" }],
  workloads: [
    {
      id: "w1",
      namespace: "default",
      kind: "Deployment",
      name: "web",
      project: "shop",
      rollout: { desired: 2, ready: 1, updated: 2 },
      pods: [
        { id: "p1", name: "web-a", namespace: "default", state: "running", restarts: 0, events: ["Started"], meter: { memory_mb: 120, cpu_percent: 3, at: 1 } },
        { id: "p2", name: "web-b", namespace: "default", state: "crashloop", restarts: 7, events: ["Back-off restarting failed container"] },
      ],
    },
  ],
  manifests: [{ path: "k8s/web.yaml", ok: true, objects: ["Deployment/web", "Service/web"], problems: [] }],
  images: ["shop-web:dev"],
  ...over,
});

const cluster = (over = {}) => ({
  id: "c1",
  name: "ducky-shop",
  state: "running" as const,
  owned: true,
  memory_mb: 4096,
  cpus: 2,
  meter: { memory_mb: 1800, cpu_percent: 12, at: 1 },
  discards: ["Namespaces and workloads", "Persistent volumes", "Loaded images"],
  ...over,
});

function fakeApi(ov: KubeOverview, actionReply: Awaited<ReturnType<KubeApi["action"]>> = { ok: true, generation: 2 }) {
  return {
    overview: vi.fn(async () => ({ ok: true as const, generation: 1, overview: ov })),
    action: vi.fn(async () => actionReply),
  } satisfies KubeApi;
}

it("file-only mode shows no cluster overhead and starts nothing by itself", async () => {
  const api = fakeApi(base());
  render(<KubernetesPane api={api} />);
  expect((await screen.findByTestId("kube-mode")).textContent).toBe("Kubernetes files (simulated)");
  expect(screen.getByTestId("kube-cost").textContent).toMatch(/no cluster memory/);
  expect(screen.getByTestId("pod-p1").textContent).toMatch(/simulated/);
  expect(screen.queryByTestId("rollout-w1")).toBeNull();
  expect(screen.getByRole("button", { name: "Simulate" })).toBeTruthy();
  expect(api.action).not.toHaveBeenCalled();
});

it("start review shows the memory commitment, what works and what doesn't", async () => {
  const api = fakeApi(base());
  render(<KubernetesPane api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Start a real cluster…" }));
  const dlg = screen.getByRole("dialog", { name: "Start a real cluster" });
  expect(dlg.textContent).toMatch(/4 GB/);
  expect(dlg.textContent).toMatch(/2 cores/);
  expect(dlg.textContent).toMatch(/Load image/);
  expect(within(dlg).getByRole("list", { name: "Not supported" }).textContent).toMatch(/LoadBalancer/);
  expect(api.action).not.toHaveBeenCalled();
  fireEvent.click(within(dlg).getByRole("button", { name: "Start cluster" }));
  await waitFor(() => expect(api.action).toHaveBeenCalledWith("cluster_start", {}, 1));
});

it("no machine: start is blocked with the fix", async () => {
  render(<KubernetesPane api={fakeApi(base({ machine: "none", machine_fix: "Turn on Ducky's Linux VM in Settings" }))} />);
  expect((await screen.findByTestId("kube-start-block")).textContent).toMatch(/Linux VM/);
  expect((screen.getByRole("button", { name: "Start a real cluster…" }) as HTMLButtonElement).disabled).toBe(true);
});

it("insufficient budget: start is blocked and the budget link navigates", async () => {
  const ov = base({ budget: { kind: "clusters", auto: false, memory_mb: 4096, cpus: 2, used_memory_mb: 2048 } });
  expect(budgetShortfall(ov)).toMatch(/2 GB/);
  const nav = vi.fn();
  render(<KubernetesPane api={fakeApi(ov)} onNavigate={nav} />);
  expect((await screen.findByTestId("kube-start-block")).textContent).toMatch(/Clusters budget/);
  expect((screen.getByRole("button", { name: "Start a real cluster…" }) as HTMLButtonElement).disabled).toBe(true);
  fireEvent.click(screen.getByRole("button", { name: "Clusters budget" }));
  expect(nav).toHaveBeenCalledWith({ kind: "limits", budget: "clusters" });
});

it("working cluster: pods with costs, rollout, restarts, failure, bounded logs and project link", async () => {
  // As `sandbox_kube_action logs` answers (`tools.rs` with_lines): plain strings.
  const lines = Array.from({ length: MAX_LOG_LINES + 50 }, (_, i) => `line ${i}`);
  const api = fakeApi(base({ mode: "cluster", cluster: cluster() }), { ok: true, generation: 1, lines });
  const nav = vi.fn();
  render(<KubernetesPane api={api} onNavigate={nav} />);
  expect((await screen.findByTestId("kube-mode")).textContent).toBe("Real cluster (isolated)");
  expect(screen.getByTestId("kube-cost").textContent).toMatch(/4 GB · 2 cores · now 1.8 GB/);
  expect(screen.getByTestId("rollout-w1").textContent).toBe("1/2 ready · 2 updated");
  expect(screen.getByTestId("pod-p1").textContent).toMatch(/120 MB/);
  const bad = screen.getByTestId("pod-p2");
  expect(bad.textContent).toMatch(/crashloop/);
  expect(bad.textContent).toMatch(/7 restarts/);
  expect(bad.textContent).toMatch(/Back-off/);
  fireEvent.click(within(bad).getByRole("button", { name: "Logs" }));
  const pre = await screen.findByText(/line 249/);
  expect(pre.textContent!.split("\n")).toHaveLength(MAX_LOG_LINES);
  expect(pre.textContent).not.toMatch(/^line 0$/m);
  fireEvent.click(screen.getByRole("button", { name: "shop" }));
  expect(nav).toHaveBeenCalledWith({ kind: "project", project: "shop" });
  fireEvent.click(screen.getByRole("button", { name: "Load image" }));
  await waitFor(() => expect(api.action).toHaveBeenCalledWith("image_load", { image: "shop-web:dev" }, 1));
});

it("unsupported capability: its button is off and a refusal shows the fix", async () => {
  const api = fakeApi(base({ supports: ["cluster_start"] }), {
    ok: false,
    code: "unsupported",
    error: "Workloads can't start on this OS",
    fix: "Use Ducky's Linux VM",
  });
  render(<KubernetesPane api={api} />);
  expect((await screen.findByRole("button", { name: "Simulate" }) as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole("button", { name: "Logs" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Start a real cluster…" }));
  fireEvent.click(screen.getByRole("button", { name: "Start cluster" }));
  expect((await screen.findByRole("alert")).textContent).toBe("Workloads can't start on this OS — Use Ducky's Linux VM");
});

it("safe teardown: removal lists what is discarded and needs a review tick", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster() }));
  render(<KubernetesPane api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Remove cluster…" }));
  const dlg = screen.getByRole("dialog", { name: "Remove cluster" });
  expect(within(dlg).getByRole("list", { name: "Discarded" }).textContent).toMatch(/Persistent volumes/);
  const remove = within(dlg).getByRole("button", { name: "Remove" }) as HTMLButtonElement;
  expect(remove.disabled).toBe(true);
  fireEvent.click(remove);
  expect(api.action).not.toHaveBeenCalled();
  fireEvent.click(within(dlg).getByRole("checkbox"));
  fireEvent.click(remove);
  await waitFor(() => expect(api.action).toHaveBeenCalledWith("cluster_remove", { target: "c1" }, 1));
});

it("another cluster: refuses it, shows no workloads and offers no actions", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster({ owned: false, name: "prod-eks" }) }));
  render(<KubernetesPane api={api} />);
  expect((await screen.findByRole("alert")).textContent).toMatch(/not a cluster Ducky made.*never your computer's current Kubernetes context/);
  expect(screen.getByTestId("kube-mode").textContent).toBe("Kubernetes files (simulated)");
  expect(screen.queryByTestId("pod-p1")).toBeNull();
  expect(screen.queryByRole("button", { name: /Remove|Stop|Start|Simulate|Load|Logs/ })).toBeNull();
  expect(api.action).not.toHaveBeenCalled();
});

it("stale generation refetches the overview", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster() }), { ok: false, code: "stale_generation", error: "Rows changed", generation: 5 });
  render(<KubernetesPane api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Stop cluster" }));
  await waitFor(() => expect(api.overview).toHaveBeenCalledTimes(2));
});

it("a disconnected backend shows the refusal instead of a page", async () => {
  const api: KubeApi = {
    overview: async () => ({ ok: false, code: "disconnected", error: "Ducky's backend is not answering" }),
    action: vi.fn(),
  };
  render(<KubernetesPane api={api} />);
  expect((await screen.findByRole("alert")).textContent).toMatch(/not answering/);
});

// ── Kept claims: a person deletes them here (agents are refused) ──

const HOLDS = "The cluster holds 1 PersistentVolumeClaim(s) with data; a person deletes those from the Sandbox tab first.";

it("a listed claim is deleted only after the confirmation, then the overview refreshes", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster(), claims: [{ namespace: "default", name: "data-db-0", size: "1Gi" }] }));
  render(<KubernetesPane api={api} />);
  const claims = await screen.findByLabelText("Kept claims");
  expect(claims.textContent).toContain("default/data-db-0");
  expect(claims.textContent).toContain("1Gi");
  fireEvent.click(within(claims).getByRole("button", { name: "Delete claim default/data-db-0…" }));
  const dlg = screen.getByRole("dialog", { name: "Delete claim" });
  expect(dlg.textContent).toContain("This deletes the data in default/data-db-0. It can't be undone.");
  // Cancel is the focused default; nothing is sent yet.
  expect(document.activeElement).toBe(within(dlg).getByRole("button", { name: "Cancel" }));
  expect(api.action).not.toHaveBeenCalled();
  fireEvent.click(within(dlg).getByRole("button", { name: "Delete data" }));
  await waitFor(() => expect(api.action).toHaveBeenCalledWith("claim_delete", { target: "default/data-db-0" }, 1));
  await waitFor(() => expect(api.overview).toHaveBeenCalledTimes(2));
});

it("cancelling the claim confirmation sends nothing", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster(), claims: [{ namespace: "default", name: "data-db-0" }] }));
  render(<KubernetesPane api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Delete claim default/data-db-0…" }));
  fireEvent.click(within(screen.getByRole("dialog", { name: "Delete claim" })).getByRole("button", { name: "Cancel" }));
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(api.action).not.toHaveBeenCalled();
});

it("a stop refused over claims shows the refusal with a way to delete the claim", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster() }), { ok: false, code: "invalid", error: HOLDS });
  render(<KubernetesPane api={api} />);
  expect(screen.queryByLabelText("Kept claims")).toBeNull();
  fireEvent.click(await screen.findByRole("button", { name: "Stop cluster" }));
  expect((await screen.findByRole("alert")).textContent).toContain("PersistentVolumeClaim");
  const claims = screen.getByLabelText("Kept claims");
  const del = within(claims).getByRole("button", { name: "Delete claim…" }) as HTMLButtonElement;
  expect(del.disabled).toBe(true);
  const input = within(claims).getByLabelText(/Claim \(namespace\/name\)/);
  fireEvent.change(input, { target: { value: "x --all" } });
  expect(del.disabled).toBe(true); // not a claim id
  fireEvent.change(input, { target: { value: "default/data-db-0" } });
  fireEvent.click(del);
  expect(api.action).toHaveBeenCalledTimes(1); // only the stop so far
  fireEvent.click(within(screen.getByRole("dialog", { name: "Delete claim" })).getByRole("button", { name: "Delete data" }));
  await waitFor(() => expect(api.action).toHaveBeenLastCalledWith("claim_delete", { target: "default/data-db-0" }, 1));
});

it("a running cluster off the wire shows every action, and each click sends its method and positional arguments", async () => {
  panel.sandbox_kube_overview.mockResolvedValue({ ...RUNNING, generation: 4, claims: [] });
  panel.sandbox_kube_action.mockResolvedValue({ ok: true });
  render(<KubernetesPane api={panelKubeApi("c1")} />);
  const pod = await screen.findByTestId("pod-default/web-7d9f-abc");
  const sent = () => panel.sandbox_kube_action.mock.calls.at(-1);
  const click = async (button: HTMLElement) => {
    await waitFor(() => expect((button as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(button);
  };

  await click(screen.getByRole("button", { name: "Stop cluster" }));
  await waitFor(() => expect(sent()).toEqual(["cluster_stop", { target: "ducky-c1", chat_id: "c1" }, 4, "c1"]));
  await click(screen.getByRole("button", { name: "Stop workload" }));
  await waitFor(() => expect(sent()).toEqual(["workload_stop", { target: "default/Deployment/web", chat_id: "c1" }, 4, "c1"]));
  await click(within(pod).getByRole("button", { name: "Logs" }));
  await waitFor(() => expect(sent()).toEqual(["logs", { target: "default/web-7d9f-abc", chat_id: "c1" }, 4, "c1"]));

  const start = screen.getByRole("button", { name: "Start workload" }) as HTMLButtonElement;
  fireEvent.change(screen.getByLabelText(/Manifest/), { target: { value: "k8s/a b.yaml" } });
  expect(start.disabled).toBe(true); // the backend refuses a space too
  fireEvent.change(screen.getByLabelText(/Manifest/), { target: { value: "k8s/web.yaml" } });
  await click(start);
  await waitFor(() => expect(sent()).toEqual(["apply", { manifest: "k8s/web.yaml", chat_id: "c1" }, 4, "c1"]));
  fireEvent.change(screen.getByLabelText(/Image/), { target: { value: "shop-web:dev" } });
  await click(screen.getByRole("button", { name: "Load image" }));
  await waitFor(() => expect(sent()).toEqual(["image_load", { image: "shop-web:dev", chat_id: "c1" }, 4, "c1"]));

  fireEvent.click(screen.getByRole("button", { name: "Remove cluster…" }));
  const dlg = screen.getByRole("dialog", { name: "Remove cluster" });
  fireEvent.click(within(dlg).getByRole("checkbox"));
  fireEvent.click(within(dlg).getByRole("button", { name: "Remove" }));
  await waitFor(() => expect(sent()).toEqual(["cluster_remove", { target: "ducky-c1", chat_id: "c1" }, 4, "c1"]));
  expect(screen.queryByRole("button", { name: "Start a real cluster…" })).toBeNull();
});

it("the wire's own supports list wins; a stopped cluster offers only Start", async () => {
  const own = fromKubeWire({ ...RUNNING, supports: ["logs"] });
  expect(own.ok && own.overview.supports).toEqual(["logs"]);
  render(<KubernetesPane api={wireApi({ ok: true, state: "stopped", cluster: "ducky-c1", workloads: [] })} />);
  expect(await screen.findByRole("button", { name: "Start cluster" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: /Stop|Remove|Load image|Start workload/ })).toBeNull();
});

it("a pod's Logs shows the backend's lines as text, never blank lines", async () => {
  panel.sandbox_kube_overview.mockResolvedValue({ ...RUNNING, generation: 2, claims: [] });
  const said = Array.from({ length: 20 }, () => "L6_TWO_SAYS_HI");
  panel.sandbox_kube_action.mockResolvedValue({ ok: true, output: said.join("\n") + "\n", lines: said });
  render(<KubernetesPane api={panelKubeApi("c1")} />);
  const pod = await screen.findByTestId("pod-default/web-7d9f-abc");
  fireEvent.click(within(pod).getByRole("button", { name: "Logs" }));
  const view = await screen.findByLabelText("Logs for default/web-7d9f-abc");
  expect(view.querySelector("pre")!.textContent!.split("\n")).toEqual(said);
});

it("a two-container pod's Logs offers each container and sends the chosen one; one container has no select", async () => {
  // RUNNING's pod has `app` and `sidecar`.
  panel.sandbox_kube_overview.mockResolvedValue({ ...RUNNING, generation: 2, claims: [] });
  panel.sandbox_kube_action.mockResolvedValueOnce({ ok: true, lines: [] }).mockResolvedValueOnce({ ok: true, lines: ["tick 1", "tick 2"] });
  render(<KubernetesPane api={panelKubeApi("c1")} />);
  fireEvent.click(within(await screen.findByTestId("pod-default/web-7d9f-abc")).getByRole("button", { name: "Logs" }));
  const view = await screen.findByLabelText("Logs for default/web-7d9f-abc");
  expect(panel.sandbox_kube_action).toHaveBeenLastCalledWith("logs", { target: "default/web-7d9f-abc", chat_id: "c1" }, 2, "c1");
  const select = within(view).getByLabelText(/Container/) as HTMLSelectElement;
  expect([...select.options].map((o) => o.value)).toEqual(["", "app", "sidecar"]);
  fireEvent.change(select, { target: { value: "sidecar" } });
  await waitFor(() => expect(panel.sandbox_kube_action).toHaveBeenLastCalledWith("logs", { target: "default/web-7d9f-abc", container: "sidecar", chat_id: "c1" }, 2, "c1"));
  expect((await screen.findByText(/tick 2/)).textContent).toBe("tick 1\ntick 2");
  cleanup();

  const one = { ...RUNNING, generation: 2, claims: [], workloads: [{ ...RUNNING.workloads![0], pods: [{ ...RUNNING.workloads![0].pods[0], containers: [{ name: "app", state: "running" }] }] }] };
  panel.sandbox_kube_overview.mockResolvedValue(one);
  panel.sandbox_kube_action.mockResolvedValue({ ok: true, lines: ["hi"] });
  render(<KubernetesPane api={panelKubeApi("c1")} />);
  fireEvent.click(within(await screen.findByTestId("pod-default/web-7d9f-abc")).getByRole("button", { name: "Logs" }));
  const solo = await screen.findByLabelText("Logs for default/web-7d9f-abc");
  expect(within(solo).queryByLabelText(/Container/)).toBeNull();
  expect(panel.sandbox_kube_action).toHaveBeenLastCalledWith("logs", { target: "default/web-7d9f-abc", chat_id: "c1" }, 2, "c1");
});

it("claim_delete reaches the backend with the target and the chat last", async () => {
  panel.sandbox_kube_action.mockResolvedValue({ ok: true });
  await panelKubeApi("c1").action("claim_delete", { target: "default/data-db-0" }, 3);
  expect(panel.sandbox_kube_action).toHaveBeenLastCalledWith("claim_delete", { target: "default/data-db-0", chat_id: "c1" }, 3, "c1");
});
