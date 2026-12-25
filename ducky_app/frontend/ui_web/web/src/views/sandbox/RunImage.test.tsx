/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SandboxActionName, SandboxJob, SandboxPermission } from "../../types/panel";
import {
  RunImage,
  buildRunSpec,
  gateActions,
  redact,
  type ImageInfo,
  type ImagePreview,
  type RunForm,
  type RunImageApi,
  type RunImageProps,
} from "./RunImage";

afterEach(() => {
  cleanup();
  localStorage.clear();
  sessionStorage.clear();
});

const T0 = 1_797_000_000;
const ALL_PERMS: SandboxPermission[] = ["view", "act", "settings", "terminal", "transfer", "backup", "restore", "recover"];
const ALL_SUPPORTS: SandboxActionName[] = ["start", "stop", "delete", "pull", "transfer", "preview", "terminal", "inspect"];

const image = (over: Partial<ImageInfo> = {}): ImageInfo => ({
  digest: "sha256:abcdef0123456789abcdef0123456789",
  tags: ["nginx:1.27", "nginx:latest"],
  origin: "registry",
  platform: "linux/amd64",
  has_shell: true,
  default_command: ["nginx", "-g", "daemon off;"],
  exposed_ports: [80],
  containers: 1,
  created: T0,
  size_mb: 190,
  disk_estimate_mb: 50,
  ...over,
});

const preview = (over: Partial<ImagePreview> = {}): ImagePreview => ({
  ref: "nginx:1.27",
  image: image(),
  cached: true,
  registry: "reachable",
  host_platform: "linux/amd64",
  platform_ok: true,
  connection: null,
  ...over,
});

const job = (id: string, state: SandboxJob["state"], action: SandboxJob["action"] = "start"): SandboxJob => ({
  id,
  action,
  state,
  started: T0,
});

function fakeApi(p: ImagePreview = preview()) {
  return {
    sandbox_image_preview: vi.fn(async (_ref: string, _project: string) => ({ ok: true as const, generation: 7, preview: p })),
    sandbox_image_transfer: vi.fn(async (_req: unknown): Promise<unknown> => ({ ok: true, generation: 7, job: job("j-t", "running", "pull") })),
    sandbox_registry_connect: vi.fn(async (req: { registry: string; username: string; project: string }): Promise<unknown> => ({
      ok: true,
      generation: 7,
      connection: { registry: req.registry, username: req.username, project: req.project, state: "connected" },
    })),
    sandbox_registry_revoke: vi.fn(async (project: string, registry: string): Promise<unknown> => ({
      ok: true,
      generation: 7,
      connection: { registry, username: "me", project, state: "revoked" },
    })),
    sandbox_container_create: vi.fn(async (_spec: unknown, _gen: number): Promise<unknown> => ({
      ok: true,
      generation: 8,
      job: job("j-run", "running"),
      row_id: "row-new",
    })),
    sandbox_job: vi.fn(async (id: string): Promise<unknown> => ({ ok: true, generation: 8, job: job(id, "done") })),
    sandbox_job_cancel: vi.fn(async (id: string): Promise<unknown> => ({ ok: true, generation: 8, job: job(id, "cancelled") })),
    sandbox_preview: vi.fn(async (row_id: string): Promise<unknown> => ({
      ok: true,
      generation: 8,
      preview: { row_id, url: "http://127.0.0.1:49152" },
    })),
  };
}
type FakeApi = ReturnType<typeof fakeApi>;

function mount(api: FakeApi, props: Partial<RunImageProps> = {}) {
  return render(
    <RunImage
      api={api as unknown as RunImageApi}
      project="Demo"
      permissions={ALL_PERMS}
      supports={ALL_SUPPORTS}
      generation={7}
      initialRef="nginx:1.27"
      now={() => T0 + 7200}
      pollMs={1}
      {...props}
    />,
  );
}

const ready = () => screen.findByText("sha256:abcdef012345");
const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;
const field = (label: RegExp) => screen.getByLabelText(label) as HTMLInputElement;

