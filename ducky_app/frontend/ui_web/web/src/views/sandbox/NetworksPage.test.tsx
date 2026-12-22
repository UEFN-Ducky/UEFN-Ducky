/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import NetworksPage, {
  NETWORK_COMMANDS,
  aliasCollisions,
  memberText,
  previewPort,
  statusLabel,
  type NetService,
  type NetworkRow,
} from "./NetworksPage";
import { PageHarness, createFakeTransport, type FakeRow } from "./pageHarness";

afterEach(cleanup);

const svc = (o: Partial<NetService> & Pick<NetService, "id" | "project" | "name">): NetService => ({
  aliases: [],
  containerPort: null,
  hostPort: null,
  owner: `${o.project}-${o.name}-1`,
  state: "reachable",
  probe: "ok",
  dependsOn: [],
  ...o,
});

const web = svc({ id: "shop/web", project: "shop", name: "web", containerPort: 80, hostPort: 8080, dependsOn: ["shop/api"] });
const api = svc({ id: "shop/api", project: "shop", name: "api", containerPort: 3000, dependsOn: ["shop/db"] });
const db = svc({ id: "shop/db", project: "shop", name: "db", containerPort: 5432, aliases: ["postgres"] });
const blogWeb = svc({ id: "blog/web", project: "blog", name: "web", containerPort: 80, hostPort: 8081, dependsOn: ["blog/cache"] });
const cache = svc({ id: "blog/cache", project: "blog", name: "cache", containerPort: 6379, aliases: ["postgres"] });

function fixture(sharedJoined = { shop: true, blog: false }): NetworkRow[] {
  return [
    { id: "net-shop", name: "shop_default", kind: "project", participants: [{ project: "shop", joined: true }], services: [web, api, db] },
    { id: "net-blog", name: "blog_default", kind: "project", participants: [{ project: "blog", joined: true }], services: [blogWeb, cache] },
    {
      id: "net-link",
      name: "shop-blog",
      kind: "shared",
      participants: [
        { project: "shop", joined: sharedJoined.shop },
        { project: "blog", joined: sharedJoined.blog },
      ],
      services: [...(sharedJoined.shop ? [web, api, db] : []), ...(sharedJoined.blog ? [blogWeb, cache] : [])],
    },
  ];
}

const flush = () => act(async () => {});

const ALL_COMMANDS = Object.values(NETWORK_COMMANDS).map((id) => ({ id, label: id }));

async function mount(rows: NetworkRow[], offline = false, commands = ALL_COMMANDS) {
  const t = createFakeTransport({ rows: rows as unknown as FakeRow[], offline });
  const r = render(<PageHarness page={NetworksPage} transport={t} id="networks" commands={commands} />);
  await flush();
  return { t, ...r };
}

const pick = (name: RegExp | string) =>
  within(screen.getByRole("region", { name: "Services by project" })).getByRole("button", { name });

const runs = (t: ReturnType<typeof createFakeTransport>) => t.calls.filter((c) => c.kind === "run");

describe("NetworksPage members", () => {
  it("lists the sandboxes and containers on each network", async () => {
    await mount([
      { id: "ducky-net-team", name: "ducky-net-team", kind: "shared", sandboxes: ["c1", "c2"], participants: [{ project: "shop", joined: true }, { project: "blog", joined: true }], services: [api, blogWeb] },
      { id: "empty", name: "empty", kind: "project", participants: [], services: [] },
    ]);
    expect(screen.getByTestId("members-ducky-net-team").textContent).toBe("ducky-net-team · sandboxes: c1, c2 · containers: api (shop, port 3000), web (blog, port 80)");
    expect(memberText({ ...db, aliases: ["postgres", "shop-db-1"] })).toBe("db (shop, port 5432, also postgres, shop-db-1)");
    expect(screen.getByTestId("members-empty").textContent).toBe("empty · containers: none");
  });
});

