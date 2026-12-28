// @vitest-environment jsdom
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { PreviewImage } from "./PreviewImage";

let size = { width: 2560, height: 1440 };
const close = vi.fn();
const drawn = vi.fn();

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn(async (url: string) => ({ blob: async () => new Blob(["x"], { type: url.endsWith(".gif") ? "image/gif" : "image/png" }) })));
  vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ ...size, close })));
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage: drawn } as never);
  vi.spyOn(HTMLCanvasElement.prototype, "toDataURL").mockReturnValue("data:image/webp;base64,small");
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.restoreAllMocks(); });

const src = () => screen.getByRole("img").getAttribute("src");

it("a big picture shows a small copy, made once, and its full one is let go", async () => {
  render(<PreviewImage src="/a.png" max={640} alt="a" />);
  await waitFor(() => expect(src()).toBe("data:image/webp;base64,small"));
  expect(drawn).toHaveBeenCalledWith(expect.anything(), 0, 0, 640, 360);
  expect(close).toHaveBeenCalled();
  cleanup();
  render(<PreviewImage src="/a.png" max={640} alt="a" />);
  await waitFor(() => expect(src()).toBe("data:image/webp;base64,small"));
  expect(fetch).toHaveBeenCalledTimes(1);
});

it("a small one, an animation and one that can't be read show as they are", async () => {
  size = { width: 300, height: 200 };
  render(<PreviewImage src="/small.png" max={640} alt="a" />);
  await waitFor(() => expect(src()).toBe("/small.png"));
  cleanup();
  render(<PreviewImage src="/moving.gif" max={640} alt="a" />);
  await waitFor(() => expect(src()).toBe("/moving.gif"));
  cleanup();
  vi.stubGlobal("fetch", vi.fn(async () => { throw new Error("offline"); }));
  render(<PreviewImage src="/gone.png" max={640} alt="a" />);
  await waitFor(() => expect(src()).toBe("/gone.png"));
});
