/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import type { SandboxRefusal } from "../../types/panel";
import type { InsightReply } from "./BuildInsight";
import BuildsPage, {
  BUILDS_PANEL_METHODS,
  MAX_LOG_LINES,
  SELECTED_KEY,
  advancedSummary,
  buildRequest,
  formatElapsed,
  lastGoodImage,
  validateBuild,
  type BuildRecord,
  type BuildRequest,
  type BuildsApi,
  type BuildsPageProps,
  type SshKeyFieldApi,
} from "./BuildsPage";

afterEach(cleanup);

const T0 = 1_797_000_000;
const REQ: BuildRequest = { context: ".", dockerfile: "Dockerfile", target: "", platform: "", tag: "app:dev", cache: "normal" };

const build = (over: Partial<BuildRecord> = {}): BuildRecord => ({
  id: "job-1",
  source: "tab",
  status: "succeeded",
  request: REQ,
  revision: "abc123",
  started: T0,
  finished: T0 + 65,
  stages: [
    { id: "s1", name: "FROM node:22", status: "done", cached: true, elapsed_s: 1 },
    { id: "s2", name: "RUN npm ci", status: "done", cached: false, elapsed_s: 60 },
  ],
  cache: { hits: 1, misses: 1 },
  image: "app:dev@sha256:good",
  log: [
    { at: T0, stream: "stdout", text: "pulling base", stage: "s1" },
    { at: T0 + 1, stream: "stdout", text: "installing deps", stage: "s2" },
  ],
  changed_inputs: [],
  ...over,
});

const failed = build({
  id: "job-2",
  status: "failed",
  started: T0 + 100,
  finished: T0 + 130,
  image: null,
  stages: [
    { id: "s1", name: "FROM node:22", status: "done", cached: true, elapsed_s: 1 },
    { id: "s2", name: "RUN npm ci", status: "failed", cached: false, elapsed_s: 29, error: "exit code 1" },
  ],
  log: [
    { at: T0, stream: "stdout", text: "pulling base", stage: "s1" },
    { at: T0 + 2, stream: "stderr", text: "npm ERR! missing lockfile", stage: "s2" },
  ],
  changed_inputs: ["package.json", "src/index.ts"],
});

function fakeApi(items: BuildRecord[], over: Partial<BuildsApi> = {}) {
  const api = {
    history: vi.fn(async () => ({ ok: true as const, generation: 1, items, next_cursor: null })),
    start: vi.fn(async (r: BuildRequest) => ({
      ok: true as const,
      generation: 2,
      build: build({ id: "job-new", status: "running", request: r, started: T0 + 200, finished: null, image: null, stages: [] }),
    })),
    cancel: vi.fn(async (id: string) => ({ ok: true as const, generation: 3, build: build({ id, status: "cancelled", image: null }) })),
    ...over,
  };
  return api;
}

function memStorage(init: Record<string, string> = {}) {
  const m = new Map(Object.entries(init));
  return { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), m };
}

const settle = () => act(async () => {});
const now = () => T0 + 1000;

async function mount(api: BuildsApi, storage = memStorage(), extra: Partial<BuildsPageProps> = {}) {
  const r = render(
    <ConfirmModalProvider>
      <BuildsPage api={api} storage={storage} now={now} {...extra} />
    </ConfirmModalProvider>,
  );
  await settle();
  return r;
}

describe("helpers", () => {
  it("validates owned context, Dockerfile, tag and target", () => {
    expect(validateBuild(REQ)).toEqual({});
    expect(validateBuild({ ...REQ, tag: "localhost:5000/team/app:1.2" })).toEqual({});
    const e = validateBuild({ ...REQ, context: "../outside", dockerfile: "C:/x/Dockerfile", tag: "App:Dev", target: "bad stage" });
    expect(Object.keys(e).sort()).toEqual(["context", "dockerfile", "tag", "target"]);
    expect(validateBuild({ ...REQ, context: "", dockerfile: "/etc/Dockerfile" }).context).toMatch(/Choose/);
  });

  it("finds the last good image for the same tag, never a newer one", () => {
    const newer = build({ id: "job-3", started: T0 + 500, image: "app:dev@sha256:newer" });
    const other = build({ id: "job-4", started: T0 + 50, request: { ...REQ, tag: "other:1" }, image: "other" });
    expect(lastGoodImage([build(), failed, newer, other], failed)).toBe("app:dev@sha256:good");
    expect(lastGoodImage([failed], failed)).toBeNull();
  });

  it("formats elapsed time and marks it unavailable", () => {
    expect(formatElapsed(65)).toBe("1m 05s");
    expect(formatElapsed(9)).toBe("9s");
    expect(formatElapsed(null)).toBe("unavailable");
  });

  it("names its panel methods", () => {
    expect(Object.keys(BUILDS_PANEL_METHODS)).toEqual(["sandbox_build_history", "sandbox_build_start", "sandbox_build_cancel", "sandbox_build_watch"]);
  });
});

