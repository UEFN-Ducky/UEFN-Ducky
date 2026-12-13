/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fixtureRow } from "../../types/sandboxFixtures";
import DetailsPane from "./DetailsPane";
import InspectPane, {
  breadcrumbs,
  parentPath,
  sizeText,
  type CopyResult,
  type InspectApi,
  type InspectDir,
  type InspectFile,
  type InspectSummary,
} from "./InspectPane";

afterEach(cleanup);

const summary = (over: Partial<InspectSummary> = {}): InspectSummary => ({
  image: "distroless/static:nonroot",
  digest: "sha256:abc",
  health: "healthy",
  has_shell: false,
  mounts: [{ host: "<sandbox>/work", guest: "/app", read_only: false }],
  ...over,
});

const ROOT: InspectDir = {
  kind: "dir",
  path: "/",
  entries: [
    { name: "out", kind: "dir" },
    { name: "secret", kind: "dir" },
    { name: "report.txt", kind: "file", size: 40 },
  ],
};

function fakeApi(over: Partial<InspectApi> = {}): InspectApi {
  return {
    summary: vi.fn(async () => summary()),
    processes: vi.fn(async (_row: string, cursor: string) =>
      cursor === ""
        ? { items: [{ pid: 1, name: "server", memory_mb: 20, cpu_percent: 1 }], next_cursor: "p2" }
        : { items: [{ pid: 7, name: "worker" }], next_cursor: null },
    ),
    listDir: vi.fn(async (_row: string, path: string): Promise<InspectDir> => {
      if (path === "/") return ROOT;
      if (path === "/secret") return { kind: "denied", path, reason: "outside the mounted folders" };
      return { kind: "dir", path, entries: [{ name: "result.log", kind: "file", size: 12 }] };
    }),
    readFile: vi.fn(async (_row: string, path: string): Promise<InspectFile> => ({
      kind: "text",
      path,
      text: "ok",
      size: 2,
      truncated: false,
    })),
    copyPreview: vi.fn(async (_r: string, path: string): Promise<CopyResult> => ({
      work_path: `work/inspect/${path.split("/").pop()}`,
      size_bytes: 14 * 1024,
    })),
    copyOut: vi.fn(async (_r: string, path: string): Promise<CopyResult> => ({
      work_path: `work/inspect/${path.split("/").pop()}`,
      size_bytes: 14 * 1024,
    })),
    ...over,
  };
}

const row = fixtureRow({ id: "row-srv", name: "srv", state: "stopped" });

async function openFiles(api: InspectApi, r = row) {
  render(<InspectPane row={r} api={api} />);
  fireEvent.click(screen.getByRole("tab", { name: "Files" }));
  await screen.findByRole("listbox", { name: "Files" });
}

