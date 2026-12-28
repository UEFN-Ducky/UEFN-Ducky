// Images page of the Sandbox tab: every sandbox image with its size, age, the
// chat that built it (or 'shared') and what uses it. Delete asks first and goes
// through the shell's `image_remove` command (sandbox_image_remove); a refusal
// shows its reason. While the VM is stopped the rows are the last known list.
// With `detail`, a click on a name opens the image's own page (ImageDetail) in place of the list;
// `api` adds its Contents tab (packages and their licenses, saved as SPDX), and a built image
// whose base moved on gets a 'newer base' chip.
import { Component, Fragment, useCallback, useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxAnswer } from "../../types/panel";
import { setVisibleInterval } from "../../utils/visibleInterval";
import type { SandboxPageProps, SandboxRow } from "./pageContract";
import { ConfirmBox, errorText, formatSize } from "./EngineBar";
import { plainImage } from "./plainName";
import ImageDetail, { type ImageDetailApi } from "./ImageDetail";
import type { ScanPaneApi } from "./ScanPane";
import type { SignatureChipApi } from "./SignatureChip";
import styles from "./ImagesPage.module.css";

export interface SandboxImageRow extends SandboxRow {
  name: string;
  /** Every name of the image, when it has more than `name`. */
  names?: readonly string[];
  /** null: not measured (shown as "—", never "0 MB"). */
  size_mb: number | null;
  /** Unix seconds the image was built or pulled; 0 = unknown. */
  created: number;
  /** The chat that built it; none = shared. */
  conv_id?: string;
  chat_title?: string;
  /** Containers using it; an image in use stays. */
  in_use_by?: string[];
  /** From the saved list, not a live engine. */
  stale?: boolean;
  /** Unix seconds a live engine last confirmed the row. */
  updated?: number;
  /** What it was built for, like "linux/arm64". */
  platform?: string;
  /** Its layers, when known: images share them, and a shared one is freed once. */
  layers?: readonly { digest: string; size_mb: number }[];
}

export interface ImagePackage {
  name: string;
  version: string;
  /** The package manager: apk, deb, npm, ... */
  kind: string;
  /** As the package declares it; "unknown" when it doesn't. */
  license: string;
}

/** `sandbox_image_sbom`. */
export interface ImageContents {
  image: string;
  image_id: string;
  total: number;
  kinds: { kind: string; count: number }[];
  licenses: { license: string; count: number }[];
  packages: ImagePackage[];
  /** More packages than rows; the saved file has them all. */
  truncated: boolean;
  /** Where the file was written, when a path was given. */
  saved?: string;
}

/** One base of an image Ducky built (`sandbox_base_updates`). */
export interface BaseUpdate {
  image: string;
  /** The build to do again (its id in the build history). */
  job: string;
  base: string;
  state: "update" | "current" | "pinned" | "unknown";
  /** "node:24-slim has a newer build than shop:1 uses." */
  said: string;
}

export interface BaseUpdates {
  /** Unix seconds; 0 = never. */
  checked: number;
  stale: boolean;
  items: BaseUpdate[];
}

/** The calls this page makes; its adapter stands in sandboxApi.ts (one object per tab: effects key on it). */
export interface ImagesPageApi {
  /** Lists the packages; with `saveTo` (a full path) also writes them there as SPDX.
   * `running`: not done yet, the same call waits on. */
  contents(image: string, saveTo?: string): Promise<SandboxAnswer<ImageContents | { running: true }>>;
  /** The kept answer; `refresh` asks the registries again. */
  baseUpdates(refresh: boolean): Promise<SandboxAnswer<BaseUpdates>>;
  /** Opens the build form filled in from this build, to take the newer base. */
  rebuild(update: BaseUpdate): void;
}

export interface ImagesPageProps extends SandboxPageProps {
  /** What Ducky's VM runs, like "linux/amd64": an image for another CPU says so. */
  hostPlatform?: string;
  api?: ImagesPageApi;
  /** The calls of an open image, bound to it. Each is asked for once per opening.
   * Without `detail` an image doesn't open; this page adds the way back, delete and the panes itself. */
  detail?(image: SandboxImageRow): Pick<ImageDetailApi, "image" | "detail" | "tag">;
  scan?(image: SandboxImageRow): ScanPaneApi;
  signature?(image: SandboxImageRow): SignatureChipApi;
  /** What an open image's buttons do, by image name; a missing one hides its button. */
  run?(name: string): void;
  push?(name: string): void;
  export?(name: string): void;
  /** Shows a container's row on the Sandboxes page. */
  openRow?(rowId: string): void;
}

