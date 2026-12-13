// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  getLocalSecret,
  installLocalSecretFetch,
  loadLocalSecret,
  localSocketProtocols,
  resetLocalSecretForTests,
  SECRET_HEADER,
} from "./remoteSocket";

afterEach(() => {
  resetLocalSecretForTests();
  delete (globalThis as { __duckyLocalSecret?: string }).__duckyLocalSecret;
});

describe("loadLocalSecret", () => {
  it("takes the value the Mac/Linux window put on the page", async () => {
    (globalThis as { __duckyLocalSecret?: string }).__duckyLocalSecret = "ab12";
    const fetchImpl = vi.fn();
    expect(await loadLocalSecret(fetchImpl as unknown as typeof fetch)).toBe("ab12");
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it("asks its own server, and a refusal (a phone) leaves it empty", async () => {
    const ok = vi.fn(async () => new Response(JSON.stringify({ secret: "ab12" }), { status: 200 }));
    expect(await loadLocalSecret(ok as unknown as typeof fetch)).toBe("ab12");
    expect(ok).toHaveBeenCalledWith("/__local_secret", { cache: "no-store" });
    resetLocalSecretForTests();
    const refused = vi.fn(async () => new Response("unauthorized", { status: 401 }));
    expect(await loadLocalSecret(refused as unknown as typeof fetch)).toBe("");
  });
});

describe("a local websocket", () => {
  it("offers the secret as its protocol, only to this PC and only once known", () => {
    expect(localSocketProtocols("ws://127.0.0.1:61436")).toBeUndefined();
    resetLocalSecretForTests("ab12");
    expect(localSocketProtocols("ws://127.0.0.1:61436")).toEqual(["ducky-secret.ab12"]);
    expect(localSocketProtocols("wss://api.openai.com/v1/realtime")).toBeUndefined();
  });
});

describe("installLocalSecretFetch", () => {
  it("adds the header to this origin's requests only", async () => {
    const seen: Array<{ url: string; header: string | null }> = [];
    const target = {
      fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
        seen.push({ url: String(input), header: new Headers(init?.headers).get(SECRET_HEADER) });
        return new Response("{}");
      }) as typeof fetch,
    };
    installLocalSecretFetch(target);
    resetLocalSecretForTests("ab12");
    await target.fetch("/__panel_api/x", { method: "POST", headers: { "Content-Type": "application/json" } });
    await target.fetch("http://127.0.0.1:8080/app");
    expect(seen[0]).toEqual({ url: "/__panel_api/x", header: "ab12" });
    expect(seen[1].header).toBeNull();
    expect(getLocalSecret()).toBe("ab12");
  });

  it("the_secret_is_in_no_log_line_or_url", async () => {
    const urls: string[] = [];
    const log = vi.spyOn(console, "log");
    const target = { fetch: (async (input: RequestInfo | URL) => (urls.push(String(input)), new Response("{}"))) as typeof fetch };
    installLocalSecretFetch(target);
    resetLocalSecretForTests("ab12");
    await target.fetch("/__panel_events?since=0");
    expect(urls.join(" ")).not.toContain("ab12");
    expect(log.mock.calls.flat().join(" ")).not.toContain("ab12");
  });
});
