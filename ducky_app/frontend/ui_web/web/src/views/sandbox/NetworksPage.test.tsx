/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import NetworksPage, {
  NETWORK_COMMANDS,
  aliasCollisions,
  memberText,
  previewPort,
  statusLabel,
  type NetService,
  type NetworkRow,
  type NetworksApi,
  type ProjectRule,
  type SharedNetwork,
} from "./NetworksPage";
import type { SandboxPageProps } from "./pageContract";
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

// ── the rules, networks made by hand and the address range ──

const rule = (o: Partial<ProjectRule> & Pick<ProjectRule, "chat_id">): ProjectRule => ({ mode: "open", allow: [], block: [], words: "open", gate: false, running: 0, again: [], blocked: [], ...o });

const READY = [
  { id: "npm", label: "npm", names: ["registry.npmjs.org", "nodejs.org"] },
  { id: "pypi", label: "PyPI", names: ["pypi.org", "files.pythonhosted.org"] },
];

async function withApi(projects: ProjectRule[], more: { networks?: SharedNetwork[]; range?: string; clashes?: unknown[]; refuse?: string } = {}, rows = fixture()) {
  const answer = (list: object) => (action: string) =>
    Promise.resolve(action === "list" ? { ok: true, ...list } : more.refuse ? { ok: false, code: "invalid", error: more.refuse } : { ok: true });
  const rules = vi.fn(answer({ projects, ready: READY, limits: "Only web traffic passes a gate.", native: "Programs on this PC know on and off." }));
  const edit = vi.fn(answer({ networks: more.networks ?? [], range: more.range ?? "", offer: "10.213.0.0/16", clashes: more.clashes ?? [] }));
  const api = { rules, edit } as unknown as NetworksApi;
  const Page = (p: SandboxPageProps) => <NetworksPage {...p} api={api} />;
  render(<PageHarness page={Page} transport={createFakeTransport({ rows: rows as unknown as FakeRow[] })} id="networks" commands={ALL_COMMANDS} />);
  await flush();
  await flush();
  const calls = (fn: typeof rules) => (fn.mock.calls as unknown[][]).filter((c) => c[0] !== "list");
  return { ruleCalls: () => calls(rules), editCalls: () => calls(edit) };
}

const card = (name: string) => within(screen.getByRole("article", { name }));

