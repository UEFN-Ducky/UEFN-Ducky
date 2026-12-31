// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SandboxOverview, SandboxRow } from "../types/panel";
import { SANDBOX_FIXTURES, fixtureRow } from "../types/sandboxFixtures";

// Replies a test swaps for its own shape (`jobs`, `code`, `files`…): typed as any reply, not the default's.
type Reply = Record<string, unknown>;
const api = vi.hoisted(() => ({
  sandbox_overview: vi.fn(),
  sandbox_rows: vi.fn(),
  sandbox_apps: vi.fn(),
  sandbox_action: vi.fn(async () => ({ ok: true, generation: 7, job: {} })),
  sandbox_stop_program: vi.fn(async (): Promise<Reply> => ({ ok: true })),
  sandbox_relaunch: vi.fn(async () => ({ ok: true })),
  sandbox_delete: vi.fn(async () => ({ ok: true })),
  sandbox_open_folder: vi.fn(async () => ({ ok: true })),
  sandbox_logs: vi.fn(),
  sandbox_image_remove: vi.fn(async () => ({ ok: true })),
  sandbox_container_create: vi.fn(),
  sandbox_change_compare: vi.fn(async () => ({ ok: true, rows: [] })),
  sandbox_compose_preview: vi.fn(async (): Promise<Reply> => ({ ok: true, token: "tok-1", errors: [], services: [], conflicts: [], capacity: { memoryMb: 0, cpus: 0, fits: true } })),
  sandbox_compose_apply: vi.fn(async (): Promise<Reply> => ({ ok: true })),
  sandbox_compose_services: vi.fn(async () => ({ ok: true, services: [] })),
  sandbox_compose_files: vi.fn(async (): Promise<Reply> => ({ ok: true, files: [], truncated: false })),
  sandbox_os_get: vi.fn(),
  sandbox_os_set: vi.fn(),
  sandbox_own_machine: vi.fn(),
  sandbox_kube_overview: vi.fn(async (): Promise<Reply> => ({ ok: true, state: "none", cluster: null, workloads: [] })),
  sandbox_kube_action: vi.fn(async () => ({ ok: true })),
  sandbox_service_action: vi.fn(async () => ({ ok: true })),
  sandbox_processes: vi.fn(async () => ({ ok: true, items: [], next_cursor: null })),
  sandbox_files: vi.fn(async (_row: string, path: string) => ({ kind: "text", path, text: "hello\n", size: 6, truncated: false })),
  sandbox_job: vi.fn(),
  sandbox_vm_start: vi.fn(async () => ({ ok: true })),
  sandbox_vm_stop: vi.fn(async () => ({ ok: true })),
  get_settings: vi.fn(async () => ({ sandbox_idle_stop_minutes: 20 })),
  plugin_call: vi.fn(),
  list_all_conversations: vi.fn(async (): Promise<Reply[]> => []),
}));
const confirm = vi.hoisted(() => vi.fn(async () => true));
const openChat = vi.hoisted(() => vi.fn(() => true));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../contexts/ConfirmModalContext", () => ({ confirmFromHost: confirm, useConfirmModal: () => ({ confirm }) }));
vi.mock("../navigation/openChatReference", () => ({ requestOpenChatTab: openChat }));

import {
  NO_CHAT_FOR_COMPOSE,
  NO_CHAT_FOR_CREATE,
  makeComposeApi,
  projectEngine,
  projectSetup,
  SANDBOX_ROWS_PAGE,
  SandboxView,
  followTabJob,
  forgetSandboxSelection,
  makeRecoveryApi,
  makeRunImageApi,
  panelFetchLogs,
  panelTransport,
  rowsForPage,
  budgetsInUse,
  fromWire,
  groupSandboxRows,
  rollUpHealth,
  containersCounted,
  kubeChats,
  makeInspectApi,
  NO_ROW_CHAT,
  withMeters,
  withoutRows,
  toActivityJob,
} from "./SandboxView";
import {
  NO_CHAT_FOR_BUILD, NO_STACK_CONTAINERS, containersApi, filesApi, imagesApi, makeBuildsApi, makeGpuApi, makeOwnMachineApi, networkApi, placeApi, stackLogs, stacksApi, systemApi,
} from "./sandbox/sandboxApi";
import { ImagesShell } from "./sandbox/shellPages";
import { totalsText } from "./sandbox/StatsPane";
import ClustersPage, { NO_KUBE_CHAT, panelKubeApi } from "./sandbox/KubernetesPane";
import { STARTING_TEXT } from "./sandbox/clusterStart";
import { EMPTY_ROW_STATE } from "./sandbox/pageContract";
import { _resetFocusedChatForAsk, setFocusedChatForAsk } from "../ask-user/focusedChatForAsk";
import { loadChatTitles } from "../hooks/agentBackgroundActivity";
import { NO_PROJECT_CHAT } from "./sandbox/ProjectList";
import { vmStateText } from "./sandbox/EngineBar";
import { clock } from "./sandbox/ActivityPane";
import type { ContainerSpec } from "./sandbox/RunImage";
import type { NetworkRow } from "./sandbox/NetworksPage";
import type { ProjectRow } from "./sandbox/ProjectList";
import { readFileSync } from "node:fs";

it("a Stop that answers its tab job is followed until it ends", async () => {
  const states = [{ job: { id: "tab-x", state: "running" } }, { job: { id: "tab-x", state: "done", result: { ok: true, stopped: true } } }];
  const read = vi.fn(async () => states.shift());
  expect(await followTabJob({ ok: true, job: { id: "tab-x", state: "running" } }, read, 0)).toEqual({ ok: true, stopped: true });
  expect(read).toHaveBeenCalledTimes(2);
  // A failed one says why; an answer without a tab job (an older backend, a refusal) is kept.
  const failed = vi.fn(async () => ({ job: { id: "tab-y", state: "failed", error: "no such container" } }));
  expect(await followTabJob({ ok: true, job: { id: "tab-y", state: "running" } }, failed, 0)).toEqual({ ok: false, error: "no such container" });
  const plain = { ok: false, code: "stale_generation", error: "rows changed" };
  expect(await followTabJob(plain, failed, 0)).toBe(plain);
  expect(await followTabJob({ ok: true, job: { id: 7, state: "running" } }, failed, 0)).toEqual({ ok: true, job: { id: 7, state: "running" } });
});

it("a tab job's follow-up stops once the tab closes", async () => {
  const read = vi.fn(async () => ({ job: { id: "tab-z", state: "running" } }));
  const closed = new AbortController();
  closed.abort();
  expect(await followTabJob({ ok: true, job: { id: "tab-z", state: "running" } }, read, 0, 600, closed.signal)).toEqual({ ok: true });
  expect(read).not.toHaveBeenCalled();
});

const sandboxCss = readFileSync("src/theme/styles/sandbox.css", "utf8"); // vitest runs in the web folder

const meter = (memory_mb: number) => ({ memory_mb, cpu_percent: 1, at: 1 });
const ROWS: SandboxRow[] = [
  fixtureRow({ id: "sb-1", kind: "sandbox", name: "Chat padding and bullets", conv_id: "c1", ports: [], image: undefined, meter: undefined, disk_mb: 212 }),
  fixtureRow({ id: "app-1", kind: "app", name: "ducky-ui-dev", conv_id: "c1", budget: "apps", ports: [63466], image: undefined, meter: meter(212) }),
  fixtureRow({ id: "stack-1", kind: "stack", name: "shop", conv_id: "c1", ports: [] }),
  fixtureRow({ id: "svc-1", kind: "container", name: "shop-db", conv_id: "c1", parent_id: "stack-1", state: "stopped", meter: null }),
  fixtureRow({ id: "vol-1", kind: "volume", name: "pgdata", conv_id: "c1", state: "stopped", ports: [], meter: null }),
  fixtureRow({ id: "net-1", kind: "network", name: "shopnet", conv_id: "c1" }),
  fixtureRow({ id: "sb-2", kind: "sandbox", name: "Empty chat", conv_id: "c2", ports: [] }),
];

const OS_INFO = {
  ok: true, os: "", pc: "windows", vm_ready: true,
  choices: [{ id: "ubuntu", label: "Ubuntu 24.04" }, { id: "debian", label: "Debian 12" }, { id: "fedora", label: "Fedora 41" }, { id: "alpine", label: "Alpine 3.21" }],
};

beforeEach(() => {
  api.sandbox_os_get.mockResolvedValue(OS_INFO);
  api.sandbox_os_set.mockResolvedValue({ ok: true, os: "ubuntu" });
  api.sandbox_own_machine.mockImplementation(async (_action: string, _chat: string, own = false) => ({ ok: true, own, text: "Its own containers.", left: [] }));
  api.sandbox_logs.mockResolvedValue({ ok: true, generation: 7, items: [], next_cursor: null });
  api.sandbox_overview.mockResolvedValue(SANDBOX_FIXTURES.success.overview);
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: ROWS, next_cursor: null });
  api.sandbox_apps.mockResolvedValue({ ok: true, apps: [
    { conv_id: "c1", name: "ducky-ui-dev", running: true, pid: 42, ports: [63466], launched: 1, picture: "" },
  ] });
});

afterEach(() => {
  cleanup();
  forgetSandboxSelection();
  _resetFocusedChatForAsk();
  vi.clearAllMocks();
  vi.useRealTimers();
});

it("lists a group per sandbox, also one without rows", async () => {
  render(<SandboxView />);
  const group = await screen.findByRole("region", { name: "Chat padding and bullets" });
  expect(within(group).getByText("Walled")).toBeTruthy();
  // What runs, its size on disk, and what its running rows use together.
  expect(within(group).getByText("2 running · 212 MB on disk · 524 MB in use")).toBeTruthy();
  expect(within(group).getByText("shared: shopnet")).toBeTruthy();
  const line = (name: string) => within(group).getByText(name).closest("li")!;
  expect(within(line("ducky-ui-dev")).getByText("app on this PC")).toBeTruthy();
  expect(within(line("ducky-ui-dev")).getByText("running")).toBeTruthy();
  expect(within(line("ducky-ui-dev")).getByRole("button", { name: "Open ducky-ui-dev" }).textContent).toBe(":63466");
  expect(within(line("ducky-ui-dev")).getByText("212 MB of 2 GB")).toBeTruthy();
  expect(within(line("ducky-ui-dev")).getByText("1% CPU")).toBeTruthy();
  // A stack counts its services while they stand under it, and names them once it is folded.
  const what = () => line("shop").querySelector(".sandbox-tab__what")?.textContent;
  expect(what()).toBe("1 service");
  fireEvent.click(within(group).getByRole("button", { name: "Hide services of shop" }));
  expect(what()).toBe("shop-db");
  // Volumes, images and networks have pages of their own.
  expect(screen.queryByText("pgdata")).toBeNull();

  const empty = screen.getByRole("region", { name: "Empty chat" });
  expect(within(empty).getByText("nothing in it · Demo")).toBeTruthy();

  fireEvent.click(within(group).getByRole("button", { name: "Open the chat Chat padding and bullets" }));
  expect(openChat).toHaveBeenCalledWith("c1", "Chat padding and bullets");
  // Its name folds it.
  fireEvent.click(within(group).getByRole("button", { name: "Chat padding and bullets" }));
  expect(within(group).queryByText("ducky-ui-dev")).toBeNull();
});

// ── Many sandboxes: what runs stands first, the rest is stacked away ──

const box = (id: string, name: string, disk_mb = 0) => fixtureRow({ id: `sb-${id}`, kind: "sandbox", name, conv_id: id, ports: [], image: undefined, meter: undefined, disk_mb });
const engineRow = (id: string, container: string, conv_id: string, state: string, detail: Record<string, unknown>) =>
  ({ ...fixtureRow({ id, kind: "service", name: container, conv_id, meter: undefined }), state, detail: JSON.stringify(detail) }) as SandboxRow;
const CROWD_ROWS = [
  ...[1, 2, 3, 4, 5].map((n) => box(`e${n}`, `Empty ${n}`, 100)),
  box("old", "Old work"), engineRow("o1", "ducky-old-redis", "old", "exited", { image: "redis:7", exit_code: 0, ended: 1000 }),
  box("new", "Newer work", 41),
  engineRow("r5", "ducky-new-run-5", "new", "exited", { image: "docker.io/library/node:24", runs: "npm test", exit_code: 1, ended: 5000 }),
  engineRow("r6", "ducky-new-run-6", "new", "exited", { image: "node:24", exit_code: 0, ended: 6000 }),
  box("live", "Live work"), engineRow("l1", "ducky-live-web", "live", "running", { image: "nginx", ports: [8080] }),
];

it("what runs stands first and open; idle sandboxes are one line each, the empty ones one line together", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: CROWD_ROWS, next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  expect(await screen.findByText("web")).toBeTruthy();
  expect(screen.getAllByRole("region").map((r) => r.getAttribute("aria-label")).filter((n) => /^(Live|Newer|Old) /.test(n ?? ""))).toEqual(["Live work", "Newer work", "Old work"]);
  expect(screen.queryByText("redis")).toBeNull();
  expect(screen.queryByRole("region", { name: "Empty 1" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Old work" }));
  expect(screen.getByText("redis")).toBeTruthy();
  // Found by a search although it is stacked away.
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "empty 3" } });
  expect(screen.getByRole("region", { name: "Empty 3" })).toBeTruthy();
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "" } });

  const fold = screen.getByRole("button", { name: /5 sandboxes with nothing in them/ });
  expect(fold.textContent).toContain("500 MB on disk");
  fireEvent.click(screen.getByRole("button", { name: "Clear all…" }));
  await waitFor(() => expect(api.sandbox_delete).toHaveBeenCalledTimes(5));
  fireEvent.click(fold);
  expect(screen.getByRole("region", { name: "Empty 1" })).toBeTruthy();
});

it("finished commands are one line that says what they ran, open on their logs, and are never offered a Start", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: CROWD_ROWS.slice(5), next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  const group = await screen.findByRole("region", { name: "Newer work" });
  const fold = within(group).getByRole("button", { name: /2 finished commands/ });
  expect(fold.textContent).toContain("1 failed");
  expect(within(group).queryByText("npm test")).toBeNull();
  fireEvent.click(fold);
  expect(within(group).getByText("npm test").closest("li")?.textContent).toMatch(/one-off · node:24failed with exit 1, \d+ days ago/);
  expect(within(group).getByText("Command in node:24").closest("li")?.textContent).toMatch(/finished, \d+ days ago/);
  expect(within(group).queryByRole("button", { name: /^Start / })).toBeNull();
  fireEvent.click(within(group).getByText("npm test").closest("button")!);
  const pane = screen.getByRole("region", { name: "Details for npm test" });
  expect(within(pane).getByRole("tab", { name: "Logs" }).getAttribute("aria-selected")).toBe("true");
  expect(within(pane).queryByRole("button", { name: "Start" })).toBeNull();
  // A container that is kept can be started.
  expect(screen.getByRole("button", { name: "Start redis" })).toBeTruthy();

  // Removed by the person: the pane closes, and nobody is told that it is gone.
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 8, items: CROWD_ROWS.slice(5).filter((r) => !/^r\d/.test(r.id)), next_cursor: null });
  fireEvent.click(within(group).getByRole("button", { name: "Remove the finished commands of Newer work" }));
  await waitFor(() => expect(api.sandbox_action.mock.calls).toEqual([["r5", "delete", 7], ["r6", "delete", 7]]));
  await waitFor(() => expect(screen.queryByRole("region", { name: "Details for npm test" })).toBeNull());
  expect(screen.queryByRole("region", { name: "Missing item" })).toBeNull();
});

