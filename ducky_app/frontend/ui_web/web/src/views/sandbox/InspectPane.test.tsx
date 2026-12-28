/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fixtureRow } from "../../types/sandboxFixtures";
import DetailsPane from "./DetailsPane";
import InspectPane, {
  breadcrumbs,
  parentPath,
  sizeText,
  writable,
  type CopyResult,
  type InspectApi,
  type InspectDir,
  type InspectFile,
  type InspectSummary,
  type InspectWriteApi,
} from "./InspectPane";

// The editor has its own tests; here only what it is opened with matters.
vi.mock("./FileEditor", () => ({
  default: ({ path, onClose }: { path: string; onClose: () => void }) => (
    <div data-testid="editor">
      {path}
      <button type="button" onClick={onClose}>
        Close editor
      </button>
    </div>
  ),
}));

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

function fakeWrite(over: Partial<InspectWriteApi> = {}): InspectWriteApi {
  return {
    pickFiles: vi.fn(async () => [{ path: "C:/me/logo.png", name: "logo.png" }]),
    droppedPaths: vi.fn(async (names: string[]) => names.map((name) => ({ path: `C:/me/${name}`, name }))),
    holdDrop: vi.fn(),
    copyIn: vi.fn(async () => ({ ok: true as const, bytes: 9 })),
    copyFolder: vi.fn(async (_r: string, _h: string, _g: string, confirm: string) =>
      confirm ? { ok: true as const, text: "Copying" } : { ok: true as const, text: "Copy site to /out/site: 3 files, 2 KB", confirm: "t1" },
    ),
    remove: vi.fn(async (_r: string, _p: string, confirm: string) =>
      confirm ? { ok: true as const, text: "Deleted 4 files in /out" } : { ok: true as const, text: "Delete 4 files in /out", confirm: "c1" },
    ),
    mkdir: vi.fn(async () => ({ ok: true as const })),
    changes: vi.fn(async () => ({ files: [{ path: "/out/result.log", change: "changed" as const }] })),
    editor: { open: vi.fn(), save: vi.fn() },
    ...over,
  };
}