describe("NetworksPage", () => {
  it("shows the published web service opening locally and api/db as project only", async () => {
    await mount(fixture());
    const shop = screen.getByRole("listbox", { name: "shop services" });
    const items = within(shop).getAllByRole("option");
    expect(items.map((i) => i.textContent)).toEqual([
      expect.stringContaining("Published"),
      expect.stringContaining("Project only"),
      expect.stringContaining("Project only"),
    ]);
    fireEvent.click(within(items[0]).getByRole("button"));
    const link = screen.getByRole("link", { name: "Open http://127.0.0.1:8080" });
    expect(link.getAttribute("href")).toBe("http://127.0.0.1:8080");
    expect(screen.getByText("shop-web-1")).toBeTruthy();

    fireEvent.click(within(items[1]).getByRole("button"));
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.getAllByText("Project only").length).toBeGreaterThan(0);
  });

  it("labels same-name services by project and keeps their ports apart", async () => {
    await mount(fixture());
    fireEvent.click(pick(/^web · blog/));
    expect(screen.getByRole("link").getAttribute("href")).toBe("http://127.0.0.1:8081");
    fireEvent.click(pick(/^web · shop/));
    expect(screen.getByRole("link").getAttribute("href")).toBe("http://127.0.0.1:8080");
  });

  it("moves through services with the keyboard and focuses one from its project", async () => {
    await mount(fixture());
    expect(pick(/^web · blog/).tabIndex).toBe(0);
    const first = pick(/^web · shop/);
    expect(first.tabIndex).toBe(-1);
    first.focus();
    fireEvent.keyDown(first, { key: "ArrowDown" });
    expect(document.activeElement?.textContent).toMatch(/^api/);
    fireEvent.keyDown(document.activeElement!, { key: "End" });
    expect(document.activeElement?.textContent).toMatch(/^db/);
    fireEvent.click(pick("blog"));
    expect(document.activeElement?.textContent).toMatch(/^web · blog/);
  });

  it("draws the dependency diagram from the same rows", async () => {
    await mount(fixture());
    const diagram = screen.getByRole("region", { name: "Dependencies" });
    const edges = within(diagram).getAllByRole("listitem").map((li) => li.textContent);
    expect(edges).toContain("web · shop →  depends on api");
    expect(edges).toContain("api →  depends on db");
    expect(edges).toContain("web · blog →  depends on cache");
  });

  it("tells a failed probe from a missing host binding, and shows pending, last known and unknown", () => {
    expect(statusLabel({ ...web, probe: "failed" })).toBe("Probe failed");
    expect(statusLabel({ ...web, probe: "no_binding" })).toBe("Host port 8080 not bound");
    expect(statusLabel({ ...web, state: "pending" })).toBe("Pending");
    expect(statusLabel({ ...web, state: "last_known", lastSeen: "12:04" })).toBe("Last known 12:04");
    expect(statusLabel({ ...web, state: "unknown" })).toBe("Unknown");
  });

  it("hides the URL when nothing is bound on the host port", async () => {
    const rows = fixture();
    rows[0].services = [{ ...web, probe: "no_binding" }, api, db];
    await mount(rows);
    fireEvent.click(pick(/^web · shop/));
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.getAllByText("Host port 8080 not bound").length).toBeGreaterThan(0);
  });

  it("an unknown service with no owner still lists", async () => {
    const rows = fixture();
    rows[0].services = [web, { ...api, state: "unknown", owner: null }, db];
    await mount(rows);
    fireEvent.click(pick(/^api/));
    expect(screen.getByText("Not running")).toBeTruthy();
    expect(screen.getAllByText("Unknown").length).toBeGreaterThan(0);
  });

  it("previews an opt-in join, waits for the other side and blocks an alias collision", async () => {
    const { t } = await mount(fixture());
    expect(screen.getByText("Waiting for blog to join")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Join as blog…" }));
    const dlg = screen.getByRole("dialog");
    expect(within(dlg).getByRole("alert").textContent).toContain("postgres");
    expect((within(dlg).getByRole("button", { name: "Join" }) as HTMLButtonElement).disabled).toBe(true);
    expect(runs(t)).toHaveLength(0);
    fireEvent.click(within(dlg).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("joins once confirmed when names don't collide", async () => {
    const rows = fixture();
    rows[1].services = [{ ...blogWeb, name: "site" }, { ...cache, aliases: [] }];
    const { t } = await mount(rows);
    expect(aliasCollisions(rows[2], "blog", rows)).toEqual([]);
    expect(aliasCollisions(fixture()[2], "blog", fixture())).toEqual(["postgres", "web"]);
    fireEvent.click(screen.getByRole("button", { name: "Join as blog…" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Join" }));
    await flush();
    expect(runs(t).map((c) => [c.commandId, c.rowIds])).toEqual([[NETWORK_COMMANDS.join, ["net-link", "blog"]]]);
  });

  it("previews leave with the services that lose a dependency", async () => {
    const rows = fixture({ shop: true, blog: true });
    const crossWeb = { ...blogWeb, dependsOn: ["shop/api"] };
    rows[1].services = [crossWeb, cache];
    rows[2].services = [web, api, db, crossWeb, cache];
    const { t } = await mount(rows);
    expect(screen.getByText("Connected")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Leave as shop…" }));
    expect(within(screen.getByRole("dialog")).getByRole("alert").textContent).toContain("web · blog (blog)");
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Leave" }));
    await flush();
    expect(runs(t).map((c) => [c.commandId, c.rowIds])).toEqual([[NETWORK_COMMANDS.leave, ["net-link", "shop"]]]);
  });

  it("previews a new loopback port around a conflict without reserving it", async () => {
    const rows = fixture();
    rows[1].services = [{ ...blogWeb, hostPort: 3000 }, cache];
    const { t } = await mount(rows);
    fireEvent.click(pick(/^api/));
    fireEvent.click(screen.getByRole("button", { name: "Publish on localhost…" }));
    const dlg = screen.getByRole("dialog");
    expect(within(dlg).getByRole("alert").textContent).toContain("Port 3000 is used by web · blog");
    expect(runs(t)).toHaveLength(0);
    fireEvent.click(within(dlg).getByRole("button", { name: "Recreate on 3001" }));
    await flush();
    expect(runs(t).map((c) => [c.commandId, c.rowIds])).toEqual([[NETWORK_COMMANDS.publish, ["shop/api", "3001"]]]);
    expect(previewPort(db, rows)).toEqual({ port: 5432, wanted: 5432, takenBy: null });
  });

  it("offers no publish where the shell can't do it", async () => {
    await mount(fixture(), false, ALL_COMMANDS.filter((c) => c.id !== NETWORK_COMMANDS.publish));
    fireEvent.click(pick(/^api/));
    expect(screen.getByRole("button", { name: "Logs" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Publish on localhost…" })).toBeNull();
  });

  it("shows a project by the name its chat gave it and still acts on the engine's", async () => {
    const own = "ducky-7d4f8670-shop";
    const { t } = await mount([
      { id: "net-link", name: "link", kind: "shared", participants: [{ project: own, joined: true }, { project: "blog", joined: true }], services: [{ ...api, project: own }, blogWeb] },
    ]);
    expect(document.body.textContent).not.toContain(own);
    fireEvent.click(screen.getByRole("button", { name: "Leave as shop…" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Leave" }));
    await flush();
    expect(runs(t).map((c) => c.rowIds)).toEqual([["net-link", own]]);
  });

  it("follows a changing mapping on the focused service", async () => {
    const { t } = await mount(fixture());
    fireEvent.click(pick(/^web · shop/));
    const next = fixture();
    next[0].services = [{ ...web, hostPort: 9090 }, api, db];
    t.rows = next as unknown as FakeRow[];
    fireEvent.click(screen.getByRole("button", { name: "Logs" }));
    await flush();
    await flush();
    expect(runs(t).map((c) => c.commandId)).toEqual([NETWORK_COMMANDS.logs]);
    expect(screen.getByRole("link").getAttribute("href")).toBe("http://127.0.0.1:9090");
  });

  it("shows offline instead of a stale map", async () => {
    await mount(fixture(), true);
    expect(screen.getByRole("alert").textContent).toBe("Sandbox service is offline.");
  });
});
