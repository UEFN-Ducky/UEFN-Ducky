/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ImageFacts } from "./ImageDetail";
import { EMPTY_ROW_STATE, type SandboxPageProps } from "./pageContract";
import {
  IMAGE_REMOVE_COMMAND,
  ImagesPage,
  VM_START_COMMAND,
  contentsFileName,
  formatAge,
  freedMb,
  imageFrom,
  otherCpu,
  sortImages,
  type BaseUpdate,
  type ImageContents,
  type ImagesPageApi,
  type SandboxImageRow,
} from "./ImagesPage";

afterEach(cleanup);

const NOW_S = Math.floor(Date.now() / 1000);

const ROWS: SandboxImageRow[] = [
  { id: "img-1", name: "ducky/node:22", size_mb: 1126, created: NOW_S - 2 * 86400, conv_id: "c1", chat_title: "Build the site", in_use_by: ["web-1"] },
  { id: "img-2", name: "ducky/python:3.12", size_mb: 640, created: NOW_S - 3 * 3600 },
];

function props(over: Partial<SandboxPageProps> = {}): SandboxPageProps {
  return {
    id: "images",
    rows: ROWS,
    load: "ready",
    rowState: EMPTY_ROW_STATE,
    onSelect: vi.fn(),
    commands: [
      { id: IMAGE_REMOVE_COMMAND, label: "Delete", destructive: true, needsSelection: true },
      { id: VM_START_COMMAND, label: "Start" },
    ],
    runCommand: vi.fn().mockResolvedValue(undefined),
    narrow: false,
    captureFocus: () => () => undefined,
    ...over,
  };
}

function row(id: string): HTMLElement {
  return document.querySelector(`tr[data-row="${id}"]`) as HTMLElement;
}

const SHOP: SandboxImageRow = { id: "img-shop", name: "localhost/ducky-c1/shop:1", size_mb: 200, created: NOW_S - 60, conv_id: "c1", chat_title: "Shop" };
/** As the page shows it: without the chat's part of the name. */
const SHOP_NAME = "shop:1";
const NEWER: BaseUpdate = { image: SHOP.name, job: "image-build-c1-4", base: "node:24-slim", state: "update", said: "node:24-slim has a newer build than shop:1 uses." };
const CONTENTS: ImageContents = {
  image: "img-shop",
  image_id: "img-shop",
  total: 3,
  kinds: [{ kind: "apk", count: 2 }, { kind: "npm", count: 1 }],
  licenses: [{ license: "MIT", count: 2 }, { license: "unknown", count: 1 }],
  packages: [
    { name: "busybox", version: "1.37", kind: "apk", license: "unknown" },
    { name: "left-pad", version: "1.3.0", kind: "npm", license: "MIT" },
    { name: "musl", version: "1.2.5", kind: "apk", license: "MIT" },
  ],
  truncated: false,
};

function imagesApi(items: BaseUpdate[] = [], over: Partial<ImagesPageApi> = {}): ImagesPageApi {
  return {
    contents: vi.fn(async (_image: string, saveTo?: string) => ({ ok: true as const, ...CONTENTS, ...(saveTo ? { saved: saveTo } : {}) })),
    baseUpdates: vi.fn(async () => ({ ok: true as const, checked: NOW_S - 7200, stale: false, items })),
    rebuild: vi.fn(),
    ...over,
  };
}

/** The open image's own calls, as sandboxApi.ts hands them in. */
function detailApi(r: SandboxImageRow) {
  const image: ImageFacts = {
    id: r.id,
    name: r.name,
    tags: [r.name],
    digest: "",
    size: 0,
    platform: "linux/amd64",
    foreign: false,
    created: r.created,
    command: [],
    entrypoint: [],
    ports: [],
    env: [],
    labels: [],
    user: "",
    folder: "",
    layers: [],
    used_by: [],
    own: false,
  };
  return { image: r.id, detail: vi.fn(async () => ({ ok: true as const, image })), tag: vi.fn(async () => ({ ok: true as const, tags: image.tags })) };
}

const press = (role: "button" | "tab", name: string) => act(async () => void fireEvent.click(screen.getByRole(role, { name })));