describe("InspectPane changes in the container", () => {
  /** The Files list of `/out`, ready to write. */
  async function openOut(write: InspectWriteApi, over: Partial<InspectApi> = {}) {
    const api = fakeApi({ write, ...over });
    await openFiles(api);
    fireEvent.click(screen.getByText("out"));
    await screen.findByText("result.log");
    return api;
  }

  const drop = (names: string[], folders: string[] = []) => {
    const dataTransfer = {
      types: ["Files"],
      files: names.map((name) => ({ name })),
      items: names.map((name) => ({ webkitGetAsEntry: () => ({ name, isDirectory: folders.includes(name) }) })),
    };
    const area = screen.getByTestId("files-drop");
    fireEvent.dragOver(area, { dataTransfer });
    fireEvent.drop(area, { dataTransfer });
  };

  const menuOn = (name: string) => {
    fireEvent.contextMenu(screen.getByText(name));
    return screen.getAllByRole("menuitem").map((i) => i.textContent);
  };

  it("copies a dropped file into the folder shown and lists it again", async () => {
    const write = fakeWrite();
    const api = await openOut(write);
    await screen.findByRole("button", { name: "Copy here…" });
    drop(["logo.png"]);
    expect(await screen.findByText("Copied logo.png to /out")).toBeTruthy();
    expect(write.holdDrop).toHaveBeenCalledWith(true);
    expect(write.copyIn).toHaveBeenCalledTimes(1);
    expect(write.copyIn).toHaveBeenCalledWith("row-srv", "C:/me/logo.png", "/out/logo.png", false);
    await waitFor(() => expect(api.listDir).toHaveBeenCalledTimes(3));
    expect(api.listDir).toHaveBeenLastCalledWith("row-srv", "/out", expect.any(AbortSignal));
  });

  it("asks before it replaces a file that is there", async () => {
    const copyIn = vi.fn(async (_r: string, _h: string, _g: string, replace: boolean) =>
      replace ? { ok: true as const, bytes: 9 } : { ok: false as const, code: "exists", error: "there already" },
    );
    await openOut(fakeWrite({ copyIn }));
    const button = await screen.findByRole("button", { name: "Copy here…" });
    fireEvent.click(button);
    expect((await screen.findByTestId("write-ask")).textContent).toContain("/out/logo.png is already there. Replace it?");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByTestId("write-ask")).toBeNull());
    expect(copyIn).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Copy here…" }));
    fireEvent.click(await screen.findByRole("button", { name: "Replace" }));
    expect(await screen.findByText("Copied logo.png to /out")).toBeTruthy();
    expect(copyIn).toHaveBeenLastCalledWith("row-srv", "C:/me/logo.png", "/out/logo.png", true);
  });

  it("shows a dropped folder's size before it copies it", async () => {
    const write = fakeWrite();
    await openOut(write);
    await screen.findByRole("button", { name: "Copy here…" });
    drop(["site"], ["site"]);
    expect((await screen.findByTestId("write-ask")).textContent).toContain("3 files, 2 KB");
    expect(write.copyFolder).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Copy" }));
    expect(await screen.findByText("Copied site to /out")).toBeTruthy();
    expect(write.copyFolder).toHaveBeenLastCalledWith("row-srv", "C:/me/site", "/out", "t1");
    expect(write.copyIn).not.toHaveBeenCalled();
  });

  it("says why a copy failed, with the fix", async () => {
    await openOut(fakeWrite({ copyIn: vi.fn(async () => ({ ok: false as const, code: "too_large", error: "Larger than 2 GB.", fix: "Mount it." })) }));
    fireEvent.click(await screen.findByRole("button", { name: "Copy here…" }));
    expect((await screen.findByRole("alert")).textContent).toBe("Larger than 2 GB. Mount it.");
  });

  it("has no Copy here in a browser on another PC, and takes no drop there", async () => {
    const write = fakeWrite({ pickFiles: undefined, droppedPaths: undefined });
    await openOut(write);
    await screen.findByRole("button", { name: "New folder…" });
    expect(screen.queryByRole("button", { name: "Copy here…" })).toBeNull();
    drop(["logo.png"]);
    expect(write.copyIn).not.toHaveBeenCalled();
  });

  it("shows the count before it deletes", async () => {
    const write = fakeWrite();
    await openFiles(fakeApi({ write }));
    await screen.findByRole("button", { name: "New folder…" });
    expect(menuOn("out")).toEqual(["Delete…", "New folder…"]);
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete…" }));
    expect((await screen.findByTestId("write-ask")).textContent).toContain("Delete 4 files in /out?");
    expect(write.remove).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    expect(await screen.findByText("Deleted 4 files in /out")).toBeTruthy();
    expect(write.remove).toHaveBeenLastCalledWith("row-srv", "/out", "c1");
  });

  it("offers nothing that writes on a read-only mount", async () => {
    const mounts = [{ host: "volume:v", guest: "/out", read_only: true }];
    const write = fakeWrite();
    await openOut(write, { summary: vi.fn(async () => summary({ mounts })) });
    await screen.findByRole("switch", { name: "Changed only" });
    expect(menuOn("result.log")).toEqual(["Edit", "Download"]);
    expect(screen.queryByRole("button", { name: /Copy here|New folder/ })).toBeNull();
    drop(["logo.png"]);
    expect(write.copyIn).not.toHaveBeenCalled();
  });

  it("opens the editor from the menu and downloads through the work folder's preview", async () => {
    const api = await openOut(fakeWrite());
    await screen.findByRole("button", { name: "New folder…" });
    menuOn("result.log");
    fireEvent.click(screen.getByRole("menuitem", { name: "Edit" }));
    expect((await screen.findByTestId("editor")).textContent).toContain("/out/result.log");
    expect(menuOn("result.log")).not.toContain("Download");
    fireEvent.click(screen.getByRole("button", { name: "Close editor" }));
    menuOn("result.log");
    fireEvent.click(screen.getByRole("menuitem", { name: "Download" }));
    expect((await screen.findByTestId("copy-preview")).textContent).toContain("result.log");
    expect(api.copyPreview).toHaveBeenCalledWith("row-srv", "/out/result.log", expect.any(AbortSignal));
  });

  it("marks changed files and hides the others on demand", async () => {
    await openFiles(fakeApi({ write: fakeWrite() }));
    const toggle = await screen.findByRole("switch", { name: "Changed only" });
    expect(screen.getByRole("img", { name: "holds changes since the start" })).toBeTruthy();
    expect(screen.getByText("report.txt")).toBeTruthy();
    fireEvent.click(toggle);
    expect(screen.queryByText("report.txt")).toBeNull();
    fireEvent.click(screen.getByText("out"));
    expect(await screen.findByText("result.log")).toBeTruthy();
    expect(screen.getByRole("img", { name: "changed since the start" })).toBeTruthy();
  });

  it("makes a folder in the one shown", async () => {
    const write = fakeWrite();
    await openOut(write);
    fireEvent.click(await screen.findByRole("button", { name: "New folder…" }));
    fireEvent.change(screen.getByRole("textbox", { name: "New folder's name" }), { target: { value: "img" } });
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
    expect(await screen.findByText("Made /out/img")).toBeTruthy();
    expect(write.mkdir).toHaveBeenCalledWith("row-srv", "/out/img");
  });

  it("keeps the editor when the row gets a newer version", async () => {
    const api = fakeApi({ write: fakeWrite() });
    const { rerender } = render(<InspectPane row={row} api={api} />);
    fireEvent.click(screen.getByRole("tab", { name: "Files" }));
    await screen.findByText("report.txt");
    await screen.findByRole("button", { name: "New folder…" });
    menuOn("report.txt");
    fireEvent.click(screen.getByRole("menuitem", { name: "Edit" }));
    await screen.findByTestId("editor");
    rerender(<InspectPane row={{ ...row, updated: row.updated + 5 }} api={api} />);
    expect(screen.getByTestId("editor")).toBeTruthy();
  });
});

describe("InspectPane helpers", () => {
  it("lets the innermost mount say whether a path can be written", () => {
    const mounts = [
      { host: "<work>", guest: "/app", read_only: false },
      { host: "volume:v", guest: "/app/data", read_only: true },
      { host: "<host>", guest: "/host", read_only: false, denied: true },
    ];
    expect(["/etc/a", "/app/a", "/app/data2"].map((p) => writable(p, mounts))).toEqual([true, true, true]);
    expect(["/app/data", "/app/data/x", "/host/a"].map((p) => writable(p, mounts))).toEqual([false, false, false]);
    expect(writable("/etc/a", null)).toBe(false);
  });

  it("builds breadcrumbs, parents and sizes", () => {
    expect(breadcrumbs("/var/log").map((c) => c.path)).toEqual(["/", "/var", "/var/log"]);
    expect(parentPath("/var/log")).toBe("/var");
    expect(parentPath("/var")).toBe("/");
    expect(sizeText(512)).toBe("512 B");
    expect(sizeText(3 * 1024 * 1024)).toBe("3.0 MB");
  });
});
