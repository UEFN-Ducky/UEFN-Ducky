/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ImageDetail, { shortName, sizeText, type ImageDetailApi, type ImageFacts } from "./ImageDetail";

afterEach(cleanup);

const MB = 1024 * 1024;

const IMAGE: ImageFacts = {
  id: "0123456789abcdef",
  name: "docker.io/library/postgres:17",
  tags: ["docker.io/library/postgres:17"],
  digest: "sha256:feed",
  size: 438 * MB,
  platform: "linux/amd64",
  foreign: false,
  created: 1_700_000_000,
  command: ["postgres"],
  entrypoint: ["docker-entrypoint.sh"],
  ports: ["5432/tcp"],
  env: [
    { name: "PGDATA", value: "/data", hidden: false },
    { name: "API_TOKEN", value: "••••", hidden: true },
  ],
  labels: [],
  user: "",
  folder: "",
  layers: [
    { step: "COPY /rootfs /", size: 128 * MB, largest: false },
    { step: "RUN npm ci", size: 212 * MB, largest: true },
    { step: 'CMD ["postgres"]', size: 0, largest: false },
  ],
  used_by: [{ row_id: "c1", name: "shop/db", container: "shop-db-1", stack: "shop", state: "running", conv_id: "chat-a" }],
  own: false,
};

function fake(over: Partial<ImageDetailApi> = {}, image: Partial<ImageFacts> = {}): ImageDetailApi {
  return {
    image: IMAGE.id,
    detail: vi.fn().mockResolvedValue({ ok: true, image: { ...IMAGE, ...image } }),
    tag: vi.fn().mockResolvedValue({ ok: true, tags: IMAGE.tags }),
    remove: vi.fn().mockResolvedValue(undefined),
    ...over,
  };
}

async function show(api: ImageDetailApi) {
  await act(async () => {
    render(<ImageDetail api={api} />);
  });
}
const button = (name: string | RegExp) => screen.getByRole("button", { name }) as HTMLButtonElement;
const click = (el: HTMLElement) =>
  act(async () => {
    fireEvent.click(el);
  });