const emptyForm = (over: Partial<RunForm> = {}): RunForm => ({
  name: "",
  command: "",
  args: "",
  ports: "",
  volumes: "",
  mounts: [],
  env: "",
  memory_mb: 2048,
  cpus: 2,
  ...over,
});

describe("RunImage helpers", () => {
  it("keeps the image default when command and arguments are empty, and binds ports to loopback", () => {
    const { spec, problems } = buildRunSpec(emptyForm({ ports: "8080\n18080:443" }), preview(), "Demo");
    expect(problems).toEqual([]);
    expect(spec.command).toBeNull();
    expect(spec.args).toBeNull();
    expect(spec.ports).toEqual([
      { host_ip: "127.0.0.1", host_port: 0, guest_port: 8080 },
      { host_ip: "127.0.0.1", host_port: 18080, guest_port: 443 },
    ]);
    expect(spec.image).toBe("nginx:1.27@sha256:abcdef0123456789abcdef0123456789");
  });

  it("passes arguments one per line with no shell", () => {
    const { spec } = buildRunSpec(emptyForm({ command: "/server", args: "--port\n8080 with spaces" }), preview(), "Demo");
    expect(spec.command).toEqual(["/server"]);
    expect(spec.args).toEqual(["--port", "8080 with spaces"]);
  });

  it("names bad ports, volumes and env lines", () => {
    const { problems } = buildRunSpec(emptyForm({ ports: "80:22\nabc", volumes: "/host:/x", env: "1BAD=x" }), preview(), "Demo");
    expect(problems).toHaveLength(4);
  });

  it("redacts typed secrets and token shapes", () => {
    expect(redact("login hunter2-pass failed", ["hunter2-pass"])).toBe("login •••• failed");
    expect(redact("auth Bearer abcdefgh12345")).toBe("auth Bearer ••••");
    expect(redact("used ghp_abcdefghijklmnop")).toBe("used ••••");
    expect(redact("token=xyz123")).toBe("token=••••");
  });

  it("gates actions by rights, platform and registry", () => {
    expect(gateActions(preview(), ["view", "act"], ALL_SUPPORTS).pull.enabled).toBe(false);
    expect(gateActions(preview({ platform_ok: false }), ALL_PERMS, ALL_SUPPORTS).run.enabled).toBe(false);
    const off = gateActions(preview({ registry: "offline" }), ALL_PERMS, ALL_SUPPORTS);
    expect(off.pull.enabled).toBe(false);
    expect(off.run.enabled).toBe(true);
    expect(gateActions(preview({ cached: false, image: null }), ALL_PERMS, ALL_SUPPORTS).run.enabled).toBe(false);
  });
});