/** One part of an open image: when it stops, the others stay. `instead` stands in for it. */
class Part extends Component<{ name: string; instead?: ReactNode; children: ReactNode }, { error: string }> {
  state = { error: "" };
  static getDerivedStateFromError(e: unknown) {
    return { error: errorText(e) || "It stopped." };
  }
  render() {
    if (!this.state.error) return this.props.children;
    return (
      <>
        <p className={styles.error} role="alert">
          {this.props.name} stopped: {this.state.error}
        </p>
        {this.props.instead}
      </>
    );
  }
}

const canRemove = (p: ImagesPageProps) => p.commands.some((c) => c.id === IMAGE_REMOVE_COMMAND);

/** Everything an open image calls. A part that can't be made is left out and named in `broken`. */
function bindImage(image: SandboxImageRow, page: { readonly current: ImagesPageProps }, back: () => void) {
  const p = page.current;
  const broken: string[] = [];
  const make = <T,>(name: string, part: (() => T) | undefined): T | undefined => {
    try {
      return part?.();
    } catch (e) {
      broken.push(`${name} stopped: ${errorText(e)}`);
      return undefined;
    }
  };
  const calls = make("The details", p.detail && (() => p.detail!(image)));
  const scan = make("The scan", p.scan && (() => p.scan!(image)));
  const signature = make("The signature check", p.signature && (() => p.signature!(image)));
  const contents = p.api && (
    <Part name="The contents">
      <ContentsPart api={p.api} image={image} />
    </Part>
  );
  // The handlers read the page as it is at the click, not as it was at the opening.
  const api: ImageDetailApi | undefined = calls && {
    ...calls,
    scan,
    signature,
    back,
    run: p.run && ((name) => page.current.run?.(name)),
    push: p.push && ((name) => page.current.push?.(name)),
    export: p.export && ((name) => page.current.export?.(name)),
    openRow: p.openRow && ((rowId) => page.current.openRow?.(rowId)),
    remove: canRemove(p) ? () => page.current.runCommand(IMAGE_REMOVE_COMMAND, [image.id]) : undefined,
    panes: contents ? [{ id: "contents", label: "Contents", content: contents }] : [],
  };
  return { api, contents, broken };
}

/** The open image, in place of the list. Leaving it ends every part's calls. */
function OpenImage({ image, updates, page, back }: { image: SandboxImageRow; updates: readonly BaseUpdate[]; page: ImagesPageProps; back(): void }) {
  const latest = useRef(page);
  latest.current = page;
  // Bound once per opening: the rows refresh every few seconds, and a new object would ask again.
  const [{ api, contents, broken }] = useState(() => bindImage(image, latest, back));
  const instead = (
    <>
      <p className={styles.note}>
        <button type="button" onClick={back}>
          All images
        </button>
      </p>
      {contents}
    </>
  );
  return (
    <div className={styles.page} data-narrow={String(page.narrow)}>
      {broken.map((said) => (
        <p key={said} className={styles.error} role="alert">
          {said}
        </p>
      ))}
      {updates.length > 0 && (
        <p className={styles.note}>
          {updates.map((u) => u.said).join(" ")}{" "}
          <button type="button" onClick={() => page.api?.rebuild(updates[0])}>
            Rebuild with it
          </button>
        </p>
      )}
      {api ? (
        <Part name="The details" instead={instead}>
          <ImageDetail api={api} />
        </Part>
      ) : (
        instead
      )}
    </div>
  );
}

/** The backend keeps its answer for a day; asking hourly notices when that day is over. */
export const BASES_EVERY_MS = 60 * 60_000;
export const SHOWN_PACKAGES = 200;
/** Pause between two asks; the backend itself waits before it answers `running`. */
const ASK_AGAIN_MS = 1000;