describe("ImagesPage with its API", () => {
  it("shows the newer base chip only with an update, and Rebuild hands that build to the form", async () => {
    const states = (["current", "pinned", "unknown"] as const).map((state) => ({ ...NEWER, image: "ducky/node:22", state }));
    const api = imagesApi([NEWER, ...states]);
    await act(async () => void render(<ImagesPage {...props({ rows: [...ROWS, SHOP] })} api={api} />));
    expect(api.baseUpdates).toHaveBeenCalledWith(false);
    expect(within(row("img-shop")).getByText("newer base").title).toBe(NEWER.said);
    expect(screen.getAllByText("newer base").length).toBe(1);
    fireEvent.click(within(row("img-shop")).getByRole("button", { name: `Rebuild ${SHOP_NAME} with it` }));
    expect(api.rebuild).toHaveBeenCalledWith(NEWER);
  });

  it("checks the bases again on a click and says why it can't", async () => {
    const baseUpdates = vi.fn(async (refresh: boolean) =>
      refresh ? { ok: false as const, code: "disconnected" as const, error: "The VM is off." } : { ok: true as const, checked: 0, stale: true, items: [] },
    );
    await act(async () => void render(<ImagesPage {...props()} api={imagesApi([], { baseUpdates })} />));
    expect(screen.queryByRole("alert")).toBeNull();
    await act(async () => void fireEvent.click(screen.getByRole("button", { name: "Check for newer bases" })));
    expect(baseUpdates).toHaveBeenLastCalledWith(true);
    expect(screen.getByRole("alert").textContent).toBe("The VM is off.");
  });

  it("lists an image's packages when asked, searches them and saves the file", async () => {
    const api = imagesApi();
    await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={api} detail={detailApi} />));
    await press("button", SHOP_NAME);
    await press("tab", "Contents");
    expect(api.contents).not.toHaveBeenCalled(); // Opening the tab runs no scanner.
    await act(async () => void fireEvent.click(screen.getByRole("button", { name: "List packages" })));
    expect(api.contents).toHaveBeenCalledWith("img-shop", undefined);
    const part = within(screen.getByRole("region", { name: `Contents of ${SHOP.name}` }));
    const shown = () => part.getAllByRole("listitem").length;
    expect(shown()).toBe(3);
    fireEvent.change(part.getByLabelText("License"), { target: { value: "MIT" } });
    expect(shown()).toBe(2);
    fireEvent.change(part.getByLabelText("Search packages"), { target: { value: "musl" } });
    expect(shown()).toBe(1);
    fireEvent.click(part.getByRole("button", { name: "Save as…" }));
    const path = part.getByRole("textbox") as HTMLInputElement;
    expect(path.value).toBe("shop-1.spdx.json");
    fireEvent.change(path, { target: { value: "D:\\lists\\shop.spdx.json" } });
    await act(async () => void fireEvent.click(part.getByRole("button", { name: "Save" })));
    expect(api.contents).toHaveBeenLastCalledWith("img-shop", "D:\\lists\\shop.spdx.json");
    expect(part.getByRole("status").textContent).toBe("Saved to D:\\lists\\shop.spdx.json");
    // Closed again: the part is gone.
    await press("button", "All images");
    expect(screen.queryByRole("region")).toBeNull();
  });

  it("waits on for a list that takes long, and stops asking once the image is closed", async () => {
    vi.useFakeTimers();
    try {
      const contents = vi.fn(async () => ({ ok: true as const, running: true as const }));
      await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={imagesApi([], { contents })} detail={detailApi} />));
      await press("button", SHOP_NAME);
      await press("tab", "Contents");
      await act(async () => void fireEvent.click(screen.getByRole("button", { name: "List packages" })));
      await act(async () => void (await vi.advanceTimersByTimeAsync(2100)));
      expect(contents).toHaveBeenCalledTimes(3);
      expect(screen.getByRole("button", { name: "Reading the image…" })).toBeTruthy();
      await press("button", "All images");
      await act(async () => void (await vi.advanceTimersByTimeAsync(5000)));
      expect(contents).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  const signed = { ok: true as const, state: "signed" as const, digest: "sha256:ab", identity: "Shop", issuer: "GitHub", signers: [{ identity: "Shop", issuer: "GitHub" }] };
  const signatureApi = (check = vi.fn(async () => signed)) => ({ check, expect: vi.fn(async () => ({ ok: true as const })), forget: vi.fn(async () => ({ ok: true as const })) });

  it("opening an image makes each part once, and a refresh of the rows makes none again", async () => {
    const chip = signatureApi();
    const signature = vi.fn(() => chip);
    const scan = vi.fn((r: SandboxImageRow) => ({ image: r.name, scan: vi.fn() }));
    const calls = detailApi(ROWS[1]);
    const detail = vi.fn(() => calls);
    const page = (rows: SandboxImageRow[]) => <ImagesPage {...props({ rows })} detail={detail} scan={scan} signature={signature} />;
    const { rerender } = render(page(ROWS));
    expect(signature).not.toHaveBeenCalled();
    await press("button", "ducky/python:3.12");
    await act(async () => void rerender(page(ROWS.map((r) => ({ ...r })))));
    await act(async () => void rerender(page([]))); // A refresh that misses the image keeps its page.
    expect(screen.getByRole("tab", { name: "Vulnerabilities" })).toBeTruthy();
    expect([detail, scan, signature, calls.detail, chip.check].map((f) => f.mock.calls.length)).toEqual([1, 1, 1, 1, 1]);
    // Another image has its own parts.
    await act(async () => void rerender(page(ROWS)));
    await press("button", "All images");
    await press("button", "ducky/node:22");
    expect(scan).toHaveBeenCalledTimes(2);
    expect(scan).toHaveBeenLastCalledWith(ROWS[0]);
  });

  it("the_scan_and_the_signature_are_there_once", async () => {
    const scan = (r: SandboxImageRow) => ({ image: r.name, scan: vi.fn() });
    await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={imagesApi()} detail={detailApi} scan={scan} signature={() => signatureApi()} />));
    await press("button", SHOP_NAME);
    expect(screen.getAllByRole("button", { name: "signed" }).length).toBe(1);
    expect(screen.queryByRole("button", { name: "Scan" })).toBeNull(); // Only in its tab.
    expect(screen.getAllByRole("tab", { name: "Vulnerabilities" }).length).toBe(1);
    await press("tab", "Vulnerabilities");
    expect(screen.getAllByRole("region", { name: `Vulnerabilities in ${SHOP.name}` }).length).toBe(1);
    expect(screen.getAllByRole("button", { name: "Scan" }).length).toBe(1);
  });

  it("contents_is_a_tab_of_the_detail_page", async () => {
    const api = imagesApi([NEWER]);
    await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={api} detail={detailApi} />));
    await press("button", SHOP_NAME);
    expect(screen.getAllByRole("tab").map((t) => t.textContent)).toEqual(["Info", "Layers", "Used by (0)", "Contents"]);
    expect(screen.queryByRole("button", { name: "List packages" })).toBeNull();
    await press("tab", "Contents");
    expect(within(screen.getByRole("tabpanel")).getByRole("button", { name: "List packages" })).toBeTruthy();
    // The newer base stays in reach on the open page.
    expect(screen.getByText(NEWER.said, { exact: false })).toBeTruthy();
    await press("button", "Rebuild with it");
    expect(api.rebuild).toHaveBeenCalledWith(NEWER);
  });

  it("back_returns_to_the_list", async () => {
    await act(async () => void render(<ImagesPage {...props()} detail={detailApi} />));
    fireEvent.click(screen.getByRole("button", { name: "Unused" }));
    await press("button", "ducky/python:3.12");
    expect(row("img-2")).toBeNull(); // The page stands in place of the list.
    await press("button", "All images");
    expect([...document.querySelectorAll("tr[data-row]")].length).toBe(1); // The filter is kept.
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "ducky/python:3.12" }));
  });

  it("an open image has the buttons the page can serve, and Delete goes back to the list", async () => {
    const p = props();
    const run = vi.fn();
    await act(async () => void render(<ImagesPage {...p} detail={detailApi} run={run} />));
    await press("button", "ducky/python:3.12");
    for (const name of ["Push", "Export"]) expect(screen.queryByRole("button", { name })).toBeNull();
    await press("button", "Run");
    expect(run).toHaveBeenCalledWith("ducky/python:3.12");
    await press("button", "Delete");
    expect(p.runCommand).not.toHaveBeenCalled();
    await act(async () => void fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" })));
    expect(p.runCommand).toHaveBeenCalledWith(IMAGE_REMOVE_COMMAND, ["img-2"]);
    expect(row("img-1")).toBeTruthy();
  });

  it("one part that fails leaves the others", async () => {
    const quiet = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const broken = () => {
      throw new Error("no signer");
    };
    await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={imagesApi()} detail={detailApi} scan={(r) => ({ image: r.name, scan: vi.fn() })} signature={broken} />));
    await press("button", SHOP_NAME);
    expect(screen.getByRole("alert").textContent).toBe("The signature check stopped: no signer");
    for (const name of ["Vulnerabilities", "Contents"]) expect(screen.getByRole("tab", { name })).toBeTruthy();
    cleanup();
    // Without the details themselves: the contents and the way back stay.
    await act(async () => void render(<ImagesPage {...props({ rows: [SHOP] })} api={imagesApi()} detail={broken} />));
    await press("button", SHOP_NAME);
    expect(screen.getByRole("alert").textContent).toBe("The details stopped: no signer");
    expect(screen.getByRole("button", { name: "List packages" })).toBeTruthy();
    await press("button", "All images");
    expect(row("img-shop")).toBeTruthy();
    quiet.mockRestore();
  });

  it("names the file after the image", () => {
    expect(contentsFileName("docker.io/library/alpine:3.25")).toBe("alpine-3.25.spdx.json");
    expect(contentsFileName("ghcr.io/org/app@sha256:ab")).toBe("app.spdx.json");
    expect(contentsFileName("")).toBe("image.spdx.json");
  });
});

