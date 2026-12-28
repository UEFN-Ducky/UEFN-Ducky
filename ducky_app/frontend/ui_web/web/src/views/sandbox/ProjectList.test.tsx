/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { EMPTY_ROW_STATE, type SandboxPageProps } from "./pageContract";
import { PageHarness, createFakeTransport, type FakeRow, type FakeTransport } from "./pageHarness";
import ProjectList, {
  BulkError,
  VIEW_KEY,
  lastSeenText,
  matchesQuery,
  projectDeepLink,
  projectFromHash,
  type ProjectListProps,
  type ProjectRow,
} from "./ProjectList";

const flush = () => act(async () => {});

beforeEach(() => localStorage.clear());
afterEach(cleanup);

const HOUR_AGO = new Date(Date.now() - 3_600_000).toISOString();

function projects(): ProjectRow[] {
  return [
    {
      id: "shop",
      name: "shop",
      kind: "compose",
      ownerChat: "Shop builder",
      ownerChatId: "chat-shop",
      state: "failed",
      health: "unhealthy",
      endpoints: ["localhost:8080"],
      cpuPct: 12.4,
      memMb: 300,
      error: "api exited with code 1",
      logTail: "Error: DATABASE_URL is not set",
      services: [
        { id: "shop-web", name: "web", state: "running", endpoints: ["localhost:8080"] },
        { id: "shop-api", name: "api", state: "failed", health: "unhealthy" },
      ],
    },
    { id: "blog", name: "blog", ownerChat: "Writer", state: "running", endpoints: ["localhost:3000"], cpuPct: 2, memMb: 120 },
    { id: "wiki", name: "wiki", state: "offline", lastSeen: HOUR_AGO },
    { id: "notes", name: "notes", state: "saved" },
  ];
}

function transportWith(rows: ProjectRow[], opts: { offline?: boolean; manual?: boolean } = {}): FakeTransport {
  return createFakeTransport({ rows: rows as FakeRow[], ...opts });
}

function mount(transport: FakeTransport, extra: Partial<ProjectListProps> = {}) {
  const Page = (p: SandboxPageProps) => <ProjectList {...p} hash="" {...extra} />;
  return render(<PageHarness page={Page} transport={transport} id="stacks" />);
}

function direct(over: Partial<ProjectListProps>) {
  const props: ProjectListProps = {
    id: "stacks",
    rows: [],
    load: "ready",
    rowState: EMPTY_ROW_STATE,
    onSelect: () => {},
    commands: [],
    runCommand: async () => {},
    narrow: false,
    captureFocus: () => () => {},
    hash: "",
    ...over,
  };
  return render(<ProjectList {...props} />);
}

const runs = (t: FakeTransport) => t.calls.filter((c) => c.kind === "run").map((c) => [c.commandId, [...(c.rowIds ?? [])]]);

