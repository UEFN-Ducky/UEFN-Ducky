/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import LogsPane, {
  LOG_POLL_MS,
  LOG_RESTARTED_TEXT,
  MAX_LOG_LINES,
  type LogsPaneProps,
  type LogsReply,
  type LogsRequest,
} from "./LogsPane";

interface Call {
  req: LogsRequest;
  signal: AbortSignal;
  resolve(reply: LogsReply): void;
}

/** A fetchLogs whose replies the test hands out; `auto` answers every ask at once. */
function fakeLogs(auto?: (req: LogsRequest, n: number) => LogsReply) {
  const calls: Call[] = [];
  const fetchLogs = vi.fn((req: LogsRequest, signal: AbortSignal) => {
    return new Promise<LogsReply>((resolve) => {
      calls.push({ req, signal, resolve });
      if (auto) resolve(auto(req, calls.length));
    });
  });
  return { calls, fetchLogs };
}

const line = (text: string, at = 0) => ({ at, stream: "stdout" as const, text });
const ok = (texts: string[], extra: Partial<Extract<LogsReply, { ok: true }>> = {}): LogsReply => ({
  ok: true,
  lines: texts.map((t, i) => line(t, i + 1)),
  ...extra,
});

const tick = () =>
  act(async () => {
    vi.advanceTimersByTime(LOG_POLL_MS);
  });
const settle = () => act(async () => {});

function mount(props: Partial<LogsPaneProps> & Pick<LogsPaneProps, "fetchLogs">) {
  const all: LogsPaneProps = { rowId: "app-1", kind: "app", running: true, visible: true, ...props };
  const r = render(<LogsPane {...all} />);
  return { ...r, rerender: (p: Partial<LogsPaneProps>) => r.rerender(<LogsPane {...all} {...p} />) };
}

