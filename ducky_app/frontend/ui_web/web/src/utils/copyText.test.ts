// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { copyTextOrThrow } from "./copyText";

const api = vi.hoisted(() => ({ copy_text: vi.fn() }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
afterEach(() => vi.unstubAllGlobals());

// WebView2 often ignores navigator.clipboard.writeText: the app copies through copyText.
const sources = import.meta.glob(["../**/*.ts", "../**/*.tsx", "!../**/*.test.ts", "!../**/*.test.tsx"], { query: "?raw", import: "default", eager: true }) as Record<string, string>;

it("only the shared helper and the bridge write to the browser's clipboard", () => {
  const direct = Object.entries(sources)
    .filter(([, text]) => /navigator\.clipboard\??\.writeText\(/.test(text))
    .map(([path]) => path);
  expect(direct.sort()).toEqual(["../hooks/usePanelApi.ts", "./copyText.ts"]);
});

it("copies through the app, and throws when nothing was copied", async () => {
  api.copy_text.mockResolvedValueOnce(true);
  await copyTextOrThrow("8080");
  expect(api.copy_text).toHaveBeenCalledWith("8080");
  api.copy_text.mockResolvedValueOnce(false);
  vi.stubGlobal("navigator", { clipboard: { writeText: vi.fn().mockRejectedValue(new Error("denied")) } });
  await expect(copyTextOrThrow("8080")).rejects.toThrow("refused");
});