it("a Compose project with no chat has its actions off, with the reason", () => {
  direct({ rows: [{ id: "stack:/shop", name: "shop", kind: "compose", ownerChatId: "", state: "running", services: [] } as ProjectRow] });
  fireEvent.click(screen.getByRole("button", { name: "Expand shop" }));
  for (const name of ["Start", "Stop", "Restart", "Remove"]) {
    const b = screen.getByRole("button", { name }) as HTMLButtonElement;
    expect(b.disabled).toBe(true);
    expect(b.title).toMatch(/chat isn't known/);
  }
  expect(screen.getByTestId("no-chat-stack:/shop").textContent).toMatch(/chat isn't known/);
});

describe("helpers", () => {
  it("deep link round-trips and ignores other pages", () => {
    expect(projectFromHash(projectDeepLink("my app"))).toBe("my app");
    expect(projectFromHash("#/sandbox/images?project=x")).toBeNull();
    expect(projectFromHash("")).toBeNull();
  });

  it("search finds name, port, chat and service", () => {
    const [shop] = projects();
    for (const q of ["SHOP", "8080", "shop builder", "chat-shop", "api"]) expect(matchesQuery(shop, q)).toBe(true);
    expect(matchesQuery(shop, "9999")).toBe(false);
  });

  it("last seen reads in minutes, hours and days", () => {
    const now = Date.parse("2026-12-13T12:00:00Z");
    expect(lastSeenText("2026-12-13T11:55:00Z", now)).toBe("last seen 5 min ago");
    expect(lastSeenText("2026-12-13T09:00:00Z", now)).toBe("last seen 3 h ago");
    expect(lastSeenText("2026-12-01T12:00:00Z", now)).toBe("last seen 12 days ago");
    expect(lastSeenText(undefined, now)).toBe("never seen");
  });
});

describe("page states", () => {
  it("empty: first use offers the three ways to start", async () => {
    const t = transportWith([]);
    mount(t);
    await flush();
    expect(screen.getByTestId("empty")).toBeTruthy();
    for (const label of ["Run image", "Build from Dockerfile", "Open Compose project"]) screen.getByRole("button", { name: label });
    // A loaded list alone says nothing about the machine.
    expect(screen.getByTestId("engine-status").textContent).toBe("Checking engine");
  });

  it("says the machine's own state beside a loaded list; a list that failed wins", () => {
    const said = () => screen.getByTestId("engine-status").textContent;
    direct({ engine: { text: "Not set up yet", tone: "off" } });
    expect(said()).toBe("Not set up yet");
    cleanup();
    direct({ load: "offline", engine: { text: "Engine ready", tone: "ready" } });
    expect(said()).toBe("Engine offline");
    cleanup();
    direct({ load: "loading", engine: { text: "Engine ready", tone: "ready" } });
    expect(said()).toBe("Checking engine");
  });

  it("loading: says so until the list replies", async () => {
    const t = transportWith(projects(), { manual: true });
    mount(t);
    expect(screen.getByText("Loading projects…")).toBeTruthy();
    t.flush();
    await flush();
    expect(screen.queryByText("Loading projects…")).toBeNull();
    expect(screen.getByTestId("activity").textContent).toBe("4 projects · 1 running · 1 problem");
  });

  it("disconnected: shows the engine offline and never wakes it by listing", async () => {
    const t = transportWith(projects(), { offline: true });
    mount(t);
    await flush();
    expect(screen.getByTestId("engine-status").textContent).toBe("Engine offline");
    expect(runs(t)).toEqual([]);
    t.offline = false;
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await flush();
    expect(runs(t)).toEqual([["refresh", []]]);
    expect(screen.getByTestId("project-shop")).toBeTruthy();
  });

  it("failed list: shows the error with Try again", () => {
    direct({ load: "error", error: "engine socket closed" });
    expect(screen.getByRole("alert").textContent).toContain("engine socket closed");
  });

  it("a failed project shows its error, log and recovery without expanding", async () => {
    const t = transportWith(projects());
    mount(t);
    await flush();
    const p = screen.getByTestId("problem-shop");
    expect(p.textContent).toContain("api exited with code 1");
    expect(p.textContent).toContain("DATABASE_URL is not set");
    fireEvent.click(within(p).getByRole("button", { name: "Restart" }));
    await flush();
    expect(runs(t)).toEqual([["start", ["shop"]]]);
  });

  it("saved and stale: offline project has Resume and last-seen; filter narrows", async () => {
    const t = transportWith(projects());
    mount(t);
    await flush();
    const wiki = screen.getByTestId("project-wiki");
    expect(wiki.textContent).toContain("last seen 1 h ago");
    fireEvent.click(within(wiki).getByRole("button", { name: "Resume" }));
    await flush();
    expect(runs(t)).toEqual([["resume", ["wiki"]]]);

    fireEvent.click(screen.getByRole("button", { name: "Saved" }));
    expect(screen.getAllByTestId(/^project-/).map((e) => e.dataset.state)).toEqual(["saved"]);
    fireEvent.click(screen.getByRole("button", { name: "Problems" }));
    expect(screen.queryByTestId("project-shop")).toBeTruthy();
    expect(screen.queryByTestId("project-blog")).toBeNull();
  });

  it("search by port", async () => {
    mount(transportWith(projects()));
    await flush();
    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "3000" } });
    expect(screen.getAllByTestId(/^project-[a-z]+$/).map((e) => e.dataset.testid)).toEqual(["project-blog"]);
  });
});