it("a stack of one service is one line; its service shows when it is opened or picked", async () => {
  const one = engineRow("d1", "ducky-1a2b3c4d-omarchy-desktop-1", "c1", "running", { project: "ducky-1a2b3c4d-omarchy", service: "desktop", image: "omarchy:full", ports: [6080] });
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], one], next_cursor: null });
  const first = render(<SandboxView widthPx={1200} />);
  const list = await screen.findByRole("list", { name: "In Chat padding and bullets" });
  expect(within(list).getAllByRole("listitem")).toHaveLength(1);
  expect(screen.getByRole("button", { name: "Open omarchy" }).textContent).toBe(":6080");
  fireEvent.click(screen.getByRole("button", { name: "Show services of omarchy" }));
  expect(within(list).getAllByRole("listitem")).toHaveLength(2);
  first.unmount();
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "d1" }} />);
  expect(await screen.findByRole("region", { name: "Details for desktop" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Open desktop" })).toBeTruthy();
});

it("the picture of how it works stays closed once it is closed, and its button brings it back", async () => {
  window.localStorage.clear();
  const first = render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  expect(screen.getByRole("region", { name: "How sandboxes work" }).textContent).toContain("2 so far");
  fireEvent.click(screen.getByRole("button", { name: "Close how sandboxes work" }));
  first.unmount();
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  expect(screen.queryByRole("region", { name: "How sandboxes work" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "How sandboxes work" }));
  expect(screen.getByRole("region", { name: "How sandboxes work" })).toBeTruthy();
});

it("renders rows from the backend's own overview shape, also an older one without supports", async () => {
  // What `overview.rs` answered before it carried the contract's fields: the tab crashed on
  // "reading 'includes'" once it had a row.
  const older = { ok: true, engine: "ready", counts: { image: 2 }, apps: { total: 0, running: 0, saved: 0 }, stale: false, last_seen_ms: 1, live: true };
  api.sandbox_overview.mockResolvedValue(older as never);
  render(<SandboxView />);
  expect(await screen.findByText("ducky-ui-dev")).toBeTruthy();
  expect(screen.queryByText(/App hit an error/)).toBeNull();
  cleanup();
  // Today's answer: the contract's fields beside the counts.
  api.sandbox_overview.mockResolvedValue({
    ...older, os: "windows", wall: "native", engine_version: "", rows: 2,
    budgets: [{ kind: "containers", auto: true, memory_mb: 4096, cpus: 4 }],
    supports: ["start", "stop", "restart", "delete", "preview", "terminal", "inspect", "backup", "restore", "transfer"],
    permissions: ["view", "act", "settings", "terminal", "transfer", "backup", "restore", "recover"],
  } as never);
  render(<SandboxView />);
  expect(await screen.findByRole("button", { name: "Stop ducky-ui-dev" })).toBeTruthy();
});

it("renders a service row (sandbox_rows' kind for a created container) and an unknown kind without crashing", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [
    fixtureRow({ id: "svc-web", kind: "service", name: "ducky-c1-web", conv_id: "c1", image: "nginx", ports: [8080] }),
    fixtureRow({ id: "odd-1", kind: "widget" as never, name: "from-a-newer-backend", conv_id: "c1", ports: [] }),
  ] });
  render(<SandboxView />);
  expect(await screen.findByText("ducky-c1-web")).toBeTruthy();
  expect(screen.getByText("from-a-newer-backend")).toBeTruthy();
  expect(screen.getByTitle("service")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Logs for ducky-c1-web" })).toBeTruthy();
  expect(screen.queryByText(/App hit an error/)).toBeNull();
});

it("a service row's Logs tab shows its log, never 'A service has no logs'", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [
    fixtureRow({ id: "svc-web", kind: "service", name: "ducky-c1-uiweb-1", conv_id: "c1", image: "nginx", ports: [8080] }),
  ] });
  api.sandbox_logs.mockResolvedValue({ ok: true, generation: 7, items: [{ at: 5, stream: "stderr", text: "[notice] 1#1: signal 29 (SIGIO) received" }], next_cursor: null });
  render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: "svc-web", pane: "logs" }} />);
  expect(await screen.findByText(/signal 29 \(SIGIO\) received/)).toBeTruthy();
  expect(api.sandbox_logs).toHaveBeenCalledWith("svc-web", "", 500);
  expect(screen.queryByText(/has no logs/)).toBeNull();
});

it("a row says it is stopping until its Stop ends, also while another row's action ends", async () => {
  let ended: (v: Reply) => void = () => {};
  api.sandbox_action.mockImplementationOnce((() => new Promise((r) => (ended = r))) as never);
  render(<SandboxView />);
  fireEvent.click(await screen.findByRole("button", { name: "Stop shop" }));
  expect(screen.getByText("stopping…")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Stop ducky-ui-dev" }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop ducky-ui-dev" })).toHaveProperty("disabled", false));
  expect(screen.getByRole("button", { name: "Stop shop" })).toHaveProperty("disabled", true);
  await act(async () => ended({ ok: true }));
  await waitFor(() => expect(screen.queryByText(/stopping…/)).toBeNull());
});

it("stops an app and a stack with their own methods", async () => {
  render(<SandboxView />);
  fireEvent.click(await screen.findByRole("button", { name: "Stop ducky-ui-dev" }));
  expect(api.sandbox_stop_program).toHaveBeenCalledWith("c1", 42);
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop shop" })).toHaveProperty("disabled", false));
  fireEvent.click(screen.getByRole("button", { name: "Stop shop" }));
  expect(api.sandbox_action).toHaveBeenCalledWith("stack-1", "stop", 7);

  // A stack shows its services until it is folded.
  const services = () => screen.queryByRole("list", { name: "Services of shop" });
  expect(services()?.textContent).toContain("shop-db");
  fireEvent.click(screen.getByRole("button", { name: "Hide services of shop" }));
  expect(services()).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Show services of shop" }));
  expect(services()?.textContent).toContain("shop-db");
});

it("filters and searches", async () => {
  render(<SandboxView />);
  await screen.findByText("ducky-ui-dev");
  expect(screen.getByRole("button", { name: "Running 2" })).toBeTruthy();
  // The stack stays for its one stopped service.
  fireEvent.click(screen.getByRole("button", { name: "Stopped 0" }));
  expect(screen.getByText("shop-db")).toBeTruthy();
  expect(screen.queryByText("ducky-ui-dev")).toBeNull();
  expect(screen.queryByRole("region", { name: "Empty chat" })).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "All 2" }));
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "ducky" } });
  expect(screen.getByText("ducky-ui-dev")).toBeTruthy();
  expect(screen.queryByText("shop-db")).toBeNull();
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

const clearBoth = async () => {
  render(<SandboxView />);
  fireEvent.click(await screen.findByLabelText("Select Chat padding and bullets"));
  fireEvent.click(screen.getByLabelText("Select Empty chat"));
  // The list asked after the clear never answers: what changes on screen comes from the clear itself.
  api.sandbox_rows.mockReturnValue(new Promise(() => {}));
  fireEvent.click(screen.getByRole("button", { name: /Clear 2/ }));
};
const C1_ROWS = ROWS.filter((r) => r.conv_id === "c1").map((r) => r.id);

it("cleared_rows_go_at_once", async () => {
  api.sandbox_delete.mockImplementation((async (conv: string) => ({ ok: true, gone: conv === "c1" ? C1_ROWS : ["sb-2"] })) as never);
  await clearBoth();
  await waitFor(() => expect(screen.queryByRole("region", { name: "Chat padding and bullets" })).toBeNull());
  expect(screen.queryByRole("region", { name: "Empty chat" })).toBeNull();
  // Listed once at the start and once right after the clear.
  await waitFor(() => expect(api.sandbox_rows).toHaveBeenCalledTimes(2));
  expect(screen.queryByRole("toolbar", { name: "Selected sandboxes" })).toBeNull();
  api.sandbox_delete.mockImplementation(async () => ({ ok: true }));
});

it("a_failed_clear_keeps_its_rows", async () => {
  api.sandbox_delete.mockImplementation((async (conv: string) =>
    conv === "c1" ? { ok: true, gone: C1_ROWS } : { ok: false, code: "busy", error: "A command is still running." }) as never);
  await clearBoth();
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toContain("Clear failed (1 of 2): Empty chat: A command is still running.");
  expect(screen.queryByRole("region", { name: "Chat padding and bullets" })).toBeNull();
  expect(screen.getByRole("region", { name: "Empty chat" })).toBeTruthy();
  // It stays ticked, and Retry asks for it alone.
  expect((screen.getByLabelText("Select Empty chat") as HTMLInputElement).checked).toBe(true);
  api.sandbox_delete.mockClear();
  fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(api.sandbox_delete.mock.calls).toEqual([["c2"]]));
  api.sandbox_delete.mockImplementation(async () => ({ ok: true }));
});

it("a project or network row goes with its last container, and stays while one is left", () => {
  const rows = fromWire(SHOP);
  const some = withoutRows(rows, ["ctr-web", "ctr-db"]);
  expect(some.some((r) => r.id === "stack:c1/shop")).toBe(true);
  const all = withoutRows(rows, ["ctr-web", "ctr-api", "ctr-db"]);
  expect(all.some((r) => r.id === "stack:c1/shop" || r.id === "shop_default")).toBe(false);
  // The shared network still has the other chat's container.
  expect((all.find((r) => r.id === "ducky-net-team") as { members?: { id: string }[] } | undefined)?.members?.map((m) => m.id)).toEqual(["ctr-other"]);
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
  expect(within(screen.getByRole("list", { name: "Services of shop" })).getByText("shop-db").closest("li")?.getAttribute("aria-current")).toBe("true");

  // Arrow keys move between the pane's tabs.
  fireEvent.keyDown(within(pane).getByRole("tab", { name: "Details" }), { key: "ArrowLeft" });
  expect(within(pane).getByRole("tab", { name: "Stats" }).getAttribute("aria-selected")).toBe("true");
});

it("a target with pane logs opens its row on the Logs tab (Apps › Logs of …)", async () => {
  render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: "svc-1", pane: "logs" }} />);
  const pane = await screen.findByRole("region", { name: "Details for shop-db" });
  expect(within(pane).getByRole("tab", { name: "Logs" }).getAttribute("aria-selected")).toBe("true");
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

// ── S8.49: keyboard, small screens, many rows ──

const flush = () => act(() => vi.advanceTimersByTimeAsync(0));

it("keyboard only: finds a stopped service, opens its logs and returns to the same row", async () => {
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("button", { name: "Stopped 0" }));
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "shop-db" } });
  // The stack opens by itself to show the matching service.
  expect(screen.getByRole("button", { name: "Hide services of shop" }).getAttribute("aria-expanded")).toBe("true");
  const logs = screen.getByRole("button", { name: "Logs for shop-db" });
  logs.focus();
  fireEvent.click(logs);
  const pane = screen.getByRole("region", { name: "Details for shop-db" });
  expect(within(pane).getByRole("tab", { name: "Logs" }).getAttribute("aria-selected")).toBe("true");
  fireEvent.keyDown(within(pane).getByRole("tab", { name: "Logs" }), { key: "Escape" });
  expect(screen.queryByRole("region", { name: "Details for shop-db" })).toBeNull();
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Logs for shop-db" }));
});

it("arrow keys move between rows and focus stays on the same row after a refresh", async () => {
  vi.useFakeTimers();
  render(<SandboxView widthPx={1200} />);
  await flush();
  const rowButton = (name: string) => screen.getByText(name).closest("button") as HTMLElement;
  // The stack leads, then its service, then the app.
  rowButton("shop").focus();
  fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
  expect(document.activeElement).toBe(rowButton("shop-db"));
  fireEvent.keyDown(document.activeElement!, { key: "End" });
  expect(document.activeElement).toBe(rowButton("ducky-ui-dev"));
  rowButton("shop").focus();
  // The next poll lists the rows in another order: focus stays on 'shop'.
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 8, items: [...ROWS].reverse(), next_cursor: null });
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(api.sandbox_rows).toHaveBeenCalledTimes(2);
  expect(document.activeElement).toBe(rowButton("shop"));
});

it("announces a repeated error once", async () => {
  vi.useFakeTimers();
  api.sandbox_rows.mockResolvedValue({ ok: false, code: "disconnected", error: "Ducky-Backend is not answering." });
  render(<SandboxView />);
  await flush();
  const first = screen.getByRole("alert");
  await act(() => vi.advanceTimersByTimeAsync(10000));
  expect(screen.getAllByRole("alert")).toHaveLength(1);
  expect(screen.getByRole("alert")).toBe(first);
  expect(first.textContent).toContain("Ducky-Backend is not answering.");
});

it("lays out split at 900 px and wide, stacked below, single with Back at 360 px", async () => {
  const { container, rerender } = render(<SandboxView widthPx={1600} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  await screen.findByRole("region", { name: "Details for ducky-ui-dev" });
  const root = container.firstElementChild as HTMLElement;
  expect(root.dataset.layout).toBe("split");
  expect(screen.getByRole("region", { name: "Chat padding and bullets" })).toBeTruthy();
  rerender(<SandboxView widthPx={900} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  expect(root.dataset.layout).toBe("split");
  rerender(<SandboxView widthPx={700} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  expect(root.dataset.layout).toBe("stacked");
  expect(screen.getByRole("region", { name: "Chat padding and bullets" })).toBeTruthy();

  // 360 px: the pane alone, with Back; Back brings the list and focus on the row.
  rerender(<SandboxView widthPx={360} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  expect(root.dataset.layout).toBe("single");
  expect(screen.queryByRole("region", { name: "Chat padding and bullets" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Back to the list" }));
  expect(screen.getByRole("region", { name: "Chat padding and bullets" })).toBeTruthy();
  expect(document.activeElement).toBe(screen.getByText("ducky-ui-dev").closest("button"));
});

it("at 200% zoom keeps primary actions and the confirm scope, with secondary ones in a menu", async () => {
  // A 900 px window at 200% zoom is 450 CSS px.
  render(<SandboxView widthPx={450} />);
  await screen.findByText("ducky-ui-dev");
  expect(screen.getByRole("button", { name: "Stop ducky-ui-dev" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Logs for ducky-ui-dev" })).toBeNull();
  const more = screen.getByRole("button", { name: "More actions for ducky-ui-dev" });
  fireEvent.click(more);
  const menu = screen.getByRole("menu", { name: "Actions for ducky-ui-dev" });
  expect(document.activeElement).toBe(within(menu).getAllByRole("menuitem")[0]);
  fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
  expect(document.activeElement).toBe(within(menu).getByRole("menuitem", { name: "Logs for ducky-ui-dev" }));
  fireEvent.keyDown(document.activeElement!, { key: "Escape" });
  expect(screen.queryByRole("menu")).toBeNull();
  expect(document.activeElement).toBe(more);

  fireEvent.click(screen.getByLabelText("Select Chat padding and bullets"));
  fireEvent.click(screen.getByLabelText("Select Empty chat"));
  fireEvent.click(screen.getByRole("button", { name: /Clear 2/ }));
  const asked = (confirm.mock.calls[0] as unknown as [{ message: string }])[0];
  expect(asked.message).toContain("Clears Chat padding and bullets, Empty chat.");
});

it("pages 500 rows and still finds the last one by search", async () => {
  const many = Array.from({ length: 500 }, (_, i) =>
    fixtureRow({ id: `c-${i}`, kind: "container", name: `worker-${i}`, conv_id: "c9", ports: [] }));
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [
    fixtureRow({ id: "sb-9", kind: "sandbox", name: "Load test", conv_id: "c9" }), ...many,
  ], next_cursor: null });
  render(<SandboxView />);
  const list = await screen.findByRole("list", { name: "In Load test" });
  expect(within(list).getAllByRole("listitem")).toHaveLength(SANDBOX_ROWS_PAGE);
  fireEvent.click(screen.getByRole("button", { name: "Show 100 more of 400 in Load test" }));
  expect(within(list).getAllByRole("listitem")).toHaveLength(2 * SANDBOX_ROWS_PAGE);
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "worker-499" } });
  expect(screen.getByText("worker-499")).toBeTruthy();
});

it("an update while a dialog is open never changes what it clears", async () => {
  let answer: (ok: boolean) => void = () => {};
  confirm.mockImplementationOnce(() => new Promise<boolean>((r) => (answer = r)));
  vi.useFakeTimers();
  render(<SandboxView />);
  await flush();
  fireEvent.click(screen.getByLabelText("Select Chat padding and bullets"));
  fireEvent.click(screen.getByRole("button", { name: /Clear 1/ }));
  // A new sandbox shows up while the dialog is open.
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 8, items: [
    ...ROWS, fixtureRow({ id: "sb-3", kind: "sandbox", name: "New chat", conv_id: "c3" }),
  ], next_cursor: null });
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(screen.getByRole("region", { name: "New chat" })).toBeTruthy();
  await act(async () => answer(true));
  await flush();
  expect(api.sandbox_delete).toHaveBeenCalledTimes(1);
  expect(api.sandbox_delete).toHaveBeenCalledWith("c1");
});

it("shows a missing item instead of selecting another row, and remembers the selection on reopen", async () => {
  const { unmount } = render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: "gone-1" }} />);
  const missing = await screen.findByRole("region", { name: "Missing item" });
  expect(missing.textContent).toContain("gone-1 is no longer listed");
  // One line: the list keeps the room a pane would take.
  expect(document.querySelector(".sandbox-tab__pane, .has-pane")).toBeNull();
  expect(within(missing).queryAllByRole("button", { name: /Remove|Stop|Clear/ })).toHaveLength(0);
  unmount();

  const first = render(<SandboxView />);
  fireEvent.click((await screen.findByText("ducky-ui-dev")).closest("button")!);
  expect(screen.getByRole("region", { name: "Details for ducky-ui-dev" })).toBeTruthy();
  first.unmount();
  render(<SandboxView />);
  expect(await screen.findByRole("region", { name: "Details for ducky-ui-dev" })).toBeTruthy();
});

