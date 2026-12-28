/** What the launcher and the dialog page say to each other over `chrome.webview`. */

export interface Ask {
  id: number | string;
  kind: string;
  [field: string]: unknown;
}

export interface Reply {
  button: "ok" | "cancel" | "extra";
  text?: string;
  user?: string;
  password?: string;
  remember?: boolean;
  /** The picked row of a `menu`. */
  pick?: number | string;
}

/** What each kind of dialog gets from the page. */
export interface KindProps {
  ask: Ask;
  /** Answered: the card is on its way out. */
  closing: boolean;
  answer: (reply: Reply) => void;
}

interface WebViewHost {
  postMessage: (message: string) => void;
  addEventListener: (type: "message", listener: (ev: { data: unknown }) => void) => void;
}

function host(): WebViewHost | undefined {
  return (window as Window & { chrome?: { webview?: WebViewHost } }).chrome?.webview;
}

export function post(message: object): void {
  host()?.postMessage(JSON.stringify(message));
}

/** A question, or null for everything else on this channel (the app's shim shares it). */
export function parseAsk(data: unknown): Ask | null {
  let msg = data;
  if (typeof msg === "string") {
    try {
      msg = JSON.parse(msg);
    } catch {
      return null;
    }
  }
  if (!msg || typeof msg !== "object") return null;
  const { id, kind } = msg as Record<string, unknown>;
  if ((typeof id !== "number" && typeof id !== "string") || typeof kind !== "string") return null;
  return msg as Ask;
}

let waiting: Ask[] = [];
let listener: ((ask: Ask) => void) | null = null;
const heard = new WeakSet<object>();

/** Listens from now on. What comes before the page has drawn waits for `onAsk`. */
export function listenForAsks(): void {
  const h = host();
  if (!h || heard.has(h)) return;
  heard.add(h);
  h.addEventListener("message", (ev) => {
    const ask = parseAsk(ev.data);
    if (!ask) return;
    if (listener) listener(ask);
    else waiting.push(ask);
  });
}

export function onAsk(cb: (ask: Ask) => void): () => void {
  listenForAsks();
  listener = cb;
  const early = waiting;
  waiting = [];
  early.forEach(cb);
  return () => {
    if (listener === cb) listener = null;
  };
}

export function textOf(value: unknown): string {
  return typeof value === "string" ? value : typeof value === "number" ? String(value) : "";
}

/** Someone else's name inside one of our sentences: one line, no turned or hidden writing. */
export function plainName(value: unknown): string {
  return textOf(value)
    .replace(/\s+/g, " ")
    .replace(/[\p{Cc}\p{Cf}]/gu, "")
    .trim();
}

/** A name a stranger chose, short enough not to push the question away. */
export function shortName(value: unknown): string {
  const letters = Array.from(plainName(value));
  return letters.length > 80 ? `${letters.slice(0, 79).join("")}\u2026` : letters.join("");
}

export function linesOf(value: unknown): string[] {
  const rows = Array.isArray(value) ? value : [value];
  return rows.map(plainName).filter(Boolean);
}
