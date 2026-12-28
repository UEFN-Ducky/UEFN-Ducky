/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import LogsPane, {
  LOG_POLL_MS,
  LOG_RESTARTED_TEXT,
  MAX_LOG_LINES,
  followLogSave,
  lineTime,
  parseWhen,
  runsAway,
  searchLines,
  type LogsPaneProps,
  type LogsReply,
  type LogsRequest,
} from "./LogsPane";

const panel = vi.hoisted(() => ({ open_external_url: vi.fn(async () => {}) }));
vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => panel }));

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

  it("says that it loads, and that there is nothing yet", async () => {
    const { calls, fetchLogs } = fakeLogs();
    mount({ fetchLogs });
    expect(screen.getByRole("status").textContent).toBe("Loading the log…");
    calls[0].resolve(ok([]));
    await settle();
    expect(screen.getByRole("status").textContent).toBe("No lines yet.");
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

  it("shows each line's time in the person's zone, and none where the log keeps none", async () => {
    const at = new Date(2026, 11, 24, 11, 2, 3).getTime() / 1000;
    const { fetchLogs } = fakeLogs(() => ({ ok: true, lines: [line("GET /cart", at), { ...line("no stamp", at), timed: false }] }));
    mount({ fetchLogs, kind: "container", running: false });
    await settle();
    expect(text()).toBe("GET /cart\nno stamp\n");
    fireEvent.click(screen.getByLabelText("Times"));
    expect(text()).toMatch(/^(2026-12-24 )?11:02:03 GET \/cart\n--:--:-- no stamp\n$/);
    expect(lineTime({ at }, new Date(2026, 11, 24, 20))).toBe("11:02:03");
    expect(lineTime({ at }, new Date(2026, 11, 25))).toBe("2026-12-24 11:02:03");
  });

  it("finds without hiding lines, and Enter and Shift+Enter jump round", async () => {
    const { fetchLogs } = fakeLogs(() => ok(["boot", "error: a, then a warn", "quiet", "Error again"]));
    mount({ fetchLogs, running: false });
    await settle();
    fireEvent.click(screen.getByLabelText("Find"));
    fireEvent.click(screen.getByLabelText("Regex"));
    const box = screen.getByLabelText("Find in the log");
    fireEvent.change(box, { target: { value: "error|warn" } });
    const pre = screen.getByTestId("logs-text");
    const current = () => [...pre.querySelectorAll("mark")].findIndex((m) => m.hasAttribute("data-current"));
    expect(text()).toBe("boot\nerror: a, then a warn\nquiet\nError again\n");
    expect([...pre.querySelectorAll("mark")].map((m) => m.textContent)).toEqual(["error", "warn", "Error"]);
    expect(screen.getByText("match 1 of 3")).toBeTruthy();
    fireEvent.keyDown(box, { key: "Enter" });
    expect(current()).toBe(1);
    fireEvent.keyDown(box, { key: "Enter" });
    fireEvent.keyDown(box, { key: "Enter" });
    expect(current()).toBe(0);
    fireEvent.keyDown(box, { key: "Enter", shiftKey: true });
    expect(screen.getByText("match 3 of 3")).toBeTruthy();
    fireEvent.click(screen.getByLabelText("Match case"));
    expect(pre.querySelectorAll("mark")).toHaveLength(2);
  });

  it("says what is wrong with a regex and keeps the lines", async () => {
    const { fetchLogs } = fakeLogs(() => ok(["a", "b"]));
    mount({ fetchLogs, running: false });
    await settle();
    fireEvent.click(screen.getByLabelText("Regex"));
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "(a" } });
    expect(screen.getByRole("alert").textContent).toMatch(/regular expression|group/i);
    expect(text()).toBe("a\nb\n");
    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "(a+)+$" } });
    expect(screen.getByRole("alert").textContent).toContain("freeze");
    expect(text()).toBe("a\nb\n");
  });

  it("refuses a regex that can run away and stops a search at its time", () => {
    for (const bad of ["(a+)+", "(a|aa)*$", "((x*)y){2,}", "(?:\\d+){3}"]) expect(runsAway(bad), bad).toBe(true);
    for (const good of ["error|warn", "(GET|POST) /", "(abc)+", "[(+)]+x", "\\(a+\\)+", "\\d{4}-\\d+"]) expect(runsAway(good), good).toBe(false);
    const lines = Array.from({ length: 10 }, () => ({ text: "x", stream: "stdout" as const }));
    expect(searchLines(lines, /x/g).searched).toBe(10);
    expect(searchLines(lines, /x/g, -1).searched).toBe(0);
    expect(searchLines(lines, /y*/g).spans.flat()).toEqual([]);
  });

  it("makes http links clickable without making HTML", async () => {
    const { fetchLogs } = fakeLogs(() => ok(['see <b>http://localhost:5173/a?b=1</b>, or javascript:alert(1)']));
    mount({ fetchLogs, running: false });
    await settle();
    const pre = screen.getByTestId("logs-text");
    const links = pre.querySelectorAll("a");
    expect(links).toHaveLength(1);
    expect(links[0].getAttribute("href")).toBe("http://localhost:5173/a?b=1");
    expect(pre.querySelector("b")).toBeNull();
    expect(text()).toBe("see <b>http://localhost:5173/a?b=1</b>, or javascript:alert(1)\n");
    expect(panel.open_external_url).not.toHaveBeenCalled();
    // The page itself never follows the link: the browser opens it.
    expect(fireEvent.click(links[0])).toBe(false);
    expect(panel.open_external_url).toHaveBeenCalledWith("http://localhost:5173/a?b=1");
  });

  it("sends a span with the read, and marks a wrong one without reloading", async () => {
    const { calls, fetchLogs } = fakeLogs(() => ok(["x"]));
    mount({ fetchLogs, kind: "container", rowId: "c-1", running: false });
    await settle();
    const from = screen.getByLabelText("From");
    fireEvent.change(from, { target: { value: "42x" } });
    fireEvent.keyDown(from, { key: "Enter" });
    await settle();
    expect(calls).toHaveLength(1);
    expect(from.getAttribute("aria-invalid")).toBe("true");
    fireEvent.change(from, { target: { value: "42m" } });
    fireEvent.keyDown(from, { key: "Enter" });
    await settle();
    expect(calls).toHaveLength(2);
    expect(calls[1].req).toEqual({ rowId: "c-1", offset: -1, from: "42m" });
    expect(from.getAttribute("aria-invalid")).toBeNull();
    expect(parseWhen("2026-12-24 11:02")).toBe(new Date(2026, 11, 24, 11, 2).toISOString());
    expect(parseWhen("2026-12-24T11:02:03Z")).toBe("2026-12-24T11:02:03.000Z");
    expect([parseWhen(""), parseWhen("1h30m"), parseWhen("yesterday"), parseWhen("2026-13-40 11:02")]).toEqual(["", "1h30m", null, null]);
  });

  it("saves the whole log, or the shown lines when a filter is on", async () => {
    const { fetchLogs } = fakeLogs(() => ok(["GET /a", "vite"]));
    const saveLog = vi.fn(async () => ({ ok: true as const, path: "C:\\logs\\shop-api.log", lines: 310_000, bytes: 48 * 1024 * 1024 }));
    mount({ fetchLogs, saveLog, kind: "container", rowId: "c-1", running: false });
    await settle();
    fireEvent.click(screen.getByText("Save…"));
    expect(screen.queryByLabelText("Shown lines only")).toBeNull();
    fireEvent.click(screen.getByLabelText("With times"));
    fireEvent.click(screen.getByText("Save to a file"));
    await settle();
    expect(saveLog.mock.calls[0]).toEqual([{ rowId: "c-1", times: true }, expect.anything()]);
    expect(screen.getByText("Saved 310,000 lines (48 MB) to shop-api.log")).toBeTruthy();

    fireEvent.change(screen.getByLabelText("Filter lines"), { target: { value: "get" } });
    fireEvent.click(screen.getByText("Save…"));
    fireEvent.click(screen.getByLabelText("With times"));
    fireEvent.click(screen.getByLabelText("Shown lines only"));
    fireEvent.click(screen.getByText("Save to a file"));
    await settle();
    expect(saveLog.mock.calls[1]).toEqual([{ rowId: "c-1", times: false, lines: ["GET /a"] }, expect.anything()]);
  });

  it("asks for a save's job until it ended", async () => {
    const answers = [{ ok: true, job: { id: "s1", state: "running" } }, { ok: true, job: { id: "s1", state: "done", path: "/x/a.log", lines: 2, bytes: 9 } }];
    const call = vi.fn(async () => answers.shift());
    const done = followLogSave(call, { rowId: "c-1", times: false, from: "42m" }, new AbortController().signal);
    await vi.advanceTimersByTimeAsync(600);
    expect(await done).toEqual({ ok: true, path: "/x/a.log", lines: 2, bytes: 9 });
    expect(call.mock.calls).toEqual([["c-1", { times: false, since: "42m" }], ["c-1", { job: "s1" }]]);
    const refused = vi.fn(async () => ({ ok: false, error: "The sandbox VM is stopped." }));
    expect(await followLogSave(refused, { rowId: "c-1", times: false }, new AbortController().signal)).toEqual({ ok: false, error: "The sandbox VM is stopped." });
  });
});
