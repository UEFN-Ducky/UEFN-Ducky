// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { KubernetesPane, MAX_LOG_LINES, budgetShortfall, fromKubeWire, panelKubeApi, withPodUse, type KubeApi, type KubeOverview, type KubeWire } from "./KubernetesPane";
import { SETTING_UP_TEXT, STARTING_TEXT, START_POLL_MS } from "./clusterStart";

const panel = vi.hoisted(() => ({ sandbox_kube_overview: vi.fn(), sandbox_kube_action: vi.fn(), sandbox_job: vi.fn() }));
vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => panel }));
// The two parts have their own tests: here only that they are there, with which calls.
const parts = vi.hoisted(() => ({ helm: vi.fn(), options: vi.fn() }));
vi.mock("./HelmCard", () => ({ default: ({ api }: { api: object }) => (parts.helm(api), <div data-testid="helm-card" />) }));
vi.mock("./ClusterOptions", () => ({ default: ({ api }: { api: object }) => (parts.options(api), <div data-testid="cluster-options" />) }));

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

it("a call that never arrived is told in words, with what to do", async () => {
  render(<KubernetesPane api={{ overview: () => Promise.reject(new TypeError("Failed to fetch")), action: vi.fn() }} />);
  expect((await screen.findByRole("alert")).textContent).toBe("Ducky did not answer. — Check the connection to your PC, then try again.");
});

// ── Five kinds by namespace ──

const SHOP: KubeWire = {
  ...RUNNING,
  workloads: [
    ...RUNNING.workloads!,
    { name: "job", namespace: "default", kind: "Pod", pods: [{ name: "job", state: "Running", restarts: 0 }] },
    {
      name: "api", namespace: "shop", kind: "Deployment", rollout: { desired: 2, ready: 0, updated: 0 }, pods: [],
      events: [{ type: "Warning", reason: "FailedCreate", message: "exceeded quota", count: 9 }],
    },
  ],
  services: [
    { namespace: "default", name: "web", type: "NodePort", ports: [{ name: "http", port: 80, target: 8080, protocol: "TCP", node_port: 30080 }] },
    { namespace: "shop", name: "api", type: "ClusterIP", ports: [{ port: 5000, target: 5000, protocol: "TCP", node_port: null }] },
  ],
  nodes: [{ name: "d-control-plane", state: "Ready", role: "control-plane", version: "v1.37.0" }, { name: "d-worker", state: "NotReady", reason: "cni not ready", role: "worker" }],
  events: [
    { namespace: "shop", about: "ReplicaSet/api-5f6d", type: "Warning", reason: "FailedCreate", message: "exceeded quota", count: 9 },
    { namespace: "default", about: "Pod/web-7d9f-abc", type: "Normal", reason: "Pulled", message: "image pulled", count: 1 },
    { namespace: "", about: "Node/d-worker", type: "Normal", reason: "NodeNotReady", message: "", count: 1 },
  ],
};

const tabNames = () => screen.getAllByRole("tab").map((t) => t.textContent);

it("the namespace filters each tab and its count; nodes belong to none", async () => {
  render(<KubernetesPane api={wireApi(SHOP)} />);
  const select = (await screen.findByLabelText(/Namespace/, { selector: "select" })) as HTMLSelectElement;
  expect([...select.options].map((o) => o.textContent)).toEqual(["All namespaces", "default", "shop"]);
  expect(tabNames()).toEqual(["Workloads 3", "Services 2", "Pods 2", "Events 3", "Nodes 2"]);

  fireEvent.change(select, { target: { value: "shop" } });
  expect(tabNames()).toEqual(["Workloads 1", "Services 1", "Pods 0", "Events 1", "Nodes 2"]);
  expect(screen.getByText("Deployment/api")).toBeTruthy(); // no pod, still there
  expect(screen.getByTestId("rollout-shop/Deployment/api").textContent).toBe("0/2 ready · 0 updated");
  expect(screen.queryByText("Deployment/web")).toBeNull();
  fireEvent.click(screen.getByRole("tab", { name: /Pods/ }));
  expect(screen.getByText("No pods.")).toBeTruthy();
  fireEvent.click(screen.getByRole("tab", { name: /Events/ }));
  expect(screen.getAllByTestId("kube-event").map((e) => e.textContent)).toEqual(["FailedCreateReplicaSet/api-5f6dshopexceeded quota9 times"]);

  fireEvent.change(select, { target: { value: "default" } });
  fireEvent.click(screen.getByRole("tab", { name: /Services/ }));
  expect(screen.getByTestId("service-default/web").textContent).toContain("80 → 8080/TCP (node port 30080)");
  expect(screen.queryByTestId("service-shop/api")).toBeNull();
  fireEvent.click(screen.getByRole("tab", { name: /Pods/ }));
  expect(screen.getByTestId("pod-default/job").textContent).toContain("job: running");
  // The arrow keys move between the tabs and take the focus along.
  fireEvent.keyDown(screen.getByRole("tab", { name: /Pods/ }), { key: "End" });
  expect(document.activeElement).toBe(screen.getByRole("tab", { name: /Nodes/, selected: true }));
  expect(screen.getByTestId("node-d-control-plane").textContent).toContain("ready");
  expect(screen.getByTestId("node-d-worker").textContent).toContain("not ready: cni not ready");
});