describe("refresh, links and restart", () => {
  it("keeps expanded rows and selection across a refresh", async () => {
    const t = transportWith(projects());
    mount(t);
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Expand blog" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select wiki" }));
    // Any row command reloads the list, like the shell's refresh.
    await act(async () => {
      fireEvent.click(within(screen.getByTestId("project-blog")).getByRole("button", { name: "Logs" }));
    });
    await flush();
    expect(t.calls.filter((c) => c.kind === "list").length).toBeGreaterThan(1);
    expect(screen.getByRole("button", { name: "Collapse blog" }).getAttribute("aria-expanded")).toBe("true");
    expect((screen.getByRole("checkbox", { name: "Select wiki" }) as HTMLInputElement).checked).toBe(true);
  });

  it("a direct link opens the project with its services", async () => {
    const t = transportWith(projects());
    mount(t, { hash: projectDeepLink("shop") });
    await flush();
    expect(screen.getByRole("button", { name: "Collapse shop" })).toBeTruthy();
    expect(within(screen.getByRole("list", { name: "shop services" })).getByText("api")).toBeTruthy();
  });

  it("reopening after a restart keeps filter, search and expanded rows", async () => {
    const first = mount(transportWith(projects()));
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Running" }));
    fireEvent.click(screen.getByRole("button", { name: "Expand blog" }));
    first.unmount();
    expect(JSON.parse(localStorage.getItem(VIEW_KEY)!)).toMatchObject({ filter: "running", expanded: ["blog"] });

    mount(transportWith(projects()));
    await flush();
    expect(screen.getByRole("button", { name: "Running" }).getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("button", { name: "Collapse blog" })).toBeTruthy();
  });

  it("ignores a corrupt saved view", async () => {
    localStorage.setItem(VIEW_KEY, "{not json");
    mount(transportWith(projects()));
    await flush();
    expect(screen.getByRole("button", { name: "All" }).getAttribute("aria-pressed")).toBe("true");
  });
});

