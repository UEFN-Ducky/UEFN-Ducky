// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  getLocalSecret,
  hmacSha256,
  installLocalSecretFetch,
  loadLocalSecret,
  localSocketProtocols,
  mediaToken,
  resetLocalSecretForTests,
  SECRET_HEADER,
  sha256,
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

describe("mediaToken", () => {
  const hex = (b: Uint8Array) => Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");

  it("is SHA-256 and HMAC-SHA256 as published", () => {
    expect(hex(sha256(new TextEncoder().encode("abc")))).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    expect(hex(sha256(new Uint8Array(0)))).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    const enc = new TextEncoder();
    expect(hex(hmacSha256(enc.encode("Jefe"), enc.encode("what do ya want for nothing?")))).toBe(
      "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
    );
  });

  it("equals the server's pinned vector, and is empty without a secret", () => {
    expect(mediaToken("project-media", "art%2Fpic%20one.png")).toBe("");
    resetLocalSecretForTests("s3cret");
    // server `the_signature_matches_the_backends`
    expect(mediaToken("project-media", "art%2Fpic%20one.png")).toBe("27db0706f8d542a4cc232c61565e7ec1");
    expect(mediaToken("plugin-ui", "rojo")).not.toBe(mediaToken("plugin-ui", "blender"));
  });
});
