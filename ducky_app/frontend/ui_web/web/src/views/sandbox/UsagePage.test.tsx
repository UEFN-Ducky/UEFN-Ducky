/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import UsagePage, { byUse, usageLine, type Usage, type UsagePageApi, type UsageRow } from "./UsagePage";

afterEach(cleanup);

const NOW = 1_797_000_600;
const MB = 1024 * 1024;
const row = (name: string, memory_mb: number, over: Partial<UsageRow> = {}): UsageRow => ({
  name, memory_mb, kind: "container", sandbox: "chat-a", budget: "containers", cpu_percent: 5, limit_mb: null, peak_mb: memory_mb, pids: 3,
  net_in: 0, net_out: 0, disk_read: 0, disk_write: 0, series: [], marks: [], ...over,
});

const ROWS = [
  row("blog", 922, { net_in: 2.1 * MB, net_out: 0.3 * MB }),
  row("chat-a/dev", 410, { kind: "app", budget: "apps", cpu_percent: 90, net_in: null, net_out: null, disk_read: null, disk_write: null }),
  row("shop", 2150, { kind: "stack", marks: [{ at: NOW - 60, name: "shop-web", what: "killed" }] }),
];

function usage(rows: UsageRow[] = ROWS, over: Partial<Usage> = {}): Usage {
  const memory_mb = rows.reduce((n, r) => n + r.memory_mb, 0);
  return {
    range: "10m", at_ms: NOW * 1000, containers: true, rows,
    total: { cpu_percent: 100, memory_mb, pids: 9, net_in: 2.1 * MB, net_out: 0.3 * MB, disk_read: 0, disk_write: null },
    budgets: [
      { kind: "containers", memory_mb: 4096, cpus: 4, used_mb: 3072 },
      { kind: "clusters", memory_mb: 2048, cpus: 2, used_mb: 0 },
      { kind: "apps", memory_mb: 2048, cpus: 4, used_mb: 410 },
    ],
    series: [{ at: NOW - 5, memory_mb, cpu_percent: 100, net_in: 2.1 * MB, net_out: 0, disk_read: 0, disk_write: null }],
    ...over,
  };
}

function fakeApi(over: Partial<UsagePageApi> = {}) {
  return {
    usage: vi.fn<UsagePageApi["usage"]>(async (range) => ({ ok: true as const, generation: 1, ...usage(undefined, { range }) })),
    stop: vi.fn<UsagePageApi["stop"]>(async () => ({ ok: true })),
    open: vi.fn<UsagePageApi["open"]>(),
    ...over,
  };
}

const flush = () => act(async () => {});
const names = () => screen.getAllByTestId("usage-row").map((tr) => within(tr).getAllByRole("button")[0].textContent);
const cells = (name: string) => [...screen.getByText(name).closest("tr")!.children].map((td) => td.textContent);

