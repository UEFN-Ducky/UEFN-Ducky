/**
 * Terminal and Verse LSP sessions talk to the desktop over local WebSockets
 * (`ws://127.0.0.1:<port>`). On a phone those addresses do not exist; in
 * direct mode the same traffic rides a `stream:<id>` DataChannel and the
 * desktop bridges it to the local socket. Callers get a WebSocket-shaped
 * object either way.
 */
import { getDirectTransport, type DirectStreamSocket } from "./directTransport";

export type RemoteSocket = Pick<WebSocket, "send" | "close" | "readyState"> & {
  onopen: ((ev?: unknown) => void) | null;
  onmessage: ((ev: { data: string | ArrayBuffer }) => void) | null;
  onclose: ((ev: { code: number; reason: string }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  binaryType: "arraybuffer" | "blob";
};

const LOCAL_WS = /^ws:\/\/(127\.0\.0\.1|localhost):\d+/;

/**
 * The launcher's local secret (S2.5): Ducky's own local server answers this PC's callers
 * only when they carry it. A websocket can't send headers, so it offers
 * `ducky-secret.<hex>` as its protocol and the endpoint echoes it.
 */
export const SECRET_HEADER = "X-Ducky-Local-Secret";
export const SECRET_PROTOCOL = "ducky-secret.";
export const LOCAL_SECRET_PATH = "/__local_secret";

let localSecret = "";

/** The secret, once {@link loadLocalSecret} found it ("" before, and on a phone). */
export function getLocalSecret(): string {
  return localSecret;
}

const tokens = new Map<string, string>();

/**
 * The UI port's media signature (`server::media_signature`): the first 32 hex characters
 * of HMAC-SHA256(secret, `ducky-media:<route>/<scope>`), `scope` as the URL text carries it
 * (percent-encoded). A link `/<route>/~<token>/<rest>` opens where the Mac/Linux window's
 * iframe or `<audio>` can't send the header. No secret (a phone, before it loaded): "".
 * Sync, not `crypto.subtle`: plugin frame and sound URLs are built during render.
 */
export function mediaToken(route: string, scope: string): string {
  if (!localSecret) return "";
  const key = `${localSecret}\n${route}/${scope}`;
  let token = tokens.get(key);
  if (token === undefined) {
    const enc = new TextEncoder();
    const mac = hmacSha256(enc.encode(localSecret), enc.encode(`ducky-media:${route}/${scope}`));
    token = Array.from(mac.slice(0, 16), (b) => b.toString(16).padStart(2, "0")).join("");
    // ponytail: scopes are plugins and sound files, a handful; a full map just starts over.
    if (tokens.size >= 512) tokens.clear();
    tokens.set(key, token);
  }
  return token;
}

const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

/** SHA-256 (FIPS 180-4), for {@link hmacSha256}. */
export function sha256(data: Uint8Array): Uint8Array {
  const h = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
  const blocks = Math.ceil((data.length + 9) / 64);
  const msg = new Uint8Array(blocks * 64);
  msg.set(data);
  msg[data.length] = 0x80;
  const view = new DataView(msg.buffer);
  view.setUint32(msg.length - 8, Math.floor(data.length / 0x20000000));
  view.setUint32(msg.length - 4, (data.length * 8) >>> 0);
  const w = new Uint32Array(64);
  const rotr = (x: number, n: number) => (x >>> n) | (x << (32 - n));
  for (let off = 0; off < msg.length; off += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(off + i * 4);
    for (let i = 16; i < 64; i++) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    let [a, b, c, d, e, f, g, hh] = h;
    for (let i = 0; i < 64; i++) {
      const t1 = hh + (rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i];
      const t2 = (rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
      [hh, g, f, e, d, c, b, a] = [g, f, e, (d + t1) >>> 0, c, b, a, (t1 + t2) >>> 0];
    }
    [a, b, c, d, e, f, g, hh].forEach((v, i) => (h[i] = h[i] + v));
  }
  const out = new Uint8Array(32);
  h.forEach((v, i) => new DataView(out.buffer).setUint32(i * 4, v));
  return out;
}

/** HMAC-SHA256 (RFC 2104). */
export function hmacSha256(key: Uint8Array, message: Uint8Array): Uint8Array {
  const block = new Uint8Array(64);
  block.set(key.length > 64 ? sha256(key) : key);
  const pad = (byte: number) => block.map((b) => b ^ byte);
  const inner = sha256(new Uint8Array([...pad(0x36), ...message]));
  return sha256(new Uint8Array([...pad(0x5c), ...inner]));
}

/**
 * Learn the secret: the Mac/Linux window puts it on `window.__duckyLocalSecret` for its
 * own origin; the Windows window adds the header to this origin's requests, so
 * `GET /__local_secret` answers it. A phone or another site gets a 401 and stays without.
 * Never logged and never put in a URL.
 */
export async function loadLocalSecret(fetchImpl: typeof fetch = fetch): Promise<string> {
  const given = (globalThis as { __duckyLocalSecret?: unknown }).__duckyLocalSecret;
  if (typeof given === "string" && given) return (localSecret = given);
  try {
    const res = await fetchImpl(LOCAL_SECRET_PATH, { cache: "no-store" });
    if (!res.ok) return localSecret;
    const body = (await res.json()) as { secret?: unknown };
    if (typeof body.secret === "string") localSecret = body.secret;
  } catch {
    // Not served by this PC's window: nothing to send.
  }
  return localSecret;
}

/** The protocols a local socket offers: the secret's, when known (else none). */
export function localSocketProtocols(url: string): string[] | undefined {
  return localSecret && LOCAL_WS.test(url) ? [SECRET_PROTOCOL + localSecret] : undefined;
}

/** True for a request to this page's own origin (relative or absolute). */
function sameOrigin(input: RequestInfo | URL): boolean {
  const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
  try {
    return new URL(raw, location.href).origin === location.origin;
  } catch {
    return false;
  }
}

let fetchWrapped = false;

/**
 * Every `fetch` to this page's own origin carries the secret header once it is known (the
 * Mac/Linux window can't add headers natively). Other origins never see it.
 */
export function installLocalSecretFetch(target: { fetch: typeof fetch } = globalThis): void {
  if (fetchWrapped && target === globalThis) return;
  if (target === globalThis) fetchWrapped = true;
  const inner = target.fetch.bind(target);
  target.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    if (!localSecret || !sameOrigin(input)) return inner(input, init);
    const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
    headers.set(SECRET_HEADER, localSecret);
    return inner(input, { ...init, headers });
  };
}

export function openRemoteSocket(url: string, kind: "terminal" | "lsp"): RemoteSocket {
  const direct = getDirectTransport();
  if (direct && LOCAL_WS.test(url)) {
    return direct.openStream(kind, url) as unknown as DirectStreamSocket as unknown as RemoteSocket;
  }
  return new WebSocket(url, localSocketProtocols(url)) as unknown as RemoteSocket;
}

/** Tests only: forget the secret. */
export function resetLocalSecretForTests(value = ""): void {
  localSecret = value;
}
