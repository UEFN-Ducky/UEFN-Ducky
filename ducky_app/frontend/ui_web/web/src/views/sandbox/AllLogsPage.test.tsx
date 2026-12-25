/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import AllLogsPage, { ALL_LOGS_POLL_MS, FILTERS_KEY, ROWS_DRAWN, whenSeconds, type AllLogsFilter, type AllLogsPageApi, type AllLogsReply, type LogSource } from "./AllLogsPage";
import type { LogSaveRequest } from "./LogsPane";

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => null }));

const NOW = new Date(2026, 11, 24, 12, 0, 0).getTime();
const T = NOW / 1000 - 600;

const source = (id: string, name: string, group = "", extra: Partial<LogSource> = {}): LogSource => ({ id, name, group, kind: "container", chat: "a", running: true, ...extra });
const SOURCES = [
  source("shop-web-1", "web", "shop"),
  source("shop-db-1", "db", "shop", { running: false }),
  source("redis", "redis"),
  source("image-build-a-1", "build api:1", "", { kind: "build", running: false }),
];
const line = (id: string, text: string, at: number) => ({ at, stream: "stdout" as const, text, source: id, name: SOURCES.find((s) => s.id === id)!.name });
const FIRST = [line("shop-web-1", "GET /cart", T), line("shop-db-1", "error: slow query", T + 1), line("redis", "ready", T + 2)];

function fakeApi(later: () => AllLogsReply = () => ({ ok: true, items: [], sources: SOURCES, next_cursor: "c2" })) {
  const reads: [string, number, AllLogsFilter][] = [];
  const api = {
    read: vi.fn(async (cursor: string, limit: number, filter: AllLogsFilter): Promise<AllLogsReply> => {
      reads.push([cursor, limit, filter]);
      if (cursor) return later();
      return { ok: true, items: FIRST.filter((l) => !filter.sources || filter.sources.includes(l.source)), sources: SOURCES, next_cursor: "c1" };
    }),
    save: vi.fn(async (_req: LogSaveRequest, _signal: AbortSignal) => ({ ok: true as const, path: "/logs/all-logs.log", lines: 1, bytes: 20 })),
  } satisfies AllLogsPageApi;
  return { api, reads };
}