describe("InspectPane", () => {
  it("inspects a shell-free image: identity, health, mounts and processes", async () => {
    const api = fakeApi();
    render(<InspectPane row={row} api={api} />);
    expect(await screen.findByTestId("no-shell")).toBeTruthy();
    expect(screen.getByText("distroless/static:nonroot")).toBeTruthy();
    expect(screen.getByTestId("inspect-health").textContent).toBe("healthy");
    expect(screen.getByRole("list", { name: "Mounts" }).textContent).toContain("/app");
    fireEvent.click(screen.getByRole("tab", { name: "Processes" }));
    expect(await screen.findByText("server")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Load more" }));
    expect(await screen.findByText("worker")).toBeTruthy();
    expect(screen.getByText("server")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Load more" })).toBeNull();
    expect(api.processes).toHaveBeenLastCalledWith("row-srv", "p2", expect.any(AbortSignal));
  });

  it("loads only the opened folder and file, never file content on its own", async () => {
    const api = fakeApi();
    await openFiles(api);
    expect(api.listDir).toHaveBeenCalledTimes(1);
    expect(api.readFile).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("out"));
    expect(await screen.findByText("result.log")).toBeTruthy();
    expect(api.listDir).toHaveBeenLastCalledWith("row-srv", "/out", expect.any(AbortSignal));
    expect(api.readFile).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "/" }));
    expect(await screen.findByText("report.txt")).toBeTruthy();
  });

  it("shows a denied mount as blocked", async () => {
    const api = fakeApi({ summary: vi.fn(async () => summary({ mounts: [{ host: "<home>", guest: "/home", read_only: true, denied: true }] })) });
    render(<InspectPane row={row} api={api} />);
    expect((await screen.findByRole("list", { name: "Mounts" })).textContent).toContain("blocked by the walls");
    fireEvent.click(screen.getByRole("tab", { name: "Files" }));
    await screen.findByRole("listbox", { name: "Files" });
    fireEvent.click(screen.getByText("secret"));
    expect((await screen.findByTestId("dir-denied")).textContent).toContain("outside the mounted folders");
  });

  it("says a binary file is not shown", async () => {
    const api = fakeApi({ readFile: vi.fn(async (_r: string, path: string): Promise<InspectFile> => ({ kind: "binary", path, size: 2048 })) });
    await openFiles(api);
    fireEvent.click(screen.getByText("report.txt"));
    expect((await screen.findByTestId("file-binary")).textContent).toContain("2 KB");
    expect(screen.queryByTestId("file-text")).toBeNull();
  });

  it("renders markup as escaped text", async () => {
    const evil = '<img src=x onerror="alert(1)"><script>alert(2)</script>';
    const api = fakeApi({ readFile: vi.fn(async (_r: string, path: string): Promise<InspectFile> => ({ kind: "text", path, text: evil, size: evil.length, truncated: false })) });
    await openFiles(api);
    fireEvent.click(screen.getByText("report.txt"));
    const pre = await screen.findByTestId("file-text");
    expect(pre.textContent).toBe(evil);
    expect(pre.querySelector("img, script")).toBeNull();
  });

  it("marks oversized output as truncated", async () => {
    const api = fakeApi({
      readFile: vi.fn(async (_r: string, path: string): Promise<InspectFile> => ({ kind: "text", path, text: "x".repeat(2048), size: 50 * 1024 * 1024, truncated: true })),
    });
    await openFiles(api);
    fireEvent.click(screen.getByText("report.txt"));
    expect((await screen.findByTestId("file-truncated")).textContent).toBe("Showing the first 2 KB of 50.0 MB.");
  });

  it("drops a late reply after a rapid row switch", async () => {
    let releaseOld!: (s: InspectSummary) => void;
    const api = fakeApi({
      summary: vi.fn((id: string) =>
        id === "row-old" ? new Promise<InspectSummary>((res) => (releaseOld = res)) : Promise.resolve(summary({ image: "new:1" })),
      ),
    });
    const { rerender } = render(<InspectPane row={fixtureRow({ id: "row-old" })} api={api} />);
    rerender(<InspectPane row={fixtureRow({ id: "row-new" })} api={api} />);
    expect(await screen.findByText("new:1")).toBeTruthy();
    await act(async () => releaseOld(summary({ image: "old:1" })));
    expect(screen.queryByText("old:1")).toBeNull();
    expect(screen.getByText("new:1")).toBeTruthy();
  });

  async function openReport(api: InspectApi) {
    await openFiles(api);
    fireEvent.click(screen.getByText("report.txt"));
    await screen.findByTestId("file-text");
    fireEvent.click(screen.getByRole("button", { name: "Copy to work folder…" }));
  }

  it("previews a copy into the work folder, copies after confirm and names the new file", async () => {
    const api = fakeApi();
    await openReport(api);
    expect((await screen.findByTestId("copy-preview")).textContent).toContain(
      "report.txt, 14 KB, into this sandbox's work folder",
    );
    expect(api.copyPreview).toHaveBeenCalledWith("row-srv", "/report.txt", expect.any(AbortSignal));
    expect(api.copyOut).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Copy" }));
    expect((await screen.findByTestId("copy-done")).textContent).toBe("Saved as work/inspect/report.txt");
    expect(api.copyOut).toHaveBeenCalledWith("row-srv", "/report.txt", expect.any(AbortSignal));
  });

  it("refuses an existing file in the work folder and copies nothing", async () => {
    const api = fakeApi({ copyPreview: vi.fn(async (): Promise<CopyResult> => ({ refused: "exists" })) });
    await openReport(api);
    expect((await screen.findByTestId("copy-refused")).textContent).toContain("already in the work folder");
    expect(screen.queryByRole("button", { name: "Copy" })).toBeNull();
    expect(api.copyOut).not.toHaveBeenCalled();
  });

  it("refuses a file that is too large", async () => {
    const api = fakeApi({ copyPreview: vi.fn(async (): Promise<CopyResult> => ({ refused: "too_large" })) });
    await openReport(api);
    expect((await screen.findByTestId("copy-refused")).textContent).toContain("too large");
    expect(api.copyOut).not.toHaveBeenCalled();
  });

  it("shows a refusal from the copy itself instead of a saved file", async () => {
    const api = fakeApi({ copyOut: vi.fn(async (): Promise<CopyResult> => ({ refused: "exists" })) });
    await openReport(api);
    fireEvent.click(await screen.findByRole("button", { name: "Copy" }));
    expect((await screen.findByTestId("copy-refused")).textContent).toContain("Nothing was copied");
    expect(screen.queryByTestId("copy-done")).toBeNull();
  });

  it("offers no folder picker and no destination outside the sandbox", async () => {
    const api = fakeApi();
    await openReport(api);
    await screen.findByTestId("copy-preview");
    expect(document.querySelector('input[type="file"]')).toBeNull();
    expect(screen.queryByRole("button", { name: /choose|browse|pick/i })).toBeNull();
    expect("pickFolder" in api).toBe(false);
  });

  it("moves through files with the keyboard", async () => {
    const api = fakeApi();
    await openFiles(api);
    const list = screen.getByRole("listbox", { name: "Files" });
    fireEvent.keyDown(list, { key: "End" });
    expect(screen.getByRole("option", { selected: true }).textContent).toContain("report.txt");
    fireEvent.keyDown(list, { key: "Home" });
    fireEvent.keyDown(list, { key: "Enter" });
    expect(await screen.findByText("result.log")).toBeTruthy();
    fireEvent.keyDown(screen.getByRole("listbox", { name: "Files" }), { key: "Backspace" });
    expect(await screen.findByText("report.txt")).toBeTruthy();
  });

  it("retries after a failed read", async () => {
    let fail = true;
    const api = fakeApi({
      summary: vi.fn(async () => {
        if (fail) throw new Error("engine not answering");
        return summary({ image: "back:1" });
      }),
    });
    render(<InspectPane row={row} api={api} />);
    expect((await screen.findByRole("alert")).textContent).toContain("engine not answering");
    fail = false;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("back:1")).toBeTruthy();
  });

  it("loads nothing while hidden", () => {
    const api = fakeApi();
    render(<InspectPane row={row} api={api} hidden />);
    expect(api.summary).not.toHaveBeenCalled();
    expect(screen.queryByRole("tablist")).toBeNull();
  });

  it("appears in Details for containers only", async () => {
    const api = fakeApi();
    const { rerender } = render(<DetailsPane row={row} rules={null} inspect={api} />);
    expect(await screen.findByRole("tab", { name: "Files" })).toBeTruthy();
    rerender(<DetailsPane row={fixtureRow({ id: "sb", kind: "sandbox" })} rules={null} inspect={api} />);
    expect(screen.queryByRole("tab", { name: "Files" })).toBeNull();
  });
});

describe("InspectPane helpers", () => {
  it("builds breadcrumbs, parents and sizes", () => {
    expect(breadcrumbs("/var/log").map((c) => c.path)).toEqual(["/", "/var", "/var/log"]);
    expect(parentPath("/var/log")).toBe("/var");
    expect(parentPath("/var")).toBe("/");
    expect(sizeText(512)).toBe("512 B");
    expect(sizeText(3 * 1024 * 1024)).toBe("3.0 MB");
  });
});
