/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi, type Mock } from "vitest";
import type { SandboxRow } from "../../types/panel";
import QuickSearch, { itemsFromRows, quickGroups, QUICK_SETTINGS, type QuickItem, type QuickSearchApi } from "./QuickSearch";

afterEach(cleanup);
const flush = () => act(async () => {});

const row = (over: Partial<SandboxRow>): SandboxRow => ({ id: "x", kind: "container", name: "x", state: "running", budget: "containers", updated: 1, ...over }) as SandboxRow;
const ROWS: SandboxRow[] = [
  row({ id: "stack:c1/shop", kind: "stack", name: "shop", conv_id: "c1" }),
  row({ id: "db1", name: "db", parent_id: "stack:c1/shop", conv_id: "c1", image: "postgres:16", ports: [5432] }),
  row({ id: "web1", name: "web", parent_id: "stack:c1/shop", conv_id: "c1", image: "node:22", ports: [8080], state: "stopped" }),
  row({ id: "img1", kind: "image", name: "postgres:16", conv_id: "c1" }),
  row({ id: "vol1", kind: "volume", name: "shop-data", conv_id: "c1" }),
];
const items = itemsFromRows(ROWS, (r) => (r.conv_id === "c1" ? "Shop builder" : undefined));

function mount(over: Partial<QuickSearchApi> = {}) {
  const api = { items: vi.fn(async () => items), open: vi.fn(), run: vi.fn(), ...over };
  render(
    <>
      <div className="sandbox-root">
        <button type="button">in the tab</button>
        <QuickSearch api={api} />
      </div>
      <button type="button">elsewhere</button>
    </>,
  );
  return api as unknown as { items: Mock; open: Mock; run: Mock };
}
const pressKey = () => fireEvent.keyDown(document.activeElement ?? document.body, { key: "k", ctrlKey: true });
const box = () => screen.getByRole("combobox");
async function search(text: string) {
  screen.getByText("in the tab").focus();
  pressKey();
  await flush();
  fireEvent.change(box(), { target: { value: text } });
}

describe("what is found", () => {
  const names = (q: string) => quickGroups([...items, ...QUICK_SETTINGS], q).flatMap((g) => g.items.map((i) => i.name));

  it("a port finds its container and nothing else", () => {
    expect(names("5432")).toEqual(["shop/db"]);
    expect(names(":8080")).toEqual(["shop/web"]);
  });

  it("an image, a chat and a setting are found by their words, each under its kind", () => {
    const found = quickGroups([...items, ...QUICK_SETTINGS], "postgres");
    expect(found.map((g) => g.label).sort()).toEqual(["Containers", "Images"]);
    expect(names("shop builder")).toContain("Shop builder");
    expect(names("notifications")).toEqual(["Notices"]);
    expect(names("")).toEqual([]);
  });
});

describe("the box", () => {
  it("the key opens it in the Sandbox tab only", async () => {
    const api = mount();
    screen.getByText("elsewhere").focus();
    pressKey();
    expect(screen.queryByRole("dialog")).toBeNull();
    screen.getByText("in the tab").focus();
    pressKey();
    await flush();
    expect(screen.getByRole("dialog", { name: "Search the Sandbox tab" })).toBeTruthy();
    expect(document.activeElement).toBe(box());
    expect(api.items).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(box(), { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(screen.getByText("in the tab"));
  });

  it("Enter opens the marked row on its page", async () => {
    const api = mount();
    await search("5432");
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(api.open).toHaveBeenCalledTimes(1);
    expect(api.open.mock.calls[0][0] as QuickItem).toMatchObject({ id: "db1", page: "stacks" });
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("arrows move over the groups; an image goes to the Images page", async () => {
    const api = mount();
    await search("postgres");
    const kinds = screen.getAllByRole("option").map((o) => o.textContent);
    expect(kinds).toHaveLength(2);
    const image = screen.getAllByRole("option").findIndex((o) => o.textContent === "postgres:16Shop builder");
    for (let i = 0; i < image; i++) fireEvent.keyDown(box(), { key: "ArrowDown" });
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(api.open.mock.calls[0][0] as QuickItem).toMatchObject({ id: "img1", page: "images" });
  });

  it("Tab shows the row's actions; Enter runs one; Escape goes back first", async () => {
    const api = mount();
    await search("8080");
    fireEvent.keyDown(box(), { key: "Tab" });
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["Start", "Logs", "Terminal", "Details"]);
    fireEvent.keyDown(box(), { key: "Escape" });
    expect(screen.getAllByRole("option")).toHaveLength(1);
    fireEvent.keyDown(box(), { key: "Tab" });
    fireEvent.keyDown(box(), { key: "ArrowDown" });
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(api.run).toHaveBeenCalledWith(expect.objectContaining({ id: "web1" }), "logs");
    expect(api.open).not.toHaveBeenCalled();
  });

  it("with the engine away the settings are still found, and it says why the rest is not", async () => {
    mount({ items: vi.fn(async () => Promise.reject(new Error("The engine isn't answering."))) });
    await search("clean up");
    await flush();
    expect(screen.getByRole("option").textContent).toContain("Disk space and clean up");
    expect(screen.getByRole("alert").textContent).toContain("isn't answering");
  });
});
