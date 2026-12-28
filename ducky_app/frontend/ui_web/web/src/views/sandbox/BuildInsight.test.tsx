/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import BuildInsight, { linePoints, timeText, type BuildInsightApi, type Insight, type InsightReply, type InsightStep, type RecentBuild } from "./BuildInsight";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const step = (over: Partial<InsightStep>): InsightStep => ({ stage: "app", number: 1, line: null, text: "FROM node:24", kind: "pull", seconds: 0.2, cached: null, error: null, ...over });

const insight = (over: Partial<Insight> = {}): Insight => ({
  build: 20,
  tag: "app:dev",
  result: "succeeded",
  seconds: 96,
  timed: true,
  parallel: false,
  steps: [step({}), step({ number: 2, line: 2, text: "RUN npm ci", kind: "run", seconds: 1, cached: true }), step({ number: 3, line: 3, text: "COPY . .", kind: "copy", seconds: 94.8, cached: false })],
  all_cached: false,
  miss: { step: 2, files: ["README.md"], again: 1, seconds: 94.8, text: "COPY . . missed the cache: README.md changed; 1 step ran again, 95 s" },
  compare: { build: 19, seconds: 50, difference: 46, slower: [{ text: "COPY . .", before: 48, after: 94.8 }] },
  bases: [{ name: "node:24", digest: "sha256:ab" }],
  downloads: [],
  dockerfile: null,
  log: [
    { at: 0.1, step: 1, text: "added 120 packages" },
    { at: 1, step: 2, text: "copied" },
  ],
  log_truncated: false,
  ...over,
});

const recent = (count: number): RecentBuild[] => Array.from({ length: count }, (_, i) => ({ build: i + 1, seconds: 10 + i, result: i === 3 ? "failed" : "succeeded", started: i }));
const reply = (over: Partial<Insight> = {}, more: Partial<InsightReply> = {}) => ({ ok: true as const, insight: insight(over), note_text: null, recent: recent(20), ...more });
const settle = () => act(async () => {});

async function mount(api: BuildInsightApi, extra: { copy?: (text: string) => Promise<boolean> } = {}) {
  const out = render(<BuildInsight api={api} jobId="job-1" pollMs={1000} {...extra} />);
  await settle();
  return out;
}

describe("BuildInsight", () => {
  it("marks the failing line with the error under it", async () => {
    const lines = ["FROM node:24", "WORKDIR /app", "RUN npm ci"];
    await mount({ insight: async () => reply({ result: "failed", dockerfile: { path: "work/app/Dockerfile", lines, failed_line: 3, error: "lock file is out of date" } }) });
    const file = screen.getByRole("region", { name: "Dockerfile" });
    const marked = within(file).getAllByRole("listitem").filter((li) => li.getAttribute("aria-current") === "true");
    expect(marked).toHaveLength(1);
    expect(marked[0].textContent).toContain("RUN npm ci");
    expect(within(marked[0]).getByRole("alert").textContent).toBe("lock file is out of date");
    expect(file.textContent).toContain("work/app/Dockerfile, line 3");
  });

  it("draws a cached step pale and the longest one full", async () => {
    await mount({ insight: async () => reply() });
    const bars = screen.getAllByTestId("step-bar");
    expect(bars.map((b) => b.className.includes("pale"))).toEqual([false, true, false]);
    expect(bars[2].style.width).toBe("100%");
    expect(screen.getByTestId("why").textContent).toContain("README.md changed");
    expect(screen.getByTestId("compare").textContent).toContain("46 s longer than build 19");
  });

  it("draws the last 20 builds", async () => {
    const { container } = await mount({ insight: async () => reply() });
    expect(container.querySelectorAll("circle")).toHaveLength(20);
    expect(container.querySelectorAll('circle[data-result="failed"]')).toHaveLength(1);
    expect(screen.getByRole("img").getAttribute("aria-label")).toContain("29 s");
    const points = linePoints(recent(20), 320, 48);
    expect(points[0].x).toBeLessThan(points[19].x);
    expect(points[19].y).toBe(4);
    expect(linePoints(recent(1), 320, 48)).toEqual([{ x: 160, y: 4 }]);
  });

  it("unfolds a step to its own lines", async () => {
    await mount({ insight: async () => reply() });
    const row = screen.getByRole("button", { name: /RUN npm ci/ });
    expect(row.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(row);
    const item = row.closest("li")!;
    expect(item.textContent).toContain("added 120 packages");
    expect(item.textContent).not.toContain("copied");
    expect(item.textContent).toContain("Dockerfile line 2");
    fireEvent.click(row);
    expect(item.textContent).not.toContain("added 120 packages");
  });

  it("grows while the build runs, then stops asking", async () => {
    vi.useFakeTimers();
    const first = reply({ result: "running", miss: null, compare: null });
    const second = reply({ log: [...first.insight.log, { at: 90, step: 2, text: "last line" }] });
    const ask = vi.fn().mockResolvedValueOnce(first).mockResolvedValue(second);
    await mount({ insight: ask });
    expect(screen.queryByText("last line")).toBeNull();
    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    expect(screen.getByText("last line")).toBeTruthy();
    await act(async () => void (await vi.advanceTimersByTimeAsync(5000)));
    expect(ask).toHaveBeenCalledTimes(2);
  });

  it("copies the log and says when it couldn't", async () => {
    const copy = vi.fn().mockResolvedValueOnce(true).mockResolvedValueOnce(false);
    await mount({ insight: async () => reply() }, { copy });
    fireEvent.click(screen.getByRole("button", { name: "Copy log" }));
    await settle();
    expect(copy).toHaveBeenCalledWith("added 120 packages\ncopied");
    expect(screen.getByRole("status").textContent).toBe("Copied.");
    fireEvent.click(screen.getByRole("button", { name: "Copy log" }));
    await settle();
    expect(screen.getByRole("status").textContent).toContain("could not be copied");
  });

  it("shows a refusal and asks again", async () => {
    const ask = vi.fn().mockResolvedValueOnce({ ok: false, code: "not_found", error: "No build 'job-1' in the Sandbox tab." }).mockResolvedValue(reply());
    await mount({ insight: ask });
    expect(screen.getByRole("alert").textContent).toContain("No build 'job-1'");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await settle();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getAllByTestId("step-bar")).toHaveLength(3);
  });

  it("says so when a build has no times", async () => {
    await mount({ insight: async () => reply({ timed: false, miss: null, compare: null, steps: [step({ seconds: null })] }) });
    expect(screen.queryByTestId("step-bar")).toBeNull();
    expect(screen.getByText("This build was recorded without times.")).toBeTruthy();
    expect([timeText(null), timeText(0.44), timeText(125)]).toEqual(["no time", "0.4 s", "2 min 05 s"]);
  });
});