const count = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/** `localhost/ducky-1a2b3c4d/shop:1` as a file name: `shop-1.spdx.json`. */
export function contentsFileName(image: string): string {
  const last = image.split("@")[0].split("/").pop() || "image";
  return `${last.replace(/[^A-Za-z0-9._-]+/g, "-")}.spdx.json`;
}

function ContentsPart({ api, image }: { api: ImagesPageApi; image: SandboxImageRow }) {
  const [contents, setContents] = useState<ImageContents | null>(null);
  const [busy, setBusy] = useState<"" | "list" | "save">("");
  const [error, setError] = useState("");
  const [query, setQuery] = useState("");
  const [license, setLicense] = useState("");
  const [saving, setSaving] = useState(false);
  const [path, setPath] = useState("");
  const [saved, setSaved] = useState("");
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const ask = async (what: "list" | "save", saveTo?: string) => {
    setBusy(what);
    setError("");
    setSaved("");
    try {
      let reply = await api.contents(image.id, saveTo);
      while (reply.ok && "running" in reply) {
        await new Promise((r) => setTimeout(r, ASK_AGAIN_MS));
        if (!alive.current) return;
        reply = await api.contents(image.id, saveTo);
      }
      if (!alive.current) return;
      if (!reply.ok) {
        setError(errorText(reply));
        return;
      }
      setContents(reply);
      if (what === "save") {
        setSaved(reply.saved ?? "");
        setSaving(false);
      }
    } catch (e) {
      if (alive.current) setError(errorText(e));
    } finally {
      if (alive.current) setBusy("");
    }
  };

  const q = query.trim().toLowerCase();
  const found = useMemo(
    () =>
      (contents?.packages ?? []).filter(
        (p) => (!license || p.license === license) && (!q || [p.name, p.version, p.kind, p.license].some((s) => s.toLowerCase().includes(q))),
      ),
    [contents, license, q],
  );

  return (
    <section aria-label={`Contents of ${image.name || image.id}`}>
      <p className={styles.note}>
        <strong>Contents</strong>
        {contents ? ` · ${count(contents.total, "package")} ` : " "}
        {!contents && (
          <button type="button" disabled={!!busy} onClick={() => void ask("list")}>
            {busy === "list" ? "Reading the image…" : "List packages"}
          </button>
        )}
        {busy === "list" && " The first list also downloads the scanner and its database (about 275 MB), which can take minutes."}
        {contents && !saving && (
          <button
            type="button"
            onClick={() => {
              setSaving(true);
              setPath((was) => was || contentsFileName(image.name));
            }}
          >
            Save as…
          </button>
        )}
      </p>
      {error && (
        <p className={styles.error} role="alert">
          {error}
        </p>
      )}
      {saving && (
        <form
          aria-label="Save the package list"
          onSubmit={(e: FormEvent) => {
            e.preventDefault();
            void ask("save", path.trim());
          }}
        >
          <label>
            Save to (folder and file name){" "}
            <input value={path} onChange={(e) => setPath(e.target.value)} />
          </label>{" "}
          <button type="submit" disabled={!!busy || !path.trim()}>
            {busy === "save" ? "Saving…" : "Save"}
          </button>{" "}
          <button type="button" onClick={() => setSaving(false)}>
            Cancel
          </button>
        </form>
      )}
      {saved && (
        <p className={styles.note} role="status">
          Saved to {saved}
        </p>
      )}
      {contents && (
        <>
          <p className={styles.note}>
            <input type="search" aria-label="Search packages" placeholder="Search packages or licenses" value={query} onChange={(e) => setQuery(e.target.value)} />{" "}
            <select aria-label="License" value={license} onChange={(e) => setLicense(e.target.value)}>
              <option value="">All licenses</option>
              {contents.licenses.map((l) => (
                <option key={l.license} value={l.license}>
                  {l.license} ({l.count})
                </option>
              ))}
            </select>
          </p>
          {found.length === 0 ? (
            <p className={styles.note}>{contents.total ? "No package matches." : "This image has no packages the scanner knows."}</p>
          ) : (
            <ul aria-label="Packages">
              {found.slice(0, SHOWN_PACKAGES).map((p) => (
                <li key={`${p.kind}/${p.name}@${p.version}`}>
                  <code>
                    {p.name} {p.version}
                  </code>{" "}
                  · {p.kind} · {p.license}
                </li>
              ))}
            </ul>
          )}
          {found.length > SHOWN_PACKAGES && <p className={styles.note}>{count(found.length - SHOWN_PACKAGES, "more package")}: search to find one.</p>}
          {contents.truncated && <p className={styles.note}>Not every package is listed here; the saved file has them all.</p>}
        </>
      )}
    </section>
  );
}

