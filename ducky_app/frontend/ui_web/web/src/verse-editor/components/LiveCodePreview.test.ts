import { describe, expect, it, vi } from "vitest";

vi.mock("../monaco/setupMonaco", () => ({ setupMonaco: vi.fn() }));

import { COLORIZE_CACHE_MAX, rememberColorized } from "./LiveCodePreview";

describe("rememberColorized", () => {
  it("keeps at most COLORIZE_CACHE_MAX entries, dropping the oldest", () => {
    const cache = new Map<string, string>();
    for (let i = 0; i <= COLORIZE_CACHE_MAX; i++) rememberColorized(`k${i}`, "<span/>", cache);
    expect(cache.size).toBe(COLORIZE_CACHE_MAX);
    expect(cache.has("k0")).toBe(false);
    expect(cache.has(`k${COLORIZE_CACHE_MAX}`)).toBe(true);
  });
});
