/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import AllowedImagesCard, { type AllowedImagesAnswer, type AllowedImagesCardApi } from "./AllowedImagesCard";

afterEach(cleanup);

const NODE = "docker.io/library/node:22";
const flush = () => act(async () => {});
const answer = (...images: string[]): AllowedImagesAnswer => ({ ok: true, images });
const fake = (first: AllowedImagesAnswer) => ({
  list: vi.fn<AllowedImagesCardApi["list"]>(async () => first),
  add: vi.fn<AllowedImagesCardApi["add"]>(async () => answer(NODE)),
  remove: vi.fn<AllowedImagesCardApi["remove"]>(async () => answer()),
});
const show = async (api: AllowedImagesCardApi) => {
  render(<AllowedImagesCard api={api} />);
  await flush();
};
const box = () => screen.getByLabelText("Image to allow") as HTMLInputElement;
const type = (text: string) => {
  fireEvent.change(box(), { target: { value: text } });
  fireEvent.submit(box().closest("form")!);
  return flush();
};

describe("AllowedImagesCard", () => {
  it("says an empty list is no limit, and the first entry turns it on", async () => {
    const api = fake(answer());
    await show(api);
    expect(screen.getByText("any image")).toBeTruthy();
    await type(" node:22 ");
    expect(api.add).toHaveBeenCalledWith("node:22");
    expect(screen.getByText("only these")).toBeTruthy();
    expect(screen.getByText(NODE)).toBeTruthy();
    expect(box().value).toBe("");
  });

  it("offers a refused image, and allows exactly that one", async () => {
    const redis = "docker.io/library/redis:7";
    const api = fake({ ok: true, images: [NODE], refused: [redis] });
    api.add.mockResolvedValueOnce(answer(NODE, redis));
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: `Allow this image: ${redis}` }));
    await flush();
    expect(api.add).toHaveBeenCalledWith(redis);
    expect(screen.queryByLabelText("Refused images")).toBeNull();
    expect(screen.getByRole("button", { name: `Remove ${redis}` })).toBeTruthy();
  });

  it("removes one entry", async () => {
    const api = fake(answer(NODE));
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: `Remove ${NODE}` }));
    await flush();
    expect(api.remove).toHaveBeenCalledWith(NODE);
    expect(screen.getByText("any image")).toBeTruthy();
  });

  it("keeps the list and the typed text when an entry is refused", async () => {
    const api = fake(answer(NODE));
    api.add.mockResolvedValueOnce({ ok: false, code: "invalid", error: "'a b' is not an image name." });
    await show(api);
    await type("a b");
    expect(screen.getByRole("alert").textContent).toBe("'a b' is not an image name.");
    expect(box().value).toBe("a b");
    expect(screen.getByText(NODE)).toBeTruthy();
  });

  it("is not shown on a Ducky that can't do it", async () => {
    await show(fake({ ok: false, code: "unsupported", error: "Not here yet." }));
    expect(screen.queryByLabelText("Allowed images")).toBeNull();
  });
});