describe("order, shown facts and filters", () => {
  const rows: ProjectRow[] = [
    { id: "blog", name: "blog", state: "running", memMb: 120, cpuPct: 40, createdAt: 2, image: "node:22", endpoints: ["localhost:3000"], health: "healthy" },
    {
      id: "shop", name: "shop", kind: "compose", state: "running", memMb: 2150, cpuPct: 3, createdAt: 1, networks: ["shop-net"],
      services: [{ id: "shop-db", name: "db", state: "running", image: "postgres:16", endpoints: ["localhost:5432"], volumes: ["shop-data"] }],
    },
    { id: "wiki", name: "wiki", state: "stopped", exitCode: 1, health: "unhealthy" },
    { id: "idle", name: "idle", state: "stopped", engineState: "paused" },
    { id: "done", name: "done", state: "stopped", exitCode: 0 },
  ];
  const order = () => screen.getAllByTestId(/^project-[a-z]+$/).map((e) => e.dataset.testid!.slice("project-".length));
  const pick = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } });

  it("by memory the biggest eater is first, and the choice is there after a reload", () => {
    const first = direct({ rows });
    expect(order()).toEqual(["blog", "done", "idle", "shop", "wiki"]);
    pick("Sort by", "memory");
    expect(order().slice(0, 2)).toEqual(["shop", "blog"]);
    expect(screen.getByTestId("project-shop").textContent).toContain("RAM 2.1 GB");
    fireEvent.click(screen.getByLabelText("CPU"));
    first.unmount();
    direct({ rows });
    expect((screen.getByLabelText("Sort by") as HTMLSelectElement).value).toBe("memory");
    expect(order()[0]).toBe("shop");
    expect(screen.getByTestId("project-shop").textContent).not.toContain("CPU");
  });

  it("pinned rows stay first in every order", () => {
    direct({ rows });
    fireEvent.click(screen.getByRole("button", { name: "Pin wiki" }));
    for (const sort of ["name", "memory", "cpu", "age", "state"]) {
      pick("Sort by", sort);
      expect(order()[0]).toBe("wiki");
    }
    fireEvent.click(screen.getByRole("button", { name: "Pin wiki" }));
    expect(order()[0]).not.toBe("wiki");
  });

  it("filters by health, pause and a stop with an error; a paused one is not called stopped", () => {
    direct({ rows });
    const shows = (filter: string, want: string[]) => {
      pick("More filters", filter);
      expect(order()).toEqual(want);
    };
    shows("unhealthy", ["wiki"]);
    shows("healthy", ["blog"]);
    shows("paused", ["idle"]);
    shows("error", ["wiki"]);
    expect(screen.getByTestId("project-wiki").textContent).toContain("exit 1");
    fireEvent.click(screen.getByRole("button", { name: "Stopped" }));
    expect(order()).toEqual(["done", "wiki"]);
  });

  it("image:, network:, volume: and port: narrow by that fact, also together with a name", () => {
    const found = (q: string) => rows.filter((r) => matchesQuery(r, q)).map((r) => r.id);
    expect(found("port:5432")).toEqual(["shop"]);
    expect(found("image:node")).toEqual(["blog"]);
    expect(found("network:shop")).toEqual(["shop"]);
    expect(found("volume:data shop")).toEqual(["shop"]);
    expect(found("volume:data blog")).toEqual([]);
    expect(found("port:432")).toEqual([]);
    expect(found("port:")).toHaveLength(rows.length);
  });

  it("disk is asked for only while it is shown, and not again on a poll", async () => {
    const disk = vi.fn(async () => ({ shop: { ownMb: 12, imageMb: 420 }, blog: { ownMb: 900 } }));
    const view = direct({ rows, disk });
    await flush();
    expect(disk).not.toHaveBeenCalled();
    fireEvent.click(screen.getByLabelText("Disk"));
    await flush();
    expect(disk).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("disk-shop").textContent).toBe("Disk 12 MB + image 420 MB");
    view.rerender(
      <ProjectList id="stacks" rows={rows.map((r) => ({ ...r }))} load="ready" rowState={EMPTY_ROW_STATE} onSelect={() => {}} commands={[]}
        runCommand={async () => {}} narrow={false} captureFocus={() => () => {}} hash="" disk={disk} />,
    );
    await flush();
    expect(disk).toHaveBeenCalledTimes(1);
    pick("Sort by", "disk");
    expect(order()[0]).toBe("blog");
  });
});