const NAMELESS: SandboxImageRow = { id: "sha256:0123456789abcdef", name: "", size_mb: 300, created: NOW_S - 9 * 86400 };

/** The page with the shell's selection behind it. */
function Ticking({ over }: { over: Partial<SandboxPageProps> }) {
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  return <ImagesPage {...props(over)} rowState={{ selected, pending: new Map() }} onSelect={(ids) => setSelected(new Set(ids))} />;
}

const rowIds = () => [...document.querySelectorAll("tr[data-row]")].map((tr) => tr.getAttribute("data-row"));

describe("ImagesPage sorting, filters and several at once", () => {
  it("sorts by name, size and age, both ways, with unknown ones last", () => {
    const rows = [...ROWS, SHOP, { ...NAMELESS, size_mb: null, created: 0 }];
    expect(sortImages(rows, "size").map((r) => r.id)).toEqual(["img-1", "img-2", "img-shop", NAMELESS.id]);
    expect(sortImages(rows, "size", true).map((r) => r.id)).toEqual(["img-shop", "img-2", "img-1", NAMELESS.id]);
    expect(sortImages(rows, "age").map((r) => r.id)).toEqual(["img-shop", "img-2", "img-1", NAMELESS.id]);
    render(<ImagesPage {...props({ rows: [ROWS[1], ROWS[0]] })} />);
    expect(rowIds()).toEqual(["img-2", "img-1"]); // As listed until a head is clicked.
    const head = screen.getByRole("button", { name: "Image" });
    fireEvent.click(head);
    expect(rowIds()).toEqual(["img-1", "img-2"]);
    expect(head.closest("th")!.getAttribute("aria-sort")).toBe("ascending");
    fireEvent.click(head);
    expect(rowIds()).toEqual(["img-2", "img-1"]);
  });

  it("filters by in use, unused and without a name", () => {
    render(<ImagesPage {...props({ rows: [...ROWS, NAMELESS] })} />);
    fireEvent.click(screen.getByRole("button", { name: "Unused" }));
    expect(rowIds()).toEqual(["img-2", NAMELESS.id]);
    fireEvent.click(screen.getByRole("button", { name: "In use" }));
    expect(rowIds()).toEqual(["img-1"]);
    fireEvent.click(screen.getByRole("button", { name: "Without a name" }));
    expect(rowIds()).toEqual([NAMELESS.id]);
    expect(screen.getByText("no name · 0123456789ab")).toBeTruthy();
  });

  it("deletes the ticked images; one in use can't be ticked and a refused one says why", async () => {
    const runCommand = vi.fn(async (_id: string, ids: readonly string[]) => {
      if (ids[0] === "img-2") throw new Error("Just started.");
    });
    render(<Ticking over={{ rows: [...ROWS, NAMELESS], runCommand }} />);
    expect((screen.getByRole("checkbox", { name: "Tick ducky/node:22" }) as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByRole("group", { name: "Ticked images" })).toBeNull();
    fireEvent.click(screen.getByRole("checkbox", { name: "Tick ducky/python:3.12" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Tick no name · 0123456789ab" }));
    expect(screen.getByRole("group", { name: "Ticked images" }).textContent).toContain("2 images, frees up to 940 MB");
    // A tick behind a filter doesn't count.
    fireEvent.click(screen.getByRole("button", { name: "Without a name" }));
    expect(screen.getByRole("group", { name: "Ticked images" }).textContent).toContain("1 image, frees up to 300 MB");
    fireEvent.click(screen.getByRole("button", { name: "All" }));
    fireEvent.click(screen.getByRole("button", { name: "Delete ticked…" }));
    expect(runCommand).not.toHaveBeenCalled();
    const dialog = screen.getByRole("alertdialog", { name: "Delete 2 images?" });
    expect(within(dialog).getAllByRole("listitem").length).toBe(2);
    await act(async () => void fireEvent.click(within(dialog).getByRole("button", { name: "Delete" })));
    expect(runCommand.mock.calls.map(([, ids]) => ids)).toEqual([["img-2"], [NAMELESS.id]]);
    expect(within(row("img-2")).getByRole("alert").textContent).toContain("Just started.");
    expect(screen.queryByRole("group", { name: "Ticked images" })).toBeNull();
  });

  it("counts a shared layer once, and not at all when a kept image has it", () => {
    const layer = (digest: string, size_mb: number) => ({ digest, size_mb });
    const a = { ...ROWS[1], id: "a", layers: [layer("base", 100), layer("a", 10)] };
    const b = { ...ROWS[1], id: "b", layers: [layer("base", 100), layer("b", 20)] };
    const c = { ...ROWS[1], id: "c", layers: [layer("base", 100)] };
    expect(freedMb([a, b], [a, b])).toBe(130);
    expect(freedMb([a, b], [a, b, c])).toBe(30);
  });

  it("marks an image for another CPU", () => {
    expect(otherCpu("linux/arm64", "linux/amd64")).toBe("arm64");
    expect(otherCpu("linux/arm64/v8", "linux/arm64")).toBe("");
    expect(otherCpu(undefined, "linux/amd64")).toBe("");
    const rows = [{ ...ROWS[0], platform: "linux/amd64" }, { ...ROWS[1], platform: "linux/arm64" }];
    render(<ImagesPage {...props({ rows })} hostPlatform="linux/amd64" />);
    expect(within(row("img-2")).getByText("for arm64").title).toContain("linux/amd64");
    expect(within(row("img-1")).queryByText(/^for /)).toBeNull();
  });

  it("offers the sort as a list on a narrow page", () => {
    render(<ImagesPage {...props({ rows: [ROWS[1], ROWS[0]], narrow: true })} />);
    fireEvent.change(screen.getByLabelText("Sort by"), { target: { value: "size" } });
    expect(rowIds()).toEqual(["img-1", "img-2"]);
  });
});

describe("ImagesPage", () => {
  it("formats ages", () => {
    const now = 1_000_000 * 1000;
    expect(formatAge(1_000_000 - 10, now)).toBe("just now");
    expect(formatAge(1_000_000 - 600, now)).toBe("10 minutes ago");
    expect(formatAge(1_000_000 - 7200, now)).toBe("2 hours ago");
    expect(formatAge(1_000_000 - 3 * 86400, now)).toBe("3 days ago");
    expect(formatAge(1_000_000 - 86400, now)).toBe("1 day ago");
  });

  it("says where an image came from", () => {
    expect(imageFrom({ name: "docker.io/library/postgres:16" })).toBe("shared · Docker Hub");
    expect(imageFrom({ name: "ghcr.io/org/app:1" })).toBe("shared · GitHub");
    expect(imageFrom({ name: "localhost/thing:dev" })).toBe("shared");
    expect(imageFrom({ name: "localhost/ducky-box:3fa91c0b77de" })).toBe("Ducky's own");
    expect(imageFrom({ name: "shop-api:dev", conv_id: "c1", chat_title: "Shop checkout flow" })).toBe("Shop checkout flow");
  });

  it("lists images with size, chat and in use", () => {
    render(<ImagesPage {...props()} />);
    expect(screen.getByRole("heading").textContent).toBe("Images · 2 · 1.7 GB");
    const a = within(row("img-1"));
    expect(a.getByText("ducky/node:22")).toBeTruthy();
    expect(a.getByText("1.1 GB")).toBeTruthy();
    expect(a.getByText("2 days ago")).toBeTruthy();
    expect(a.getByText("Build the site")).toBeTruthy();
    expect(a.getByText("web-1")).toBeTruthy();
    const b = within(row("img-2"));
    expect(b.getByText("640 MB")).toBeTruthy();
    expect(b.getByText("3 hours ago")).toBeTruthy();
    expect(b.getByText("shared")).toBeTruthy();
    expect(b.getByText("not in use")).toBeTruthy();
  });

  it("deletes an image after the confirm", async () => {
    const p = props();
    render(<ImagesPage {...p} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    expect(screen.getByRole("alertdialog", { name: "Delete image ducky/python:3.12?" }).textContent).toContain("640 MB");
    expect(p.runCommand).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    });
    expect(p.runCommand).toHaveBeenCalledWith(IMAGE_REMOVE_COMMAND, ["img-2"]);
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("cancel leaves the image alone", () => {
    const p = props();
    render(<ImagesPage {...p} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(p.runCommand).not.toHaveBeenCalled();
  });

  it("shows why an image in use stays", async () => {
    const runCommand = vi.fn().mockRejectedValue({ code: "busy", error: "Used by a stopped container", fix: "Remove api-2 first." });
    render(<ImagesPage {...props({ runCommand })} />);
    const inUse = screen.getByRole("button", { name: "Delete ducky/node:22" }) as HTMLButtonElement;
    expect(inUse.disabled).toBe(true);
    expect(inUse.title).toBe("Stays while web-1 uses it");
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    await act(async () => {
      fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    });
    expect(within(row("img-2")).getByRole("alert").textContent).toBe(
      "Couldn't delete ducky/python:3.12: Used by a stopped container Remove api-2 first.",
    );
  });

  it("shows a pending delete instead of the button", () => {
    const rowState = { selected: new Set<string>(), pending: new Map([["img-2", IMAGE_REMOVE_COMMAND]]) };
    render(<ImagesPage {...props({ rowState })} />);
    expect(within(row("img-2")).getByText("deleting…")).toBeTruthy();
  });

  it("shows cached images while waiting for a live refresh", () => {
    const stale = ROWS.map((r) => ({ ...r, stale: true, updated: NOW_S - 3600 }));
    const p = props({ rows: stale, load: "offline" });
    const { rerender } = render(<ImagesPage {...p} />);
    expect(row("img-1")).toBeTruthy();
    const note = screen.getByRole("status");
    expect(note.textContent).toContain("Last known images");
    expect(p.runCommand).not.toHaveBeenCalled();
    fireEvent.click(within(note).getByRole("button", { name: "Start" }));
    expect(p.runCommand).toHaveBeenCalledWith(VM_START_COMMAND, []);
    rerender(<ImagesPage {...props({ rows: stale, load: "loading" })} />);
    expect(screen.getByRole("status").textContent).toContain("Showing the last known images while the list refreshes");
    expect(row("img-2")).toBeTruthy();
  });

  it("hides Delete without the remove command", () => {
    render(<ImagesPage {...props({ commands: [] })} />);
    expect(screen.queryByRole("button", { name: /Delete/ })).toBeNull();
  });

  it("an image not measured shows — for size and age, never 0 MB", () => {
    const unmeasured = ROWS.map((r) => ({ ...r, size_mb: null, created: 0 }));
    render(<ImagesPage {...props({ rows: unmeasured })} />);
    const a = within(row("img-1"));
    expect(a.getAllByText("—").length).toBe(2);
    expect(screen.queryByText("0 MB")).toBeNull();
    expect(screen.getByRole("heading").textContent).toBe("Images · 2");
  });
});
