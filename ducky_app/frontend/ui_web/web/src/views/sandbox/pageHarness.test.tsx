/** @vitest-environment jsdom */
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { BuildRecord, BuildsApi, BuildsPageProps } from "./BuildsPage";
import {
  EMPTY_ROW_STATE,
  MIN_WIDTH_PX,
  SANDBOX_PAGE_SLOTS,
  definePage,
  reconcileRowState,
  rovingIndex,
  withPending,
  type SandboxPageProps,
  type SandboxTransport,
} from "./pageContract";
import { PageHarness, createFakeTransport, harnessFor, makeRows } from "./pageHarness";

afterEach(cleanup);

function ProbePage(p: SandboxPageProps) {
  const [restore, setRestore] = useState<null | (() => void)>(null);
  return (
    <div data-testid="probe" data-load={p.load} data-narrow={String(p.narrow)}>
      <span data-testid="count">{p.rows.length}</span>
      {p.rows.slice(0, 3).map((r) => (
        <span key={r.id} data-testid={`pending-${r.id}`}>{p.rowState.pending.get(r.id) ?? ""}</span>
      ))}
      <button onClick={() => setRestore(() => p.captureFocus())}>Open</button>
      {restore && (
        <div role="dialog">
          <button
            autoFocus
            onClick={() => {
              setRestore(null);
              restore();
            }}
          >
            Close
          </button>
        </div>
      )}
    </div>
  );
}

const flush = () => act(async () => {});

describe("row identity", () => {
  it("a replacement row with a new id can't inherit a pending delete", () => {
    let s = withPending(EMPTY_ROW_STATE, ["a"], "delete");
    s = { ...s, selected: new Set(["a", "b"]) };
    const next = reconcileRowState(s, [{ id: "a2" }, { id: "b" }]);
    expect(next.pending.has("a")).toBe(false);
    expect(next.pending.has("a2")).toBe(false);
    expect([...next.selected]).toEqual(["b"]);
  });

  it("keeps the same state object when every id is still listed", () => {
    const s = { selected: new Set(["a"]), pending: new Map([["a", "delete"]]) };
    expect(reconcileRowState(s, [{ id: "a" }, { id: "z" }])).toBe(s);
  });

  it("shows pending on the row while its command runs and clears it after", async () => {
    const t = createFakeTransport({ rows: makeRows(2), manual: true });
    let props!: SandboxPageProps;
    function Grab(p: SandboxPageProps) {
      props = p;
      return <ProbePage {...p} />;
    }
    render(<PageHarness page={Grab} transport={t} />);
    await act(async () => t.flush());
    let done!: Promise<void>;
    act(() => {
      done = props.runCommand("delete", ["row-0"]);
    });
    expect(screen.getByTestId("pending-row-0").textContent).toBe("delete");
    await act(async () => {
      t.flush();
      await done;
    });
    await act(async () => t.flush());
    expect(screen.getByTestId("count").textContent).toBe("1");
    expect(screen.queryByTestId("pending-row-0")).toBeNull();
  });
});

describe("harness states", () => {
  it("empty, 500-row and offline", async () => {
    for (const [name, count, load] of [
      ["empty", "0", "ready"],
      ["many", "500", "ready"],
      ["offline", "0", "offline"],
    ] as const) {
      render(<PageHarness {...harnessFor(name, ProbePage)} />);
      await flush();
      expect(screen.getByTestId("count").textContent).toBe(count);
      expect(screen.getByTestId("probe").dataset.load).toBe(load);
      cleanup();
    }
  });

  it("lays out narrow at 360 px", async () => {
    const { container } = render(<PageHarness {...harnessFor("narrow", ProbePage)} />);
    await flush();
    const root = container.firstElementChild as HTMLElement;
    expect(root.dataset.width).toBe(String(MIN_WIDTH_PX));
    expect(root.classList.contains("sandbox-root--narrow")).toBe(true);
    expect(root.querySelector(".sandbox-root__page--containers")).not.toBeNull();
    expect(screen.getByTestId("probe").dataset.narrow).toBe("true");
  });
});

describe("unmount", () => {
  it("cancels the in-flight list", async () => {
    const t = createFakeTransport({ rows: makeRows(5), manual: true });
    const { unmount } = render(<PageHarness page={ProbePage} transport={t} />);
    expect(t.calls).toHaveLength(1);
    unmount();
    expect(t.calls[0].signal.aborted).toBe(true);
    await act(async () => t.flush());
  });
});

describe("page slots", () => {
  it("every_page_file_has_a_slot", () => {
    // AllLogsPage.tsx is the slot "all-logs".
    const ids = Object.keys(import.meta.glob("./*Page.tsx")).map((f) => f.slice(2, -"Page.tsx".length).replace(/([a-z])([A-Z])/g, "$1-$2").toLowerCase());
    expect(ids).toContain("builds");
    for (const id of ids) expect(SANDBOX_PAGE_SLOTS).toContain(id);
  });

  it("mounts a page with its own API built from the transport", async () => {
    const buildsApi = (t: SandboxTransport): BuildsApi => ({
      history: async (signal) => ({
        ok: true,
        generation: 1,
        items: (await t.list("builds", signal)) as unknown as BuildRecord[],
        next_cursor: null,
      }),
      start: async (request, signal) => {
        await t.run("builds", "start", [], signal);
        return { ok: false, code: "invalid", error: `not started: ${request.tag}` };
      },
      cancel: async (jobId) => {
        await t.run("builds", "cancel", [jobId], new AbortController().signal);
        return { ok: false, code: "not_found", error: jobId };
      },
    });
    const apis = new WeakMap<SandboxTransport, BuildsApi>();
    const apiFor = (t: SandboxTransport) => apis.get(t) ?? apis.set(t, buildsApi(t)).get(t)!;
    const entry = definePage<BuildsPageProps>({
      id: "builds",
      title: "Builds",
      load: () => import("./BuildsPage"),
      props: (ctx) => ({ api: apiFor(ctx.transport), narrow: ctx.narrow, storage: null }),
    });
    const Builds = await entry.load();
    const h = harnessFor("empty", Builds);
    render(<PageHarness {...h} id="builds" />);
    await flush();
    const builds = h.transport.calls.filter((c) => c.kind === "list" && c.page === "builds");
    // The harness's own load and one BuildsApi.history: the API stays the same object across renders.
    expect(builds).toHaveLength(2);
    expect(entry.id).toBe("builds");
  });
});

describe("keyboard and focus", () => {
  it("moves the roving index with arrows, Home and End", () => {
    expect(rovingIndex("ArrowRight", 2, 3)).toBe(0);
    expect(rovingIndex("ArrowLeft", 0, 3)).toBe(2);
    expect(rovingIndex("Home", 2, 3)).toBe(0);
    expect(rovingIndex("End", 0, 3)).toBe(2);
    expect(rovingIndex("a", 0, 3)).toBeNull();
    expect(rovingIndex("ArrowRight", 0, 0)).toBeNull();
  });

  it("returns focus to the opener when the modal closes", async () => {
    render(<PageHarness {...harnessFor("empty", ProbePage)} />);
    await flush();
    const open = screen.getByText("Open");
    open.focus();
    fireEvent.click(open);
    const close = screen.getByText("Close");
    expect(document.activeElement).toBe(close);
    fireEvent.click(close);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(open);
  });
});