describe("a build another page asks for again", () => {
  it("opens its form filled in, once", async () => {
    const taken = vi.fn();
    const api = fakeApi([build(), failed]);
    await mount(api, memStorage(), { retryJob: "job-2", onRetryTaken: taken });
    const form = screen.getByRole("form", { name: "Retry build" });
    expect((within(form).getByLabelText("Tag") as HTMLInputElement).value).toBe("app:dev");
    expect(taken).toHaveBeenCalledTimes(1);
    fireEvent.click(within(form).getByRole("button", { name: "Rebuild" }));
    await settle();
    expect(api.start).toHaveBeenCalledWith(expect.objectContaining({ retry_of: "job-2" }), expect.anything());
    expect(screen.queryByRole("form")).toBeNull();
  });

  it("says so when the history no longer has it", async () => {
    await mount(fakeApi([build()]), memStorage(), { retryJob: "gone" });
    expect(screen.queryByRole("form")).toBeNull();
    expect(screen.getByRole("alert").textContent).toContain("no longer in the history");
  });
});

describe("history", () => {
  it("lists builds from every source and filters by status and text", async () => {
    await mount(fakeApi([build({ source: "chat" }), { ...failed, source: "compose" }, build({ id: "job-5", source: "tab", request: { ...REQ, tag: "api:1" } })]));
    const list = screen.getByRole("list", { name: "Build history" });
    expect(within(list).getAllByRole("button")).toHaveLength(3);
    expect(list.textContent).toContain("chat");
    expect(list.textContent).toContain("compose");
    fireEvent.change(screen.getByLabelText("Status filter"), { target: { value: "failed" } });
    expect(within(list).getAllByRole("button")).toHaveLength(1);
    fireEvent.change(screen.getByLabelText("Status filter"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Search builds"), { target: { value: "api" } });
    expect(within(list).getAllByRole("button")).toHaveLength(1);
  });

  it("shows a denial with its fix", async () => {
    const denied: SandboxRefusal = { ok: false, code: "forbidden", error: "This chat may not build images.", fix: "Open it from your own chat." };
    await mount(fakeApi([], { history: vi.fn(async () => denied) }));
    expect(screen.getByRole("alert").textContent).toContain("may not build images");
    expect(screen.getByRole("alert").textContent).toContain("Open it from your own chat.");
  });

  it("marks missing cache metadata and revision unavailable", async () => {
    await mount(fakeApi([build({ cache: null, revision: null, stages: [{ id: "s1", name: "FROM x", status: "done", cached: null, elapsed_s: null }] })]));
    fireEvent.click(screen.getByText("app:dev"));
    expect(screen.getByTestId("build-cache").textContent).toBe("unavailable");
    expect(screen.getByText("cache unavailable")).toBeTruthy();
    expect(screen.getAllByText("unavailable").length).toBeGreaterThanOrEqual(2);
  });
});

describe("failed build", () => {
  it("opens at the failed step and keeps the previous image", async () => {
    const onOpenImage = vi.fn();
    await mount(fakeApi([build(), failed]), memStorage(), { onOpenImage });
    fireEvent.click(screen.getAllByText("app:dev")[1]);
    expect(screen.getByTestId("failed-stage").textContent).toContain("RUN npm ci");
    expect(screen.getByTestId("failed-stage").textContent).toContain("exit code 1");
    const log = screen.getByLabelText("Build log");
    expect(log.textContent).toContain("npm ERR!");
    expect(log.textContent).not.toContain("pulling base");
    fireEvent.click(within(screen.getByTestId("last-good")).getByRole("button"));
    expect(onOpenImage).toHaveBeenCalledWith("app:dev@sha256:good");
  });

  it("keeps the selection after reopening", async () => {
    const storage = memStorage();
    await mount(fakeApi([build(), failed]), storage);
    fireEvent.click(screen.getAllByText("app:dev")[1]);
    expect(storage.m.get(SELECTED_KEY)).toBe("job-2");
    cleanup();
    await mount(fakeApi([build(), failed]), storage);
    expect(screen.getByTestId("build-status").textContent).toBe("failed");
    expect(screen.getByTestId("last-good").textContent).toContain("app:dev@sha256:good");
  });
});

describe("log", () => {
  it("searches and bounds the log, and says when lines were dropped", async () => {
    const log = Array.from({ length: MAX_LOG_LINES + 20 }, (_, i) => ({ at: T0 + i, stream: "stdout" as const, text: `line ${i}` }));
    await mount(fakeApi([build({ log, log_truncated: true })]));
    fireEvent.click(screen.getByText("app:dev"));
    const pre = screen.getByLabelText("Build log");
    expect(pre.children).toHaveLength(MAX_LOG_LINES);
    expect(pre.textContent).not.toContain("line 0line");
    expect(screen.getByTestId("log-truncated")).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Search log"), { target: { value: "line 519" } });
    expect(pre.children).toHaveLength(1);
  });
});

describe("advanced", () => {
  const sshApi = (over: Partial<SshKeyFieldApi> = {}) => ({
    list: vi.fn<SshKeyFieldApi["list"]>(async () => ({ ok: true, keys: [] })),
    pick: vi.fn<SshKeyFieldApi["pick"]>(async () => "C:/keys/id_ed25519"),
    add: vi.fn<SshKeyFieldApi["add"]>(async () => ({ ok: true, keys: ["id_ed25519"], name: "id_ed25519" })),
    ...over,
  });
  const allFields = () => ({
    ssh: sshApi(),
    secrets: { list: vi.fn(async () => ({ ok: true as const, generation: 1, secrets: ["npm"] })), add: vi.fn(), remove: vi.fn() },
    cache: { list: vi.fn(async () => ({ ok: true as const, write: [] })), allow: vi.fn(), takeBack: vi.fn() },
    platforms: {},
  });
  const open = async () => {
    fireEvent.click(screen.getByRole("button", { name: "Advanced" }));
    await settle();
  };

  it("is closed at first, and not there without its calls", async () => {
    await mount(fakeApi([]), memStorage(), { fields: allFields() });
    fireEvent.click(screen.getByText("New build"));
    expect(screen.getByRole("button", { name: "Advanced" }).getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByRole("group", { name: "SSH key" })).toBeNull();
    await open();
    for (const name of ["SSH key", "Secrets", "Shared build cache", "Platforms"]) expect(screen.getByRole("group", { name }), name).toBeTruthy();
    cleanup();
    await mount(fakeApi([]));
    fireEvent.click(screen.getByText("New build"));
    expect(screen.queryByRole("button", { name: "Advanced" })).toBeNull();
  });

  it("saves the picked key's path and sends its name with the build", async () => {
    const api = fakeApi([]);
    const ssh = sshApi();
    await mount(api, memStorage(), { fields: { ssh } });
    fireEvent.click(screen.getByText("New build"));
    fireEvent.change(screen.getByLabelText(/^Tag/), { target: { value: "app:dev" } });
    await open();
    fireEvent.click(screen.getByText("Pick a key file"));
    await settle();
    expect(ssh.add).toHaveBeenCalledWith("C:/keys/id_ed25519");
    expect(screen.getByTestId("ssh-summary").textContent).toContain("SSH key: id_ed25519 · this build only");
    fireEvent.click(screen.getByText("Start build"));
    await settle();
    const sent = vi.mocked(api.start).mock.calls[0][0];
    expect(sent.ssh).toBe("id_ed25519");
    expect(JSON.stringify(sent)).not.toContain("C:/keys");
  });

  it("says why a key can't be used and keeps none", async () => {
    const ssh = sshApi({ add: vi.fn<SshKeyFieldApi["add"]>(async () => ({ ok: false, code: "invalid", error: "A key with a passphrase can't be used by the builder." })) });
    await mount(fakeApi([]), memStorage(), { fields: { ssh } });
    fireEvent.click(screen.getByText("New build"));
    await open();
    fireEvent.click(screen.getByText("Pick a key file"));
    await settle();
    expect(screen.getByRole("alert").textContent).toContain("passphrase");
    expect(screen.queryByTestId("ssh-summary")).toBeNull();
  });

  it("a retry sends the names again without a value", async () => {
    const chosen = { ...REQ, secrets: ["npm"], ssh: "id_ed25519", cache_repo: "ghcr.io/me/shop-cache", platforms: ["linux/amd64", "linux/arm64"] };
    const api = fakeApi([{ ...failed, request: chosen }]);
    await mount(api, memStorage(), { fields: allFields() });
    fireEvent.click(screen.getByText("app:dev"));
    fireEvent.click(screen.getByText("Retry"));
    expect(screen.getByTestId("advanced-summary").textContent).toContain("secrets: npm");
    fireEvent.click(screen.getByText("Rebuild"));
    await settle();
    expect(vi.mocked(api.start).mock.calls[0][0]).toEqual({ ...chosen, retry_of: "job-2" });
  });

  it("leaves unset fields out and opens at a wrong cache repository", async () => {
    expect(buildRequest({ ...REQ, secrets: [], ssh: "", cache_repo: "", cache_write: false, platforms: [] })).toEqual(REQ);
    expect(advancedSummary(REQ)).toBe("");
    const api = fakeApi([{ ...failed, request: { ...REQ, cache_repo: "ghcr.io/me/shop:v1" } }]);
    await mount(api, memStorage(), { fields: allFields() });
    fireEvent.click(screen.getByText("app:dev"));
    fireEvent.click(screen.getByText("Retry"));
    fireEvent.click(screen.getByText("Rebuild"));
    await settle();
    expect(api.start).not.toHaveBeenCalled();
    expect(screen.getByText(/Leave out the tag/)).toBeTruthy();
  });
});

describe("check and insight", () => {
  it("shows the Dockerfile's notes under its field", async () => {
    const check = vi.fn(async () => ({ ok: true as const, notes: [{ line: 1, text: "line 1: alpine means its newest version." }], stops_note: null }));
    await mount(fakeApi([]), memStorage(), { check });
    vi.useFakeTimers();
    try {
      fireEvent.click(screen.getByText("New build"));
      expect(check).not.toHaveBeenCalled();
      await act(async () => void (await vi.advanceTimersByTimeAsync(500)));
      expect(check).toHaveBeenCalledWith({ context: ".", dockerfile: "Dockerfile", target: "" });
      expect(screen.getByLabelText(/^Dockerfile/).closest("label")!.textContent).toContain("alpine means its newest version");
    } finally {
      vi.useRealTimers();
    }
  });

  it("a row opens its insight, and the plain log is one click away", async () => {
    const reply: InsightReply = {
      insight: {
        build: 1, tag: "app:dev", result: "succeeded", seconds: 65, timed: true, parallel: false, steps: [], all_cached: false,
        miss: { step: 0, files: [], again: 1, seconds: 60, text: "COPY . . missed the cache: README.md changed." },
        compare: null, bases: [], downloads: [], dockerfile: null, log: [], log_truncated: false,
      },
      note_text: null,
      recent: [],
    };
    const insight = { insight: vi.fn(async () => ({ ok: true as const, ...reply })) };
    await mount(fakeApi([build()]), memStorage(), { insight });
    fireEvent.click(screen.getByText("app:dev"));
    await settle();
    expect(insight.insight).toHaveBeenCalledWith("job-1", expect.anything());
    expect(screen.getByTestId("why").textContent).toContain("README.md changed");
    expect(screen.queryByLabelText("Search log")).toBeNull();
    fireEvent.click(screen.getByText("Stages and log search"));
    expect(screen.getByLabelText("Search log")).toBeTruthy();
    expect(screen.queryByTestId("why")).toBeNull();
  });

  it("an interrupted build is over: it can be retried and is not watched", async () => {
    const watch = vi.fn(() => new Promise<void>(() => {}));
    await mount(fakeApi([build({ status: "interrupted", image: null })], { watch }));
    fireEvent.click(screen.getByText("app:dev"));
    expect(screen.getByText("Retry")).toBeTruthy();
    expect(watch).not.toHaveBeenCalled();
  });
});

describe("start, cancel, retry", () => {
  it("shows validation errors before starting", async () => {
    const api = fakeApi([]);
    await mount(api);
    fireEvent.click(screen.getByText("New build"));
    fireEvent.click(screen.getByText("Start build"));
    await settle();
    expect(api.start).not.toHaveBeenCalled();
    expect(screen.getByText(/lowercase image tag/)).toBeTruthy();
  });

  it("shows a denied start and leaves the form open", async () => {
    const denied: SandboxRefusal = { ok: false, code: "over_budget", error: "Containers budget is full.", fix: "Raise it in Budgets." };
    const api = fakeApi([], { start: vi.fn(async () => denied) });
    await mount(api);
    fireEvent.click(screen.getByText("New build"));
    const form = screen.getByRole("form", { name: "New build" });
    fireEvent.change(within(form).getByLabelText(/Tag/), { target: { value: "app:dev" } });
    fireEvent.click(screen.getByText("Start build"));
    await settle();
    expect(within(form).getByRole("alert").textContent).toContain("Raise it in Budgets.");
  });

  it("cancels a running build by job id", async () => {
    const api = fakeApi([build({ id: "job-run", status: "running", finished: null })]);
    await mount(api);
    fireEvent.click(screen.getByText("app:dev"));
    fireEvent.click(screen.getByText("Cancel"));
    await settle();
    expect(api.cancel).toHaveBeenCalledWith("job-run");
    expect(screen.getByTestId("build-status").textContent).toBe("cancelled");
  });

  it("retries with changed inputs shown and a no-cache rebuild", async () => {
    const api = fakeApi([build(), failed]);
    await mount(api);
    fireEvent.click(screen.getAllByText("app:dev")[1]);
    fireEvent.click(screen.getByText("Retry"));
    expect(screen.getByLabelText("Changed inputs").textContent).toContain("package.json, src/index.ts");
    fireEvent.click(screen.getByText("Rebuild without cache"));
    await settle();
    expect(api.start).toHaveBeenCalledWith(expect.objectContaining({ cache: "no_cache", retry_of: "job-2", tag: "app:dev" }), expect.anything());
    expect(screen.getByTestId("build-status").textContent).toBe("running");
  });

  it("a successful rebuild replaces the failure and selects the new build", async () => {
    let finish!: () => void;
    const watch = vi.fn((_id: string, onUpdate: (b: BuildRecord) => void) => {
      return new Promise<void>((resolve) => {
        finish = () => {
          onUpdate(build({ id: "job-new", started: T0 + 200, finished: T0 + 230, image: "app:dev@sha256:fresh" }));
          resolve();
        };
      });
    });
    const api = fakeApi([build(), failed], { watch });
    await mount(api);
    fireEvent.click(screen.getAllByText("app:dev")[1]);
    fireEvent.click(screen.getByText("Retry"));
    fireEvent.click(screen.getByText("Rebuild"));
    await settle();
    expect(watch).toHaveBeenCalledWith("job-new", expect.any(Function), expect.anything());
    await act(async () => finish());
    expect(screen.getByTestId("build-status").textContent).toBe("succeeded");
    expect(screen.getByText("app:dev@sha256:fresh")).toBeTruthy();
    expect(screen.queryByTestId("last-good")).toBeNull();
  });

  it("reports an interrupted progress stream and reconnects", async () => {
    let calls = 0;
    const watch = vi.fn(() => (++calls === 1 ? Promise.reject(new Error("stream closed")) : new Promise<void>(() => {})));
    const api = fakeApi([build({ id: "job-run", status: "running", finished: null })], { watch });
    await mount(api);
    fireEvent.click(screen.getByText("app:dev"));
    await settle();
    expect(screen.getByRole("alert").textContent).toContain("stream closed");
    fireEvent.click(screen.getByText("Reconnect"));
    await settle();
    expect(api.history).toHaveBeenCalledTimes(2);
    expect(screen.queryByText(/stream closed/)).toBeNull();
  });
});