it("aborts an obsolete detail request when the target changes", async () => {
  const signals: AbortSignal[] = [];
  const detail = vi.fn((_t: unknown, _tab: unknown, signal: AbortSignal) => {
    signals.push(signal);
    return null;
  });
  render(<SandboxView detail={detail} />);
  fireEvent.click((await screen.findByText("ducky-ui-dev")).closest("button")!);
  const firstSignal = signals[signals.length - 1];
  expect(firstSignal.aborted).toBe(false);
  fireEvent.click(screen.getByText("shop").closest("button")!);
  expect(firstSignal.aborted).toBe(true);
  expect(signals[signals.length - 1].aborted).toBe(false);
});

it("a plain button is as wide as its words, also in a column that stretches its parts", () => {
  const rule = /:where\(\.sandbox-tab\) button:where\(:not\(\[class\]\), \[class=""\]\),[^{]*\{([^}]*)\}/.exec(sandboxCss)?.[1] ?? "";
  expect(rule).toContain("width: fit-content");
});

it.each([
  [null, "Not set up yet", "not set up"],
  [{ state: "stopped" }, "Stopped, starts by itself", "stopped"],
  [{ state: "starting" }, "Starting", "starting"],
  [{ state: "setting_up", setup_step: "preparing" }, "Setting up", "setting up: preparing"],
  [{ state: "unavailable", reason: "WSL is off." }, "Can't run", "can't run: WSL is off."],
  [{ state: "running" }, "Engine ready", "running · 1 container"],
] as const)("the Projects page and the engine bar say the same about the machine: %o", async (vm, label, bar) => {
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, os: "windows", vm: vm?.state === "running" ? { ...vm, running: ["web"] } : vm } as never);
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("tab", { name: "Projects" }));
  await waitFor(() => expect(screen.getByTestId("engine-status").textContent).toBe(label), { timeout: 4000 });
  expect((await screen.findByTestId("vm-state", {}, { timeout: 4000 })).textContent).toBe(bar);
});

it("the machine's state is unknown until the overview answers", () => {
  expect(projectEngine(null)).toBeUndefined();
});

it("uses theme variables only, with visible focus, so dark and light themes both hold", () => {
  expect(sandboxCss).not.toMatch(/#[0-9a-fA-F]{3,8}\b|rgba?\(|hsla?\(/);
  expect(sandboxCss).toContain(":focus-visible");
});

// ── view-link: pages, adapters and the transport ──

const PAGE_TITLES = ["Run image", "Images", "Projects", "Networks", "Clusters", "Use and limits", "Builds", "Volumes", "Storage", "Models",
  "Templates", "Usage", "All logs", "Developer tools", "Settings"];

it("the logs adapter maps next to cursor", async () => {
  api.sandbox_logs.mockResolvedValueOnce({ ok: true, generation: 7, items: [{ at: 5, stream: "stdout", text: "a" }], next_cursor: "c2" });
  expect(await panelFetchLogs({ rowId: "row-web", offset: -1 })).toEqual({ ok: true, lines: [{ at: 5, stream: "stdout", text: "a" }], next: "c2" });
  expect(api.sandbox_logs).toHaveBeenLastCalledWith("row-web", "", 500);

  api.sandbox_logs.mockResolvedValueOnce({ ok: true, generation: 7, items: [{ at: 5, stream: "stdout", text: "a" }, { at: 6, stream: "stdout", text: "b" }], next_cursor: null });
  const later = await panelFetchLogs({ rowId: "row-web", next: "c2", since: 5 });
  expect(api.sandbox_logs).toHaveBeenLastCalledWith("row-web", "c2", 500);
  expect(later).toEqual({ ok: true, lines: [{ at: 6, stream: "stdout", text: "b" }], next: null });

  api.sandbox_logs.mockResolvedValueOnce({ ok: false, code: "not_found", error: "No such row." });
  expect(await panelFetchLogs({ rowId: "gone" })).toEqual({ ok: false, error: "No such row." });
});

it("enters each page from a stopped project without a page failing", async () => {
  api.sandbox_overview.mockResolvedValue(SANDBOX_FIXTURES.stopped.overview);
  api.sandbox_rows.mockResolvedValue(SANDBOX_FIXTURES.stopped.rows);
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("web");
  const strip = screen.getByRole("tablist", { name: "Sandbox pages" });
  for (const title of PAGE_TITLES) {
    fireEvent.click(within(strip).getByRole("tab", { name: title }));
    const panel = screen.getByRole("tabpanel", { name: title });
    await waitFor(() => expect(panel.textContent).not.toMatch(new RegExp(`^Loading ${title}`)), { timeout: 4000 });
    await act(async () => {});
    expect(panel.textContent).not.toMatch(/stopped: |didn't load/);
  }
  fireEvent.click(within(strip).getByRole("tab", { name: "Sandboxes" }));
  expect(screen.getByText("web")).toBeTruthy();
}, 60000);

it("at 200% zoom and narrow the page strip stays and arrows move between pages", async () => {
  const { container } = render(<SandboxView widthPx={450} />);
  await screen.findByText("ducky-ui-dev");
  expect((container.firstElementChild as HTMLElement).dataset.layout).toBe("single");
  const first = screen.getByRole("tab", { name: "Sandboxes" });
  first.focus();
  fireEvent.keyDown(first, { key: "ArrowRight" });
  const images = screen.getByRole("tab", { name: "Images" });
  expect(document.activeElement).toBe(images);
  // The next page is under More, which opens for it and closes again on the way back.
  const more = screen.getByRole("button", { name: "More pages" });
  expect(more.getAttribute("aria-expanded")).toBe("false");
  fireEvent.keyDown(images, { key: "ArrowRight" });
  const runImage = screen.getByRole("tab", { name: "Run image" });
  expect(screen.getByRole("button", { name: "Run image, more pages" }).getAttribute("aria-expanded")).toBe("true");
  expect(document.activeElement).toBe(runImage);
  expect(runImage.getAttribute("aria-selected")).toBe("true");
  fireEvent.keyDown(runImage, { key: "End" });
  const last = screen.getByRole("tab", { name: PAGE_TITLES[PAGE_TITLES.length - 1] });
  expect(last.getAttribute("aria-selected")).toBe("true");
  fireEvent.keyDown(last, { key: "Home" });
  expect(screen.getByText("ducky-ui-dev")).toBeTruthy();
});

it("names chats and users of an image, and offers no Start on an engine that runs", async () => {
  const rows = fromWire([
    fixtureRow({ id: "sb-1", kind: "sandbox", name: "Shop checkout flow", conv_id: "c1", image: undefined }),
    fixtureRow({ id: "img", kind: "image", name: "shop-api:dev", conv_id: "c1" }),
    { ...fixtureRow({ id: "s1", kind: "service", name: "shop-api-1", conv_id: "c1" }), detail: JSON.stringify({ project: "shop", service: "api", image: "shop-api:dev" }) } as SandboxRow,
  ]);
  expect(rowsForPage("images", rows)[0]).toMatchObject({ chat_title: "Shop checkout flow", in_use_by: ["shop › api"] });
  // The backend's word for a running engine is "ready".
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, engine: "ready" } as never);
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [fixtureRow({ id: "img", kind: "image", name: "shop-api:dev", conv_id: "c1", stale: true, state: "stopped" })] });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("tab", { name: "Images" }));
  expect(await screen.findByText("shop-api:dev")).toBeTruthy();
  expect(within(screen.getByRole("tabpanel", { name: "Images" })).queryByRole("button", { name: "Start" })).toBeNull();
  // The header's search narrows the images too.
  fireEvent.change(screen.getByLabelText("Search sandboxes"), { target: { value: "postgres" } });
  expect(screen.queryByText("shop-api:dev")).toBeNull();
});

it("a VM still being set up is told by the engine bar as a note, a real refusal as an error", async () => {
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, vm: { state: "stopped" } } as never);
  api.sandbox_vm_start
    .mockResolvedValueOnce({ ok: false, code: "setting_up", error: "Setting up the sandbox VM. Try again shortly." } as never)
    .mockResolvedValueOnce({ ok: false, code: "unsupported", error: "This PC needs WSL." } as never);
  render(<SandboxView widthPx={1200} />);
  const bar = await screen.findByRole("region", { name: "Sandbox engine" });
  fireEvent.click(within(bar).getByRole("button", { name: "Start" }));
  expect((await within(bar).findByText("Setting up the sandbox VM. Try again shortly.")).getAttribute("role")).toBe("status");
  expect(within(bar).queryByRole("alert")).toBeNull();
  fireEvent.click(await within(bar).findByRole("button", { name: "Start" }));
  expect((await within(bar).findByRole("alert")).textContent).toBe("This PC needs WSL.");
});

it("the engine bar starts and stops the VM and opens the budgets with the saved idle minutes", async () => {
  const vm = { state: "stopped" };
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, vm } as never);
  render(<SandboxView widthPx={1200} />);
  const bar = await screen.findByRole("region", { name: "Sandbox engine" });
  fireEvent.click(within(bar).getByRole("button", { name: "Start" }));
  await waitFor(() => expect(api.sandbox_vm_start).toHaveBeenCalledTimes(1));
  fireEvent.click(within(bar).getByRole("button", { name: "Limits…" }));
  const dialog = await screen.findByRole("dialog", { name: "Sandbox limits" });
  // It read 0 before: saving a budget then turned the idle stop off.
  expect((within(dialog).getByLabelText("Idle minutes") as HTMLInputElement).value).toBe("20");
});

it("keeps the newly chosen target when an action on another row ends", async () => {
  let done: (v: Reply) => void = () => {};
  api.sandbox_stop_program.mockImplementationOnce(() => new Promise((r) => (done = r)));
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Stop ducky-ui-dev" }));
  fireEvent.click(screen.getByText("shop").closest("button")!);
  expect(screen.getByRole("region", { name: "Details for shop" })).toBeTruthy();
  await act(async () => done({ ok: true }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop ducky-ui-dev" })).toHaveProperty("disabled", false));
  expect(screen.getByRole("region", { name: "Details for shop" })).toBeTruthy();
});

it("stale data: a stale reply shows with Retry, and a newer generation makes the open page list again", async () => {
  api.sandbox_rows.mockResolvedValueOnce(SANDBOX_FIXTURES.stale.rows);
  vi.useFakeTimers();
  render(<SandboxView widthPx={1200} />);
  await flush();
  expect(screen.getByRole("alert").textContent).toContain("Rows changed; refetch.");
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  await flush();
  expect(screen.queryByRole("alert")).toBeNull();

  fireEvent.click(screen.getByRole("tab", { name: "Images" }));
  await act(() => vi.advanceTimersByTimeAsync(50));
  const before = api.sandbox_rows.mock.calls.length;
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 9, items: ROWS, next_cursor: null });
  await act(() => vi.advanceTimersByTimeAsync(5000));
  // The shell's poll, then the Images page listing again for generation 9.
  expect(api.sandbox_rows.mock.calls.length).toBe(before + 2);
});

it("the transport maps page rows and commands to the backend", async () => {
  const open = vi.fn();
  const transport = panelTransport({
    generation: () => 7, overview: () => null, rows: () => ROWS, open, openByName: vi.fn(), goTo: vi.fn(), reload: vi.fn(), chatId: () => "", project: () => "",
  });
  // As `sandbox_rows` sends an image (`overview::parse_images`): size and build time in `detail`, no meter.
  const wireImage = { ...fixtureRow({ id: "img-1", kind: "image", name: "node:22" }), meter: undefined, detail: JSON.stringify({ size_mb: 180, created: 1_700_000_000, conv_id: "", own: false, names: ["node:22"] }) } as SandboxRow;
  const images = rowsForPage("images", [wireImage, { ...wireImage, id: "img-2", detail: JSON.stringify({ size_mb: 0, created: 0 }) } as SandboxRow]);
  expect(images).toEqual([
    expect.objectContaining({ id: "img-1", name: "node:22", size_mb: 180, created: 1_700_000_000 }),
    expect.objectContaining({ id: "img-2", size_mb: null, created: 0 }), // not measured: "—", never "0 MB"
  ]);
  const projects = rowsForPage("stacks", ROWS) as Array<{ id: string; services?: { id: string }[] }>;
  expect(projects.find((p) => p.id === "stack-1")?.services?.map((s) => s.id)).toEqual(["svc-1"]);

  const signal = new AbortController().signal;
  await transport.run("images", "image_remove", ["img-1"], signal);
  expect(api.sandbox_image_remove).toHaveBeenCalledWith("img-1");
  await transport.run("stacks", "stop", ["stack-1"], signal);
  expect(api.sandbox_action).toHaveBeenCalledWith("stack-1", "stop", 7);
  await transport.run("stacks", "logs", ["stack-1"], signal);
  expect(open).toHaveBeenCalledWith("stack-1", "logs");
  // A command this Ducky doesn't serve yet is refused with a fix, never sent elsewhere.
  await expect(transport.run("stacks", "delete-volumes", ["stack-1"], signal)).rejects.toThrow(/can't do "delete volumes" yet/);
});

it("a build carries the chat whose folder it reads; without one nothing is sent", async () => {
  const start = vi.fn(async (): Promise<Reply> => ({ ok: true, build: {} }));
  serve({ sandbox_build_start: start });
  const request = { context: ".", dockerfile: "Dockerfile", tag: "app:dev", cache: "normal" as const };
  await makeBuildsApi(() => "c1").start(request, new AbortController().signal);
  expect(start.mock.calls).toEqual([[request, "c1"]]);
  expect(await makeBuildsApi(() => "").start(request, new AbortController().signal)).toMatchObject({ ok: false, error: NO_CHAT_FOR_BUILD });
  expect(start).toHaveBeenCalledTimes(1);
});

it("a log's From and Until go to the backend; a plain look sends neither", async () => {
  api.sandbox_logs.mockClear();
  await panelFetchLogs({ rowId: "svc-web", offset: -1 });
  await panelFetchLogs({ rowId: "svc-web", next: "c2", from: "42m" });
  await panelFetchLogs({ rowId: "svc-web", until: "2026-12-24T11:02:00.000Z" });
  expect(api.sandbox_logs.mock.calls).toEqual([
    ["svc-web", "", 500], ["svc-web", "c2", 500, "42m", ""], ["svc-web", "", 500, "", "2026-12-24T11:02:00.000Z"],
  ]);
});

it("the GPU card is handed its project's name, and a drop over a container's files is held", async () => {
  expect(makeGpuApi("c1", "Demo").project).toBe("Demo");
  const target = vi.fn(async () => undefined);
  serve({ set_import_drop_target: target });
  const write = makeInspectApi("c1").write!;
  write.holdDrop!(true);
  write.holdDrop!(false);
  expect(target.mock.calls).toEqual([[":chat-attach:"], [""]]);
});

it("project rows carry the engine's own words: paused, exit code, age, networks and volumes", () => {
  const wire = (id: string, service: string, state: string, detail: Record<string, unknown>) =>
    ({ id, kind: "service", name: `shop-${service}-1`, conv_id: "c1", state, stale: false, detail: JSON.stringify({ project: "shop", service, ...detail }) }) as unknown as SandboxRow;
  const both = [
    wire("w", "web", "paused", { created: 1_700_000_300, networks: ["shop_default"], volumes: ["shop_cache"] }),
    wire("d", "db", "paused", { created: 1_700_000_100, networks: ["shop_default"], volumes: ["shop_db"] }),
  ];
  const [paused] = rowsForPage("stacks", fromWire(both)) as ProjectRow[];
  expect(paused).toMatchObject({ engineState: "paused", createdAt: 1_700_000_100_000, networks: ["shop_default"], volumes: ["shop_cache", "shop_db"] });
  // One of them ended: the project is not paused, and the exit code stands on that one.
  const [mixed] = rowsForPage("stacks", fromWire([both[0], wire("d", "db", "exited", { exit_code: 1 })])) as ProjectRow[];
  expect(mixed.engineState).toBeUndefined();
  expect(mixed.exitCode).toBeUndefined();
  expect(mixed.services?.map((s) => s.exitCode)).toEqual([undefined, 1]);
});

it("an image row carries its names, platform and layers; a half-known layer list is left out", () => {
  const image = (detail: Record<string, unknown>) => ({ ...fixtureRow({ id: "i", kind: "image", name: "api:1" }), detail: JSON.stringify(detail) }) as SandboxRow;
  const layers = [{ digest: "sha256:a", size_mb: 80 }];
  expect(rowsForPage("images", [image({ names: ["api:1", "api:dev"], platform: "linux/arm64", layers })])[0]).toMatchObject({ names: ["api:1", "api:dev"], platform: "linux/arm64", layers });
  expect((rowsForPage("images", [image({ layers: [...layers, { digest: "sha256:b" }] })])[0] as { layers?: unknown }).layers).toBeUndefined();
});

it("Run on an image opens Run image with it filled in", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [...ROWS, fixtureRow({ id: "img-1", kind: "image", name: "node:22", conv_id: "c1" })] });
  const detail = { id: "sha256:1", name: "node:22", tags: ["node:22"], digest: "", size: 1, platform: "linux/amd64", foreign: false, created: 0, command: [], entrypoint: [], ports: [], env: [], labels: [], user: "", folder: "", layers: [], used_by: [], own: false };
  serve({ sandbox_image_detail: vi.fn(async () => ({ ok: true, image: detail })) });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Images" }));
  fireEvent.click(await screen.findByRole("button", { name: "node:22" }, { timeout: 4000 }));
  fireEvent.click(await screen.findByRole("button", { name: /^Run/ }, { timeout: 4000 }));
  expect(await screen.findByDisplayValue("node:22", {}, { timeout: 4000 })).toBeTruthy();
  expect(screen.getByRole("tabpanel", { name: "Run image" })).toBeTruthy();
});