describe("RunImage", () => {
  it("shows digest, tags, origin, platform, usage, age and disk", async () => {
    mount(fakeApi());
    await ready();
    const facts = screen.getByLabelText("Image facts");
    expect(facts.textContent).toContain("nginx:1.27, nginx:latest");
    expect(facts.textContent).toContain("registry");
    expect(facts.textContent).toContain("linux/amd64");
    expect(facts.textContent).toContain("1 container");
    expect(facts.textContent).toContain("2 h ago");
    expect(facts.textContent).toContain("190 MB + about 50 MB per container");
  });

  it("runs a no-shell image with its packaged command, focuses the row and offers the URL", async () => {
    const api = fakeApi(preview({ image: image({ has_shell: false, default_command: ["/server"] }) }));
    const onFocusRow = vi.fn();
    const onJob = vi.fn();
    mount(api, { onFocusRow, onJob });
    await ready();
    expect(screen.getByText(/No shell inside/)).toBeTruthy();
    expect(screen.getByLabelText("What will run").textContent).toContain("image default: /server");
    fireEvent.click(button("Run"));
    await waitFor(() => expect(onFocusRow).toHaveBeenCalledWith("row-new"));
    const [spec, gen] = api.sandbox_container_create.mock.calls[0];
    expect(gen).toBe(7);
    expect(spec).toMatchObject({ command: null, args: null, ports: [{ host_ip: "127.0.0.1", host_port: 0, guest_port: 80 }] });
    expect(JSON.stringify(spec)).not.toMatch(/sh -c|\/bin\/sh/);
    expect(await screen.findByRole("link", { name: "http://127.0.0.1:49152" })).toBeTruthy();
    expect(onJob.mock.calls.map((c) => (c[0] as SandboxJob).state)).toEqual(["running", "done"]);
  });

  it("refuses an image built for another CPU and says why", async () => {
    const api = fakeApi(preview({ platform_ok: false, image: image({ platform: "linux/arm64" }) }));
    mount(api);
    await ready();
    expect(button("Run").disabled).toBe(true);
    expect(screen.getAllByText(/Built for linux\/arm64; this PC runs linux\/amd64/).length).toBeGreaterThan(0);
    expect(api.sandbox_container_create).not.toHaveBeenCalled();
  });

  it("an image not on this PC yet: its platform is checked when it is pulled, and Run stays offered", async () => {
    const unknown = preview({ image: null, cached: false, platform_known: false });
    expect(gateActions(unknown, ALL_PERMS, ALL_SUPPORTS).run.enabled).toBe(true);
    // An older backend that doesn't say still asks for a pull first.
    expect(gateActions(preview({ image: null, cached: false }), ALL_PERMS, ALL_SUPPORTS).run.enabled).toBe(false);
    mount(fakeApi(unknown));
    expect(await screen.findByText(/Its platform is checked when the image is pulled/)).toBeTruthy();
    expect(button("Run").disabled).toBe(false);
  });

  it("a stored image's platform says nothing about a pull", async () => {
    mount(fakeApi(preview({ platform_known: true })));
    await ready();
    expect(screen.queryByText(/checked when the image is pulled/)).toBeNull();
  });

  it("retries a name collision with the suggested name", async () => {
    const api = fakeApi();
    api.sandbox_container_create.mockResolvedValueOnce({
      ok: false,
      code: "busy",
      error: "Name web is taken.",
      conflict: { field: "name", value: "web", suggestion: "web-2" },
    });
    mount(api);
    await ready();
    fireEvent.change(field(/^Name$/), { target: { value: "web" } });
    fireEvent.click(button("Run"));
    fireEvent.click(await screen.findByRole("button", { name: "Use web-2 and retry" }));
    await waitFor(() => expect(api.sandbox_container_create).toHaveBeenCalledTimes(2));
    expect(api.sandbox_container_create.mock.calls[1][0]).toMatchObject({ name: "web-2" });
  });

  it("retries a port collision with the suggested port", async () => {
    const api = fakeApi();
    api.sandbox_container_create.mockResolvedValueOnce({
      ok: false,
      code: "busy",
      error: "Port 18080 is in use.",
      conflict: { field: "port", value: "18080", suggestion: "18081" },
    });
    mount(api);
    await ready();
    fireEvent.change(field(/^Ports/), { target: { value: "18080:80" } });
    fireEvent.click(button("Run"));
    fireEvent.click(await screen.findByRole("button", { name: "Use 18081 and retry" }));
    await waitFor(() => expect(api.sandbox_container_create).toHaveBeenCalledTimes(2));
    expect(api.sandbox_container_create.mock.calls[1][0]).toMatchObject({ ports: [{ host_port: 18081, guest_port: 80 }] });
  });

  it("runs the cached copy while the registry is offline", async () => {
    const api = fakeApi(preview({ registry: "offline" }));
    const onFocusRow = vi.fn();
    mount(api, { onFocusRow });
    await ready();
    expect(button("Pull").disabled).toBe(true);
    expect(screen.getByText(/Run uses the copy already on this PC/)).toBeTruthy();
    fireEvent.click(button("Run"));
    await waitFor(() => expect(onFocusRow).toHaveBeenCalledWith("row-new"));
    expect(api.sandbox_image_transfer).not.toHaveBeenCalled();
  });

  it("explains a missing transfer right and a backend refusal with its fix", async () => {
    const api = fakeApi();
    api.sandbox_container_create.mockResolvedValueOnce({
      ok: false,
      code: "forbidden",
      error: "This chat may not start containers.",
      fix: "Ask the project owner for the act right.",
    });
    mount(api, { permissions: ["view", "act"] });
    await ready();
    expect(button("Pull").disabled).toBe(true);
    expect(button("Import").disabled).toBe(true);
    expect(screen.getAllByText(/transfer right/).length).toBeGreaterThan(0);
    fireEvent.click(button("Run"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Not allowed");
    expect(alert.textContent).toContain("Ask the project owner for the act right.");
  });

  it("never shows or stores a registry token", async () => {
    const api = fakeApi();
    api.sandbox_registry_connect.mockResolvedValueOnce({
      ok: false,
      code: "invalid",
      error: "login with hunter2-pass refused by ghcr.io",
    });
    const onJob = vi.fn();
    mount(api, { onJob });
    await ready();
    fireEvent.change(field(/^Registry$/), { target: { value: "ghcr.io" } });
    fireEvent.change(field(/^User$/), { target: { value: "me" } });
    const token = field(/^Token$/);
    expect(token.type).toBe("password");
    fireEvent.change(token, { target: { value: "hunter2-pass" } });
    fireEvent.click(button("Connect"));
    const alert = await screen.findByRole("alert");
    expect(api.sandbox_registry_connect).toHaveBeenCalledWith({ project: "Demo", registry: "ghcr.io", username: "me", secret: "hunter2-pass" });
    expect(alert.textContent).toContain("••••");
    expect(document.body.innerHTML).not.toContain("hunter2-pass");
    expect(token.value).toBe("");
    expect(JSON.stringify({ ...localStorage })).not.toContain("hunter2-pass");
    expect(JSON.stringify({ ...sessionStorage })).not.toContain("hunter2-pass");
    expect(JSON.stringify(onJob.mock.calls)).not.toContain("hunter2-pass");
  });

  it("says who a token is kept for, by the project's plain name or not at all", async () => {
    mount(fakeApi(), { project: "ducky-1a2b3c4d-shop" });
    await ready();
    expect(screen.getByText("Kept on this PC for shop only; never shown in chat.")).toBeTruthy();
    cleanup();
    mount(fakeApi(), { project: "" });
    await ready();
    expect(screen.getByText("Kept on this PC only; never shown in chat.")).toBeTruthy();
  });

  it("shows the project's registry connection and revokes it", async () => {
    const api = fakeApi(preview({ connection: { registry: "ghcr.io", username: "me", project: "Demo", state: "connected" } }));
    mount(api);
    await ready();
    fireEvent.click(button("Revoke"));
    await waitFor(() => expect(api.sandbox_registry_revoke).toHaveBeenCalledWith("Demo", "ghcr.io"));
    expect(await screen.findByRole("button", { name: "Connect" })).toBeTruthy();
  });

  it("cancels a running pull", async () => {
    const api = fakeApi();
    api.sandbox_job.mockImplementation(async (id: string) => ({ ok: true, generation: 8, job: job(id, "running", "pull") }));
    const onJob = vi.fn();
    mount(api, { onJob, pollMs: 5 });
    await ready();
    fireEvent.click(button("Pull"));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(api.sandbox_job_cancel).toHaveBeenCalledWith("j-t"));
    expect(await screen.findByText("Cancelled.")).toBeTruthy();
    expect((onJob.mock.calls[onJob.mock.calls.length - 1][0] as SandboxJob).state).toBe("cancelled");
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("stays cancelled when a poll answer lands after the cancel", async () => {
    const api = fakeApi();
    // The poll is out when Cancel is pressed; its answer ("running") comes back after the cancel's.
    let answerPoll = () => {};
    api.sandbox_job.mockImplementation(
      (id: string) => new Promise((resolve) => (answerPoll = () => resolve({ ok: true, generation: 8, job: job(id, "running", "pull") }))),
    );
    const onJob = vi.fn();
    mount(api, { onJob });
    await ready();
    fireEvent.click(button("Pull"));
    const cancel = await screen.findByRole("button", { name: "Cancel" });
    await waitFor(() => expect(api.sandbox_job).toHaveBeenCalledTimes(1));
    const settled = () => new Promise((r) => setTimeout(r, 0));
    // One act: React renders nothing between the two answers, as when both arrive together.
    await act(async () => {
      fireEvent.click(cancel);
      await settled();
      answerPoll();
      await settled();
    });
    expect(onJob.mock.calls.map((c) => (c[0] as SandboxJob).state)).toEqual(["running", "cancelled"]);
    expect(screen.getByRole("status", { name: "Job" }).textContent).toBe("pull: cancelled");
    expect(screen.getByText("Cancelled.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
    expect(api.sandbox_job).toHaveBeenCalledTimes(1);
  });

  it("confirms an export and asks again before replacing a file", async () => {
    const api = fakeApi();
    api.sandbox_image_transfer.mockResolvedValueOnce({ ok: false, code: "invalid", error: "A file exists.", exists: true });
    mount(api);
    await ready();
    fireEvent.change(field(/^Export to/), { target: { value: "out.tar" } });
    fireEvent.click(button("Export"));
    const dialog = screen.getByRole("alertdialog");
    expect(dialog.textContent).toContain("Write nginx:1.27 to out.tar?");
    expect(api.sandbox_image_transfer).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole("button", { name: "Export" }));
    expect(await screen.findByText(/Replace it\?/)).toBeTruthy();
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Replace" }));
    await waitFor(() => expect(api.sandbox_image_transfer).toHaveBeenCalledTimes(2));
    expect(api.sandbox_image_transfer.mock.calls[0][0]).toMatchObject({ direction: "export", host_path: "out.tar", overwrite: false });
    expect(api.sandbox_image_transfer.mock.calls[1][0]).toMatchObject({ direction: "export", host_path: "out.tar", overwrite: true });
  });

  it("previews env names but not their values", async () => {
    mount(fakeApi());
    await ready();
    fireEvent.change(field(/^Environment/), { target: { value: "API_KEY=s3cretvalue" } });
    const what = screen.getByLabelText("What will run");
    expect(what.textContent).toContain("API_KEY");
    expect(what.textContent).not.toContain("s3cretvalue");
  });

  // ── a pasted line, env files, saved secrets, Docker Hub ──

  const lineAnswer = {
    ok: true,
    reading: {
      image: "postgres:17",
      name: "db",
      args: ["-c", "shared_buffers=256MB"],
      workdir: "/work",
      ports: [{ host_ip: "127.0.0.1", host_port: 5432, guest_port: 5432 }],
      publish_all: false,
      volumes: [{ name: "pg", guest: "/var/lib/postgresql/data" }],
      env: { POSTGRES_PASSWORD: "hunter2-pass", TZ: "UTC" },
      secret_names: ["POSTGRES_PASSWORD"],
      memory_mb: 1024,
      cpus: null,
      restart: "always",
      start_with_ducky: true,
      options: { user: "999", shm_size: 256, tmpfs: [], labels: {}, health: null },
      taken: ["--publish"],
      refused: [],
      left_out: [],
      questions: [],
      open: [],
      notes: [],
    },
  };
  const more = (api: FakeApi, over: Record<string, unknown>) => Object.assign(api, over) as FakeApi;

  it("a pasted docker run line fills the form and what will run", async () => {
    const readLine = vi.fn(async (_line: string) => lineAnswer);
    const api = more(fakeApi(), { sandbox_run_line: readLine });
    mount(api);
    await ready();
    fireEvent.change(field(/^Docker run line/), { target: { value: "docker run -p 5432:5432 postgres:17" } });
    fireEvent.click(button("Fill the form"));
    await waitFor(() => expect(api.sandbox_image_preview).toHaveBeenLastCalledWith("postgres:17", "Demo"));
    await waitFor(() => expect(field(/^Name$/).value).toBe("db"));
    expect(field(/^Ports/).value).toBe("5432:5432");
    expect(field(/^Run as user/).value).toBe("999");
    await waitFor(() => expect(button("Run").disabled).toBe(false));
    fireEvent.click(button("Run"));
    await waitFor(() => expect(api.sandbox_container_create).toHaveBeenCalled());
    expect(api.sandbox_container_create.mock.calls[0][0]).toMatchObject({
      name: "db",
      args: ["-c", "shared_buffers=256MB"],
      volumes: [{ name: "pg", guest: "/var/lib/postgresql/data" }],
      env: { POSTGRES_PASSWORD: "hunter2-pass", TZ: "UTC" },
      limits: { memory_mb: 1024, cpus: 2 },
      workdir: "/work",
      restart: "always",
      options: { user: "999", shm_size: 256 },
    });
  });

  it("a typed key is offered as a saved secret and leaves the form", async () => {
    const save = vi.fn(async (_action: string, name: string, _value: string) => ({ ok: true, secrets: [name] }));
    const api = more(fakeApi(), { sandbox_build_secrets: save });
    mount(api);
    await ready();
    fireEvent.change(field(/^Environment/), { target: { value: "API_KEY=s3cretvalue\nMODE=dev" } });
    fireEvent.click(button("Save as secret"));
    await waitFor(() => expect(field(/^Environment/).value).toBe("MODE=dev"));
    expect(save).toHaveBeenCalledWith("add", "Demo.API_KEY", "s3cretvalue");
    expect(screen.getByLabelText("What will run").textContent).toContain("MODE, API_KEY (secret)");
    fireEvent.click(button("Run"));
    await waitFor(() => expect(api.sandbox_container_create).toHaveBeenCalled());
    const spec = api.sandbox_container_create.mock.calls[0][0];
    expect(spec).toMatchObject({ env: { MODE: "dev" }, secrets: { API_KEY: "Demo.API_KEY" } });
    expect(JSON.stringify(spec)).not.toContain("s3cretvalue");
  });

  const envFile = {
    ok: true,
    variables: [
      { name: "API_KEY", value: "s3cretvalue", secret: true },
      { name: "GREETING", value: "hello-there", secret: false },
    ],
    problems: ["Line 3: not NAME=value."],
  };

  it("an env file shows its names, never its values", async () => {
    const readEnv = vi.fn(async (_path: string) => envFile);
    const save = vi.fn(async (_action: string, name: string, _value: string) => ({ ok: true, secrets: [name] }));
    const api = more(fakeApi(), {
      sandbox_env_file: readEnv,
      sandbox_build_secrets: save,
      pick_workflow_files: vi.fn(async () => ({ ok: true, files: [{ path: "C:/a/.env" }, { path: "C:/a/.env.local" }] })),
    });
    mount(api);
    await ready();
    fireEvent.click(button("Load an env file"));
    const group = await screen.findByRole("group", { name: "Env files" });
    await waitFor(() => expect(group.textContent).toContain("Read: API_KEY, GREETING"));
    expect(readEnv).toHaveBeenCalledWith("C:/a/.env\nC:/a/.env.local");
    expect(group.textContent).toContain("Line 3: not NAME=value.");
    fireEvent.click(button("Use them"));
    expect(await screen.findByText("2 variables read, 1 saved as secret.")).toBeTruthy();
    expect(save).toHaveBeenCalledTimes(1);
    expect(group.textContent).toContain("GREETING (value hidden)");
    for (const value of ["s3cretvalue", "hello-there"]) expect(document.body.innerHTML).not.toContain(value);
    fireEvent.click(button("Run"));
    await waitFor(() => expect(api.sandbox_container_create).toHaveBeenCalled());
    expect(api.sandbox_container_create.mock.calls[0][0]).toMatchObject({ env: { GREETING: "hello-there" }, secrets: { API_KEY: "Demo.API_KEY" } });
  });

  it("keys of a dropped env file stay plain when the person says no", async () => {
    const readEnv = vi.fn(async (_path: string) => envFile);
    const save = vi.fn();
    const api = more(fakeApi(), { sandbox_env_file: readEnv, sandbox_build_secrets: save });
    mount(api);
    await ready();
    const files = [{ size: 9, text: async () => "A=1\nB=ü" }];
    fireEvent.drop(screen.getByRole("group", { name: "Env files" }), { dataTransfer: { files } });
    fireEvent.click(await screen.findByRole("checkbox", { name: /Save the 1 that looks like a key/ }));
    expect(readEnv).toHaveBeenCalledWith("data:,A%3D1%0AB%3D%C3%BC");
    fireEvent.click(button("Use them"));
    expect(await screen.findByText("2 variables read, 0 saved as secrets.")).toBeTruthy();
    expect(save).not.toHaveBeenCalled();
  });

  it("a typed line wins over an env file and over a saved secret", () => {
    const form = emptyForm({ env: "A=typed\nK=typed", fileEnv: { A: "file", B: "file" }, secrets: { K: "Demo.K", L: "Demo.L" } });
    const { spec } = buildRunSpec(form, preview(), "Demo");
    expect(spec.env).toEqual({ A: "typed", K: "typed", B: "file" });
    expect(spec.secrets).toEqual({ L: "Demo.L" });
  });

  it("picking a Docker Hub result fills the image and looks it up", async () => {
    const rows = [{ name: "postgres", description: "<b>The</b> database", stars: 14000, official: true }, { name: "bitnami/redis", description: "", stars: 9, official: false }];
    const search = vi.fn(async (_q: string) => ({ ok: true, rows }));
    const api = more(fakeApi(), { sandbox_image_search: search });
    mount(api);
    await ready();
    fireEvent.change(field(/^Search Docker Hub/), { target: { value: "postgres" } });
    fireEvent.click(button("Search"));
    const found = await screen.findByRole("list", { name: "Images on Docker Hub" });
    expect(found.textContent).toContain("<b>The</b> database");
    expect(found.querySelector("b")).toBeNull();
    expect(within(found).getAllByText("Official")).toHaveLength(1);
    fireEvent.click(within(found).getAllByRole("button")[0]);
    await waitFor(() => expect(api.sandbox_image_preview).toHaveBeenLastCalledWith("docker.io/library/postgres", "Demo"));
    expect((screen.getByPlaceholderText(/^nginx:1\.27 or/) as HTMLInputElement).value).toBe("docker.io/library/postgres");
  });

  it("a stopped VM is said with Start, and the search goes on after it", async () => {
    const search = vi
      .fn()
      .mockResolvedValueOnce({ ok: false, code: "disconnected", error: "Ducky's Linux VM is asleep.", fix: "Start the VM." })
      .mockResolvedValue({ ok: true, rows: [] });
    const start = vi.fn(async () => ({ ok: true }));
    mount(more(fakeApi(), { sandbox_image_search: search, sandbox_vm_start: start }));
    await ready();
    fireEvent.change(field(/^Search Docker Hub/), { target: { value: "redis" } });
    fireEvent.click(button("Search"));
    fireEvent.click(await screen.findByRole("button", { name: "Start the VM" }));
    expect(await screen.findByText("Nothing found on Docker Hub.")).toBeTruthy();
    expect(start).toHaveBeenCalledTimes(1);
    expect(search).toHaveBeenCalledTimes(2);
  });

  it("a VM that is still being set up is a note in the search, not an error", async () => {
    const said = "Setting up the sandbox VM (first time, a few minutes). Try again shortly.";
    const search = vi.fn(async () => ({ ok: false, code: "disconnected", error: "Ducky's Linux VM is asleep.", fix: "Start the VM." }));
    const start = vi.fn(async () => ({ ok: false, code: "setting_up", error: said }));
    mount(more(fakeApi(), { sandbox_image_search: search, sandbox_vm_start: start }));
    await ready();
    fireEvent.change(field(/^Search Docker Hub/), { target: { value: "redis" } });
    fireEvent.click(button("Search"));
    fireEvent.click(await screen.findByRole("button", { name: "Start the VM" }));
    expect((await screen.findByText(said)).getAttribute("role")).toBe("status");
    expect(screen.queryByText(/is asleep/)).toBeNull();
  });

  it("stops following a job when the page closes", async () => {
    const api = fakeApi();
    api.sandbox_job.mockImplementation(async (id: string) => ({ ok: true, generation: 8, job: job(id, "running") }));
    const view = mount(api, { pollMs: 5 });
    await ready();
    fireEvent.click(button("Run"));
    await waitFor(() => expect(api.sandbox_job).toHaveBeenCalled());
    view.unmount();
    const calls = api.sandbox_job.mock.calls.length;
    await act(() => new Promise((r) => setTimeout(r, 30)));
    expect(api.sandbox_job.mock.calls.length).toBeLessThanOrEqual(calls + 1);
  });
});