/** Shell command ids this page runs; the shell maps them to the backend methods. */
export const IMAGE_REMOVE_COMMAND = "image_remove"; // sandbox_image_remove
export const VM_START_COMMAND = "vm_start";

const sizeText = (mb: number | null) => (mb ? formatSize(mb) : "—");

export function formatAge(created: number, nowMs: number = Date.now()): string {
  if (!(created > 0)) return "—";
  const s = Math.max(0, Math.floor(nowMs / 1000 - created));
  if (s < 60) return "just now";
  const ago = (n: number, unit: string) => `${n} ${unit}${n === 1 ? "" : "s"} ago`;
  if (s < 3600) return ago(Math.floor(s / 60), "minute");
  if (s < 86400) return ago(Math.floor(s / 3600), "hour");
  return ago(Math.floor(s / 86400), "day");
}

export type ImageSort = "name" | "size" | "age";
export type ImageFilter = "all" | "used" | "unused" | "nameless";
const FILTERS: readonly (readonly [ImageFilter, string])[] = [["all", "All"], ["used", "In use"], ["unused", "Unused"], ["nameless", "Without a name"]];
const SORTS: readonly (readonly [ImageSort, string])[] = [["name", "Image"], ["size", "Size"], ["age", "Built or pulled"]];

const isUsed = (r: SandboxImageRow) => !!r.in_use_by?.length;
/** Podman lists an image whose tag moved on without a name. */
const isNameless = (r: SandboxImageRow) => !r.name || r.name.includes("<none>");
const labelOf = (r: SandboxImageRow) => (isNameless(r) ? `no name · ${r.id.replace(/^sha256:/, "").slice(0, 12)}` : plainImage(r.name));

export function filterImages(rows: readonly SandboxImageRow[], filter: ImageFilter): SandboxImageRow[] {
  return rows.filter((r) => filter === "all" || (filter === "nameless" ? isNameless(r) : isUsed(r) === (filter === "used")));
}

/** Name A to Z, size largest first, age newest first; `reverse` turns it round. An unknown size or age stays last. */
export function sortImages(rows: readonly SandboxImageRow[], by: ImageSort, reverse = false): SandboxImageRow[] {
  const turn = reverse ? -1 : 1;
  const value = (r: SandboxImageRow) => (by === "size" ? r.size_mb || 0 : r.created);
  return [...rows].sort((a, b) => {
    if (by === "name") return turn * labelOf(a).localeCompare(labelOf(b), undefined, { numeric: true });
    const [x, y] = [value(a), value(b)];
    if (!(x > 0) || !(y > 0)) return Number(y > 0) - Number(x > 0);
    return turn * (y - x);
  });
}

/** At most this much goes: a layer several ticked images share counts once, one that a kept image has not at all. */
export function freedMb(ticked: readonly SandboxImageRow[], all: readonly SandboxImageRow[]): number {
  const gone = new Set(ticked.map((r) => r.id));
  const kept = new Set(all.filter((r) => !gone.has(r.id)).flatMap((r) => (r.layers ?? []).map((l) => l.digest)));
  const seen = new Set<string>();
  let mb = 0;
  for (const r of ticked) {
    if (!r.layers) mb += r.size_mb || 0;
    for (const l of r.layers ?? []) {
      if (kept.has(l.digest) || seen.has(l.digest)) continue;
      seen.add(l.digest);
      mb += l.size_mb;
    }
  }
  return mb;
}

/** The CPU an image is for, when the VM has another one; '' = it fits, or nobody knows. */
export function otherCpu(platform: string | undefined, host: string | undefined): string {
  const cpu = (p: string | undefined) => p?.split("/")[1] ?? "";
  return cpu(platform) && cpu(host) && cpu(platform) !== cpu(host) ? cpu(platform) : "";
}

