/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import TemplatesPage, { RECIPES, templateLine, type SandboxTemplate, type TemplateCheck, type TemplatesPageApi } from "./TemplatesPage";

afterEach(cleanup);

const flush = () => act(async () => {});
const tools = (over: Partial<SandboxTemplate> = {}): SandboxTemplate => ({
  id: "a1", name: "web-tools", note: "", runtimes: ["node"], size_bytes: 1181116006, box: true, imported: false, problem: "", runs_here: "", used_by: [], ...over,
});
const seen = (over: Partial<TemplateCheck> = {}): TemplateCheck => ({
  size_bytes: 5 << 20, keys_left_out: [], keys_in_box: [], checkouts_left_out: [], not_in_it: "Volumes, the project's files and secret values are not in it.", ...over,
});
const fake = (...templates: SandboxTemplate[]) => ({
  list: vi.fn<TemplatesPageApi["list"]>(async () => ({ ok: true, templates, default: null })),
  check: vi.fn<TemplatesPageApi["check"]>(async () => ({ ok: true, ...seen() })),
  save: vi.fn<TemplatesPageApi["save"]>(async () => ({ ok: true })),
  use: vi.fn<TemplatesPageApi["use"]>(async () => ({ ok: true })),
  setDefault: vi.fn<TemplatesPageApi["setDefault"]>(async () => ({ ok: true })),
  exportTo: vi.fn<TemplatesPageApi["exportTo"]>(async () => ({ ok: true })),
  importFrom: vi.fn<TemplatesPageApi["importFrom"]>(async () => ({ ok: true })),
  remove: vi.fn<TemplatesPageApi["remove"]>(async () => ({ ok: true })),
  recipe: vi.fn<TemplatesPageApi["recipe"]>(async () => ({ ok: true })),
  pickSave: vi.fn<TemplatesPageApi["pickSave"]>(async () => "D:/web-tools.ducky-template"),
  pickOpen: vi.fn<TemplatesPageApi["pickOpen"]>(async () => "D:/theirs.ducky-template"),
});
const show = async (api: TemplatesPageApi, props: { hasChat?: boolean } = {}) => {
  render(<ConfirmModalProvider><TemplatesPage api={api} {...props} /></ConfirmModalProvider>);
  await flush();
};
const click = async (name: string | RegExp) => {
  fireEvent.click(screen.getByRole("button", { name }));
  await flush();
};

describe("TemplatesPage", () => {
  it("lists the four recipes when nothing is saved, and sets one up after a yes", async () => {
    const api = fake();
    await show(api);
    expect(screen.getByText(/No template is saved yet/)).toBeTruthy();
    const recipes = within(screen.getByRole("region", { name: "Recipes" })).getAllByRole("article");
    expect(recipes.map((r) => r.getAttribute("aria-label"))).toEqual(["Recipe Web app", "Recipe Python data", "Recipe API with a database", "Recipe Browser tests"]);
    expect(screen.getByText("Node 24 and Postgres 17")).toBeTruthy();
    await click("Set up API with a database");
    expect(api.recipe).not.toHaveBeenCalled();
    await click(/^Set up \(/);
    expect(api.recipe).toHaveBeenCalledWith(RECIPES[2]);
  });

  it("every recipe is a kit of version 1, and one with a stack brings its file", () => {
    for (const r of RECIPES) {
      expect(r.kit.startsWith("version: 1\n")).toBe(true);
      const stack = /^stack: (.+)$/m.exec(r.kit)?.[1];
      if (stack) expect(Object.keys(r.files ?? {})).toContain(stack);
    }
  });

  it("a template in use names its chats and can't be deleted", async () => {
    await show(fake(tools({ used_by: [{ chat: "c1", title: "Shop page" }, { chat: "c2", title: "" }] })));
    const card = within(screen.getByRole("article", { name: "Template web-tools" }));
    expect(card.getByText("Node · Linux box · 1.1 GB")).toBeTruthy();
    expect(card.getByText("Used by Shop page, a chat without a name")).toBeTruthy();
    expect(card.getByRole("button", { name: "Delete web-tools" })).toHaveProperty("disabled", true);
    expect(templateLine(tools({ runtimes: [], box: false, size_bytes: 10 }))).toBe("under 1 MB");
  });

  it("asks once more before a sandbox that has a box gets a new one", async () => {
    const api = fake(tools());
    api.use.mockResolvedValueOnce({ ok: false, code: "confirm", error: "This sandbox already has a box." });
    await show(api);
    await click("Use web-tools");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(api.use).toHaveBeenLastCalledWith("web-tools", false);
    await click(/^Start again/);
    expect(api.use).toHaveBeenLastCalledWith("web-tools", true);
    expect(screen.getByRole("status").textContent).toBe("This sandbox started from web-tools.");
  });

  it("a template of another CPU type says so and can't be used", async () => {
    await show(fake(tools({ runs_here: "It was made on a PC with another CPU type." })));
    expect(screen.getByText("It was made on a PC with another CPU type.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Use web-tools" })).toHaveProperty("disabled", true);
  });

  it("names what looks like a key before saving, and waits for the yes to each", async () => {
    const api = fake();
    api.check.mockResolvedValue({ ok: true, ...seen({ keys_left_out: ["home/.npmrc"], keys_in_box: ["/root/.docker/config.json"], checkouts_left_out: ["work/shop"] }) });
    await show(api);
    expect(screen.queryByLabelText(/^Name/)).toBeNull();
    await click("Look what it would hold");
    expect(api.check).toHaveBeenCalledWith(["home"]);
    expect(screen.getByText(/look like keys: home\/\.npmrc/)).toBeTruthy();
    expect(screen.getByText(/are projects: work\/shop/)).toBeTruthy();
    expect(screen.getByText(/Volumes, the project's files and secret values are not in it/)).toBeTruthy();
    fireEvent.change(screen.getByLabelText(/^Name/), { target: { value: " web-tools " } });
    expect(screen.getByRole("button", { name: "Save template" })).toHaveProperty("disabled", true);
    fireEvent.click(screen.getByLabelText(/Save it anyway: \/root\/\.docker\/config\.json/));
    await click("Save template");
    expect(api.save).toHaveBeenCalledWith({ name: "web-tools", note: "", folders: ["home"], accept: ["/root/.docker/config.json"], replace: false });
    expect(screen.getByRole("status").textContent).toBe("web-tools is saved.");
  });

  it("exports to the chosen file, and a cancelled dialog does nothing", async () => {
    const api = fake(tools());
    await show(api);
    await click("Export web-tools");
    expect(api.exportTo).toHaveBeenCalledWith("web-tools", "D:/web-tools.ducky-template");
    api.pickOpen.mockResolvedValueOnce(null);
    await click("Import a template");
    expect(api.importFrom).not.toHaveBeenCalled();
    await click("Import a template");
    await click(/^Import \(/);
    expect(api.importFrom).toHaveBeenCalledWith("D:/theirs.ducky-template");
  });

  it("without a chat there is nothing to save or start", async () => {
    await show(fake(tools()), { hasChat: false });
    expect(screen.queryByRole("region", { name: "Save this sandbox" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Use web-tools" })).toBeNull();
    expect(screen.getByRole("button", { name: "Set up Web app" })).toHaveProperty("disabled", true);
  });
});
