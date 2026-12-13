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