const REGISTRIES: Record<string, string> = { "docker.io": "Docker Hub", "ghcr.io": "GitHub", "quay.io": "Quay", "mcr.microsoft.com": "Microsoft" };
/** Ducky's own box image: built again when it is needed. */
const isDuckys = (name: string) => /(^|\/)ducky-box(:|@|$)/.test(name);

/** Where an image came from: the chat that built it, Ducky, or the registry it was pulled from. */
export function imageFrom(r: Pick<SandboxImageRow, "name" | "chat_title" | "conv_id">): string {
  if (isDuckys(r.name)) return "Ducky's own";
  if (r.chat_title || r.conv_id) return r.chat_title || r.conv_id!;
  const registry = REGISTRIES[r.name.split("/")[0]];
  return registry ? `shared · ${registry}` : "shared";
}

export function ImagesPage(p: ImagesPageProps) {
  const images = p.rows as readonly SandboxImageRow[];
  const [asking, setAsking] = useState<readonly SandboxImageRow[] | null>(null);
  const [filter, setFilter] = useState<ImageFilter>("all");
  const [sort, setSort] = useState<{ by: ImageSort; reverse: boolean } | null>(null);
  const [restore, setRestore] = useState<null | (() => void)>(null);
  const [refusals, setRefusals] = useState<Record<string, string>>({});
  /** The image as it was when opened: a refresh that misses it doesn't close its page. */
  const [open, setOpen] = useState<SandboxImageRow | null>(null);
  /** The image just left: its name gets the focus back. */
  const left = useRef("");
  useEffect(() => {
    if (!open) left.current = "";
  }, [open]);
  const [bases, setBases] = useState<BaseUpdates | null>(null);
  const [basesBusy, setBasesBusy] = useState(false);
  const [basesError, setBasesError] = useState("");

  const { api } = p;
  const askBases = useCallback(
    async (refresh: boolean, live: () => boolean = () => true) => {
      if (!api) return;
      if (refresh) {
        setBasesBusy(true);
        setBasesError("");
      }
      try {
        const reply = await api.baseUpdates(refresh);
        if (!live()) return;
        if (reply.ok) setBases(reply);
        else if (refresh) setBasesError(errorText(reply)); // Only a click's refusal is shown.
      } catch (e) {
        if (refresh && live()) setBasesError(errorText(e));
      } finally {
        if (refresh && live()) setBasesBusy(false);
      }
    },
    [api],
  );
  useEffect(() => {
    if (!api) return;
    let on = true;
    const ask = () => void askBases(false, () => on);
    ask();
    const stop = setVisibleInterval(ask, BASES_EVERY_MS);
    return () => {
      on = false;
      stop();
    };
  }, [api, askBases]);
  const updatesOf = (r: SandboxImageRow) =>
    (bases?.items ?? []).filter((u) => u.state === "update" && (u.image === r.name || !!r.names?.includes(u.image)));

  const canDelete = canRemove(p);
  const canStart = p.commands.some((c) => c.id === VM_START_COMMAND);
  const cached = p.load === "offline" || images.some((r) => r.stale);
  const lastSeen = Math.max(0, ...images.map((r) => r.updated ?? 0));
  const totalMb = images.reduce((n, r) => n + (r.size_mb || 0), 0);

  const filtered = filterImages(images, filter);
  const shown = sort ? sortImages(filtered, sort.by, sort.reverse) : filtered;
  // Only what is on screen: a tick behind a filter never deletes.
  const ticked = shown.filter((r) => p.rowState.selected.has(r.id) && !isUsed(r) && !p.rowState.pending.has(r.id));
  const tick = (r: SandboxImageRow, on: boolean) => p.onSelect([...ticked.filter((t) => t.id !== r.id).map((t) => t.id), ...(on ? [r.id] : [])]);
  const sortBy = (by: ImageSort) => setSort((s) => ({ by, reverse: s?.by === by ? !s.reverse : false }));

  const ask = (rows: readonly SandboxImageRow[]) => {
    setRestore(() => p.captureFocus());
    setAsking(rows);
  };
  const close = () => {
    setAsking(null);
    restore?.();
    setRestore(null);
  };
  const remove = async (rows: readonly SandboxImageRow[]) => {
    close();
    setRefusals((m) => Object.fromEntries(Object.entries(m).filter(([id]) => !rows.some((r) => r.id === id))));
    if (rows.length > 1) p.onSelect([]);
    // One after another: a refused one keeps its own reason and the rest still go.
    for (const r of rows) {
      try {
        await p.runCommand(IMAGE_REMOVE_COMMAND, [r.id]);
      } catch (e) {
        setRefusals((m) => ({ ...m, [r.id]: errorText(e) }));
      }
    }
  };

  if (open) {
    const back = () => {
      left.current = open.id;
      setOpen(null);
    };
    return <OpenImage image={open} updates={updatesOf(open)} page={p} back={back} />;
  }

  return (
    <div className={styles.page} data-narrow={String(p.narrow)}>
      <h3 className={styles.hidden}>
        Images · {images.length}
        {totalMb > 0 ? ` · ${formatSize(totalMb)}` : ""}
      </h3>

      {p.load === "loading" && images.length > 0 && (
        <p className={styles.note} role="status">
          Showing the last known images while the list refreshes.
        </p>
      )}
      {cached && p.load !== "loading" && (
        <p className={styles.note} role="status">
          Last known images{lastSeen ? ` (as of ${new Date(lastSeen * 1000).toLocaleString()})` : ""}. The sandbox VM
          isn't answering.
          {canStart && (
            <>
              {" "}
              <button type="button" onClick={() => void p.runCommand(VM_START_COMMAND, []).catch(() => undefined)}>
                Start
              </button>{" "}
              to refresh.
            </>
          )}
        </p>
      )}
      {p.load === "error" && p.error && (
        <p className={styles.error} role="alert">
          {p.error}{" "}
          <button type="button" onClick={() => void p.runCommand("refresh", []).catch(() => undefined)}>
            Retry
          </button>
        </p>
      )}
      {p.load === "loading" && images.length === 0 && <p className={styles.note} role="status">Loading images…</p>}
      {p.load === "ready" && images.length === 0 && <p className={styles.note}>No sandbox images yet.</p>}

      {api && images.length > 0 && (
        <p className={styles.note}>
          <button type="button" disabled={basesBusy} onClick={() => void askBases(true)}>
            {basesBusy ? "Checking bases…" : "Check for newer bases"}
          </button>
          {bases && bases.checked > 0 ? ` Checked ${formatAge(bases.checked)}.` : ""}
        </p>
      )}
      {basesError && (
        <p className={styles.error} role="alert">
          {basesError}
        </p>
      )}

      {images.length > 0 && (
        <p className={styles.note} role="group" aria-label="Show images">
          {FILTERS.map(([id, label]) => (
            <Fragment key={id}>
              <button type="button" aria-pressed={filter === id} onClick={() => setFilter(id)}>
                {label}
              </button>{" "}
            </Fragment>
          ))}
          {p.narrow && (
            // The column heads are not shown on a narrow page.
            <select aria-label="Sort by" value={sort?.by ?? ""} onChange={(e) => setSort(e.target.value ? { by: e.target.value as ImageSort, reverse: false } : null)}>
              <option value="">As listed</option>
              {SORTS.map(([by, label]) => (
                <option key={by} value={by}>
                  {label}
                </option>
              ))}
            </select>
          )}
        </p>
      )}
      {canDelete && ticked.length > 0 && (
        <p className={styles.note} role="group" aria-label="Ticked images">
          {count(ticked.length, "image")}
          {freedMb(ticked, images) > 0 ? `, frees up to ${formatSize(freedMb(ticked, images))}` : ""}{" "}
          <button type="button" onClick={() => ask(ticked)}>
            Delete ticked…
          </button>{" "}
          <button type="button" onClick={() => p.onSelect([])}>
            Untick all
          </button>
        </p>
      )}
      {images.length > 0 && shown.length === 0 && <p className={styles.note}>No image matches this filter.</p>}

      {shown.length > 0 && (
        <table className={styles.table}>
          <thead>
            <tr>
              {SORTS.map(([by, label]) => (
                <th key={by} scope="col" aria-sort={sort?.by !== by ? "none" : (by === "name") !== sort.reverse ? "ascending" : "descending"}>
                  <button type="button" onClick={() => sortBy(by)}>
                    {label}
                  </button>
                </th>
              ))}
              <th scope="col">From</th>
              <th scope="col">In use by</th>
              {canDelete && <th scope="col">
                <span className={styles.hidden}>Actions</span>
              </th>}
            </tr>
          </thead>
          <tbody>
            {shown.map((r) => {
              const users = r.in_use_by ?? [];
              const label = labelOf(r);
              const cpu = otherCpu(r.platform, p.hostPlatform);
              const pending = p.rowState.pending.get(r.id);
              const refusal = refusals[r.id];
              const updates = updatesOf(r);
              return (
                <tr key={r.id} data-row={r.id} data-stale={r.stale ? "true" : undefined}>
                  <td data-label="Image">
                    <span className={styles.name}>
                      {canDelete && (
                        <input
                          type="checkbox"
                          aria-label={`Tick ${label}`}
                          checked={ticked.includes(r)}
                          disabled={users.length > 0 || !!pending}
                          title={users.length ? `Stays while ${users.join(", ")} uses it` : undefined}
                          onChange={(e) => tick(r, e.target.checked)}
                        />
                      )}
                      <span className="sandbox-tab__kind">{isDuckys(r.name) ? <Icons.Shield /> : <Icons.Layers />}</span>
                      {p.detail ? (
                        <button
                          type="button"
                          title={r.name || undefined}
                          ref={(el) => {
                            if (el && left.current === r.id) el.focus();
                          }}
                          onClick={() => setOpen(r)}
                        >
                          {label}
                        </button>
                      ) : (
                        label
                      )}
                      {cpu && (
                        <span className="sandbox-tab__chip" title={`Built for ${r.platform}; Ducky's VM runs ${p.hostPlatform}.`}>
                          for {cpu}
                        </span>
                      )}
                      {updates.length > 0 && (
                        <span className="sandbox-tab__chip" title={updates.map((u) => u.said).join(" ")}>
                          newer base
                        </span>
                      )}
                    </span>
                    {api && updates.length > 0 && (
                      <button type="button" aria-label={`Rebuild ${label} with it`} title={updates[0].said} onClick={() => api.rebuild(updates[0])}>
                        Rebuild with it
                      </button>
                    )}
                  </td>
                  <td data-label="Size">{sizeText(r.size_mb)}</td>
                  <td data-label="Built or pulled">{formatAge(r.created)}</td>
                  <td data-label="From">{imageFrom(r)}</td>
                  <td data-label="In use by" className={users.length ? styles.inUse : undefined}>{users.length ? users.join(", ") : "not in use"}</td>
                  {canDelete && (
                    <td data-label="" className={styles.act}>
                      {pending ? (
                        <span>{pending === IMAGE_REMOVE_COMMAND ? "deleting…" : `${pending}…`}</span>
                      ) : (
                        <button
                          type="button"
                          className="icon-btn"
                          disabled={users.length > 0}
                          title={users.length ? `Stays while ${users.join(", ")} uses it` : "Delete"}
                          aria-label={`Delete ${label}`}
                          onClick={() => ask([r])}
                        >
                          <Icons.Trash />
                        </button>
                      )}
                      {refusal && (
                        <span className={styles.error} role="alert">
                          Couldn't delete {label}: {refusal}
                        </span>
                      )}
                    </td>
                  )}
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
      {images.length > 0 && (
        <p className={styles.note}>An image in use stays until what runs on it is removed. Ducky's own image is built again when it is needed.</p>
      )}

      {asking && (
        <ConfirmBox
          title={asking.length === 1 ? `Delete image ${labelOf(asking[0])}?` : `Delete ${asking.length} images?`}
          confirmLabel="Delete"
          onCancel={close}
          onConfirm={() => void remove(asking)}
        >
          {asking.length > 1 && (
            <ul>
              {asking.map((r) => (
                <li key={r.id}>{labelOf(r)}</li>
              ))}
            </ul>
          )}
          {freedMb(asking, images) > 0 ? `This frees up to ${formatSize(freedMb(asking, images))}. ` : ""}
          {asking.length === 1 ? "A sandbox that needs it builds or pulls it again." : "A sandbox that needs one of them builds or pulls it again."}
        </ConfirmBox>
      )}
    </div>
  );
}

export default ImagesPage;
