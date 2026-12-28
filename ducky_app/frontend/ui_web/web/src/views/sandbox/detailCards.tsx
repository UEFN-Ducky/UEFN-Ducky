// The cards under a row's Details (ports, devices, sync…): which row kinds each is for, and how its
// calls are bound to the row. A card's code loads when a row of its kind is opened; each stands in
// its own error boundary; one whose first call answers `unsupported` is not shown.
import { Component, Suspense, lazy, useCallback, useMemo, useState, type ComponentType, type ErrorInfo, type ReactNode } from "react";
import type { SandboxRow, SandboxRowKind } from "../../types/panel";
import { makeConnectionsApi, makeDevicesApi, makeGpuApi, makePortsApi, makeRevisionsApi, makeSyncApi, refused } from "./sandboxApi";

/** Keeps a page or card that throws from taking the tab with it: its name, why, and Retry. */
export class PageBoundary extends Component<{ name: string; children: ReactNode }, { error: string }> {
  state = { error: "" };
  static getDerivedStateFromError(e: Error) {
    return { error: e.message || "It stopped." };
  }
  componentDidCatch(_e: Error, _info: ErrorInfo) {}
  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div role="alert" className="sandbox-tab__error">
        <span>{this.props.name} stopped: {this.state.error}</span>
        <button type="button" onClick={() => this.setState({ error: "" })}>Retry</button>
      </div>
    );
  }
}

export interface DetailCardProps {
  row: SandboxRow;
  /** The card can't work in this Ducky: take it off the pane. */
  hide(): void;
}

export interface DetailCard {
  id: string;
  title: string;
  kinds: readonly SandboxRowKind[];
  load(): Promise<{ default: ComponentType<DetailCardProps> }>;
  /** When this changes for the same row, the card starts over (what it read is about the old state). */
  freshWith?(row: SandboxRow): string;
}

/** `api` with each call watched until one is answered: if that answer is `unsupported`, `hide` runs. */
export function hideWhenUnsupported<A extends object>(api: A, hide: () => void): A {
  let answered = false;
  const look = (r: unknown) => {
    if (answered) return;
    if (refused(r) && r.code === "unsupported") hide();
    else answered = true;
  };
  return Object.fromEntries(
    Object.entries(api).map(([name, value]) => [
      name,
      typeof value !== "function" ? value : (...args: unknown[]) => {
        const out: unknown = value.apply(api, args);
        if (out instanceof Promise) out.then(look, () => undefined);
        return out;
      },
    ]),
  ) as A;
}

/** One card: `api` builds its calls for a row, once per row (cards load in an effect keyed on `api`). */
export function defineCard<A extends object>(entry: {
  id: string;
  title: string;
  kinds: readonly SandboxRowKind[];
  load(): Promise<{ default: ComponentType<{ api: A }> }>;
  api(row: SandboxRow): A;
  freshWith?(row: SandboxRow): string;
}): DetailCard {
  return {
    freshWith: entry.freshWith,
    id: entry.id,
    title: entry.title,
    kinds: entry.kinds,
    async load() {
      const Card = (await entry.load()).default;
      return {
        default: function BoundCard({ row, hide }: DetailCardProps) {
          // Each poll brings a new row object; only another row, chat or project means other calls.
          // eslint-disable-next-line react-hooks/exhaustive-deps
          const api = useMemo(() => hideWhenUnsupported(entry.api(row), hide), [row.id, row.conv_id, row.project, hide]);
          return <Card api={api} />;
        },
      };
    },
  };
}

/** Every card, in the order the pane draws them. What a whole chat is allowed (devices, synced
 *  folders) stands on its sandbox row, not on each of its containers. */
export const detailCards: readonly DetailCard[] = [
  defineCard({ id: "ports", title: "Ports", kinds: ["container"], load: () => import("./PortsCard"), api: (r) => makePortsApi(r.id), freshWith: (r) => r.state }),
  defineCard({ id: "revisions", title: "Revisions", kinds: ["stack"], load: () => import("./RevisionsCard"), api: (r) => makeRevisionsApi(r.project ?? "", r.conv_id ?? "") }),
  defineCard({ id: "connections", title: "Connections", kinds: ["sandbox"], load: () => import("./ConnectionsCard"), api: (r) => makeConnectionsApi(r.conv_id ?? "") }),
  defineCard({ id: "sync", title: "Synced folders", kinds: ["sandbox"], load: () => import("./SyncCard"), api: (r) => makeSyncApi(r.conv_id ?? "") }),
  defineCard({ id: "gpu", title: "GPU", kinds: ["sandbox"], load: () => import("./GpuCard"), api: (r) => makeGpuApi(r.conv_id ?? "", r.project || r.chat_title || r.name) }),
  defineCard({ id: "devices", title: "Devices", kinds: ["sandbox"], load: () => import("./DevicesCard"), api: (r) => makeDevicesApi(r.conv_id ?? "") }),
];

const loaded = new WeakMap<DetailCard, ComponentType<DetailCardProps>>();
/** A card's lazy component, one per card for the app's life. */
function lazyCard(card: DetailCard): ComponentType<DetailCardProps> {
  let C = loaded.get(card);
  if (!C) loaded.set(card, (C = lazy(card.load)));
  return C;
}

function CardSlot({ card, row }: { card: DetailCard; row: SandboxRow }) {
  const [hidden, setHidden] = useState(false);
  const hide = useCallback(() => setHidden(true), []);
  if (hidden) return null;
  const Card = lazyCard(card);
  return (
    <PageBoundary name={card.title}>
      <Suspense fallback={null}><Card row={row} hide={hide} /></Suspense>
    </PageBoundary>
  );
}

/** The cards for one row, by its kind. */
export function DetailCards({ row, cards = detailCards }: { row: SandboxRow; cards?: readonly DetailCard[] }) {
  return <>{cards.filter((c) => c.kinds.includes(row.kind)).map((c) => <CardSlot key={`${row.id}:${c.id}:${c.freshWith?.(row) ?? ""}`} card={c} row={row} />)}</>;
}