describe("UsagePage", () => {
  it("lists the rows by use", async () => {
    render(<UsagePage api={fakeApi()} now={() => NOW} />);
    await flush();
    expect(names()).toEqual(["shop", "blog", "dev"]);
    fireEvent.change(screen.getByLabelText("Sort"), { target: { value: "cpu" } });
    expect(names()[0]).toBe("dev");
    // Who fills the line; a row nobody knows it of goes last.
    fireEvent.change(screen.getByLabelText("Sort"), { target: { value: "network" } });
    expect(names()).toEqual(["blog", "shop", "dev"]);
    expect(byUse(ROWS, "disk").map((r) => r.name)).toEqual(["blog", "shop", "chat-a/dev"]);
  });

  it("the total matches the rows", async () => {
    render(<UsagePage api={fakeApi()} now={() => NOW} />);
    await flush();
    expect(screen.getByTestId("usage-line").textContent).toBe("3.4 of 8 GB: shop 2.1, blog 0.9, dev 0.4");
    expect(screen.getByRole("meter", { name: "Containers memory" }).getAttribute("aria-valuenow")).toBe("3072");
    const many = usage([...ROWS, row("a", 512), row("b", 512)]);
    expect(usageLine(many)).toBe("4.4 of 8 GB: shop 2.1, blog 0.9, a 0.5, 2 more 0.9");
    expect(usageLine({ rows: [], budgets: [] })).toBe("0 MB");
  });

  it("a small use stands in MB, never as 0 of a budget", () => {
    const small = usage([row("shop", 12), row("web", 5)], { budgets: [{ kind: "containers", memory_mb: 20480, cpus: 4, used_mb: 17 }] });
    expect(usageLine(small)).toBe("17 MB of 20 GB: shop 12 MB, web 5 MB");
  });

  it("each figure carries its label for a narrow tab, and an ended row has no Stop", async () => {
    const api = fakeApi({ usage: vi.fn(async () => ({ ok: true as const, generation: 1, ...usage([row("ducky-1a2b3c4d-run-2", 3, { title: "run-2", ended: true })]) })) });
    render(<UsagePage api={api} now={() => NOW} />);
    await flush();
    const tr = screen.getByText("run-2").closest("tr")!;
    expect([...tr.querySelectorAll("td[data-label]")].map((td) => td.getAttribute("data-label"))).toEqual(["CPU", "Memory", "Network in / out", "Disk read / written", "Processes"]);
    expect(within(tr).getByText("ended")).toBeTruthy();
    expect(within(tr).queryByRole("button", { name: /^Stop/ })).toBeNull();
  });

  it("shows a dash for an unknown number", async () => {
    render(<UsagePage api={fakeApi()} now={() => NOW} />);
    await flush();
    expect(cells("dev").slice(1, 6)).toEqual(["90%", "410 MB", "— / —", "— / —", "3"]);
    expect(cells("blog")[3]).toBe("2.1 MB/s / 0.3 MB/s");
    expect(screen.getByTestId("usage-total").textContent).toContain("disk 0 B/s read, — written");
  });

  it("stops a row, says why it could not, and measures again", async () => {
    const api = fakeApi({ stop: vi.fn(async () => ({ ok: false, error: "the engine is busy" })) });
    render(<UsagePage api={api} now={() => NOW} />);
    await flush();
    fireEvent.click(screen.getByLabelText("Stop blog"));
    expect((screen.getByLabelText("Stop blog") as HTMLButtonElement).disabled).toBe(true);
    await flush();
    expect(api.stop).toHaveBeenCalledWith(ROWS[0]);
    expect(screen.getByRole("alert").textContent).toBe("blog: the engine is busy");
    expect(api.usage).toHaveBeenCalledTimes(2);
  });

  it("opens a row's details", async () => {
    const api = fakeApi();
    render(<UsagePage api={api} now={() => NOW} />);
    await flush();
    fireEvent.click(screen.getByText("shop"));
    expect(api.open).toHaveBeenCalledWith(ROWS[2]);
  });

  it("asks for up to 7 days and shows a memory kill", async () => {
    const api = fakeApi();
    render(<UsagePage api={api} now={() => NOW} />);
    await flush();
    expect(within(screen.getByLabelText("What happened")).getByText(/^shop-web killed by its memory cap at \d\d:\d\d$/)).toBeTruthy();
    fireEvent.click(screen.getByLabelText("7 days"));
    await flush();
    expect(api.usage).toHaveBeenLastCalledWith("7d");
    expect(screen.getByRole("img", { name: "Network (MB/s)" })).toBeTruthy();
  });

  it("says when containers are not measured, and a refusal", async () => {
    const asleep = fakeApi({ usage: vi.fn(async () => ({ ok: true as const, generation: 1, ...usage([], { containers: false }) })) });
    render(<UsagePage api={asleep} now={() => NOW} />);
    await flush();
    expect(screen.getByText("Nothing is running.")).toBeTruthy();
    expect(screen.getByText(/the Linux VM is not running/)).toBeTruthy();
    cleanup();
    const refused = fakeApi({ usage: vi.fn(async () => ({ ok: false as const, code: "invalid" as const, error: "not now" })) });
    render(<UsagePage api={refused} now={() => NOW} />);
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("not now");
  });
});