// ── Hand-off: the chat with Run image's create, the project with Compare ──

const SPEC = { project: "Demo", image: "nginx:1.27", name: "api", command: null, args: null, ports: [], volumes: [] } as unknown as ContainerSpec;

it("a create carries the chat and maps the answer to a row", async () => {
  const reload = vi.fn();
  const runImage = makeRunImageApi({ chatId: () => "c1", generation: () => 7, reload });
  api.sandbox_container_create.mockResolvedValueOnce({ ok: true, name: "api", state: "running" });
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 8, items: [
    ...ROWS,
    fixtureRow({ id: "api-other", kind: "container", name: "api", conv_id: "c2" }),
    fixtureRow({ id: "api-1", kind: "container", name: "api", conv_id: "c1" }),
  ], next_cursor: null });
  const reply = await runImage.sandbox_container_create(SPEC, 7);
  expect(api.sandbox_container_create).toHaveBeenCalledWith({ ...SPEC, chat_id: "c1" }, 7);
  expect(reply).toEqual(expect.objectContaining({ ok: true, row_id: "api-1", generation: 7 }));
  // Listed again so the new row shows.
  expect(reload).toHaveBeenCalled();

  // A refusal passes through unchanged.
  const refusal = { ok: false, code: "busy", error: "The name api is taken.", conflict: { field: "name", suggestion: "api-2" } };
  api.sandbox_container_create.mockResolvedValueOnce(refusal);
  expect(await runImage.sandbox_container_create(SPEC, 7)).toEqual(refusal);
});

it("a create with no chat never reaches the backend", async () => {
  const runImage = makeRunImageApi({ chatId: () => "", generation: () => 7, reload: vi.fn() });
  const reply = await runImage.sandbox_container_create(SPEC, 7);
  expect(api.sandbox_container_create).not.toHaveBeenCalled();
  expect(reply).toEqual(expect.objectContaining({ ok: false, error: NO_CHAT_FOR_CREATE }));
});

// ── Hand-off: the chat with the compose preview and apply ──

it("compose preview sends the project's chat", async () => {
  const compose = makeComposeApi(() => "c1");
  const inputs = { files: ["work/compose.yaml"], profiles: [] };
  const preview = await compose.preview(inputs, new AbortController().signal);
  expect(api.sandbox_compose_preview).toHaveBeenCalledWith({ ...inputs, chat_id: "c1" }, "c1");
  expect(preview.token).toBe("tok-1");
});

it("compose apply sends the same chat", async () => {
  const compose = makeComposeApi(() => "c1");
  await compose.preview({ files: ["work/compose.yaml"], profiles: [] }, new AbortController().signal);
  expect(await compose.apply("tok-1", () => undefined)).toEqual({ ok: true });
  expect(api.sandbox_compose_apply).toHaveBeenCalledWith("tok-1", "c1");
});

it("the create dialog reads where it runs from the overview and enables Continue", async () => {
  const ov = SANDBOX_FIXTURES.success.overview as SandboxOverview;
  expect(projectSetup(null)).toBeUndefined();
  expect(projectSetup({ ...ov, os: "windows", vm: { state: "unavailable", reason: "WSL is off.", fix: "Turn on WSL." } })).toEqual({ target: "Ducky's Linux VM", available: false, reason: "WSL is off. Turn on WSL." });
  expect(projectSetup({ ...ov, os: "linux", vm: null, supports: [] })?.available).toBe(false);
  expect(projectSetup({ ...ov, os: "windows", vm: null })).toMatchObject({ available: true, target: expect.stringMatching(/not set up yet/) });

  api.sandbox_overview.mockResolvedValue({ ...ov, os: "windows", vm: { state: "running", running: [] } });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  fireEvent.click(await screen.findByRole("button", { name: "Open Compose project" }, { timeout: 4000 }));
  const dlg = screen.getByRole("dialog", { name: "Open Compose project" });
  expect(within(dlg).getByTestId("setup").textContent).toBe("Runs inDucky's Linux VM · readySetup downloadNothing to downloadAvailableYes");
  expect((within(dlg).getByRole("button", { name: "Continue" }) as HTMLButtonElement).disabled).toBe(false);
});

it("a preview that is still setting up is asked again; an apply follows each service's job", async () => {
  const preview = { ok: true, token: "tok-2", errors: [], services: [{ name: "web", change: "create", dependsOn: [], image: { to: "nginx:1.27" }, mounts: [], retainedData: [], exposure: [] }], conflicts: [], capacity: { memoryMb: 64, cpus: 1, fits: true } };
  api.sandbox_compose_preview
    .mockResolvedValueOnce({ ok: false, code: "setting_up", error: "Ducky is fetching docker-compose into its VM; preview again shortly." })
    .mockResolvedValueOnce(preview);
  api.sandbox_compose_apply.mockResolvedValueOnce({ ok: true, jobs: [{ job: { id: 9, resource: "web", state: "running" } }] });
  api.sandbox_job.mockResolvedValueOnce({ ok: true, job: { state: "running" } }).mockResolvedValueOnce({ ok: true, job: { state: "done" } });
  const compose = makeComposeApi(() => "c1", 0);
  const inputs = { files: ["work/page/compose.yaml"], profiles: [] };
  expect((await compose.preview(inputs, new AbortController().signal)).token).toBe("tok-2");
  expect(api.sandbox_compose_preview).toHaveBeenCalledTimes(2);
  const stages: unknown[] = [];
  expect(await compose.apply("tok-2", (s) => stages.push(s))).toEqual({ ok: true });
  expect(api.sandbox_compose_apply).toHaveBeenCalledWith("tok-2", "c1");
  expect(api.sandbox_job.mock.calls).toEqual([["9"], ["9"]]);
  expect(stages).toEqual([{ service: "web", step: "start", status: "running" }, { service: "web", step: "start", status: "done" }]);

  // A failed job is the apply's failure; a stale preview passes through for the page to preview again.
  api.sandbox_compose_apply.mockResolvedValueOnce({ ok: true, jobs: [{ job: { id: 10, resource: "web", state: "running" } }] });
  api.sandbox_job.mockResolvedValueOnce({ ok: true, job: { state: "failed", error: "port 80 is taken" } });
  expect(await compose.apply("tok-2", () => undefined)).toEqual({ ok: false, failure: { service: "web", message: "port 80 is taken", irreversible: [] } });
  api.sandbox_compose_apply.mockResolvedValueOnce({ ok: false, code: "stale_generation", stale: true, error: "That preview is unknown or expired; nothing was started." });
  expect(await compose.apply("tok-2", () => undefined)).toMatchObject({ ok: false, stale: true });
});

it("the Compose pane takes a typed file, previews it and applies the preview's token for the chat", async () => {
  api.sandbox_compose_preview.mockResolvedValue({ ok: true, token: "tok-3", errors: [], conflicts: [], capacity: { memoryMb: 64, cpus: 1, fits: true },
    services: [{ name: "web", change: "create", dependsOn: [], image: { to: "nginx:1.27" }, mounts: [], retainedData: [], exposure: [] }] });
  api.sandbox_compose_apply.mockResolvedValue({ ok: true, jobs: [] });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  const field = await screen.findByLabelText(/Compose file/, {}, { timeout: 4000 });
  fireEvent.change(field, { target: { value: "work/page/compose.yaml" } });
  fireEvent.click(screen.getByRole("button", { name: "Add file" }));
  expect((screen.getByRole("checkbox", { name: "work/page/compose.yaml" }) as HTMLInputElement).checked).toBe(true);
  fireEvent.click(screen.getByRole("button", { name: "Preview changes" }));
  expect((await screen.findByTestId("preview-web")).dataset.change).toBe("create");
  expect(api.sandbox_compose_preview).toHaveBeenCalledWith({ files: ["work/page/compose.yaml"], profiles: [], chat_id: "c1" }, "c1");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  await waitFor(() => expect(api.sandbox_compose_apply).toHaveBeenCalledWith("tok-3", "c1"));
});

const openCompose = async () => {
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  return screen.findByLabelText(/Compose file/, {}, { timeout: 4000 });
};

it("the Compose pane lists the chat's compose files; a ticked one is previewed; Refresh asks again", async () => {
  api.sandbox_compose_files.mockResolvedValue({ ok: true, files: [{ path: "work/page/compose.yaml" }, { path: "work/shop/docker-compose.yml" }], truncated: false });
  await openCompose();
  const shop = (await screen.findByRole("checkbox", { name: "work/shop/docker-compose.yml" })) as HTMLInputElement;
  expect(screen.getByRole("checkbox", { name: "work/page/compose.yaml" })).toBeTruthy();
  expect(api.sandbox_compose_files.mock.calls).toEqual([["c1"]]);
  expect(screen.queryByText(/The list is cut/)).toBeNull();
  fireEvent.click(shop);
  fireEvent.click(screen.getByRole("button", { name: "Preview changes" }));
  await waitFor(() => expect(api.sandbox_compose_preview).toHaveBeenCalledWith({ files: ["work/shop/docker-compose.yml"], profiles: [], chat_id: "c1" }, "c1"));
  fireEvent.click(screen.getByRole("button", { name: "Refresh files" }));
  await waitFor(() => expect(api.sandbox_compose_files).toHaveBeenCalledTimes(2));
});

it("a cut list says so", async () => {
  api.sandbox_compose_files.mockResolvedValue({ ok: true, files: [{ path: "work/a/compose.yaml" }], truncated: true });
  await openCompose();
  expect(await screen.findByText(/The list is cut/)).toBeTruthy();
  expect(screen.getByRole("checkbox", { name: "work/a/compose.yaml" })).toBeTruthy();
});

it("a failed or unknown file list leaves the typed field working", async () => {
  api.sandbox_compose_files.mockResolvedValue({ ok: false, code: "unsupported", error: "This Ducky can't do \"compose files\" yet." });
  const field = await openCompose();
  await waitFor(() => expect(api.sandbox_compose_files).toHaveBeenCalled());
  expect(screen.queryByRole("alert")).toBeNull();
  fireEvent.change(field, { target: { value: "work/page/compose.yaml" } });
  fireEvent.click(screen.getByRole("button", { name: "Add file" }));
  fireEvent.click(screen.getByRole("button", { name: "Preview changes" }));
  await waitFor(() => expect(api.sandbox_compose_preview).toHaveBeenCalledWith({ files: ["work/page/compose.yaml"], profiles: [], chat_id: "c1" }, "c1"));
});

it("the file list carries the chat last and is never asked without one", async () => {
  api.sandbox_compose_files.mockResolvedValueOnce({ ok: true, files: [{ path: "work/page/compose.yaml" }, { path: "" }], truncated: false });
  expect(await makeComposeApi(() => "c1").files!(new AbortController().signal)).toEqual({ files: ["work/page/compose.yaml"], truncated: false });
  expect(api.sandbox_compose_files).toHaveBeenLastCalledWith("c1");
  await expect(makeComposeApi(() => "").files!(new AbortController().signal)).rejects.toThrow(NO_CHAT_FOR_COMPOSE);
  expect(api.sandbox_compose_files).toHaveBeenCalledTimes(1);
});

it("no chat shows the pick-a-chat state and calls nothing", async () => {
  const compose = makeComposeApi(() => "");
  await expect(compose.preview({ files: ["work/compose.yaml"], profiles: [] }, new AbortController().signal)).rejects.toThrow(NO_CHAT_FOR_COMPOSE);
  await expect(compose.apply("tok-1", () => undefined)).rejects.toThrow(NO_CHAT_FOR_COMPOSE);

  // On the Projects page with no project picked and no chat selected, the page says so instead.
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  expect(await screen.findByText(NO_CHAT_FOR_COMPOSE, {}, { timeout: 4000 })).toBeTruthy();
  expect(api.sandbox_compose_preview).not.toHaveBeenCalled();
  expect(api.sandbox_compose_apply).not.toHaveBeenCalled();
  expect(api.sandbox_compose_services).not.toHaveBeenCalled();
});

// ── OS14: the sandbox OS picker (its own cases are in sandbox/OsPicker.test.tsx) ──

it("the pane shows the OS picker for the row's chat", async () => {
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  expect(await screen.findByLabelText("Operating system")).toBeTruthy();
  expect(api.sandbox_os_get).toHaveBeenCalledWith("c1");
  fireEvent.click(screen.getByRole("radio", { name: "Ubuntu 24.04" }));
  // Positional (os, chat_id): the panel binds them as {os: "ubuntu", chat_id: "c1"}.
  await waitFor(() => expect(api.sandbox_os_set).toHaveBeenCalledWith("ubuntu", "c1"));
});

it("no chat shows no picker", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [
    ...ROWS, fixtureRow({ id: "loose-1", kind: "container", name: "loose", conv_id: undefined }),
  ], next_cursor: null });
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "loose-1" }} />);
  expect(await screen.findByRole("region", { name: "Details for loose" })).toBeTruthy();
  expect(screen.queryByLabelText("Operating system")).toBeNull();
  expect(api.sandbox_os_get).not.toHaveBeenCalled();
});

