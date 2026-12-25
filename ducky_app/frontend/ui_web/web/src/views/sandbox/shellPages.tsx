// Pages made of more than one part: a page with the card that belongs beside it. Loaded when the
// first of them opens; each card's own code loads with its page.
import { Suspense, lazy, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { setVisibleInterval } from "../../utils/visibleInterval";
import type { ImagesPageProps } from "./ImagesPage";
import { PageBoundary } from "./detailCards";
import type { SandboxPageProps } from "./pageContract";
import { makeAllowedImagesApi, networkApi, proxyApi, runtimesApi, snapshotsApi, toolsApi } from "./sandboxApi";
import type { StorageApi } from "./StoragePage";
import type { UsagePageApi } from "./UsagePage";

const ImagesPage = lazy(() => import("./ImagesPage"));
const AllowedImagesCard = lazy(() => import("./AllowedImagesCard"));
const NetworksPage = lazy(() => import("./NetworksPage"));
const ProxyCard = lazy(() => import("./ProxyCard"));
const StoragePage = lazy(() => import("./StoragePage").then((m) => ({ default: m.StoragePage })));
const SnapshotsCard = lazy(() => import("./SnapshotsCard"));
const DevToolsCard = lazy(() => import("./DevToolsCard"));
const RuntimesCard = lazy(() => import("./RuntimesCard"));
const UsagePage = lazy(() => import("./UsagePage"));

/** A part of a page: it loads and fails on its own. */
function Part({ name, children }: { name: string; children: ReactNode }) {
  return (
    <PageBoundary name={name}>
      <Suspense fallback={<p className="sandbox-tab__muted" role="status">Loading…</p>}>{children}</Suspense>
    </PageBoundary>
  );
}

/** A chat with a sandbox, by its title. */
export interface ChatChoice {
  id: string;
  title: string;
}

/** An image a project's list refused, and the chat it was refused for. */
export interface RefusedImage {
  image: string;
  chat: string;
}

interface AllowedImagesProps {
  chats: readonly ChatChoice[];
  /** The selected row's chat ('' when none). */
  chatId: string;
  asked?: RefusedImage | null;
  /** The refused image was allowed, or left alone. */
  onAsked?(): void;
}

/** One project's allowed images. A refused image that led here stands above the list, one press from allowed. */
function AllowedImages({ chats, chatId, asked, onAsked }: AllowedImagesProps) {
  const [picked, setPicked] = useState("");
  const [turn, setTurn] = useState(0);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const chat = asked?.chat || picked || chatId || chats[0]?.id || "";
  // A new object makes the card read its list again.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  const api = useMemo(() => makeAllowedImagesApi(chat), [chat, turn]);
  useEffect(() => {
    if (asked) box.current?.scrollIntoView?.({ block: "nearest" });
  }, [asked]);
  if (!chat) return null;

  const allow = async (image: string) => {
    setBusy(true);
    setError("");
    try {
      const r = await api.add(image);
      if (!r.ok) return setError(r.fix ? `${r.error} ${r.fix}` : r.error);
      setPicked(chat); // stay with this project once the question is gone
      setTurn((n) => n + 1);
      onAsked?.();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div ref={box} style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      {asked ? (
        <div role="group" aria-label="Refused image" style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
          <span><b>{asked.image}</b> isn't on this project's list.</span>
          <button type="button" disabled={busy} onClick={() => void allow(asked.image)}>Allow {asked.image}</button>
          <button type="button" disabled={busy} onClick={onAsked}>Leave it out</button>
          {error ? <span role="alert" className="sandbox-tab__os-error">{error}</span> : null}
        </div>
      ) : null}
      {chats.length > 1 ? (
        <label>
          Project{" "}
          <select value={chat} disabled={!!asked} onChange={(e) => setPicked(e.target.value)}>
            {chats.some((c) => c.id === chat) ? null : <option value={chat}>This chat</option>}
            {chats.map((c) => <option key={c.id} value={c.id}>{c.title}</option>)}
          </select>
        </label>
      ) : null}
      <Part name="Allowed images"><AllowedImagesCard api={api} /></Part>
    </div>
  );
}

export type ImagesShellProps = ImagesPageProps & { allowed: AllowedImagesProps };
export function ImagesShell({ allowed, ...page }: ImagesShellProps) {
  return (
    <>
      <Part name="Images"><ImagesPage {...page} /></Part>
      <AllowedImages {...allowed} />
    </>
  );
}

export function NetworksShell(page: SandboxPageProps) {
  return (
    <>
      <Part name="Networks"><NetworksPage {...page} api={networkApi} /></Part>
      <div style={{ marginTop: 12 }}>
        <Part name="Proxy, certificates and mirrors"><ProxyCard api={proxyApi} /></Part>
      </div>
    </>
  );
}

export function StorageShell({ api }: { api: StorageApi }) {
  return (
    <>
      <Part name="Storage"><StoragePage api={api} /></Part>
      <Part name="Snapshots"><SnapshotsCard api={snapshotsApi} /></Part>
    </>
  );
}

/** Developer tools: the person's own tools on the engine, their editor, and the installed languages. */
export function ToolsPage({ chatId }: { chatId: string }) {
  return (
    <>
      <Part name="Own tools"><DevToolsCard api={toolsApi} chatId={chatId} /></Part>
      <Part name="Languages"><RuntimesCard api={runtimesApi} /></Part>
    </>
  );
}

/** Usage reads again while the tab is on screen. */
export function UsageShell({ api, everyMs = 5000 }: { api: UsagePageApi; everyMs?: number }) {
  const [tick, setTick] = useState(0);
  useEffect(() => setVisibleInterval(() => setTick((t) => t + 1), everyMs), [everyMs]);
  return <Part name="Usage"><UsagePage api={api} tick={tick} /></Part>;
}
