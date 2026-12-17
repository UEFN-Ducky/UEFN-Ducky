import { describe, expect, it, vi } from "vitest";

vi.mock("./registerLspProviders", () => ({ registerVerseLspProviders: vi.fn() }));

import { sameProjectRoot } from "./verseLspSession";
import { VerseLspClient } from "./verseLspClient";

describe("sameProjectRoot", () => {
  it("ignores slash style, case and a trailing slash", () => {
    expect(sameProjectRoot("C:\\Proj\\Island\\", "c:/proj/island")).toBe(true);
    expect(sameProjectRoot("C:/Proj/Island", "C:/Proj/Other")).toBe(false);
  });
});

describe("VerseLspClient request on a closed socket", () => {
  it("rejects at once and frees its queue slot", async () => {
    const client = new VerseLspClient();
    const request = (client as unknown as {
      request: (m: string, p: object, t?: number) => Promise<unknown>;
      pending: Map<number, unknown>;
    });
    const started = Date.now();
    await expect(request.request("textDocument/hover", {}, 60_000)).rejects.toThrow("LSP not connected");
    expect(Date.now() - started).toBeLessThan(1_000);
    expect(request.pending.size).toBe(0);
  });
});