const settle = () => act(async () => {});
const shownRows = () => screen.queryAllByRole("row").map((r) => within(r).getAllByRole("cell").map((c) => c.textContent));
const messages = () => shownRows().map((cells) => cells[cells.length - 1]);

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(NOW);
  localStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("AllLogsPage", () => {
  it("shows time, source and message, and a row opens to its full text", async () => {
    const { api, reads } = fakeApi();
    render(<AllLogsPage api={api} />);
    await settle();
    expect(reads[0][2]).toEqual({});
    expect(shownRows()).toEqual([
      ["11:50:00", "web", "GET /cart"],
      ["11:50:01", "db", "error: slow query"],
      ["11:50:02", "redis", "ready"],
    ]);
    fireEvent.click(screen.getByLabelText("Times"));
    expect(shownRows()[0]).toEqual(["web", "GET /cart"]);
    const expand = screen.getAllByLabelText("Full text")[1];
    fireEvent.click(expand);
    expect(expand.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getAllByRole("row")[1].hasAttribute("data-open")).toBe(true);
  });

  it("says that it loads, and what shows here once it is empty", async () => {
    const { api } = fakeApi();
    let answer: (r: AllLogsReply) => void = () => {};
    api.read.mockImplementationOnce(() => new Promise<AllLogsReply>((r) => (answer = r)));
    render(<AllLogsPage api={api} />);
    expect(screen.getByRole("status").textContent).toBe("Loading the logs…");
    await act(async () => answer({ ok: true, items: [], sources: [], next_cursor: "c1" }));
    expect(screen.getByRole("status").textContent).toContain("No logs yet. What an app, a container or a build writes shows up here.");
  });

  it("picking a stack picks its services", async () => {
    const { api, reads } = fakeApi();
    render(<AllLogsPage api={api} />);
    await settle();
    const stack = screen.getByRole("group", { name: "Stack shop" });
    fireEvent.click(within(stack).getByText("shop"));
    await settle();
    expect(reads[reads.length - 1]).toEqual(["", 500, { sources: ["shop-web-1", "shop-db-1"] }]);
    expect(messages()).toEqual(["GET /cart", "error: slow query"]);
    // One service can be taken out again, and Everything goes back to all.
    fireEvent.click(within(stack).getByText("web"));
    await settle();
    expect(messages()).toEqual(["error: slow query"]);
    fireEvent.click(screen.getByText("Everything"));
    await settle();
    expect(messages()).toHaveLength(3);
  });

  it("adds what is new in time order, from the cursor on", async () => {
    const { api, reads } = fakeApi(() => ({ ok: true, items: [line("shop-web-1", "between", T + 1.5)], sources: SOURCES, next_cursor: "c2" }));
    render(<AllLogsPage api={api} />);
    await settle();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ALL_LOGS_POLL_MS);
    });
    expect(reads[1][0]).toBe("c1");
    expect(messages()).toEqual(["GET /cart", "error: slow query", "between", "ready"]);
    fireEvent.click(screen.getByLabelText("Follow"));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ALL_LOGS_POLL_MS * 3);
    });
    expect(reads).toHaveLength(2);
  });

  it("a saved filter comes back", async () => {
    const { api, reads } = fakeApi();
    const first = render(<AllLogsPage api={api} />);
    await settle();
    fireEvent.click(within(screen.getByRole("group", { name: "Stack shop" })).getByText("shop"));
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "error" } });
    const from = screen.getByLabelText("From");
    fireEvent.change(from, { target: { value: "42m" } });
    fireEvent.keyDown(from, { key: "Enter" });
    fireEvent.change(screen.getByLabelText("Filter name"), { target: { value: "shop errors" } });
    fireEvent.click(screen.getByText("Save filter"));
    await settle();
    first.unmount();

    render(<AllLogsPage api={api} />);
    await settle();
    expect(messages()).toHaveLength(3);
    fireEvent.click(screen.getByText("shop errors"));
    await settle();
    expect(reads[reads.length - 1][2]).toEqual({ sources: ["shop-web-1", "shop-db-1"], since: "42m" });
    expect((screen.getByLabelText("From") as HTMLInputElement).value).toBe("42m");
    expect(messages()).toEqual(["error: slow query"]);
    fireEvent.click(screen.getByLabelText("Forget shop errors"));
    expect(JSON.parse(localStorage.getItem(FILTERS_KEY)!)).toEqual([]);
  });

  it("Clear hides, it does not delete", async () => {
    const { api } = fakeApi(() => ({ ok: true, items: [line("redis", "after", NOW / 1000 + 1)], sources: SOURCES, next_cursor: "c2" }));
    render(<AllLogsPage api={api} />);
    await settle();
    fireEvent.click(screen.getByText("Clear"));
    expect(messages()).toEqual([]);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ALL_LOGS_POLL_MS);
    });
    expect(messages()).toEqual(["after"]);
    fireEvent.click(screen.getByText("Show them"));
    expect(messages()).toEqual(["GET /cart", "error: slow query", "ready", "after"]);

    // Up to a chosen time.
    const upTo = screen.getByLabelText("Clear up to");
    const iso = new Date((T + 0.5) * 1000);
    expect(whenSeconds("10m", NOW)).toBe(T);
    expect(whenSeconds(iso.toISOString())).toBe(T + 0.5);
    fireEvent.change(upTo, { target: { value: "9m58s" } });
    fireEvent.keyDown(upTo, { key: "Enter" });
    // The clock moved on by one poll (2 s): everything up to T + 4 is hidden.
    expect(messages()).toEqual(["after"]);
  });

  it("finds across sources and saves the lines shown", async () => {
    const { api } = fakeApi();
    render(<AllLogsPage api={api} />);
    await settle();
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "slow" } });
    fireEvent.click(screen.getByText("Save shown lines"));
    await settle();
    expect(api.save.mock.calls[0][0]).toEqual({ rowId: "", name: "all-logs", times: true, lines: ["11:50:01 db: error: slow query"] });
    expect(screen.getByRole("status").textContent).toContain("all-logs.log");
  });

  it("draws the end of a long log, and reaches back for a match", async () => {
    const many = Array.from({ length: ROWS_DRAWN + 50 }, (_, i) => line("redis", i === 3 ? "needle" : `l${i}`, T + i / 1000));
    const read = async (): Promise<AllLogsReply> => ({ ok: true, items: many, sources: SOURCES, next_cursor: "c1" });
    render(<AllLogsPage api={{ read }} />);
    await settle();
    expect(document.querySelectorAll('[role="row"]')).toHaveLength(ROWS_DRAWN);
    fireEvent.click(screen.getByLabelText("Find"));
    fireEvent.change(screen.getByLabelText("Find in the log"), { target: { value: "needle" } });
    expect(screen.getByText("needle").hasAttribute("data-current")).toBe(true);
  });

  it("says why a source or the whole view can't be read", async () => {
    const stopped = SOURCES.map((s) => (s.kind === "container" ? { ...s, error: "The sandbox VM is stopped." } : s));
    let reply: AllLogsReply = { ok: false, error: "engine offline" };
    render(<AllLogsPage api={{ read: async () => reply }} />);
    await settle();
    expect(screen.getByRole("alert").textContent).toContain("engine offline");
    reply = { ok: true, items: [], sources: stopped, next_cursor: "c1" };
    fireEvent.click(screen.getByText("Retry"));
    await settle();
    expect(screen.getByText(/The sandbox VM is stopped/).textContent).toBe("web, db, redis: The sandbox VM is stopped.");
  });
});