it("the pane's Own machine switch asks and sets for the row's chat", async () => {
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "app-1" }} />);
  const own = await screen.findByRole("switch", { name: "Own machine" });
  expect(api.sandbox_own_machine).toHaveBeenCalledWith("get", "c1");
  expect((own as HTMLInputElement).checked).toBe(false);
  fireEvent.click(own);
  await waitFor(() => expect(api.sandbox_own_machine).toHaveBeenCalledWith("set", "c1", true));
  await waitFor(() => expect((own as HTMLInputElement).checked).toBe(true));
});

it("a machine a deleted chat left is removed by that chat's id", async () => {
  await makeOwnMachineApi("c1").remove("gone-1");
  expect(api.sandbox_own_machine).toHaveBeenCalledWith("remove", "gone-1");
});

// ── Not in this version: the tab shows the backend's sentence instead of a control that refuses ──

const NO_OS = "Choosing a Linux OS for a sandbox is not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
const NO_STACKS = "Compose stacks are not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
const NO_KUBE = "Kubernetes files are not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
const NO_CLUSTER = "A Kubernetes cluster is not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
const LEFT_OUT = { os: NO_OS, stacks: NO_STACKS, kube: NO_KUBE, cluster: NO_CLUSTER };

it("stacks and clusters left out: their pages show the sentence and offer no control", async () => {
  api.sandbox_os_get.mockResolvedValue({ ...OS_INFO, choices: [], note: NO_OS, not_in_this_version: LEFT_OUT });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  expect(await screen.findByText(NO_STACKS, {}, { timeout: 4000 })).toBeTruthy();
  expect(screen.queryByText(NO_CHAT_FOR_COMPOSE)).toBeNull();
  fireEvent.click(screen.getByRole("tab", { name: "Clusters" }));
  const clusters = screen.getByRole("tabpanel", { name: "Clusters" });
  await waitFor(() => expect(clusters.textContent).toContain(NO_CLUSTER), { timeout: 4000 });
  expect(clusters.textContent).toContain(NO_KUBE);
  expect(within(clusters).queryByRole("button")).toBeNull();
  expect(api.sandbox_compose_preview).not.toHaveBeenCalled();
  expect(api.sandbox_compose_apply).not.toHaveBeenCalled();
});

it("the Clusters page says it is loading while it asks what this Ducky has", async () => {
  api.sandbox_os_get.mockReturnValue(new Promise(() => undefined));
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Clusters" }));
  const clusters = screen.getByRole("tabpanel", { name: "Clusters" });
  await waitFor(() => expect(within(clusters).getByRole("status").textContent).toBe("Loading…"), { timeout: 4000 });
});

// ── The rows as `sandbox_rows` sends them: one `service` row per container, its project in `detail` ──

const wire = (id: string, name: string, state: SandboxRow["state"], detail: Record<string, unknown>, conv_id = "c1"): SandboxRow =>
  ({ ...fixtureRow({ id, kind: "service", name, conv_id, state, project: undefined, ports: undefined, image: undefined }), detail: JSON.stringify(detail) }) as SandboxRow;
const SHOP = [
  wire("ctr-web", "shop-web-1", "running", {
    project: "shop", service: "web", image: "node:22", ports: [8080], networks: ["shop_default"], health: "healthy",
    network_details: [{ name: "shop_default", aliases: ["web", "shop-web-1"] }], container_ports: [80, 443], depends_on: ["api"],
  }),
  wire("ctr-api", "shop-api-1", "running", {
    project: "shop", service: "api", image: "python:3.12", ports: [], networks: ["shop_default", "ducky-net-team"], health: "unhealthy",
    network_details: [{ name: "shop_default", aliases: ["api", "shop-api-1"] }, { name: "ducky-net-team", aliases: ["api", "shop-api-1"] }],
    container_ports: [3000], depends_on: ["db"],
  }),
  wire("ctr-db", "shop-db-1", "stopped", { project: "shop", service: "db", image: "postgres:16", ports: [], networks: ["shop_default"], health: null }),
  wire("ctr-solo", "redis-1", "running", { image: "redis:7", ports: [6379], networks: ["podman"] }),
  wire("ctr-other", "blog-web-1", "running", { project: "blog", service: "web", image: "nginx", networks: ["ducky-net-team"] }, "c2"),
  wire("ctr-box", "ducky-box-c1", "running", { box: true }),
];

it("wire rows become one project over its containers, and networks list who is on them", () => {
  const rows = fromWire(SHOP);
  const shop = rows.find((r) => r.id === "stack:c1/shop")!;
  expect(shop).toMatchObject({ kind: "stack", name: "shop", state: "running", ports: [8080], conv_id: "c1" });
  expect(rows.filter((r) => r.parent_id === shop.id).map((r) => [r.name, r.kind, r.image, r.state])).toEqual([
    ["web", "container", "node:22", "running"], ["api", "container", "python:3.12", "running"], ["db", "container", "postgres:16", "stopped"],
  ]);
  expect(rows.find((r) => r.id === "ctr-solo")).toMatchObject({ kind: "container", name: "redis-1", image: "redis:7", ports: [6379] });
  expect(rows.find((r) => r.id === "ctr-box")?.kind).toBe("service");
  // Podman's default bridge is no network row; a shared one lists both chats' containers.
  expect(rows.filter((r) => r.kind === "network").map((r) => r.name).sort()).toEqual(["ducky-net-team", "shop_default"]);
  const [team] = rowsForPage("networks", rows).filter((n) => n.id === "ducky-net-team") as NetworkRow[];
  expect(team).toMatchObject({ kind: "shared", sandboxes: ["Chat sandbox", "Chat sandbox"], participants: [{ project: "shop", joined: true }, { project: "blog", joined: true }] });
  expect(team.services.map((s) => `${s.project}/${s.name}`)).toEqual(["shop/api", "blog/web"]);
  // Aliases and container ports per member; depends_on becomes the dependency list (a service of the same project).
  const [own] = rowsForPage("networks", rows).filter((n) => n.id === "shop_default") as NetworkRow[];
  expect(own.services.map((s) => [s.name, s.aliases, s.containerPort, s.hostPort, s.dependsOn])).toEqual([
    // Its engine name is an alias to Podman only: it says nothing the service's name doesn't.
    ["web", [], 80, 8080, ["ctr-api"]], ["api", [], 3000, null, ["ctr-db"]], ["db", [], null, null, []],
  ]);
  // The projects page: the stack with its containers' images and ports, and the lone container.
  const projects = rowsForPage("stacks", rows) as ProjectRow[];
  expect(projects.find((p) => p.id === shop.id)?.services?.map((s) => [s.name, s.image, s.endpoints, s.health])).toEqual([
    ["web", "node:22", ["localhost:8080"], "healthy"], ["api", "python:3.12", [], "unhealthy"], ["db", "postgres:16", [], undefined],
  ]);
  // Any unhealthy container makes the project unhealthy.
  expect(projects.find((p) => p.id === shop.id)?.health).toBe("unhealthy");
  expect(projects.find((p) => p.id === "ctr-solo")).toMatchObject({ kind: "image", image: "redis:7", endpoints: ["localhost:6379"] });
});

it("a container Ducky stopped for its memory says why, on its own row and its project's", () => {
  const why = "shop used 0.6 GB, over its memory budget of 0.5 GB, so its newest container (shop-db-1) was stopped.";
  const rows = rowsForPage("stacks", fromWire([
    wire("ctr-web", "shop-web-1", "running", { project: "shop", service: "web", stopped_why: null }),
    wire("ctr-db", "shop-db-1", "stopped", { project: "shop", service: "db", stopped_why: why }),
    wire("ctr-solo", "redis-1", "stopped", { stopped_why: why }),
    wire("ctr-up", "redis-2", "running", { stopped_why: why }),
  ])) as ProjectRow[];
  expect(rows.map((r) => [r.id, r.error])).toEqual(expect.arrayContaining([["stack:c1/shop", why], ["ctr-solo", why], ["ctr-up", undefined]]));
});

it("a project's health rolls up: unhealthy, then starting, then healthy", () => {
  expect(rollUpHealth(["healthy", undefined, "unhealthy", "starting"])).toBe("unhealthy");
  expect(rollUpHealth(["healthy", "starting"])).toBe("starting");
  expect(rollUpHealth(["healthy", undefined])).toBe("healthy");
  expect(rollUpHealth([undefined])).toBeUndefined();
});

it("a project's Stop and Remove are one action on the project; a container's its own", async () => {
  const rows = fromWire(SHOP);
  const transport = panelTransport({
    generation: () => 7, overview: () => null, rows: () => rows, open: vi.fn(), openByName: vi.fn(), goTo: vi.fn(), reload: vi.fn(), chatId: () => "", project: () => "",
  });
  const signal = new AbortController().signal;
  api.sandbox_action.mockClear();
  await transport.run("stacks", "stop", ["stack:c1/shop"], signal);
  await transport.run("stacks", "remove", ["ctr-db"], signal);
  await transport.run("stacks", "remove", ["stack:c1/shop"], signal);
  expect(api.sandbox_action.mock.calls).toEqual([["stack:c1/shop", "stop", 7], ["ctr-db", "delete", 7], ["stack:c1/shop", "delete", 7]]);
});

it("stacks offered: the Projects page lists the project and opens it to its containers", async () => {
  api.sandbox_os_get.mockResolvedValue({ ...OS_INFO, choices: [], note: NO_OS, not_in_this_version: { os: NO_OS } });
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [...ROWS, ...SHOP], next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
  expect(await screen.findByText("shop (3 containers)", {}, { timeout: 4000 })).toBeTruthy();
  expect(screen.queryByText(NO_STACKS)).toBeNull();
  const row = screen.getByTestId("project-stack:c1/shop"); // the fixture's own "shop" stack is listed too
  expect(row.querySelector("div")?.textContent).toContain("shop (3 containers)runningunhealthy");
  fireEvent.click(within(row).getByRole("button", { name: "Expand shop" }));
  const services = within(row).getByRole("list", { name: "shop services" });
  expect(within(services).getAllByRole("listitem").map((li) => li.querySelector("span")?.textContent)).toEqual(["web", "api", "db"]);
  expect(services.textContent).toContain("postgres:16");
});

// ── The detail cards: each under its row kind, its calls bound to the row or its chat ──

/** Serves panel methods the default mock leaves out, until the test ends. */
const extra: string[] = [];
const serve = (methods: Record<string, (...args: never[]) => unknown>) => {
  for (const [name, fn] of Object.entries(methods)) {
    (api as unknown as Record<string, unknown>)[name] = fn;
    extra.push(name);
  }
};
afterEach(() => {
  for (const name of extra.splice(0)) delete (api as unknown as Record<string, unknown>)[name];
});
const openRow = (row_id: string, widthPx = 1200) => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], ...SHOP], next_cursor: null });
  render(<SandboxView widthPx={widthPx} route={{ tab: "sandboxes", view: "rows", row_id }} />);
};

it("a running service's Details shows Ports with 'Open on this PC', also at 360 px", async () => {
  const port = { port: 3000, pc_port: null, how: null, listening: true, name: null, asked: false, lan: null };
  const open_port = vi.fn(async (action: string) => ({ ok: true, service: "api", running: true, ports: [action === "open" ? { ...port, pc_port: 61000, how: "tab" } : port] }));
  serve({ sandbox_open_port: open_port });
  openRow("ctr-api", 360);
  const card = await screen.findByRole("region", { name: "Ports" }, { timeout: 4000 });
  fireEvent.click(await within(card).findByRole("button", { name: "Open on this PC" }));
  expect(await within(card).findByText("127.0.0.1:61000")).toBeTruthy();
  expect(open_port.mock.calls).toEqual([["list", "ctr-api"], ["open", "ctr-api", 3000]]);
  // What the whole chat is allowed isn't repeated on each container.
  expect(screen.queryByLabelText("GPU access")).toBeNull();
  expect(screen.queryByRole("region", { name: "Revisions" })).toBeNull();
});

it("a call the connection dropped is a refusal the card shows, not a crash", async () => {
  // What a phone's panel API answers then (usePanelApi).
  serve({ sandbox_open_port: vi.fn(async () => undefined) });
  openRow("ctr-api");
  const card = await screen.findByRole("region", { name: "Ports" }, { timeout: 4000 });
  expect((await within(card).findByRole("alert")).textContent).toContain("Ducky did not answer.");
  expect(screen.queryByText(/Ports stopped/)).toBeNull();
});

it("a project's Details shows its own revisions, reading past other projects' pages", async () => {
  const rev = (id: string, row_project: string, chat_id = "c1") => ({
    id, chat_id, project: row_project, row_project, generation: 1, newest: true, at: 1_797_000_000, summary: `applied ${id}`, state: "healthy", services: ["web"], images: {}, fields: {},
  });
  const revisions = vi.fn(async (cursor: string) =>
    cursor ? { ok: true, generation: 7, items: [rev("mine", "shop"), rev("other-chat", "shop", "c2")], next_cursor: null } : { ok: true, generation: 7, items: [rev("blog", "blog")], next_cursor: "p2" });
  serve({ sandbox_revisions: revisions });
  openRow("stack:c1/shop");
  const card = await screen.findByRole("region", { name: "Revisions" }, { timeout: 4000 });
  expect(await within(card).findByText("applied mine")).toBeTruthy();
  expect(card.textContent).not.toMatch(/applied (blog|other-chat)/);
  expect(revisions.mock.calls.map((c) => c[0])).toEqual(["", "p2"]);
});

it("a sandbox's Details shows its synced folders, GPU and devices for its chat; one this Ducky lacks stays away", async () => {
  const sync = vi.fn(async () => ({ ok: true, folders: [] }));
  const gpu = vi.fn(async () => ({ ok: true, project: "Demo", allowed: false, state: "ready", gpu: "RTX", driver: "1", memory_mb: 8192 }));
  serve({ sandbox_sync: sync, sandbox_gpu: gpu }); // no sandbox_devices
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  expect(await screen.findByRole("region", { name: "Synced folders" }, { timeout: 4000 })).toBeTruthy();
  expect(await screen.findByLabelText("GPU access", {}, { timeout: 4000 })).toBeTruthy();
  expect(sync).toHaveBeenCalledWith("list", "", "c1");
  expect(gpu).toHaveBeenCalledWith("look", "c1");
  await waitFor(() => expect(screen.queryByRole("region", { name: "Devices" })).toBeNull());
  cleanup();
  forgetSandboxSelection();
  const devices = vi.fn(async () => ({ ok: true, devices: [{ id: "fuse", use_for: "mounting", means: "It can mount.", allowed: true }] }));
  serve({ sandbox_devices: devices });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  expect(await screen.findByText("device: fuse", {}, { timeout: 4000 })).toBeTruthy();
  expect(devices).toHaveBeenCalledWith("list", "", "c1");
});

// ── Models, Settings and what opens from it ──

const SETTINGS = {
  sandbox_memory_budget_gb: 0, sandbox_cpu_budget: 0, sandbox_cluster_memory_gb: 0, sandbox_cluster_cpu_budget: 0, sandbox_apps_memory_gb: 0, sandbox_apps_cpu_budget: 0,
  sandbox_idle_stop_minutes: 10, sandbox_project_budgets: {}, sandbox_cleanup_days: 0, sandbox_cleanup_gb: 0, sandbox_autostart: [], sandbox_notices: {},
  sandbox_data_dir: "D:/Ducky", sandbox_vm_disk_gb: 0, sandbox_slow_vm: false, sandbox_proxy: {}, sandbox_certs: [], sandbox_mirrors: {},
  sandbox_home_ports: false, sandbox_own_kubectl: false, sandbox_engine_door: false,
};
const settingsReply = (over = {}) => ({ ok: true, generation: 41, settings: { ...SETTINGS, ...over }, automatic: {}, projects_use: {} });
const openPage = async (title: string) => {
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("tab", { name: title }));
  return screen.getByRole("tabpanel", { name: title });
};

