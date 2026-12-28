/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SandboxMetricPoint, SandboxRow } from "../../types/panel";
import { fixtureRow } from "../../types/sandboxFixtures";
import StatsPane, { HISTORY_SECONDS, axis, formatRate, ioLine, meterTone, peakOf, type MetricsFetch, type PodsFetch, type StatsMark } from "./StatsPane";

afterEach(cleanup);

const NOW = 1_797_000_600;
const row = (id: string, memory: number | null, cpu = 1, over: Partial<SandboxRow> = {}): SandboxRow =>
  fixtureRow({
    id,
    name: id,
    ports: [],
    limits: { memory_mb: 512, cpus: 1, enforced_by: "os" },
    meter: memory === null ? null : { memory_mb: memory, cpu_percent: cpu, at: NOW },
    ...over,
  });

const points = (n: number, mem: number): SandboxMetricPoint[] =>
  Array.from({ length: n }, (_, i) => ({ at: NOW - (n - i) * 5, memory_mb: mem + i, cpu_percent: 10 + i }));

function fakeMetrics(series: Record<string, SandboxMetricPoint[]>) {
  return vi.fn<MetricsFetch>(async () => ({ ok: true as const, generation: 1, series }));
}

const flush = () => act(async () => {});

describe("StatsPane", () => {
  it("shows CPU and memory with the cap bar", () => {
    render(<StatsPane rows={[row("api", 212, 12)]} />);
    const meter = screen.getByTestId("meter-api");
    expect(meter.textContent).toContain("CPU 12% · 212 MB of 512 MB");
    const bar = within(meter).getByRole("meter");
    expect(bar.getAttribute("aria-valuenow")).toBe("212");
    expect(bar.getAttribute("aria-valuemax")).toBe("512");
  });

  it("says so when there is nothing to measure", () => {
    render(<StatsPane rows={[]} />);
    expect(screen.getByRole("status").textContent).toContain("Nothing to measure now.");
  });

  it("shows the number alone without a cap", () => {
    render(<StatsPane rows={[row("api", 212, 12, { limits: undefined })]} />);
    const meter = screen.getByTestId("meter-api");
    expect(meter.textContent).toContain("CPU 12% · 212 MB");
    expect(meter.textContent).not.toContain(" of ");
    expect(within(meter).queryByRole("meter")).toBeNull();
  });

  it("colours a row near its cap", () => {
    expect(meterTone(400, 512)).toBe("ok");
    expect(meterTone(410, 512)).toBe("warn");
    expect(meterTone(461, 512)).toBe("high");
    render(<StatsPane rows={[row("calm", 100), row("warm", 420), row("hot", 490, 3, { ports: [3000] })]} />);
    expect(screen.getByTestId("meter-calm").dataset.tone).toBe("ok");
    expect(screen.getByTestId("meter-warm").dataset.tone).toBe("warn");
    expect(screen.getByTestId("meter-hot").dataset.tone).toBe("high");
    expect(screen.getByTestId("meter-hot").textContent).toBe("running · :3000 · CPU 3% · 490 MB of 512 MB");
    // 471 of 512 is 92%: red from 90%.
    expect(meterTone(471, 512)).toBe("high");
  });

  it("sorts by memory", () => {
    const { container } = render(<StatsPane rows={[row("a", 100), row("b", 300), row("c", null), row("d", 200)]} />);
    const order = () => [...container.querySelectorAll("[data-testid^='row-']")].map((e) => e.getAttribute("data-testid"));
    expect(order()).toEqual(["row-a", "row-b", "row-c", "row-d"]);
    fireEvent.change(screen.getByLabelText("Sort"), { target: { value: "memory" } });
    expect(order()).toEqual(["row-b", "row-d", "row-a", "row-c"]);
  });

  it("shows the totals line", () => {
    const rows = [
      row("box", null, 0, { kind: "sandbox" }),
      row("api", 1500, 9, { parent_id: "box" }),
      row("db", 650, 5, { parent_id: "box" }),
    ];
    render(<StatsPane rows={rows} os="windows" vmMemoryMb={1946} pcFreeMb={9421} />);
    expect(screen.getByTestId("stats-totals").textContent).toBe(
      "Sandboxes: 2.1 GB, 14% CPU · Linux VM (shared with your own WSL) 1.9 GB · PC 9.2 GB free",
    );
    // The sandbox header shows its children's sums.
    expect(screen.getByTestId("meter-box").textContent).toContain("CPU 14% · 2.1 GB");
    render(<StatsPane rows={[row("x", 100)]} os="linux" vmMemoryMb={1024} />);
    expect(screen.getAllByTestId("stats-totals")[1].textContent).toBe("Sandboxes: 100 MB, 1% CPU · Linux VM 1 GB");
  });

  it("draws two charts for the selected row", async () => {
    const metrics = fakeMetrics({ api: points(4, 200) });
    const { container } = render(
      <StatsPane rows={[row("api", 203)]} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />,
    );
    await flush();
    const page = screen.getByTestId("stats-page");
    expect(within(page).getByRole("img", { name: "Memory (MB)" })).toBeTruthy();
    expect(within(page).getByRole("img", { name: "CPU (%)" })).toBeTruthy();
    expect(page.textContent).toMatch(/peak 203 MB at \d\d:\d\d · 13% CPU · cap 512 MB, 1 core/);
    expect(container.querySelectorAll("polyline")).toHaveLength(2);
    // Under half of its cap: no cap line.
    expect(page.textContent).not.toContain("cap 512 MBcap");
  });

  it("draws the cap a service is near, and the peak of a stack together", async () => {
    const rows = [row("shop", null, 0, { kind: "stack", limits: undefined }), row("api", 5, 1, { parent_id: "shop" }), row("db", 6, 1, { parent_id: "shop" })];
    const metrics = fakeMetrics({ api: points(3, 400), db: points(3, 50) });
    render(<StatsPane rows={rows} selectedId="shop" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    const memory = within(screen.getByTestId("stats-page")).getByRole("img", { name: "Memory (MB)" });
    expect(memory.textContent).toContain("api cap 512 MB");
    expect(screen.getByTestId("stats-page").textContent).toContain("caps: api 512 MB, db 512 MB");
    expect(peakOf([points(3, 400), points(3, 50)], "memory_mb")?.value).toBe(454);
  });

  it("draws network and disk under them, a stack's services together", async () => {
    const MB = 1024 * 1024;
    const io = (n: number) => points(3, 100).map((p) => ({ ...p, net_in: n * MB, net_out: null, disk_read: 0, disk_write: 2048 }));
    const rows = [row("shop", null, 0, { kind: "stack" }), row("api", 5, 1, { parent_id: "shop" }), row("db", 6, 1, { parent_id: "shop" })];
    render(<StatsPane rows={rows} selectedId="shop" detailPage="stats" metrics={fakeMetrics({ api: io(2), db: io(1) })} now={() => NOW} />);
    await flush();
    const page = within(screen.getByTestId("stats-page"));
    expect(page.getAllByRole("img").map((e) => e.getAttribute("aria-label"))).toEqual(["Memory (MB)", "CPU (%)", "Network (MB/s)", "Disk (KB/s)"]);
    expect(page.queryByTestId("io-unknown")).toBeNull();
    expect(ioLine([io(2), io(1)], "net_in").map((p) => p.value / MB)).toEqual([3, 3, 3]);
    expect(ioLine([io(2)], "net_out")).toEqual([]);
  });

  it("says network and disk are not known, never 0", async () => {
    render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={fakeMetrics({ api: points(2, 100) })} now={() => NOW} />);
    await flush();
    expect(screen.getByTestId("io-unknown").textContent).toBe("Network and Disk: not known here.");
    expect([null, undefined, 0, 512, 20_480, 314_573, 2_202_010].map(formatRate)).toEqual(["—", "—", "0 B/s", "512 B/s", "20 KB/s", "0.3 MB/s", "2.1 MB/s"]);
  });

  it("marks a memory kill on the line", async () => {
    const marks: Record<string, StatsMark[]> = { api: [{ at: NOW - 60, name: "ducky-1a2b3c4d-api", what: "killed" }, { at: NOW - 90_000, name: "api", what: "start" }] };
    const metrics = vi.fn<MetricsFetch>(async () => ({ ok: true as const, generation: 1, series: { api: points(2, 100) }, marks }));
    const { container } = render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    expect(screen.getByTestId("marks").textContent).toMatch(/^api killed by its memory cap at \d\d:\d\d$/);
    // On the memory and the CPU chart; the start is older than the range.
    expect(container.querySelectorAll("[data-mark=killed]")).toHaveLength(2);
    expect(container.querySelectorAll("[data-mark=start]")).toHaveLength(0);
  });

  it("rounds an axis a little above what it shows", () => {
    expect(axis(512, 100)).toEqual([0, 200, 400, 600]);
    expect(axis(3, 100)).toEqual([0, 25, 50, 75, 100]);
    expect(axis(1500, 100)).toEqual([0, 500, 1000, 1500]);
  });

  it("draws one line per service for a stack", async () => {
    const rows = [row("shop", null, 0, { kind: "stack" }), row("api", 5, 1, { parent_id: "shop" }), row("db", 6, 1, { parent_id: "shop" })];
    const metrics = fakeMetrics({ api: points(3, 100), db: points(3, 50) });
    render(<StatsPane rows={rows} selectedId="shop" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    expect(metrics).toHaveBeenCalledWith(["api", "db"], NOW - HISTORY_SECONDS, "10m");
    expect(screen.getAllByText("api", { selector: "figcaption span" })).toHaveLength(2);
    expect(screen.getAllByText("db", { selector: "figcaption span" })).toHaveLength(2);
  });

  it("asks for history only on the Stats page", async () => {
    const metrics = fakeMetrics({ api: points(2, 100) });
    const rows = [row("api", 100)];
    const { rerender } = render(<StatsPane rows={rows} selectedId="api" detailPage="logs" metrics={metrics} tick={0} />);
    await flush();
    expect(metrics).not.toHaveBeenCalled();
    rerender(<StatsPane rows={rows} selectedId="api" detailPage="stats" metrics={metrics} tick={0} now={() => NOW} />);
    await flush();
    expect(metrics).toHaveBeenCalledTimes(1);
    expect(metrics).toHaveBeenCalledWith(["api"], NOW - HISTORY_SECONDS, "10m");
    // The shell's 5 s tick asks again; there is no timer of its own.
    rerender(<StatsPane rows={rows} selectedId="api" detailPage="stats" metrics={metrics} tick={1} now={() => NOW} />);
    await flush();
    expect(metrics).toHaveBeenCalledTimes(2);
    rerender(<StatsPane rows={rows} selectedId="api" detailPage="logs" metrics={metrics} tick={2} />);
    await flush();
    expect(metrics).toHaveBeenCalledTimes(2);
  });

  it("switches the range", async () => {
    const metrics = fakeMetrics({ api: points(3, 100) });
    const rows = [row("api", 100)];
    render(<StatsPane rows={rows} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    const radios = screen.getAllByRole("radio") as HTMLInputElement[];
    expect(radios.map((r) => r.value)).toEqual(["10m", "1h", "24h", "7d"]);
    expect(radios[0].checked).toBe(true);
    fireEvent.click(screen.getByLabelText("24 hours"));
    await flush();
    expect(metrics).toHaveBeenLastCalledWith(["api"], NOW - 86400, "24h");
    expect((screen.getByLabelText("24 hours") as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByLabelText("1 hour"));
    await flush();
    expect(metrics).toHaveBeenLastCalledWith(["api"], NOW - 3600, "1h");
    fireEvent.click(screen.getByLabelText("7 days"));
    await flush();
    expect(metrics).toHaveBeenLastCalledWith(["api"], NOW - 604800, "7d");
    expect(metrics).toHaveBeenCalledTimes(4);
  });

  it("shows the history note", async () => {
    const note = "kept in memory: it starts again when Ducky restarts";
    const metrics = vi.fn<MetricsFetch>(async () => ({ ok: true as const, generation: 1, series: { api: points(2, 100) }, history_note: note }));
    render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    expect(screen.getByTestId("history-note").textContent).toBe(note);
    cleanup();
    render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={fakeMetrics({ api: points(2, 100) })} now={() => NOW} />);
    await flush();
    expect(screen.queryByTestId("history-note")).toBeNull();
  });

  it("a late answer for the old range is dropped", async () => {
    const waiting: Array<(v: Awaited<ReturnType<MetricsFetch>>) => void> = [];
    const metrics = vi.fn<MetricsFetch>(() => new Promise((resolve) => waiting.push(resolve)));
    render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    fireEvent.click(screen.getByLabelText("24 hours"));
    await flush();
    expect(waiting).toHaveLength(2);
    // The 24-hour answer comes first, then the 10-minute one arrives late.
    await act(async () => waiting[1]({ ok: true, generation: 1, series: { api: points(2, 1400) } }));
    await act(async () => waiting[0]({ ok: true, generation: 1, series: { api: points(2, 100) } }));
    const page = screen.getByTestId("stats-page");
    expect((screen.getByLabelText("24 hours") as HTMLInputElement).checked).toBe(true);
    expect(page.textContent).toMatch(/peak 1\.4 GB at \d\d:\d\d · 11% CPU/);
  });

  it("lists a cluster's pods", async () => {
    let fail = true;
    const pods = vi.fn<PodsFetch>(async () => {
      if (fail) throw new Error("the cluster is not answering");
      return [
        { name: "api-7d9", cpu_percent: 22, memory_mb: 610 },
        { name: "worker-1", memory_mb: 120 },
        { name: "init-x" },
      ];
    });
    const cluster = row("kube", 900, 30, { kind: "cluster" });
    render(<StatsPane rows={[cluster]} selectedId="kube" detailPage="stats" metrics={fakeMetrics({ kube: points(2, 900) })} pods={pods} now={() => NOW} />);
    await flush();
    expect(pods).toHaveBeenCalledWith("kube", expect.any(AbortSignal));
    fail = false;
    fireEvent.click(screen.getByText("Retry"));
    await flush();
    const cells = [...screen.getByTestId("pods").querySelectorAll("tbody tr")].map((tr) => [...tr.children].map((td) => td.textContent));
    expect(cells).toEqual([
      ["api-7d9", "22%", "610 MB"],
      ["worker-1", "—", "120 MB"],
      ["init-x", "—", "—"],
    ]);
    cleanup();
    // Not a cluster: no pod table and no pod read.
    pods.mockClear();
    render(<StatsPane rows={[row("api", 100)]} selectedId="api" detailPage="stats" metrics={fakeMetrics({ api: points(2, 100) })} pods={pods} now={() => NOW} />);
    await flush();
    expect(pods).not.toHaveBeenCalled();
    expect(screen.queryByTestId("pods")).toBeNull();
  });

  it("shows a dash for a missing figure", () => {
    render(
      <StatsPane
        rows={[row("new", null), row("old", 300, 4, { state: "stopped", stale: true }), row("free", null, 0, { limits: undefined })]}
      />,
    );
    expect(screen.getByTestId("meter-new").textContent).toContain("CPU — · — of 512 MB");
    expect(screen.getByTestId("meter-old").textContent).toContain("CPU — · — of 512 MB");
    expect(screen.getByTestId("meter-free").textContent).toContain("CPU — · —");
    expect(screen.getByTestId("meter-new").textContent).not.toMatch(/\b0%|\b0 MB/);
    expect(screen.getByTestId("stats-totals").textContent).toBe("Sandboxes: —");
  });
});
