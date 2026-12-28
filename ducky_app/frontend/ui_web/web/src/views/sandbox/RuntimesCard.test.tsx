// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { SandboxAnswer } from "../../types/panel";
import RuntimesCard, { type RuntimeLanguage, type RuntimesCardApi, type RuntimesList } from "./RuntimesCard";

const MB = 1024 * 1024;

const node: RuntimeLanguage = {
  language: "node",
  title: "Node",
  versions: [
    { version: "24.21.0", bytes: 100 * MB, current: true, update: null, used_by: [{ chat: "c1", title: "Shop page" }] },
    { version: "22.9.0", bytes: 80 * MB, current: false, update: "22.24.0", used_by: [] },
  ],
  offered: ["22.24.0", "26.15.1"],
  image: null,
};
const ruby: RuntimeLanguage = { language: "ruby", title: "Ruby", versions: [], offered: [], image: "ruby:3" };

const list = (over: Partial<RuntimesList> = {}): RuntimesList => ({ items: [node, ruby], total_bytes: 180 * MB, adding: [], ...over });

function fakeApi(first: RuntimesList = list()) {
  return {
    list: vi.fn(async () => ({ ok: true as const, ...first })),
    add: vi.fn(async () => ({ ok: true as const })),
    update: vi.fn(async () => ({ ok: true as const })),
    remove: vi.fn(async () => ({ ok: true as const })),
    agree: vi.fn(async () => ({ ok: true as const })),
  };
}

const show = (api: RuntimesCardApi) => render(<RuntimesCard api={api} pollMs={0} />);
const button = (name: string) => screen.findByRole("button", { name });

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("lists versions with their size, and Remove is off for one in use, with the chat named", async () => {
  const api = fakeApi();
  show(api);
  const used = await button("Remove Node 24.21.0");
  expect(used).toHaveProperty("disabled", true);
  expect(used.getAttribute("title")).toBe("In use by Shop page");
  expect(screen.getByText("in use by Shop page")).toBeTruthy();
  expect(screen.getByText("24.21.0 · 100 MB")).toBeTruthy();
  expect(screen.getByText("180 MB on this PC")).toBeTruthy();
  const free = await button("Remove Node 22.9.0");
  expect(free).toHaveProperty("disabled", false);
  fireEvent.click(free);
  await waitFor(() => expect(api.remove).toHaveBeenCalledWith("node", "22.9.0"));
  await waitFor(() => expect(api.list).toHaveBeenCalledTimes(2));
});

it("updates a replaced version and adds the picked one", async () => {
  const api = fakeApi();
  show(api);
  fireEvent.click(await button("Update Node 22.9.0 to 22.24.0"));
  await waitFor(() => expect(api.update).toHaveBeenCalledWith("node", "22.9.0"));
  await waitFor(async () => expect(await button("Add Node")).toHaveProperty("disabled", false));
  fireEvent.change(screen.getByLabelText("Node version to add"), { target: { value: "26.15.1" } });
  fireEvent.click(await button("Add Node"));
  await waitFor(() => expect(api.add).toHaveBeenCalledWith("node", "26.15.1"));
});

it("names the image where a language has no build, and offers no Add", async () => {
  show(fakeApi());
  expect(await screen.findByText("ruby:3")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Add Ruby" })).toBeNull();
});

it("looks again while a download runs, then stops", async () => {
  const api = fakeApi();
  api.list.mockResolvedValueOnce({ ok: true, ...list({ adding: [{ language: "node", version: "26.15.1", error: null }] }) });
  show(api);
  expect(await screen.findByText("Downloading Node 26.15.1…")).toBeTruthy();
  await waitFor(() => expect(screen.queryByText("Downloading Node 26.15.1…")).toBeNull());
  expect(api.list).toHaveBeenCalledTimes(2);
});

it("a list that can't be read offers Retry", async () => {
  const api = fakeApi();
  api.list.mockRejectedValueOnce(new Error("Ducky did not answer."));
  show(api);
  expect((await screen.findByRole("alert")).textContent).toContain("Ducky did not answer.");
  fireEvent.click(await button("Retry"));
  expect(await screen.findByText("180 MB on this PC")).toBeTruthy();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("shows a publisher's terms with their link before the first download, and adds after the yes", async () => {
  const url = "https://dotnet.microsoft.com/dotnet_library_license.htm";
  const text = "This downloads Microsoft's .NET SDK. Its terms:";
  // As `terms.rs` refuses it.
  const refused = { ok: false as const, code: "confirm" as const, error: `Nothing was downloaded: the person has not agreed to the terms yet. ${text} ${url}`, terms: { text, url } };
  const dotnet: RuntimeLanguage = { language: "dotnet", title: ".NET", versions: [], offered: ["10.0.405"], image: null };
  const add = vi.fn<RuntimesCardApi["add"]>(async () => ({ ok: true }) as SandboxAnswer<object>);
  add.mockResolvedValueOnce(refused).mockResolvedValueOnce(refused);
  const api = { ...fakeApi(list({ items: [dotnet] })), add };
  show(api);
  (await button("Add .NET")).focus();
  fireEvent.click(await button("Add .NET"));
  expect((await screen.findByRole("alertdialog")).textContent).toContain(text);
  expect(screen.getByRole("link", { name: url }).getAttribute("href")).toBe(url);
  // No is no: nothing is agreed or downloaded, and the focus is back where it was.
  await waitFor(async () => expect(((await button("Add .NET")) as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(await button("Cancel"));
  expect(document.activeElement).toBe(await button("Add .NET"));
  expect(screen.queryByRole("alertdialog")).toBeNull();
  expect(api.agree).not.toHaveBeenCalled();
  await waitFor(async () => expect(await button("Add .NET")).toHaveProperty("disabled", false));
  fireEvent.click(await button("Add .NET"));
  fireEvent.click(await button("Agree and download"));
  await waitFor(() => expect(add).toHaveBeenCalledTimes(3));
  expect(api.agree.mock.calls).toEqual([["dotnet"]]);
  expect(add).toHaveBeenLastCalledWith("dotnet", "10.0.405");
  expect(screen.queryByRole("alertdialog")).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("says why a download or a removal failed", async () => {
  const api = fakeApi(list({ adding: [{ language: "node", version: "26.15.1", error: "HTTP 500" }] }));
  const refused = { ok: false as const, code: "busy" as const, error: "node 22.9.0 was not removed: a program still runs from node-22.9.0." };
  show({ ...api, remove: async () => refused });
  expect((await screen.findByRole("alert")).textContent).toBe("Node 26.15.1 was not added: HTTP 500");
  fireEvent.click(await button("Remove Node 22.9.0"));
  expect(await screen.findByText(refused.error)).toBeTruthy();
});