it("Settings, Data location, Change… opens the dialog with the present folder, and the page reads again after it", async () => {
  const get = vi.fn(async () => settingsReply());
  serve({
    sandbox_settings_get: get,
    sandbox_place: vi.fn(async () => ({ ok: true, folder: "D:/Ducky", missing: null, parts: { vm: 22e9, sandboxes: 8e9, backups: 1e9 }, job: null, old: null })),
  });
  const page = await openPage("Settings");
  const change = await within(page).findByRole("button", { name: "Change location" }, { timeout: 4000 });
  change.focus();
  fireEvent.click(change);
  const dialog = await screen.findByRole("dialog", { name: "Data location" }, { timeout: 4000 });
  expect(await within(dialog).findByText("D:/Ducky")).toBeTruthy();
  expect(get).toHaveBeenCalledTimes(1);
  fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
  await waitFor(() => expect(get).toHaveBeenCalledTimes(2));
  expect(screen.queryByRole("dialog")).toBeNull();
});

it("cleanup, project move and the person's distros open from Settings; Escape closes and focus goes back", async () => {
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, os: "windows" } as never);
  serve({
    sandbox_settings_get: vi.fn(async () => settingsReply()),
    sandbox_own_distro: vi.fn(async () => ({ ok: true, distros: [] })),
    sandbox_project_move: vi.fn(async () => ({ ok: true, projects: [], chats: [] })),
  });
  const page = await openPage("Settings");
  for (const [button, title] of [["Your WSL distros…", "Your WSL distros"], ["Cleanup and start…", "Cleanup and start"]]) {
    const opener = await within(page).findByRole("button", { name: button }, { timeout: 4000 });
    opener.focus();
    fireEvent.click(opener);
    const dialog = await screen.findByRole("dialog", { name: title }, { timeout: 4000 });
    fireEvent.keyDown(dialog, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(opener);
  }
  fireEvent.click(within(page).getByRole("button", { name: "Export or import a project…" }));
  expect(await screen.findByRole("dialog", {}, { timeout: 4000 })).toBeTruthy();
});

it("a way in from outside is asked about first; a No saves nothing", async () => {
  const set = vi.fn(async () => settingsReply({ sandbox_home_ports: true }));
  serve({ sandbox_settings_get: vi.fn(async () => settingsReply()), sandbox_settings_set: set });
  const page = await openPage("Settings");
  confirm.mockResolvedValueOnce(false);
  const change = await within(page).findByRole("button", { name: "Change ports on the home network" }, { timeout: 4000 });
  fireEvent.click(change);
  await waitFor(() => expect(confirm).toHaveBeenCalledTimes(1));
  await act(async () => {});
  expect(set).not.toHaveBeenCalled();
  fireEvent.click(within(page).getByRole("button", { name: "Change ports on the home network" }));
  await waitFor(() => expect(set).toHaveBeenCalledWith({ sandbox_home_ports: true }, 41));
});

it("the Models page lists the models and offers the projects to link", async () => {
  const models = vi.fn(async () => ({ ok: true, models: [], address: "http://127.0.0.1:7788/v1", key: "dk-12345", budget_mb: 8192, links: [] }));
  serve({ sandbox_models: models });
  const page = await openPage("Models");
  expect(await within(page).findByText("http://127.0.0.1:7788/v1", {}, { timeout: 4000 })).toBeTruthy();
  expect(models).toHaveBeenCalledWith("list");
});

it("Migrate calls sandbox_vm_migrate; the slow VM notice is asked for on Linux only", async () => {
  const migrate = vi.fn(async () => ({ ok: true }));
  const slow = vi.fn(async () => ({ ok: true, needed: true, on: false, slow: false, virtualization_fix: "Turn it on in the BIOS.", qemu_fix: "" }));
  serve({ sandbox_vm_migrate: migrate, sandbox_slow_vm: slow });
  const vm = { state: "running", running: [], upgrade: { state: "waiting", from_version: "5.4", to_version: "5.6" } };
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, os: "windows", vm } as never);
  render(<SandboxView widthPx={1200} />);
  const bar = await screen.findByRole("region", { name: "Sandbox engine" }, { timeout: 4000 });
  fireEvent.click(await within(bar).findByRole("button", { name: "Migrate…" }));
  fireEvent.click(await screen.findByRole("button", { name: "Migrate" }));
  await waitFor(() => expect(migrate).toHaveBeenCalledTimes(1));
  expect(slow).not.toHaveBeenCalled();
  cleanup();
  api.sandbox_overview.mockResolvedValue({ ...SANDBOX_FIXTURES.success.overview, os: "linux", vm: null } as never);
  render(<SandboxView widthPx={1200} />);
  expect(await screen.findByRole("region", { name: "Slow VM" }, { timeout: 4000 })).toBeTruthy();
  expect(slow).toHaveBeenCalledWith(null);
});

// ── The page switch in groups, the row's menu, quick search and the allowed images ──

it("More lists its pages in five groups, and a page asks for nothing before it opens", async () => {
  const usage = vi.fn(async () => ({ ok: false, code: "disconnected", error: "The meter is off." }));
  const templates = vi.fn(async () => ({ ok: true, templates: [], default: null }));
  serve({ sandbox_usage: usage, sandbox_templates: templates });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  fireEvent.click(screen.getByRole("button", { name: "More pages" }));
  const strip = screen.getByRole("tablist", { name: "Sandbox pages" });
  for (const group of ["Apps", "Images and builds", "Data", "Network", "System"]) expect(within(strip).getByText(group)).toBeTruthy();
  expect(within(strip).getAllByRole("tab")).toHaveLength(PAGE_TITLES.length + 1);
  expect(usage).not.toHaveBeenCalled();
  expect(templates).not.toHaveBeenCalled();
  fireEvent.click(within(strip).getByRole("tab", { name: "Usage" }));
  await waitFor(() => expect(usage).toHaveBeenCalled(), { timeout: 4000 });
  expect(templates).not.toHaveBeenCalled();
});

const menuOf = async (name: string) => {
  fireEvent.click(await screen.findByRole("button", { name: `More actions for ${name}` }));
  return screen.getByRole("menu", { name: `Actions for ${name}` });
};

it("a container's rare actions are under More: Pause runs, Kill asks first, a stack's service can't be renamed", async () => {
  const state = vi.fn(async () => ({ ok: true }));
  serve({ sandbox_container_state: state });
  openRow("ctr-solo");
  fireEvent.click(within(await menuOf("redis-1")).getByRole("menuitem", { name: "Pause redis-1" }));
  await waitFor(() => expect(state).toHaveBeenCalledWith("ctr-solo", "pause"));
  await waitFor(() => expect(screen.getByRole("button", { name: "Stop redis-1" })).toHaveProperty("disabled", false));
  confirm.mockResolvedValueOnce(false);
  fireEvent.click(within(await menuOf("redis-1")).getByRole("menuitem", { name: "Kill redis-1" }));
  await act(async () => {});
  expect(state).toHaveBeenCalledTimes(1);
  const service = await menuOf("api");
  expect(within(service).queryByRole("menuitem", { name: /Rename|Edit settings/ })).toBeNull();
  expect(within(service).getByRole("menuitem", { name: "Save api as an image…" })).toBeTruthy();
});

it("Rename keeps its dialog open with the reason, and closes when it worked", async () => {
  const rename = vi.fn(async (_row: string, name: string) => (name === "taken" ? { ok: false, code: "busy", error: "The name taken is in use." } : { ok: true }));
  serve({ sandbox_container_rename: rename });
  openRow("ctr-solo");
  fireEvent.click(within(await menuOf("redis-1")).getByRole("menuitem", { name: "Rename redis-1…" }));
  const dialog = await screen.findByRole("dialog", { name: "Rename redis-1" }, { timeout: 4000 });
  const field = within(dialog).getByLabelText("New name") as HTMLInputElement;
  expect(field.value).toBe("redis-1");
  fireEvent.change(field, { target: { value: "taken" } });
  fireEvent.click(within(dialog).getByRole("button", { name: "Rename" }));
  expect(await within(dialog).findByText("The name taken is in use.")).toBeTruthy();
  fireEvent.change(field, { target: { value: "cache" } });
  fireEvent.click(within(dialog).getByRole("button", { name: "Rename" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(rename.mock.calls).toEqual([["ctr-solo", "taken"], ["ctr-solo", "cache"]]);
});

it("quick search finds a container and shows its details, from another page too", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], ...SHOP], next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("redis-1");
  fireEvent.click(screen.getByRole("tab", { name: "Volumes" }));
  fireEvent.click(await screen.findByRole("button", { name: "Search everything in the Sandbox tab" }, { timeout: 4000 }));
  fireEvent.change(await screen.findByRole("combobox"), { target: { value: "redis" } });
  fireEvent.click(await screen.findByRole("option", { name: /redis-1/ }));
  expect(await screen.findByRole("region", { name: "Details for redis-1" })).toBeTruthy();
  expect(screen.getByRole("tab", { name: "Sandboxes" }).getAttribute("aria-selected")).toBe("true");
});

it("the allowed images stand on the Images page, for the picked project", async () => {
  const allowed = vi.fn(async () => ({ ok: true, images: [], refused: [] }));
  serve({ sandbox_allowed_images: allowed });
  await openPage("Images");
  await waitFor(() => expect(allowed).toHaveBeenCalledWith("list", "", "c1"), { timeout: 4000 });
  fireEvent.change(screen.getByRole("combobox", { name: /^Project/ }), { target: { value: "c2" } });
  await waitFor(() => expect(allowed).toHaveBeenCalledWith("list", "", "c2"));
});

it("a run the project's list refuses is reported with its image; any other refusal isn't", async () => {
  const notAllowed = vi.fn();
  const runImage = makeRunImageApi({ chatId: () => "c1", generation: () => 7, reload: vi.fn(), notAllowed });
  api.sandbox_container_create.mockResolvedValueOnce({ ok: false, code: "busy", error: "The name api is taken." });
  await runImage.sandbox_container_create(SPEC, 7);
  expect(notAllowed).not.toHaveBeenCalled();
  // As `signatures.rs` says it.
  api.sandbox_container_create.mockResolvedValueOnce({ ok: false, code: "forbidden",
    error: "nginx:1.27 is not on this project's list of allowed images. The person can allow it in the Sandbox tab, under Allowed images." });
  await runImage.sandbox_container_create(SPEC, 7);
  expect(notAllowed.mock.calls).toEqual([["nginx:1.27"]]);
});

it("the refused image stands above the list and is allowed with one press, for the chat it was refused in", async () => {
  const allowed = vi.fn(async () => ({ ok: true, images: [], refused: [] }));
  serve({ sandbox_allowed_images: allowed });
  const onAsked = vi.fn();
  const page = { id: "images" as const, rows: [], load: "ready" as const, rowState: EMPTY_ROW_STATE, onSelect: () => {}, commands: [], runCommand: async () => {}, narrow: false, captureFocus: () => () => {} };
  render(<ImagesShell {...page} allowed={{ chats: [{ id: "c1", title: "One" }, { id: "c2", title: "Two" }], chatId: "c1", asked: { image: "nginx:1.27", chat: "c2" }, onAsked }} />);
  fireEvent.click(await screen.findByRole("button", { name: "Allow nginx:1.27" }));
  await waitFor(() => expect(onAsked).toHaveBeenCalledTimes(1));
  expect(allowed).toHaveBeenCalledWith("add", "nginx:1.27", "c2");
});

// ── A row exactly as `rows::rows_with` sends it: no `updated`, `budget` or `meter`; `stale` is its list's age ──

const real = (id: string, name: string, state: string, detail: Record<string, unknown>, conv_id = "c1", extra: Record<string, unknown> = {}) =>
  ({ id, kind: "service", name, owner_chat: conv_id, conv_id, state, engine_state: state, detail: JSON.stringify(detail), stale: true,
    last_seen_ms: null, actions: [], ...extra }) as unknown as SandboxRow;
const REAL_SHOP = [
  real("r-web", "shop-web-1", "running", { project: "shop", service: "web", image: "nginx", ports: [8080], networks: ["shop_default"] }),
  real("r-api", "shop-api-1", "running", { project: "shop", service: "api", image: "node:22", networks: ["shop_default"] }),
  real("r-db", "shop-db-1", "running", { project: "shop", service: "db", image: "postgres:16", networks: ["shop_default"] }),
];

it("real rows with no time field list on every page without a date error", () => {
  const rows = fromWire(REAL_SHOP);
  for (const page of ["stacks", "networks", "images", "clusters", "overview"] as const) expect(() => rowsForPage(page, rows)).not.toThrow();
  const [shop] = rowsForPage("stacks", rows) as ProjectRow[];
  expect(shop).toMatchObject({ name: "shop", state: "running", lastSeen: undefined });
  expect(shop.services).toHaveLength(3);
  // last_seen_ms, when sent, dates the row.
  const seen = fromWire([real("r-x", "x", "saved", {}, "c1", { kind: "container", last_seen_ms: 1_797_000_000_000 })]);
  expect(seen[0].updated).toBe(1_797_000_000);
});

it("the Projects page lists real rows: no Invalid time value, and a running project is not 'not live'", async () => {
  api.sandbox_os_get.mockResolvedValue({ ...OS_INFO, choices: [], note: NO_OS, not_in_this_version: { os: NO_OS } });
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: REAL_SHOP, next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("tab", { name: "Projects" }));
  const row = await screen.findByTestId("project-stack:c1/shop", {}, { timeout: 4000 });
  expect(row.textContent).toContain("shop (3 containers)running");
  expect(row.textContent).not.toContain("last seen");
  expect(document.body.textContent).not.toMatch(/Invalid time value|Engine error/);
});

it("a running row is live; a saved one keeps its stale mark", () => {
  const [running, saved] = fromWire([
    real("a", "a", "running", {}, "c1", { kind: "container" }),
    real("b", "b", "saved", {}, "c1", { kind: "container" }),
  ]);
  expect([running.stale, saved.stale]).toEqual([false, true]);
});

it("a project with no chat never sends stack:/<project>", async () => {
  const rows = fromWire([real("r-web", "shop-web-1", "running", { project: "shop", service: "web" }, "")]);
  const [shop] = rowsForPage("stacks", rows) as ProjectRow[];
  expect(shop).toMatchObject({ id: "stack:/shop", ownerChatId: "" });
  const transport = panelTransport({
    generation: () => 7, overview: () => null, rows: () => rows, open: vi.fn(), openByName: vi.fn(), goTo: vi.fn(), reload: vi.fn(),
    chatId: () => "", project: () => "",
  });
  api.sandbox_action.mockClear();
  for (const cmd of ["start", "stop", "restart", "remove"]) {
    await expect(transport.run("stacks", cmd, [shop.id], new AbortController().signal)).rejects.toThrow(NO_PROJECT_CHAT);
  }
  expect(api.sandbox_action).not.toHaveBeenCalled();
});

it("the engine bar counts containers only once they are listed", () => {
  const ov = (counts: Record<string, number | null>, running: string[]) =>
    ({ os: "windows", vm: { state: "running", running }, counts }) as unknown as Parameters<typeof containersCounted>[0];
  expect(vmStateText(containersCounted(ov({ service: null }, []))!)).toBe("running · counting containers…");
  expect(vmStateText(containersCounted(ov({ service: 0 }, []))!)).toBe("running · 0 containers");
  expect(vmStateText(containersCounted(ov({ service: 3 }, ["a", "b"]))!)).toBe("running · 2 containers");
});

it("a job time that is not a number shows no time instead of throwing", () => {
  expect(clock(Number.NaN)).toBe("");
  expect(clock(0)).toBe("00:00:00");
});

// ── Each call carries the chat that owns its row, project or cluster, last (`chat_id=''`) ──

it("cluster calls carry the cluster's chat; no chat sends nothing", async () => {
  api.sandbox_kube_overview.mockClear();
  api.sandbox_kube_action.mockClear();
  const kube = panelKubeApi("c1");
  await kube.overview();
  await kube.action("cluster_start", { target: "k1" }, 3);
  expect(api.sandbox_kube_overview.mock.calls).toEqual([["", "c1"]]);
  expect(api.sandbox_kube_action.mock.calls).toEqual([["cluster_start", { target: "k1", chat_id: "c1" }, 3, "c1"]]);
  const none = panelKubeApi("");
  expect(await none.overview()).toMatchObject({ ok: false, error: NO_KUBE_CHAT });
  expect(await none.action("cluster_start", {}, 3)).toMatchObject({ ok: false, error: NO_KUBE_CHAT });
  expect(api.sandbox_kube_overview).toHaveBeenCalledTimes(1);
  expect(api.sandbox_kube_action).toHaveBeenCalledTimes(1);
});

