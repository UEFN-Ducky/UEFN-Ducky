/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SandboxMetricPoint, SandboxRow } from "../../types/panel";
import { fixtureRow } from "../../types/sandboxFixtures";
import StatsPane, { HISTORY_SECONDS, meterTone, type MetricsFetch } from "./StatsPane";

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
    expect(meterTone(487, 512)).toBe("high");
    render(<StatsPane rows={[row("calm", 100), row("warm", 420), row("hot", 490, 3, { ports: [3000] })]} />);
    expect(screen.getByTestId("meter-calm").dataset.tone).toBe("ok");
    expect(screen.getByTestId("meter-warm").dataset.tone).toBe("warn");
    expect(screen.getByTestId("meter-hot").dataset.tone).toBe("high");
    expect(screen.getByTestId("meter-hot").textContent).toBe("running · :3000 · CPU 3% · 490 MB of 512 MB");
    // 471 of 512 is 92%: amber, red only from 95%.
    expect(meterTone(471, 512)).toBe("warn");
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
    expect(screen.getAllByTestId("stats-totals")[1].textContent).toBe("Sandboxes: 100 MB, 1% CPU · Linux VM 1.0 GB");
  });

  it("draws two charts for the selected row", async () => {
    const metrics = fakeMetrics({ api: points(4, 200) });
    const { container } = render(
      <StatsPane rows={[row("api", 203)]} selectedId="api" detailPage="stats" metrics={metrics} now={() => NOW} />,
    );
    await flush();
    const page = screen.getByTestId("stats-page");
    expect(page.querySelectorAll("figure.rich-chart")).toHaveLength(2);
    expect(page.textContent).toContain("CPU (last 10 minutes)");
    expect(page.textContent).toContain("Memory (last 10 minutes)");
    expect(page.textContent).toContain("Peak 13% CPU · 203 MB · cap 1 CPU, 512 MB");
    expect(container.querySelectorAll("polyline, path").length).toBeGreaterThan(0);
  });

  it("draws one line per service for a stack", async () => {
    const rows = [row("shop", null, 0, { kind: "stack" }), row("api", 5, 1, { parent_id: "shop" }), row("db", 6, 1, { parent_id: "shop" })];
    const metrics = fakeMetrics({ api: points(3, 100), db: points(3, 50) });
    render(<StatsPane rows={rows} selectedId="shop" detailPage="stats" metrics={metrics} now={() => NOW} />);
    await flush();
    expect(metrics).toHaveBeenCalledWith(["api", "db"], NOW - HISTORY_SECONDS);
    expect(screen.getAllByText("api", { selector: ".rich-chart-legend-item" })).toHaveLength(2);
    expect(screen.getAllByText("db", { selector: ".rich-chart-legend-item" })).toHaveLength(2);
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
    expect(metrics).toHaveBeenCalledWith(["api"], NOW - HISTORY_SECONDS);
    // The shell's 5 s tick asks again; there is no timer of its own.
    rerender(<StatsPane rows={rows} selectedId="api" detailPage="stats" metrics={metrics} tick={1} now={() => NOW} />);
    await flush();
    expect(metrics).toHaveBeenCalledTimes(2);
    rerender(<StatsPane rows={rows} selectedId="api" detailPage="logs" metrics={metrics} tick={2} />);
    await flush();
    expect(metrics).toHaveBeenCalledTimes(2);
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
