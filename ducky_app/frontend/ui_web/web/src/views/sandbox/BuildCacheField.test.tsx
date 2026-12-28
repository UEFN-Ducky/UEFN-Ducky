/** @vitest-environment jsdom */
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import BuildCacheField, { cacheRepoError, type BuildCacheChoice, type BuildCacheFieldApi } from "./BuildCacheField";

afterEach(cleanup);

const REPO = "ghcr.io/me/shop-cache";
const flush = () => act(async () => {});
const fake = (write: string[] = []) => ({
  list: vi.fn<BuildCacheFieldApi["list"]>(async () => ({ ok: true, write })),
  allow: vi.fn<BuildCacheFieldApi["allow"]>(async (repo) => ({ ok: true, write: [...write, repo] })),
  takeBack: vi.fn<BuildCacheFieldApi["takeBack"]>(async (repo) => ({ ok: true, write: write.filter((r) => r !== repo) })),
});

const show = async (api: BuildCacheFieldApi, first: Partial<BuildCacheChoice> = {}, onConnect?: () => void) => {
  const seen: { value: BuildCacheChoice } = { value: { cache_repo: "", cache_write: false, ...first } };
  function Form() {
    const [value, setValue] = useState(seen.value);
    seen.value = value;
    return <BuildCacheField api={api} value={value} onChange={setValue} onConnect={onConnect} last={{ hits: 4, misses: 1 }} />;
  }
  render(<ConfirmModalProvider><Form /></ConfirmModalProvider>);
  await flush();
  return seen;
};
const input = () => screen.getByLabelText(/^Cache repository/) as HTMLInputElement;
const use = () => screen.getByLabelText(/^Cache use/) as HTMLSelectElement;
const pick = async (what: "read" | "write") => {
  fireEvent.change(use(), { target: { value: what } });
  await flush();
};

describe("BuildCacheField", () => {
  it("reads by default and says so in one line", async () => {
    const seen = await show(fake());
    expect(screen.queryByLabelText(/^Cache use/)).toBeNull();
    fireEvent.change(input(), { target: { value: ` ${REPO} ` } });
    expect(seen.value).toEqual({ cache_repo: REPO, cache_write: false });
    expect(screen.getByTestId("cache-summary").textContent).toBe(`${REPO} · read · last build: 4 cached, 1 rebuilt`);
  });

  it("marks a tag in the name and offers no use for it", async () => {
    await show(fake(), { cache_repo: `${REPO}:v1` });
    expect(input().getAttribute("aria-invalid")).toBe("true");
    expect(screen.getByText(/Leave out the tag/)).toBeTruthy();
    expect(screen.queryByLabelText(/^Cache use/)).toBeNull();
    for (const bad of [`${REPO}@sha256:abc`, "nas:5000/cache:v1", "me/shop-cache", "ghcr.io/Me/x", "ghcr.io"]) expect(cacheRepoError(bad), bad).not.toBe("");
    for (const good of ["", REPO, "nas:5000/cache", "docker.io/me/x"]) expect(cacheRepoError(good), good).toBe("");
  });

  it("asks before it writes, names what is sent, and a no changes nothing", async () => {
    const api = fake();
    const seen = await show(api, { cache_repo: REPO });
    await pick("write");
    expect(screen.getByText(/such as your source code/)).toBeTruthy();
    expect(api.allow).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /^Cancel/ }));
    await flush();
    expect(api.allow).not.toHaveBeenCalled();
    expect(seen.value.cache_write).toBe(false);

    await pick("write");
    fireEvent.click(screen.getByRole("button", { name: /^Allow writing/ }));
    await flush();
    expect(api.allow).toHaveBeenCalledWith(REPO);
    expect(seen.value.cache_write).toBe(true);

    // Asked once: back to reading and to writing again needs no second yes.
    await pick("read");
    await pick("write");
    expect(screen.queryByRole("button", { name: /^Allow writing/ })).toBeNull();
    expect(seen.value.cache_write).toBe(true);
    expect(api.allow).toHaveBeenCalledTimes(1);
  });

  it("starts another repository at reading and asks for it again", async () => {
    const api = fake([REPO]);
    const seen = await show(api, { cache_repo: REPO, cache_write: true });
    fireEvent.change(input(), { target: { value: "ghcr.io/me/other-cache" } });
    expect(seen.value.cache_write).toBe(false);
    await pick("write");
    expect(screen.getByRole("button", { name: /^Allow writing/ })).toBeTruthy();
    expect(seen.value.cache_write).toBe(false);
  });

  it("stays at reading when the yes can't be saved, and says why", async () => {
    const api = fake();
    api.allow.mockResolvedValueOnce({ ok: false, code: "unknown", error: "The cache choice could not be saved." });
    const seen = await show(api, { cache_repo: REPO });
    await pick("write");
    fireEvent.click(screen.getByRole("button", { name: /^Allow writing/ }));
    await flush();
    expect(seen.value.cache_write).toBe(false);
    expect(screen.getByRole("alert").textContent).toBe("The cache choice could not be saved.");
  });

  it("takes writing back with one click", async () => {
    const api = fake([REPO]);
    const seen = await show(api, { cache_repo: REPO, cache_write: true });
    fireEvent.click(screen.getByRole("button", { name: "Take back writing" }));
    await flush();
    expect(api.takeBack).toHaveBeenCalledWith(REPO);
    expect(seen.value.cache_write).toBe(false);
    expect(screen.queryByRole("button", { name: "Take back writing" })).toBeNull();
  });

  it("says that a login is needed and leads to it", async () => {
    const onConnect = vi.fn();
    await show(fake(), { cache_repo: REPO }, onConnect);
    expect(screen.getByText(/A private repository needs a login for ghcr\.io\./)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Connect one on the Images page" }));
    expect(onConnect).toHaveBeenCalledTimes(1);
  });

  it("is not shown on a Ducky that can't do it", async () => {
    const api = fake();
    api.list.mockResolvedValueOnce({ ok: false, code: "unsupported", error: "Not here yet." });
    await show(api);
    expect(screen.queryByLabelText("Shared build cache")).toBeNull();
  });
});