const clustersProps = { id: "clusters" as const, rows: [], load: "ready" as const, rowState: EMPTY_ROW_STATE, onSelect: () => {}, commands: [],
  runCommand: async () => {}, narrow: false, captureFocus: () => () => {} };

it("two chats with clusters make two overview calls; the selected chat makes one; none says why", async () => {
  api.sandbox_kube_overview.mockClear();
  render(<ClustersPage {...clustersProps} chatIds={["c1", "c2", "c1", ""]} />);
  await waitFor(() => expect(api.sandbox_kube_overview.mock.calls).toEqual([["", "c1"], ["", "c2"]]));
  cleanup();
  api.sandbox_kube_overview.mockClear();
  render(<ClustersPage {...clustersProps} chatId="c2" chatIds={["c1", "c2"]} />);
  await waitFor(() => expect(api.sandbox_kube_overview.mock.calls).toEqual([["", "c2"]]));
  cleanup();
  api.sandbox_kube_overview.mockClear();
  render(<ClustersPage {...clustersProps} chatIds={[]} />);
  expect(screen.getByRole("status").textContent).toBe(NO_KUBE_CHAT);
  expect(api.sandbox_kube_overview).not.toHaveBeenCalled();
});

it("with a chat's details open, the Clusters tab shows that chat's cluster page, and Sandboxes the details again", async () => {
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "running", cluster: "ducky-c1", workloads: [], claims: [] });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  expect(screen.getByRole("region", { name: "Details for Chat padding and bullets" })).toBeTruthy();
  fireEvent.click(screen.getByRole("tab", { name: "Clusters" }));
  const clusters = screen.getByRole("tabpanel", { name: "Clusters" });
  expect(await within(clusters).findByText("ducky-c1: running", {}, { timeout: 4000 })).toBeTruthy();
  expect(within(clusters).getByRole("button", { name: "Stop cluster" })).toBeTruthy();
  expect(screen.queryByRole("region", { name: "Details for Chat padding and bullets" })).toBeNull();
  expect(api.sandbox_kube_overview.mock.calls).toEqual([["", "c1"]]);
  fireEvent.click(screen.getByRole("tab", { name: "Sandboxes" }));
  expect(screen.getByRole("region", { name: "Details for Chat padding and bullets" })).toBeTruthy();
});

const NO_ROWS = { ok: true, generation: 7, items: [], next_cursor: null };
const COMING = { ok: true, state: "starting", cluster: null, workloads: [], claims: [] };
/** The Clusters page, opened behind More when the row of page tabs doesn't show it. */
async function openClusters() {
  if (!screen.queryByRole("tab", { name: "Clusters" })) fireEvent.click(await screen.findByRole("button", { name: "More" }));
  fireEvent.click(await screen.findByRole("tab", { name: "Clusters" }));
  return screen.findByRole("region", { name: "Kubernetes" }, { timeout: 4000 });
}

it("a first start shows for the open chat although no row of it exists yet, and offers no second one", async () => {
  api.sandbox_rows.mockResolvedValue(NO_ROWS);
  api.sandbox_kube_overview.mockResolvedValue(COMING);
  setFocusedChatForAsk("c-new");
  render(<SandboxView widthPx={1200} />);
  await openClusters();
  expect((await screen.findByTestId("kube-starting")).textContent).toBe(STARTING_TEXT);
  expect(screen.getByRole("button", { name: "Start a real cluster…" })).toHaveProperty("disabled", true);
  expect(new Set(api.sandbox_kube_overview.mock.calls.map((c) => (c as unknown[])[1]))).toEqual(new Set(["c-new"]));
});

it("the chat the tab was opened for comes before the open chat; with neither, the page says where to go", async () => {
  api.sandbox_rows.mockResolvedValue(NO_ROWS);
  api.sandbox_kube_overview.mockResolvedValue(COMING);
  setFocusedChatForAsk("c-new");
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "missing:c-asked/" }} />);
  await openClusters();
  await screen.findByTestId("kube-starting");
  expect(new Set(api.sandbox_kube_overview.mock.calls.map((c) => (c as unknown[])[1]))).toEqual(new Set(["c-asked"]));
  cleanup();
  forgetSandboxSelection();
  _resetFocusedChatForAsk();
  api.sandbox_kube_overview.mockClear();
  render(<SandboxView widthPx={1200} />);
  expect((await openClusters()).textContent).toBe(NO_KUBE_CHAT);
  expect(api.sandbox_kube_overview).not.toHaveBeenCalled();
});

it("a picked row wins over the open chat on the Clusters page", async () => {
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "running", cluster: "ducky-c1", workloads: [], claims: [] });
  setFocusedChatForAsk("c-new");
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  await openClusters();
  expect(await screen.findByText("ducky-c1: running")).toBeTruthy();
  expect(api.sandbox_kube_overview.mock.calls).toEqual([["", "c1"]]);
});

it("the page and the question before a start name the open chat, and the start goes to that chat", async () => {
  api.sandbox_rows.mockResolvedValue(NO_ROWS);
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "none", cluster: null, workloads: [] });
  setFocusedChatForAsk("c-shop");
  render(<SandboxView widthPx={1200} />);
  const page = await openClusters();
  // The title isn't known yet: neutral words, never the id.
  expect((await within(page).findByTestId("kube-owner")).textContent).toBe("For the chat you last had open");
  expect(page.textContent).not.toContain("c-shop");
  expect(api.list_all_conversations).not.toHaveBeenCalled();
  // Ducky's header reads the chat list: the page follows it.
  api.list_all_conversations.mockResolvedValueOnce([{ id: "c-shop", title: "Shop <b>website</b>" }]);
  await act(async () => void (await loadChatTitles()));
  const words = "For the chat “Shop <b>website</b>”";
  expect(within(page).getByTestId("kube-owner").textContent).toBe(words);
  expect(within(page).getByTestId("kube-owner").title).toBe(words);
  fireEvent.click(within(page).getByRole("button", { name: "Start a real cluster…" }));
  const question = within(page).getByRole("dialog", { name: "Start a real cluster" });
  expect(question.firstElementChild?.textContent).toBe(words);
  fireEvent.click(within(question).getByRole("button", { name: "Start cluster" }));
  await waitFor(() => expect(api.sandbox_kube_action).toHaveBeenCalledTimes(1));
  expect(api.sandbox_kube_action.mock.calls[0]).toEqual(["cluster_start", { chat_id: "c-shop" }, 0, "c-shop"]);
});

it("a picked row's chat is the one named, not the open chat", async () => {
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "running", cluster: "ducky-c1", workloads: [], claims: [] });
  setFocusedChatForAsk("c-new");
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("button", { name: "Details for Chat padding and bullets" }));
  await openClusters();
  expect((await screen.findByTestId("kube-owner")).textContent).toBe("For the chat “Chat padding and bullets”");
});

it("several chats: each name stands once, in its heading, and in its own question; no id shows", async () => {
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "none", cluster: null, workloads: [] });
  const { container } = render(<ClustersPage {...clustersProps} chatIds={["c-one", "c-two"]} chatTitles={{ "c-one": "Shop", "c-two": "c-two" }} openChatId="c-new" />);
  const shop = await screen.findByRole("region", { name: "Shop" });
  fireEvent.click(await within(shop).findByRole("button", { name: "Start a real cluster…" }));
  expect(screen.getAllByTestId("kube-owner").map((e) => e.textContent)).toEqual(["For the chat “Shop”"]);
  expect(within(shop).getByRole("dialog").firstElementChild?.textContent).toBe("For the chat “Shop”");
  expect(screen.getByRole("region", { name: "A chat that has no title yet" })).toBeTruthy();
  expect(container.textContent).not.toMatch(/c-one|c-two/);
});

it("a question open for one chat is gone when the page turns to another chat", async () => {
  api.sandbox_kube_overview.mockResolvedValue({ ok: true, state: "none", cluster: null, workloads: [] });
  const page = (chatId: string) => <ClustersPage {...clustersProps} chatId={chatId} chatTitles={{ "c-one": "Shop", "c-two": "Game" }} />;
  const { rerender } = render(page("c-one"));
  fireEvent.click(await screen.findByRole("button", { name: "Start a real cluster…" }));
  expect(screen.getByRole("dialog")).toBeTruthy();
  rerender(page("c-two"));
  expect((await screen.findByTestId("kube-owner")).textContent).toBe("For the chat “Game”");
  expect(screen.queryByRole("dialog")).toBeNull();
});

it("the chats with Kubernetes are those with a cluster row or a pod's or cluster's container", () => {
  const rows = fromWire([
    { ...fixtureRow({ id: "k1", kind: "cluster", name: "dev", conv_id: "c1" }) },
    wire("pod-web", "web-pod", "running", { pod: "web" }, "c2"),
    wire("plain", "redis-1", "running", { image: "redis:7" }, "c3"),
    wire("orphan", "node", "running", { cluster: "x" }, ""),
  ]);
  expect(kubeChats(rows)).toEqual(["c1", "c2"]);
});

it("a service action carries the project's chat; Restart sends restart; no chat sends nothing", async () => {
  api.sandbox_service_action.mockClear();
  await makeComposeApi(() => "c1").serviceAction("web", "restart");
  expect(api.sandbox_service_action.mock.calls).toEqual([["web", "restart", "c1"]]);
  await expect(makeComposeApi(() => "").serviceAction("web", "stop")).rejects.toThrow(NO_CHAT_FOR_COMPOSE);
  expect(api.sandbox_service_action).toHaveBeenCalledTimes(1);
});

it("Details reads a row's processes with its chat; no chat reads nothing", async () => {
  api.sandbox_processes.mockClear();
  const signal = new AbortController().signal;
  await makeInspectApi("c1").processes("ctr-web", "", signal);
  expect(api.sandbox_processes.mock.calls).toEqual([["ctr-web", "", "c1"]]);
  await expect(makeInspectApi("").processes("ctr-web", "", signal)).rejects.toThrow(NO_ROW_CHAT);
  expect(api.sandbox_processes).toHaveBeenCalledTimes(1);
});

it("a clicked file asks sandbox_files for that file and shows its text", async () => {
  api.sandbox_files.mockClear();
  const signal = new AbortController().signal;
  const file = await makeInspectApi("c1").readFile("ctr-web", "/app/notes.txt", signal);
  expect(api.sandbox_files.mock.calls).toEqual([["ctr-web", "/app/notes.txt"]]);
  expect(file).toEqual({ kind: "text", path: "/app/notes.txt", text: "hello\n", size: 6, truncated: false });
});

it("compare sends the row's project", async () => {
  let project = "shop-a";
  const recovery = makeRecoveryApi(() => project);
  await recovery.compare("db", new AbortController().signal);
  expect(api.sandbox_change_compare).toHaveBeenLastCalledWith("shop-a", "db");
  project = "shop-b";
  await recovery.compare("db", new AbortController().signal);
  expect(api.sandbox_change_compare).toHaveBeenLastCalledWith("shop-b", "db");
});

it("adapters_send_arguments_in_contract_order", async () => {
  const cases: [string, () => Promise<unknown>, unknown[]][] = [
    ["sandbox_place", () => placeApi.move("D:/Ducky"), ["move", "D:/Ducky"]],
    ["sandbox_devices", () => systemApi.devices("allow", "fuse", "c1"), ["allow", "fuse", "c1"]],
    ["sandbox_container_edit", () => containersApi.edit("ctr-web", { ports: [] }, 7), ["ctr-web", { ports: [] }, 7]],
    ["sandbox_file_write", () => filesApi.write("ctr-web", "/a.txt", "hi", "seen-1"), ["ctr-web", "/a.txt", "hi", "seen-1"]],
    ["sandbox_init_project", () => stacksApi.init("write", "c1", { kind: "node" }), ["write", "c1", { kind: "node" }]],
    ["sandbox_stack_scale", () => stacksApi.scale("shop", "web", 3, "c1"), ["shop", "web", 3, "c1"]],
    ["sandbox_signature_rules", () => imagesApi.signatureRules("add", "nginx", "me", "c1"), ["add", "nginx", "me", "c1"]],
    ["sandbox_connections", () => networkApi.connections("c1", "next"), ["c1", "next"]],
  ];
  const panel = api as unknown as Record<string, unknown>;
  for (const [name, call, args] of cases) {
    const fn = vi.fn(async () => ({ ok: true }));
    panel[name] = fn;
    expect(await call()).toEqual({ ok: true });
    expect(fn.mock.calls).toEqual([args]);
    delete panel[name];
    // A Ducky without the method answers `unsupported`; the card hides itself.
    expect(await call()).toMatchObject({ ok: false, code: "unsupported" });
  }
});

// ── R5: figures the tab showed wrong ──

it("Use and limits: each row gets its meter from sandbox_metrics, so nothing reads CPU — · —", () => {
  // As `sandbox_rows` sends them: no meter.
  const rows = fromWire([wire("ctr-web", "shop-web-1", "running", { project: "shop", service: "web" }, "c1"), wire("ctr-api", "api", "running", {}, "c2")])
    .map((r) => ({ ...r, meter: undefined }));
  // As `metrics_answer` serialises `stats::Snapshot`: rows by meter name and chat, the VM, the PC.
  const now = {
    at_ms: 1_797_000_000_000,
    rows: [
      { name: "shop", kind: "stack", sandbox: "c1", cpu_percent: 12.5, memory_mb: 300 },
      { name: "shop-web-1", kind: "container", sandbox: "c1", cpu_percent: 12.5, memory_mb: 300 },
      { name: "api", kind: "container", sandbox: "c2", cpu_percent: 1, memory_mb: 80 },
    ],
    vm: { memory_mb: 1946 },
    pc: { free_mb: 9421 },
  };
  const metered = withMeters(rows, now);
  expect(metered.find((r) => r.id === "ctr-api")?.meter).toEqual({ memory_mb: 80, cpu_percent: 1, at: 1_797_000_000 });
  expect(metered.find((r) => r.kind === "stack")?.meter?.memory_mb).toBe(300);
  // The stack's container (listed as "web") gets its own container's figure.
  expect(metered.find((r) => r.id === "ctr-web")).toMatchObject({ name: "web", meter: { memory_mb: 300, cpu_percent: 12.5 } });
  expect(totalsText({ rows: metered, os: "windows", vmMemoryMb: now.vm.memory_mb, pcFreeMb: now.pc.free_mb })).toBe(
    "Sandboxes: 380 MB, 14% CPU · Linux VM (shared with your own WSL) 1.9 GB · PC 9.2 GB free",
  );
  // A row the meter didn't measure keeps no meter ("—"), never a zero.
  expect(withMeters(rows, null).every((r) => r.meter === undefined)).toBe(true);
});