describe("ImageDetail", () => {
  it("says name, size, CPU type and who uses it", async () => {
    await show(fake());
    const head = screen.getByRole("heading", { name: "postgres:17" }).parentElement!;
    for (const text of ["438 MB", "amd64", "used by shop/db"]) expect(within(head).getByText(text)).toBeTruthy();
    expect(screen.getByText("••••").title).toContain("Looks like a key");
  });

  it("says what Ducky's own build was made from, and nothing for another image", async () => {
    await show(fake({}, { built: "built from work/shop on node:22, 3 of 9 steps from the cache, 41 s" }));
    expect(screen.getByText("This build").nextElementSibling!.textContent).toContain("3 of 9 steps from the cache");
    cleanup();
    await show(fake({}, { built: null }));
    expect(screen.queryByText("This build")).toBeNull();
  });

  it("Delete is off with a user named", async () => {
    await show(fake());
    expect(button("Delete").disabled).toBe(true);
    expect(button("Delete").title).toBe("Stays while shop/db uses it");
  });

  it("deletes an unused image after the confirm and goes back", async () => {
    const api = fake({ back: vi.fn() }, { used_by: [] });
    await show(api);
    await click(button("Delete"));
    expect(api.remove).not.toHaveBeenCalled();
    await click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    expect(api.remove).toHaveBeenCalledWith(IMAGE.id);
    expect(api.back).toHaveBeenCalled();
  });

  it("a refused delete stays on the page with its reason", async () => {
    const api = fake({ back: vi.fn(), remove: vi.fn().mockRejectedValue(new Error("In use by api-2")) }, { used_by: [] });
    await show(api);
    await click(button("Delete"));
    await click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    expect(screen.getByRole("alert").textContent).toBe("In use by api-2");
    expect(api.back).not.toHaveBeenCalled();
  });

  it("the largest layer is marked", async () => {
    await show(fake());
    await click(screen.getByRole("tab", { name: "Layers" }));
    const rows = within(screen.getByRole("list", { name: "Layers" })).getAllByRole("listitem");
    expect(rows.map((r) => !!within(r).queryByText("largest"))).toEqual([false, true, false]);
    expect(rows[1].textContent).toContain("RUN npm ci");
    expect(rows[1].textContent).toContain("212 MB of 340 MB");
    expect(rows[2].textContent).toContain("no files");
  });

  it("Used by jumps to the container", async () => {
    const openRow = vi.fn();
    await show(fake({ openRow }));
    await click(screen.getByRole("tab", { name: "Used by (1)" }));
    await click(button("shop/db"));
    expect(openRow).toHaveBeenCalledWith("c1");
  });

  it("copies the name, id and digest in full", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    await show(fake());
    for (const what of ["name", "id", "digest"]) await click(button(`Copy ${what}`));
    expect(writeText.mock.calls.map((c) => c[0])).toEqual([IMAGE.name, IMAGE.id, IMAGE.digest]);
  });

  it("adds a tag and reads the image again", async () => {
    const api = fake();
    await show(api);
    fireEvent.change(screen.getByLabelText("New tag"), { target: { value: " ghcr.io/me/api:1.4 " } });
    await click(button("Add tag"));
    expect(api.tag).toHaveBeenCalledWith("add", "ghcr.io/me/api:1.4");
    expect(api.detail).toHaveBeenCalledTimes(2);
  });

  it("asks before a tag moves from another image", async () => {
    const tag = vi
      .fn()
      .mockResolvedValueOnce({ ok: false, code: "confirm", error: "site:1 already names another image.", confirm: "move" })
      .mockResolvedValueOnce({ ok: true, tags: [], note: "The image that had it (b1) has no name now." });
    await show(fake({ tag }));
    fireEvent.change(screen.getByLabelText("New tag"), { target: { value: "site:1" } });
    await click(button("Add tag"));
    expect(tag).toHaveBeenCalledTimes(1);
    await click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Move" }));
    expect(tag).toHaveBeenLastCalledWith("move", "site:1");
    expect(screen.getByRole("status").textContent).toContain("has no name now");
  });

  it("shows only the buttons and panes it was given", async () => {
    await show(fake());
    for (const name of ["Run", "Push", "Export"]) expect(screen.queryByRole("button", { name })).toBeNull();
    expect(screen.queryByRole("tab", { name: "Vulnerabilities" })).toBeNull();
    cleanup();
    const run = vi.fn();
    await show(fake({ run, scan: { image: IMAGE.id, scan: vi.fn() }, panes: [{ id: "contents", label: "Contents", content: "all of it" }] }));
    await click(button("Run"));
    expect(run).toHaveBeenCalledWith(IMAGE.name);
    expect(screen.getByRole("tab", { name: "Vulnerabilities" })).toBeTruthy();
    await click(screen.getByRole("tab", { name: "Contents" }));
    expect(screen.getByRole("tabpanel").textContent).toBe("all of it");
  });

  it("says why an image can't be read and tries again", async () => {
    const detail = vi
      .fn()
      .mockResolvedValueOnce({ ok: false, code: "disconnected", error: "The sandbox VM isn't running.", fix: "Start the VM." })
      .mockResolvedValueOnce({ ok: true, image: IMAGE });
    await show(fake({ detail }));
    expect(screen.getByRole("alert").textContent).toBe("The sandbox VM isn't running. Start the VM.");
    await click(button("Try again"));
    expect(screen.getByRole("heading", { name: "postgres:17" })).toBeTruthy();
  });

  it("writes short names and sizes", () => {
    expect(shortName("localhost/api:dev")).toBe("api:dev");
    expect(shortName("localhost/ducky-1a2b3c4d/shop:1")).toBe("shop:1");
    expect(shortName("docker.io/me/api:1")).toBe("me/api:1");
    expect(shortName("ghcr.io/me/api:1")).toBe("ghcr.io/me/api:1");
    expect(sizeText(2048)).toBe("2 KB");
    expect(sizeText(1536 * MB)).toBe("1.5 GB");
  });
});