describe("NetworksPage rules", () => {
  it("shows each project's rule, with a chip only where it is not open", async () => {
    await withApi([
      rule({ chat_id: "c1", title: "Shop", mode: "listed", allow: ["github.com"], words: "only 1 name", gate: true, again: ["shop-web-1"] }),
      rule({ chat_id: "c2", title: "Blog" }),
    ]);
    const shop = card("Network rule of Shop");
    expect(shop.getByText("only 1 name")).toBeTruthy();
    expect((shop.getByRole("radio", { name: "Only these" }) as HTMLInputElement).checked).toBe(true);
    expect(shop.getByText(/Make again to use this rule: shop-web-1/)).toBeTruthy();
    expect(shop.getByText("Only web traffic passes a gate.")).toBeTruthy();
    const blog = card("Network rule of Blog");
    expect(blog.queryByText("open")).toBeNull();
    expect(blog.queryByRole("form", { name: "Allowed names" })).toBeNull();
  });

  it("allows a name that was blocked lately", async () => {
    const { ruleCalls } = await withApi([rule({ chat_id: "c1", title: "Shop", mode: "listed", words: "only 0 names", gate: true, blocked: [{ name: "telemetry.example", count: 14, last: "" }] })]);
    expect(screen.getByRole("list", { name: "Blocked lately in Shop" }).textContent).toContain("telemetry.example 14 times");
    fireEvent.click(screen.getByRole("button", { name: "Allow telemetry.example" }));
    await flush();
    expect(ruleCalls()).toEqual([["allow", { name: "telemetry.example" }, "c1"]]);
  });

  it("adds and removes names and whole ready lists", async () => {
    const { ruleCalls } = await withApi([rule({ chat_id: "c1", title: "Shop", mode: "listed", allow: ["nodejs.org"], block: ["ads.example.com"], words: "only 1 name", gate: true })]);
    const shop = card("Network rule of Shop");
    fireEvent.change(shop.getByRole("textbox", { name: "Add to allowed" }), { target: { value: " github.com " } });
    fireEvent.submit(shop.getByRole("form", { name: "Allowed names" }));
    await flush();
    fireEvent.click(shop.getByRole("button", { name: "+ npm" }));
    await flush();
    fireEvent.click(shop.getByRole("button", { name: "Remove ads.example.com" }));
    await flush();
    expect(ruleCalls().map((c) => c[1])).toEqual([
      { mode: "listed", allow: ["nodejs.org", "github.com"], block: ["ads.example.com"] },
      { mode: "listed", allow: ["nodejs.org", "registry.npmjs.org"], block: ["ads.example.com"] },
      { mode: "listed", allow: ["nodejs.org"], block: [] },
    ]);
  });

  it("keeps what was typed when it is refused, beside the reason", async () => {
    await withApi([rule({ chat_id: "c1", title: "Shop" })], { refuse: "'1.1.1.1' can't be used: a rule is for a name, never for an address." });
    const box = screen.getByRole("textbox", { name: "Add to blocked" }) as HTMLInputElement;
    fireEvent.change(box, { target: { value: "1.1.1.1" } });
    fireEvent.submit(screen.getByRole("form", { name: "Blocked names" }));
    await flush();
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("never for an address");
    expect(box.value).toBe("1.1.1.1");
  });

  it("asks before None only when something runs", async () => {
    const { ruleCalls } = await withApi([rule({ chat_id: "c1", title: "Shop", running: 2 }), rule({ chat_id: "c2", title: "Blog" })]);
    fireEvent.click(card("Network rule of Shop").getByRole("radio", { name: "None" }));
    const dialog = within(screen.getByRole("dialog", { name: "No internet for Shop?" }));
    expect(ruleCalls()).toEqual([]);
    fireEvent.click(dialog.getByRole("button", { name: "Cancel" }));
    expect(ruleCalls()).toEqual([]);
    fireEvent.click(card("Network rule of Blog").getByRole("radio", { name: "None" }));
    await flush();
    fireEvent.click(card("Network rule of Shop").getByRole("radio", { name: "None" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Cut it off" }));
    await flush();
    const none = { mode: "none", allow: [], block: [] };
    expect(ruleCalls()).toEqual([["set", none, "c2"], ["set", none, "c1"]]);
  });
});

describe("NetworksPage networks made by hand", () => {
  const backstage: SharedNetwork = { name: "backstage", by_hand: true, note: "shop and blog", internal: true, ipv6: false, projects: ["c1"], subnet: "10.213.0.0/24", on: [] };

  it("makes one from the dialog, also before any network exists", async () => {
    const { editCalls } = await withApi([rule({ chat_id: "c1", title: "Shop" }), rule({ chat_id: "c2", title: "Blog" })], {}, []);
    expect(screen.getByText("No networks yet.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "New shared network…" }));
    const dialog = within(screen.getByRole("dialog", { name: "New shared network" }));
    const make = dialog.getByRole("button", { name: "Make it" }) as HTMLButtonElement;
    fireEvent.change(dialog.getByRole("textbox", { name: "Name" }), { target: { value: "Back Stage" } });
    expect(make.disabled).toBe(true);
    expect(dialog.getByRole("alert").textContent).toContain("lowercase");
    fireEvent.change(dialog.getByRole("textbox", { name: "Name" }), { target: { value: "backstage" } });
    fireEvent.click(dialog.getByRole("checkbox", { name: "No internet on this network" }));
    fireEvent.click(dialog.getByRole("checkbox", { name: "Shop" }));
    fireEvent.click(dialog.getByRole("checkbox", { name: "Blog" }));
    fireEvent.click(make);
    await flush();
    await flush();
    expect(editCalls()).toEqual([["create", "backstage", { projects: ["c1", "c2"], note: "", internal: true, ipv6: false }]]);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("deletes only an empty one and connects one container", async () => {
    const used: SharedNetwork = { ...backstage, name: "used", on: [{ chat_id: "c1", title: "shop", containers: [{ container: "shop-api-1", service: "api" }] }] };
    const { editCalls } = await withApi([rule({ chat_id: "c1", title: "Shop" })], { networks: [backstage, used, { ...backstage, name: "team-dev", by_hand: false, projects: null }] });
    expect((screen.getByRole("button", { name: "Delete used" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.queryByRole("button", { name: "Delete team-dev" })).toBeNull();
    const connect = screen.getByRole("combobox", { name: "Connect a container to used" });
    expect([...connect.querySelectorAll("option")].map((o) => o.value)).not.toContain("shop-api-1");
    fireEvent.change(connect, { target: { value: "blog-web-1" } });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Disconnect shop-api-1 from used" }));
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Delete backstage" }));
    await flush();
    expect(editCalls().map((c) => c.slice(0, 3))).toEqual([
      ["connect", "used", { container: "blog-web-1" }],
      ["disconnect", "used", { container: "shop-api-1" }],
      ["delete", "backstage", undefined],
    ]);
  });

  it("names a clash with the VPN and offers a free range", async () => {
    const { editCalls } = await withApi([], { clashes: [{ network: "shop_default", subnet: "10.89.0.0/24", with: "10.89.0.0/16", when: "Made again on the next start, when nothing is on it." }] });
    expect(screen.getByRole("list", { name: "Networks to make again" }).textContent).toContain("shop_default (10.89.0.0/24) clashes with 10.89.0.0/16");
    fireEvent.click(screen.getByRole("button", { name: "Use 10.213.0.0/16" }));
    await flush();
    expect(editCalls()).toEqual([["range", "", { subnet: "10.213.0.0/16" }]]);
  });
});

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