describe("bulk", () => {
  function selectAll() {
    for (const n of ["shop", "blog", "wiki"]) fireEvent.click(screen.getByRole("checkbox", { name: `Select ${n}` }));
  }

  it("previews the scope, keeps failed ones with Retry and clears the rest", async () => {
    const t = transportWith(projects());
    const run = t.run.bind(t);
    let fail = true;
    t.run = async (page, cmd, ids, signal) => {
      await run(page, cmd, ids, signal);
      if (fail && cmd === "stop") throw new BulkError(["blog"], "blog did not stop");
    };
    mount(t);
    await flush();
    selectAll();
    fireEvent.click(within(screen.getByRole("toolbar", { name: "Selected projects" })).getByRole("button", { name: "Stop" }));
    const dialog = screen.getByRole("dialog", { name: "Stop preview" });
    expect(within(dialog).getByTestId("bulk-scope").textContent).toBe("shopblogwiki");
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "Stop" }));
    });
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("Stop failed for 1 project: blog did not stop");
    expect((screen.getByRole("checkbox", { name: "Select blog" }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole("checkbox", { name: "Select shop" }) as HTMLInputElement).checked).toBe(false);

    fail = false;
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    await flush();
    expect(runs(t).at(-1)).toEqual(["stop", ["blog"]]);
    expect(screen.queryByText(/Stop failed/)).toBeNull();
    expect(screen.queryByRole("toolbar", { name: "Selected projects" })).toBeNull();
  });

  it("Clear never deletes data volumes; that is its own command", async () => {
    const t = transportWith(projects());
    mount(t);
    await flush();
    selectAll();
    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    const dialog = screen.getByRole("dialog", { name: "Clear preview" });
    expect(dialog.textContent).toContain("Data volumes are kept");
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "Clear" }));
    });
    await flush();
    expect(runs(t)).toEqual([["clear", ["shop", "blog", "wiki"]]]);
  });

  it("Cancel runs nothing", async () => {
    const t = transportWith(projects());
    mount(t);
    await flush();
    selectAll();
    fireEvent.click(screen.getByRole("button", { name: "Delete data volumes" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(runs(t)).toEqual([]);
  });
});

describe("a project and its containers", () => {
  const shop: ProjectRow = {
    id: "stack:c1/shop", name: "shop", kind: "compose", ownerChatId: "c1", state: "running",
    services: [
      { id: "ctr-web", name: "web", state: "running", image: "node:22", endpoints: ["localhost:8080"] },
      { id: "ctr-api", name: "api", state: "running", image: "python:3.12" },
      { id: "ctr-db", name: "db", state: "stopped", image: "postgres:16" },
    ],
  };

  it("is one row with its container count that opens to each container's name, state, image and ports", async () => {
    mount(transportWith([shop, { id: "ctr-solo", name: "redis-1", kind: "image", state: "running", image: "redis:7" }]));
    await flush();
    expect(screen.getByText("shop (3 containers)")).toBeTruthy();
    expect(screen.getByText("redis:7")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Expand shop" }));
    const web = screen.getByTestId("service-ctr-web").textContent!;
    for (const part of ["web", "running", "node:22", "localhost:8080"]) expect(web).toContain(part);
    expect(screen.getByTestId("service-ctr-db").textContent).toContain("postgres:16");
  });

  it("Start, Stop and Restart go to the project or to one container; Remove asks first", async () => {
    const t = transportWith([shop]);
    mount(t);
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Expand shop" }));
    const detail = screen.getByTestId("project-stack:c1/shop");
    fireEvent.click(within(detail).getAllByRole("button", { name: "Restart" })[0]);
    fireEvent.click(screen.getByRole("button", { name: "Stop api" }));
    fireEvent.click(screen.getByRole("button", { name: "Logs of db" }));
    await flush();
    expect(runs(t)).toEqual([["restart", ["stack:c1/shop"]], ["stop", ["ctr-api"]], ["logs", ["ctr-db"]]]);
    fireEvent.click(screen.getByRole("button", { name: "Remove db" }));
    const dialog = screen.getByRole("dialog", { name: "Remove preview" });
    expect(dialog.textContent).toContain("db");
    expect(runs(t)).toHaveLength(3);
    fireEvent.click(within(dialog).getByRole("button", { name: "Remove" }));
    await flush();
    expect(runs(t).at(-1)).toEqual(["remove", ["ctr-db"]]);
  });
});

describe("create", () => {
  it("shows target, setup size and availability before a download", async () => {
    const t = transportWith([]);
    mount(t, { setup: { target: "Ducky Linux VM", sizeMb: 420, available: true } });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Run image" }));
    const setup = screen.getByTestId("setup").textContent!;
    expect(setup).toContain("Ducky Linux VM");
    expect(setup).toContain("420 MB");
    expect(runs(t)).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await flush();
    expect(runs(t)).toEqual([["run-image", []]]);
  });

  it("can't continue when the setup isn't available, and says why", async () => {
    mount(transportWith([]), { setup: { target: "native", available: false, reason: "turn on virtualization" } });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Open Compose project" }));
    expect(screen.getByTestId("setup").textContent).toContain("turn on virtualization");
    expect((screen.getByRole("button", { name: "Continue" }) as HTMLButtonElement).disabled).toBe(true);
  });
});