it("a warning event shows on its workload's row; one without a warning has no chip", async () => {
  render(<KubernetesPane api={wireApi(SHOP)} />);
  expect((await screen.findByTestId("warning-shop/Deployment/api")).textContent).toBe("Warning: FailedCreate");
  // A pod's warning counts for its deployment.
  expect(screen.getByTestId("warning-default/Deployment/web").textContent).toBe("Warning: BackOff");
  expect(screen.queryByTestId("warning-default/Pod/job")).toBeNull();
});

it("services and nodes that couldn't be read are said, never shown as none", async () => {
  render(<KubernetesPane api={wireApi({ ...RUNNING, objects_error: "kubectl get took longer than 120 s" })} />);
  expect((await screen.findByText(/took longer than 120 s/)).closest("[role=status]")).toBeTruthy();
});

it("the Helm card and the cluster options are mounted with their own calls", async () => {
  const [helmApi, optionsApi] = [{ part: "helm" } as never, { part: "options" } as never];
  render(<KubernetesPane api={wireApi(RUNNING)} helmApi={helmApi} optionsApi={optionsApi} />);
  expect(await screen.findByTestId("helm-card")).toBeTruthy();
  expect(parts.helm).toHaveBeenLastCalledWith(helmApi);
  expect(parts.options).toHaveBeenLastCalledWith(optionsApi);
  cleanup();
  // No cluster: its options can be chosen before the start, releases can't exist.
  render(<KubernetesPane api={wireApi({ ok: true, state: "none", cluster: null, workloads: [] })} helmApi={helmApi} optionsApi={optionsApi} />);
  expect(await screen.findByTestId("cluster-options")).toBeTruthy();
  expect(screen.queryByTestId("helm-card")).toBeNull();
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

it("what the pods use comes after the overview, and a cluster without figures says 'not measured yet'", async () => {
  const pods = vi.fn(async () => [{ name: "web-7d9f-abc", namespace: "default", memory_mb: 48, cpu_percent: 2 }, { name: "coredns", namespace: "kube-system", memory_mb: 20, cpu_percent: 1 }]);
  const answered = fromKubeWire(RUNNING);
  const cluster = answered.ok ? answered.overview.cluster! : null;
  render(<KubernetesPane api={{ ...wireApi(RUNNING), pods }} />);
  expect(await screen.findByText(/now 68 MB · 3% CPU/)).toBeTruthy();
  expect(pods).toHaveBeenCalledWith(cluster!.id);
  expect(screen.getByTestId("pod-default/web-7d9f-abc").textContent).toContain("48 MB · 2% CPU");
  cleanup();
  render(<KubernetesPane api={{ ...wireApi(RUNNING), pods: async () => [] }} />);
  expect(await screen.findByText(/now use not measured yet/)).toBeTruthy();
  // No figure is made up: an empty answer leaves the overview as it was.
  if (answered.ok) expect(withPodUse(answered.overview, [])).toBe(answered.overview);
});

it("a cluster page that can't be read offers Retry", async () => {
  const overview = vi.fn(async () => fromKubeWire(RUNNING));
  overview.mockResolvedValueOnce(fromKubeWire({ ok: false, state: "unreachable", error: "kubectl failed" }));
  render(<KubernetesPane api={{ overview, action: vi.fn() }} />);
  expect((await screen.findByRole("alert")).textContent).toContain("kubectl failed");
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(await screen.findByText("ducky-c1: running")).toBeTruthy();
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

it("whose cluster it is stays in the same line, cut to one line, while none, a starting and a running one shows", async () => {
  const owner = `For the chat “${"Shop website ".repeat(20).trim()}”`;
  for (const ov of [base(), base({ starting: true }), base({ mode: "cluster", cluster: cluster() })]) {
    render(<KubernetesPane api={fakeApi(ov)} owner={owner} />);
    const line = await screen.findByTestId("kube-owner");
    expect(line.textContent).toBe(owner);
    expect(line.title).toBe(owner);
    expect(line.style.textOverflow).toBe("ellipsis");
    expect(line.style.whiteSpace).toBe("nowrap");
    cleanup();
  }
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

it("a removal refused over claims shows the refusal with a way to delete the claim", async () => {
  const api = fakeApi(base({ mode: "cluster", cluster: cluster() }), { ok: false, code: "invalid", error: HOLDS });
  render(<KubernetesPane api={api} />);
  expect(screen.queryByLabelText("Kept claims")).toBeNull();
  // Stop keeps the work, so only a removal answers this.
  fireEvent.click(await screen.findByRole("button", { name: "Remove cluster…" }));
  const ask = within(screen.getByRole("dialog", { name: "Remove cluster" }));
  fireEvent.click(ask.getByRole("checkbox"));
  fireEvent.click(ask.getByRole("button", { name: "Remove" }));
  expect((await screen.findByRole("alert")).textContent).toContain("PersistentVolumeClaim");
  const claims = screen.getByLabelText("Kept claims");
  const del = within(claims).getByRole("button", { name: "Delete claim…" }) as HTMLButtonElement;
  expect(del.disabled).toBe(true);
  const input = within(claims).getByLabelText(/Claim \(namespace\/name\)/);
  fireEvent.change(input, { target: { value: "x --all" } });
  expect(del.disabled).toBe(true); // not a claim id
  fireEvent.change(input, { target: { value: "default/data-db-0" } });
  fireEvent.click(del);
  expect(api.action).toHaveBeenCalledTimes(1); // only the removal so far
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

it("the wire's own supports list wins; a stopped cluster offers only Start and Remove", async () => {
  const own = fromKubeWire({ ...RUNNING, supports: ["logs"] });
  expect(own.ok && own.overview.supports).toEqual(["logs"]);
  render(<KubernetesPane api={wireApi({ ok: true, state: "stopped", cluster: "ducky-c1", workloads: [] })} />);
  expect(await screen.findByRole("button", { name: "Start cluster" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Remove cluster…" })).toBeTruthy();
  expect(screen.getByTestId("kube-cost").textContent).toMatch(/no cluster memory used/);
  expect(screen.queryByRole("button", { name: /Stop|Load image|Start workload/ })).toBeNull();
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

// ── A start that takes longer than the page's call (`tools.rs` cluster_on_its_way) ──

const SETTING_UP = { ok: true, state: "setting_up", note: "Ducky's Linux VM is being set up first. Call sandbox_k8s_start again in a few minutes." };
const ON_ITS_WAY = {
  ok: true, state: "starting", fallback: null, note: "The cluster is still starting. sandbox_job_status(id=7) follows it.",
  job: { id: 7, resource: "ducky-c1", state: "running", detail: "", progress: [], exit_code: null, stdout: null, stderr: null },
};
/** `sandbox_job` as `page_job` answers it. */
const startJob = (state: string, over = {}) => ({
  ok: true,
  job: { id: "7", job_id: 7, row_id: null, action: "cluster-start", kind: "service cluster-start", resource: "ducky-c1", chat: "c1", state, started: 0, ended: null, error: null, lines: [], ...over },
});

async function startSlowly() {
  panel.sandbox_kube_overview.mockReset().mockResolvedValue({ ok: true, state: "none", cluster: null, workloads: [], generation: 1 });
  panel.sandbox_kube_action.mockReset();
  panel.sandbox_job.mockReset();
  vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  const page = render(<KubernetesPane api={panelKubeApi("c1")} />);
  const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
  await wait(0);
  return { ...page, wait };
}
async function clickStart(wait: (ms: number) => Promise<void>) {
  fireEvent.click(screen.getByRole("button", { name: "Start a real cluster…" }));
  fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Start cluster" }));
  await wait(0);
}
const startingText = () => screen.queryByTestId("kube-starting")?.textContent;

it("a start that goes on by itself is followed through the VM's set-up and its job to the running cluster", async () => {
  vi.useFakeTimers();
  try {
    const { wait } = await startSlowly();
    panel.sandbox_kube_action.mockResolvedValueOnce(SETTING_UP).mockResolvedValue(ON_ITS_WAY);
    panel.sandbox_job.mockResolvedValue(startJob("running", { lines: ["Creating cluster", "Ensuring node image "] }));
    await clickStart(wait);
    // The page's own words: the note names an agent's tools.
    expect(startingText()).toBe(SETTING_UP_TEXT);
    expect(panel.sandbox_job).not.toHaveBeenCalled();

    await wait(START_POLL_MS);
    expect(startingText()).toBe(STARTING_TEXT);
    expect((screen.getByRole("button", { name: "Start a real cluster…" }) as HTMLButtonElement).disabled).toBe(true);
    await wait(START_POLL_MS);
    expect(panel.sandbox_job).toHaveBeenLastCalledWith("7");
    expect(startingText()).toBe(`${STARTING_TEXT} Now: Ensuring node image`);
    // An ask that got no answer ends nothing.
    panel.sandbox_job.mockRejectedValueOnce(new Error("Failed to fetch"));
    await wait(START_POLL_MS);
    expect(startingText()).toContain(STARTING_TEXT);

    panel.sandbox_kube_overview.mockResolvedValue({ ...RUNNING, generation: 2 });
    panel.sandbox_job.mockResolvedValue(startJob("done"));
    await wait(START_POLL_MS);
    await wait(0);
    expect(screen.getByText("ducky-c1: running")).toBeTruthy();
    expect(startingText()).toBeUndefined();
    expect(panel.sandbox_kube_action).toHaveBeenCalledTimes(2); // the job is followed, not started again
  } finally {
    vi.useRealTimers();
  }
});

it("a start that fails later says why and can be tried again; a closed page asks no more", async () => {
  vi.useFakeTimers();
  try {
    const { wait, unmount } = await startSlowly();
    panel.sandbox_kube_action.mockResolvedValue(ON_ITS_WAY);
    panel.sandbox_job.mockResolvedValue(startJob("failed", { error: "kind create cluster: no space left on device" }));
    await clickStart(wait);
    await wait(START_POLL_MS);
    expect(screen.getByRole("alert").textContent).toContain("no space left on device");
    expect(startingText()).toBeUndefined();
    expect((screen.getByRole("button", { name: "Start a real cluster…" }) as HTMLButtonElement).disabled).toBe(false);

    panel.sandbox_job.mockClear();
    await clickStart(wait);
    expect(screen.queryByRole("alert")).toBeNull();
    unmount();
    await wait(START_POLL_MS * 3);
    expect(panel.sandbox_job).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
  }
});

it("a start an agent began shows as starting, offers no second one and is followed until it runs", async () => {
  vi.useFakeTimers();
  try {
    vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    const coming = { ok: true, state: "starting", cluster: null, workloads: [], generation: 1 };
    panel.sandbox_kube_action.mockReset();
    panel.sandbox_kube_overview.mockReset().mockResolvedValue(coming);
    render(<KubernetesPane api={panelKubeApi("c1")} helmApi={{ part: "helm" } as never} optionsApi={{ part: "options" } as never} />);
    const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    await wait(0);
    expect(startingText()).toBe(STARTING_TEXT);
    expect(screen.queryByTestId("kube-start-block")).toBeNull();
    expect((screen.getByRole("button", { name: "Start a real cluster…" }) as HTMLButtonElement).disabled).toBe(true);

    panel.sandbox_kube_overview.mockResolvedValue({ ...coming, cluster: "ducky-c1" });
    await wait(START_POLL_MS);
    expect(screen.getByText("ducky-c1: starting")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Start|Remove/ })).toBeNull();
    // Neither part asks a cluster that is only half made: its answer was a red error.
    expect(screen.queryByTestId("helm-card") ?? screen.queryByTestId("cluster-options")).toBeNull();

    panel.sandbox_kube_overview.mockResolvedValue({ ...RUNNING, generation: 2 });
    await wait(START_POLL_MS);
    expect(screen.getByText("ducky-c1: running")).toBeTruthy();
    expect(startingText()).toBeUndefined();
    expect(screen.getByTestId("helm-card") && screen.getByTestId("cluster-options")).toBeTruthy();
    const asked = panel.sandbox_kube_overview.mock.calls.length;
    await wait(START_POLL_MS * 3);
    expect(panel.sandbox_kube_overview).toHaveBeenCalledTimes(asked);
    expect(panel.sandbox_kube_action).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
  }
});

it("a page open on no cluster sees one an agent starts; a look that fails meanwhile shows nothing", async () => {
  vi.useFakeTimers();
  try {
    const { wait } = await startSlowly();
    expect(startingText()).toBeUndefined();
    panel.sandbox_kube_overview.mockRejectedValueOnce(new Error("Failed to fetch"));
    await wait(START_POLL_MS);
    expect(screen.queryByRole("alert")).toBeNull();
    panel.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "starting", cluster: null, workloads: [], generation: 2 });
    await wait(START_POLL_MS);
    expect(startingText()).toBe(STARTING_TEXT);
    expect(panel.sandbox_kube_action).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
  }
});

it("claim_delete reaches the backend with the target and the chat last", async () => {
  panel.sandbox_kube_action.mockResolvedValue({ ok: true });
  await panelKubeApi("c1").action("claim_delete", { target: "default/data-db-0" }, 3);
  expect(panel.sandbox_kube_action).toHaveBeenLastCalledWith("claim_delete", { target: "default/data-db-0", chat_id: "c1" }, 3, "c1");
});