const text = () => screen.getByTestId("logs-text").textContent ?? "";

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("LogsPane", () => {
  it("loads the end then appends what is new", async () => {
    const { calls, fetchLogs } = fakeLogs((req, n) =>
      n === 1 ? ok(["boot", "ready"], { next: "c1" }) : ok([`new ${n}`], { next: `c${n}` }),
    );
    mount({ fetchLogs });
    await settle();
    expect(calls[0].req).toEqual({ rowId: "app-1", offset: -1 });
    expect(text()).toBe("boot\nready\n");
    await tick();
    expect(calls[1].req).toEqual({ rowId: "app-1", next: "c1" });
    expect(text()).toBe("boot\nready\nnew 2\n");
    await tick();
    expect(calls[2].req.next).toBe("c2");
  });

  it("asks with since when there is no cursor, and containers start without since", async () => {
    const { calls, fetchLogs } = fakeLogs((_, n) => (n === 1 ? ok(["a", "b"]) : ok([])));
    mount({ fetchLogs, kind: "container", rowId: "c-1" });
    await settle();
    expect(calls[0].req).toEqual({ rowId: "c-1", offset: -1 });
    await tick();
    expect(calls[1].req).toEqual({ rowId: "c-1", since: 2 });
  });

  it("stops asking when Follow is off, the row stops or the pane hides", async () => {
    const { calls, fetchLogs } = fakeLogs(() => ok([]));
    const m = mount({ fetchLogs });
    await settle();
    await tick();
    expect(calls).toHaveLength(2);

    fireEvent.click(screen.getByLabelText("Follow"));
    await tick();
    await tick();
    expect(calls).toHaveLength(2);
    fireEvent.click(screen.getByLabelText("Follow"));
    await tick();
    expect(calls).toHaveLength(3);

    m.rerender({ running: false });
    await tick();
    await tick();
    expect(calls).toHaveLength(3);
    expect(screen.queryByLabelText("Follow")).toBeNull();

    m.rerender({ running: true, visible: false });
    await tick();
    await tick();
    expect(calls).toHaveLength(3);
  });

  it("aborts the ask in flight when another row is picked", async () => {
    const { calls, fetchLogs } = fakeLogs();
    const m = mount({ fetchLogs });
    expect(calls).toHaveLength(1);
    m.rerender({ rowId: "app-2" });
    expect(calls[0].signal.aborted).toBe(true);
    expect(calls[1].req.rowId).toBe("app-2");
  });

  it("keeps the scroll place when the person scrolled up", async () => {
    const { calls, fetchLogs } = fakeLogs();
    mount({ fetchLogs });
    const pre = screen.getByTestId("logs-text");
    let top = 0;
    Object.defineProperty(pre, "scrollHeight", { configurable: true, get: () => 1000 });
    Object.defineProperty(pre, "clientHeight", { configurable: true, get: () => 100 });
    Object.defineProperty(pre, "scrollTop", { configurable: true, get: () => top, set: (v: number) => (top = v) });

    await act(async () => calls[0].resolve(ok(["a"])));
    expect(top).toBe(1000);

    top = 200;
    fireEvent.scroll(pre);
    await tick();
    await act(async () => calls[1].resolve(ok(["b"])));
    expect(text()).toContain("b");
    expect(top).toBe(200);

    top = 900;
    fireEvent.scroll(pre);
    await tick();
    await act(async () => calls[2].resolve(ok(["c"])));
    expect(top).toBe(1000);
  });

  it("filters lines", async () => {
    const { fetchLogs } = fakeLogs(() => ok(["GET /a 200", "GET /b 404", "vite ready"]));
    mount({ fetchLogs, running: false });
    await settle();
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "get" } });
    expect(text()).toBe("GET /a 200\nGET /b 404\n");
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "" } });
    expect(text()).toBe("GET /a 200\nGET /b 404\nvite ready\n");
  });

  it("drops the oldest past 5,000 lines", async () => {
    const first = Array.from({ length: MAX_LOG_LINES }, (_, i) => `l${i}`);
    const { fetchLogs } = fakeLogs((_, n) => (n === 1 ? ok(first, { next: "x" }) : ok(["tail1", "tail2"], { next: "y" })));
    mount({ fetchLogs });
    await settle();
    await tick();
    const shown = screen.getByTestId("logs-text").children;
    expect(shown).toHaveLength(MAX_LOG_LINES);
    expect(shown[0].textContent).toBe("l2\n");
    expect(shown[shown.length - 1].textContent).toBe("tail2\n");
  });

  it("adds a divider when the log started over", async () => {
    const { fetchLogs } = fakeLogs((_, n) => (n === 1 ? ok(["old"], { next: "a" }) : ok(["fresh"], { restarted: true, next: "b" })));
    mount({ fetchLogs });
    await settle();
    await tick();
    expect(text()).toBe(`old\n${LOG_RESTARTED_TEXT}\nfresh\n`);
    const divider = screen.getByTestId("logs-text").children[1] as HTMLElement;
    expect(divider.dataset.stream).toBe("divider");
  });

  it("shows markup as text", async () => {
    const markup = '<img src=x onerror="alert(1)"><b>bold</b>';
    const { fetchLogs } = fakeLogs(() => ok([markup]));
    mount({ fetchLogs, running: false });
    await settle();
    const pre = screen.getByTestId("logs-text");
    expect(pre.tagName).toBe("PRE");
    expect(pre.hasAttribute("data-no-translate")).toBe(true);
    expect(pre.querySelector("img, b")).toBeNull();
    expect(text()).toBe(`${markup}\n`);
  });

  it("asks once at a time", async () => {
    const { calls, fetchLogs } = fakeLogs();
    mount({ fetchLogs });
    await act(async () => calls[0].resolve(ok(["a"], { next: "n1" })));
    await tick();
    expect(calls).toHaveLength(2);
    await tick();
    await tick();
    expect(calls).toHaveLength(2);
    await act(async () => calls[1].resolve(ok(["b"], { next: "n2" })));
    await tick();
    expect(calls).toHaveLength(3);
    expect(calls[2].req.next).toBe("n2");
  });

  it("shows an error as one line with Retry", async () => {
    const { calls, fetchLogs } = fakeLogs((_, n) => (n === 1 ? { ok: false, error: "engine offline" } : ok(["back"])));
    mount({ fetchLogs });
    await settle();
    expect(screen.getByRole("alert").textContent).toContain("engine offline");
    await tick();
    expect(calls).toHaveLength(1);
    fireEvent.click(screen.getByText("Retry"));
    await settle();
    expect(calls[1].req.offset).toBe(-1);
    expect(text()).toBe("back\n");
  });

  it("clears the view, and a stack asks for the picked service", async () => {
    const { calls, fetchLogs } = fakeLogs(() => ok(["x"]));
    mount({ fetchLogs, kind: "stack", rowId: "s-1", services: ["web", "db"], running: false });
    await settle();
    expect(calls[0].req).toEqual({ rowId: "s-1", service: "web", offset: -1 });
    fireEvent.click(screen.getByText("Clear"));
    expect(text()).toBe("");
    fireEvent.change(screen.getByLabelText("Service"), { target: { value: "db" } });
    await settle();
    expect(calls[1].req).toEqual({ rowId: "s-1", service: "db", offset: -1 });
  });
});