it("rows read by the names their chat gave them, under the chat's title, with their use and caps", () => {
  const chat = "b2e65e88-ecd9-49b7-9e34-e0d9a5c51312";
  const app = { id: `app:${chat}/vite`, kind: "app", name: "vite", state: "running", conv_id: chat, chat_title: "Build shop API", updated: 1 } as never as SandboxRow;
  const box = { id: `sandbox:${chat}`, kind: "sandbox", name: "Build shop API", state: "open", conv_id: chat, chat_title: "Build shop API", disk_mb: 2150, walls: "native", updated: 1 } as never as SandboxRow;
  const rows = fromWire([
    box, app,
    wire("ctr-web", "ducky-7d4f8670-shop-web-1", "running", { project: "ducky-7d4f8670-shop", service: "web", networks: ["ducky-7d4f8670-shop_default"] }, chat),
    wire("ctr-pg", `ducky-${chat}-postgres-test`, "running", {}, chat),
  ]);
  const name = (id: string) => rows.find((r) => r.id === id)?.name;
  expect(rows.find((r) => r.kind === "stack")).toMatchObject({ name: "shop", project: "ducky-7d4f8670-shop" });
  expect([name("ctr-web"), name("ctr-pg"), rows.find((r) => r.kind === "network")?.name]).toEqual(["web", "postgres-test", "shop_default"]);

  const metered = withMeters(rows, {
    rows: [
      { name: `${chat}/vite`, sandbox: chat, cpu_percent: 4, memory_mb: 120 },
      { name: "ducky-7d4f8670-shop", sandbox: chat, cpu_percent: 14, memory_mb: 1331 },
      { name: `ducky-${chat}-postgres-test`, sandbox: chat, cpu_percent: 1, memory_mb: 60 },
    ],
    limits: [
      { sandbox: chat, name: "vite", memory_mb: 4096, cpus: 4, enforced_by: "watchdog" },
      { sandbox: chat, name: `ducky-${chat}-postgres-test`, memory_mb: 512, cpus: 1, enforced_by: "os" },
    ],
  });
  const row = (id: string) => metered.find((r) => r.id === id);
  expect(row(app.id)).toMatchObject({ meter: { memory_mb: 120 }, limits: { memory_mb: 4096, enforced_by: "watchdog" } });
  expect(row("ctr-pg")).toMatchObject({ meter: { memory_mb: 60 }, limits: { memory_mb: 512, cpus: 1, enforced_by: "os" } });
  expect(metered.find((r) => r.kind === "stack")?.meter?.memory_mb).toBe(1331);
  expect(groupSandboxRows(metered).map((g) => [g.title, g.sandbox?.disk_mb])).toEqual([["Build shop API", 2150]]);
  // Limits says what each budget's rows use now; nothing measured yet says nothing.
  const caps = [{ kind: "containers", auto: true, memory_mb: 4096, cpus: 4 }, { kind: "apps", auto: true, memory_mb: 8192, cpus: 8 }] as never as SandboxOverview["budgets"];
  expect(budgetsInUse(caps, groupSandboxRows(metered)).map((b) => b.used_memory_mb)).toEqual([1331 + 60, 120]);
  expect(budgetsInUse(caps, null)).toBe(caps);
  // No title yet: never the chat's id.
  expect(groupSandboxRows([{ ...box, name: chat, chat_title: undefined }])[0].title).toBe("Chat sandbox");
});

it("Activity: a tab job the backend lists shows its action, times and outcome", () => {
  const job = toActivityJob({ id: "tab-sandbox_action-stop-stack:c1/shop-7", row_id: "stack:c1/shop", action: "stop", state: "done", started: 100, ended: 130 } as never);
  expect(job).toMatchObject({ kind: "stop", label: "stop", phase: "finished", outcome: "ok", startedAt: 100_000, endedAt: 130_000 });
});

// ── What the tab got wrong with a real engine's rows ──

it("a project's Logs ask its service's own container, never the project's row", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], ...SHOP], next_cursor: null });
  api.sandbox_logs.mockResolvedValue({ ok: true, generation: 7, items: [{ at: 5, stream: "stdout", text: "GET /cart" }], next_cursor: null });
  render(<SandboxView widthPx={1200} route={{ tab: "sandboxes", view: "rows", row_id: "stack:c1/shop", pane: "logs" }} />);
  expect(await screen.findByText(/GET \/cart/, {}, { timeout: 4000 })).toBeTruthy();
  expect([...new Set((api.sandbox_logs.mock.calls as unknown[][]).map((c) => c[0]))]).toEqual(["ctr-web"]);
});

it("copies of a service are told apart by their container, and a project without containers says so", async () => {
  const copy = (n: number) => ({ ...fixtureRow({ id: `ctr-${n}`, kind: "container", name: "web", conv_id: "c1" }), container: `ducky-1a2b3c4d-shop-web-${n}` });
  const logs = stackLogs([copy(1), copy(2)]);
  expect(logs.names).toEqual(["shop-web-1", "shop-web-2"]);
  await logs.fetchLogs({ rowId: "stack:c1/shop", service: "shop-web-2", offset: -1 });
  expect(api.sandbox_logs).toHaveBeenLastCalledWith("ctr-2", "", 500);
  expect(await stackLogs([]).fetchLogs({ rowId: "stack:c1/shop", offset: -1 })).toEqual({ ok: false, error: NO_STACK_CONTAINERS });
  expect(api.sandbox_logs).toHaveBeenCalledTimes(1);
});

it("the picked service goes along with a stack's or pod's own row, for its lines and for the saved file", async () => {
  // As `panel_logs_within` answers for one container of the group.
  api.sandbox_logs.mockResolvedValue({ ok: true, generation: 7, items: [{ at: 5, stream: "stdout", text: "ready" }], next_cursor: "9f.s5.1" });
  expect(await panelFetchLogs({ rowId: "stack:c1/shop", service: "db", offset: -1 })).toMatchObject({ ok: true, next: "9f.s5.1" });
  await panelFetchLogs({ rowId: "pod:c1/web", service: "app", next: "9f.s5.1" });
  // No service picked: the whole group. A container has none to name.
  await panelFetchLogs({ rowId: "stack:c1/shop", offset: -1 });
  await panelFetchLogs({ rowId: "ctr-web", service: "web", offset: -1 });
  expect((api.sandbox_logs.mock.calls as unknown[][]).slice(-4).map((c) => [c[0], c[1]])).toEqual([
    ["stack:c1/shop/db", ""], ["pod:c1/web/app", "9f.s5.1"], ["stack:c1/shop", ""], ["ctr-web", ""],
  ]);

  const save = vi.fn(async (): Promise<Reply> => ({ ok: true, job: { id: "save-1", state: "done", path: "C:/logs/shop-db.log", lines: 2, bytes: 20 } }));
  const served = api as unknown as Record<string, unknown>;
  served.sandbox_log_save = save;
  try {
    const { panelSaveLog } = await import("./sandbox/LogsPane");
    expect(await panelSaveLog({ rowId: "stack:c1/shop", service: "db", times: false }, new AbortController().signal)).toMatchObject({ ok: true, lines: 2 });
    expect(save).toHaveBeenCalledWith("stack:c1/shop/db", { times: false });
  } finally {
    delete served.sandbox_log_save;
  }
});

it("a container's Summary reads the backend's own answer; one it can't read says why", async () => {
  // As `sandbox_inspect` answers: the fields themselves, with no `ok` around them.
  const facts = { digest: "sha256:feed", health: "none", has_shell: true, mounts: [{ host: "work/web", guest: "/app", read_only: true }] };
  const inspect = vi.fn(async (): Promise<Reply> => ({ ...facts, image: "localhost/ducky-1a2b3c4d/shop-web:1", state: "running", running: true }));
  serve({ sandbox_inspect: inspect });
  const signal = new AbortController().signal;
  expect(await makeInspectApi("c1").summary("ctr-web", signal)).toEqual({ ...facts, image: "shop-web:1" });
  expect(inspect.mock.calls).toEqual([["ctr-web"]]);
  inspect.mockResolvedValue({ unavailable: "the container is stopped" });
  await expect(makeInspectApi("c1").summary("ctr-web", signal)).rejects.toThrow("This can't be read now: the container is stopped.");
});

it("going from page to page never draws one page with another's rows", async () => {
  const image = fixtureRow({ id: "img-1", kind: "image", name: "node:22", conv_id: "c1" });
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], ...SHOP, image], next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  const tab = async (name: string) => {
    fireEvent.click(await screen.findByRole("tab", { name }));
    return screen.getByRole("tabpanel", { name });
  };
  // Both pages' code is loaded once, so the next visit draws at once.
  await waitFor(async () => expect((await tab("Networks")).textContent).toContain("shop_default"), { timeout: 4000 });
  await waitFor(async () => expect((await tab("Projects")).textContent).toContain("shop (3 containers)"), { timeout: 4000 });
  await tab("Images");
  expect(await screen.findByText("node:22", {}, { timeout: 4000 })).toBeTruthy();
  api.sandbox_rows.mockReturnValue(new Promise(() => {}));
  for (const name of ["Networks", "Projects"]) {
    const panel = await tab(name);
    await act(async () => {});
    expect(panel.textContent).not.toMatch(/stopped: |is not iterable/);
    expect(panel.textContent).not.toContain("img-1");
    expect(within(panel).queryByText("node:22")).toBeNull();
    await tab("Images");
  }
});

it("an image is one row, by the name a person gave it, however often the engine lists it", () => {
  const names = ["localhost/ducky-image-7f3a:latest", "localhost/ducky-1a2b3c4d/plain:1"];
  const rows = fromWire([
    ...names.map((name) => ({ ...fixtureRow({ id: "img", kind: "image", name, conv_id: "c1" }), detail: JSON.stringify({ names }) }) as SandboxRow).reverse(),
    wire("ctr", "web", "running", { image: names[1] }),
  ]);
  expect(rowsForPage("images", rows)).toEqual([expect.objectContaining({ id: "img", name: names[1], in_use_by: ["web"] })]);
});

it("a chat's cluster has a plain name, and a meter at 0 is no measurement", () => {
  const own = "ducky-realcalls-00-3ad8b4ba";
  const rows = fromWire([{ ...fixtureRow({ id: "k1", kind: "cluster", name: own, conv_id: "c1" }), meter: undefined }]);
  expect(rows[0].name).toBe("cluster");
  const now = (memory_mb: number) => ({ rows: [{ name: own, sandbox: "c1", cpu_percent: 0, memory_mb }] });
  expect(withMeters(rows, now(0))[0].meter).toBeUndefined();
  expect(withMeters(rows, now(900))[0].meter?.memory_mb).toBe(900);
});

it("a container's Details show neither the chat's operating system nor the chat's walls", async () => {
  const rules = vi.fn(async () => ({ ok: true }));
  serve({ sandbox_rules: rules });
  openRow("ctr-web");
  expect(await screen.findByRole("region", { name: "Details for web" })).toBeTruthy();
  await act(async () => {});
  expect(screen.queryByLabelText("Operating system")).toBeNull();
  expect(rules).not.toHaveBeenCalled();
});

it("a service in the list says its state in words", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, items: [ROWS[0], ...SHOP.slice(0, 3)], next_cursor: null });
  render(<SandboxView widthPx={1200} />);
  const line = async (name: string) => (await screen.findByText(name)).closest("li")!;
  expect((await line("web")).querySelector(".sandbox-tab__state")?.textContent).toBe("running");
  expect((await line("web")).querySelector(".sandbox-tab__port")?.textContent).toBe(":8080");
  expect((await line("db")).textContent).toContain("stopped");
  expect((await line("db")).querySelector(".sandbox-tab__dot")?.getAttribute("aria-hidden")).toBe("true");
});

it("a use against its cap names both units", async () => {
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [
    ROWS[0], fixtureRow({ id: "small", kind: "container", name: "small", conv_id: "c1", ports: [], meter: meter(10), limits: { memory_mb: 256, cpus: 1, enforced_by: "os" } }),
  ] });
  render(<SandboxView widthPx={1200} />);
  expect(await screen.findByText("10 MB of 256 MB")).toBeTruthy();
});

it("More pages by keyboard: opening goes to its pages, Escape and a pick go back to the button", async () => {
  render(<SandboxView widthPx={1200} />);
  await screen.findByText("ducky-ui-dev");
  const more = screen.getByRole("button", { name: "More pages" });
  more.focus();
  fireEvent.click(more);
  const first = screen.getByRole("tab", { name: "Run image" });
  expect(document.activeElement).toBe(first);
  // The list itself is no stop of its own.
  expect((first.parentElement as HTMLElement).tabIndex).toBe(-1);
  fireEvent.keyDown(first, { key: "Escape" });
  expect(more.getAttribute("aria-expanded")).toBe("false");
  expect(document.activeElement).toBe(more);
  fireEvent.click(more);
  fireEvent.click(screen.getByRole("tab", { name: "Networks" }));
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Networks, more pages" }));
});

it("one failure stands once on a page, in words with a next step", async () => {
  const down = vi.fn(async () => Promise.reject(new TypeError("Failed to fetch")));
  api.sandbox_rows.mockImplementation(down as never);
  serve({ sandbox_volumes: down });
  render(<SandboxView widthPx={1200} />);
  expect((await screen.findByRole("alert")).textContent).toContain("Ducky did not answer. Check the connection to your PC, then try again.");
  fireEvent.click(screen.getByRole("tab", { name: "Volumes" }));
  await waitFor(() => expect(screen.getByRole("tabpanel", { name: "Volumes" }).textContent).toContain("Ducky did not answer."), { timeout: 4000 });
  expect(screen.getAllByText(/Ducky did not answer\./)).toHaveLength(1);
  expect(document.body.textContent).not.toContain("Failed to fetch");
});

it("a container that is gone is named in words, never by its 64 letters", async () => {
  const id = "adeeb8a654c2".padEnd(64, "0");
  render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: id }} />);
  const missing = await screen.findByRole("region", { name: "Missing item" });
  expect(missing.textContent).toContain("The container you had open is no longer listed.");
  expect(document.body.textContent).not.toContain(id);
});

it("a chat's sandbox with nothing in it is named too, never a blank", async () => {
  render(<SandboxView route={{ tab: "sandboxes", view: "rows", row_id: "c-empty/" }} />);
  const missing = await screen.findByRole("region", { name: "Missing item" });
  expect(missing.textContent).toContain("This sandbox is no longer listed.");
});

it("Usage names a row as the list does, and offers no Stop on one that ended", async () => {
  const use = { kind: "container", sandbox: "c1", budget: "containers", cpu_percent: 1, memory_mb: 10, peak_mb: 10, pids: 1, series: [], marks: [] };
  api.sandbox_rows.mockResolvedValue({ ok: true, generation: 7, next_cursor: null, items: [
    ROWS[0], wire("ctr-new", "ducky-1a2b3c4d-renamed-1", "running", { given: "renamed" }), wire("ctr-run", "ducky-1a2b3c4d-run-2", "stopped", {}),
  ] });
  serve({ sandbox_usage: vi.fn(async () => ({
    ok: true, generation: 7, range: "10m", at_ms: 1_797_000_000_000, containers: true, total: { cpu_percent: 2, memory_mb: 20, pids: 2 }, budgets: [], series: [],
    rows: [{ ...use, name: "ducky-1a2b3c4d-renamed-1" }, { ...use, name: "ducky-1a2b3c4d-run-2" }],
  })) });
  render(<SandboxView widthPx={1200} />);
  fireEvent.click(await screen.findByRole("tab", { name: "Usage" }));
  expect(await screen.findByRole("button", { name: "Stop renamed" }, { timeout: 4000 })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Stop run-2" })).toBeNull();
  expect(screen.getByText("ended")).toBeTruthy();
});

it("at 360 px the page switch, the engine bar and the tables stay inside the tab", () => {
  // No layout in jsdom: the rules that keep them inside are read from the files.
  const css = (name: string) => readFileSync(`src/views/sandbox/${name}.module.css`, "utf8");
  const single = '[data-layout="single"]';
  expect(sandboxCss).toContain(`.sandbox-tab${single} .sandbox-tab__more-pages > .sandbox-tab__page-tab`);
  expect(css("EngineBar")).toContain(`:global(.sandbox-tab${single}) .bar`);
  expect(css("UsagePage")).toContain(`:global(.sandbox-tab${single}) .table td[data-label]::before`);
  expect(css("VolumesPage")).toContain(`:global(.sandbox-tab${single}) .toolbar`);
  expect(css("ImagesPage")).toMatch(/\.name button \{[^}]*white-space: normal/);
});

it("a project Start from the Projects page follows its job and lists again when it ends", async () => {
  const reload = vi.fn();
  const transport = panelTransport({
    generation: () => 7, overview: () => null, rows: () => fromWire(SHOP), open: vi.fn(), openByName: vi.fn(), goTo: vi.fn(), reload, chatId: () => "", project: () => "",
  });
  api.sandbox_action.mockResolvedValueOnce({ ok: true, generation: 7, job: { id: "tab-sandbox_action-start-stack:c1/shop-7", state: "running" } } as never);
  api.sandbox_job.mockResolvedValueOnce({ ok: true, job: { id: "tab-sandbox_action-start-stack:c1/shop-7", state: "done", result: { ok: true } } });
  await transport.run("stacks", "start", ["stack:c1/shop"], new AbortController().signal);
  expect(api.sandbox_job).toHaveBeenCalledWith("tab-sandbox_action-start-stack:c1/shop-7");
  expect(reload).toHaveBeenCalledTimes(1);
});
