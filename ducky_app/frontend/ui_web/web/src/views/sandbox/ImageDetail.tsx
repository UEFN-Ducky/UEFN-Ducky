// One image: what it is made of, who uses it and its names. Only the open image is read.
// Values that look like keys arrive already hidden. The scan and other panes are their own
// components; they show here when the api brings them.
import { useCallback, useEffect, useRef, useState, type FormEvent, type KeyboardEvent, type ReactNode } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxAnswer } from "../../types/panel";
import { copyTextOrThrow } from "../../utils/copyText";
import { ConfirmBox, errorText, formatSize } from "./EngineBar";
import { formatAge } from "./ImagesPage";
import { rovingIndex } from "./pageContract";
import { plainImage } from "./plainName";
import ScanPane, { type ScanPaneApi } from "./ScanPane";
import SignatureChip, { type SignatureChipApi } from "./SignatureChip";
import styles from "./ImageDetail.module.css";

export interface ImageLayer {
  /** As its Dockerfile has it: "RUN npm ci". */
  step: string;
  /** Bytes. */
  size: number;
  largest: boolean;
}

export interface ImageValue {
  name: string;
  value: string;
  /** Looks like a key: `value` is only dots. */
  hidden: boolean;
}

export interface ImageUser {
  row_id: string;
  /** "shop/db" for a stack's or pod's, else the container's name. */
  name: string;
  container: string;
  stack: string;
  state: string;
  conv_id: string;
}

export interface ImageFacts {
  id: string;
  name: string;
  tags: string[];
  digest: string;
  /** Bytes. */
  size: number;
  /** "linux/amd64". */
  platform: string;
  /** Built for another CPU type than this PC's. */
  foreign: boolean;
  /** Unix seconds; 0 = unknown. */
  created: number;
  command: string[];
  entrypoint: string[];
  ports: string[];
  env: ImageValue[];
  labels: ImageValue[];
  user: string;
  folder: string;
  layers: ImageLayer[];
  used_by: ImageUser[];
  /** What Ducky's own build of it was made from; null for an image from elsewhere. */
  built?: string | null;
  /** Ducky's own box image. */
  own: boolean;
}

/** `move` and `remove_used` are the person's yes to a `confirm` answer. */
export type ImageTagAction = "add" | "remove" | "move" | "remove_used";
/** Something else uses the name: `confirm` is the action to send after a yes. */
export interface ImageTagQuestion {
  ok: false;
  code: "confirm";
  error: string;
  confirm: ImageTagAction;
}
export type ImageTagAnswer = SandboxAnswer<{ tags: string[]; note?: string | null }> | ImageTagQuestion;

/** The calls this component makes, bound to one image; its adapter stands in sandboxApi.ts.
 * A missing optional call hides its button or pane. */
export interface ImageDetailApi {
  /** Its id or a name; a new one starts the page afresh. */
  image: string;
  /** sandbox_image_detail(image) */
  detail(): Promise<SandboxAnswer<{ image: ImageFacts }>>;
  /** sandbox_image_tag(action, image, tag) */
  tag(action: ImageTagAction, tag: string): Promise<ImageTagAnswer>;
  run?(name: string): void;
  push?(name: string): void;
  export?(name: string): void;
  /** sandbox_image_remove(id). Rejects on a refusal. */
  remove?(id: string): Promise<void>;
  /** Selects a container's row on the Sandboxes page. */
  openRow?(rowId: string): void;
  /** Back to the list; also after a delete. */
  back?(): void;
  scan?: ScanPaneApi;
  signature?: SignatureChipApi;
  /** Further panes, each a tab after the built-in ones (contents). */
  panes?: readonly { id: string; label: string; content: ReactNode }[];
}

const MB = 1024 * 1024;
export const sizeText = (bytes: number) => (bytes > 0 && bytes < MB ? `${Math.max(1, Math.round(bytes / 1024))} KB` : formatSize(bytes / MB));

/** `docker.io/library/postgres:17` reads as `postgres:17`, a chat's own `localhost/ducky-1a2b3c4d/shop:1` as `shop:1`. */
export const shortName = (name: string) => plainImage(name).replace(/^docker\.io\/library\/|^docker\.io\/|^localhost\//, "");

const refusalText = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);

function CopyButton({ what, text }: { what: string; text: string }) {
  const [said, setSaid] = useState("");
  const copy = async () => {
    try {
      await copyTextOrThrow(text);
      setSaid("Copied");
    } catch {
      setSaid("Couldn't copy");
    }
  };
  return (
    <>
      <button type="button" className="icon-btn" aria-label={`Copy ${what}`} title={`Copy ${what}`} onClick={() => void copy()}>
        <Icons.Copy />
      </button>
      {said && (
        <span role="status" className={styles.muted}>
          {said}
        </span>
      )}
    </>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </>
  );
}

function Values({ title, values }: { title: string; values: readonly ImageValue[] }) {
  if (!values.length) return null;
  return (
    <section className={styles.card} aria-label={title}>
      <h4 className={styles.heading}>{title}</h4>
      <dl className={styles.facts}>
        {values.map((v) => (
          <Fact key={v.name} label={v.name}>
            <code title={v.hidden ? "Looks like a key, so Ducky hides it" : undefined}>{v.value || "(empty)"}</code>
          </Fact>
        ))}
      </dl>
    </section>
  );
}

function InfoTab({ image, tags }: { image: ImageFacts; tags: ReactNode }) {
  return (
    <>
      <section className={styles.card} aria-label="Facts">
        <dl className={styles.facts}>
          <Fact label="Id">
            <code>{image.id.slice(0, 12)}</code>
            <CopyButton what="id" text={image.id} />
          </Fact>
          {image.digest && (
            <Fact label="Digest">
              <code>{image.digest}</code>
              <CopyButton what="digest" text={image.digest} />
            </Fact>
          )}
          <Fact label="Built or pulled">{formatAge(image.created)}</Fact>
          {image.built && <Fact label="This build">{image.built}</Fact>}
          <Fact label="CPU type">{image.platform || "unknown"}</Fact>
          <Fact label="Entrypoint">{image.entrypoint.length ? <code>{image.entrypoint.join(" ")}</code> : "none"}</Fact>
          <Fact label="Command">{image.command.length ? <code>{image.command.join(" ")}</code> : "none"}</Fact>
          <Fact label="Ports">{image.ports.join(", ") || "none"}</Fact>
          <Fact label="User">{image.user || "root"}</Fact>
          <Fact label="Folder">{image.folder || "/"}</Fact>
        </dl>
      </section>
      {tags}
      <Values title="Variables" values={image.env} />
      <Values title="Labels" values={image.labels} />
    </>
  );
}

function LayersTab({ image }: { image: ImageFacts }) {
  const total = image.layers.reduce((n, l) => n + l.size, 0);
  if (!image.layers.length) return <p className={styles.muted}>This image doesn't say how it was built.</p>;
  return (
    <ol className={styles.layers} aria-label="Layers">
      {image.layers.map((layer, i) => (
        <li key={i} data-largest={layer.largest || undefined}>
          <code className={styles.step}>{layer.step || "(no step recorded)"}</code>
          {layer.largest && <span className={styles.chipWarn}>largest</span>}
          <span className={styles.size}>{layer.size ? `${sizeText(layer.size)} of ${sizeText(total)}` : "no files"}</span>
          {layer.size > 0 && (
            <meter className="sandbox-tab__meter" min={0} max={1} value={layer.size / total} aria-label={`Share of layer ${i + 1}`} />
          )}
        </li>
      ))}
    </ol>
  );
}

function UsedByTab({ users, openRow }: { users: readonly ImageUser[]; openRow?: (rowId: string) => void }) {
  if (!users.length) return <p className={styles.muted}>Nothing uses this image. It can be deleted.</p>;
  return (
    <ul className={styles.users} aria-label="Used by">
      {users.map((u) => (
        <li key={u.row_id}>
          {openRow ? (
            <button type="button" className={styles.link} title={`Show ${u.container}`} onClick={() => openRow(u.row_id)}>
              {u.name}
            </button>
          ) : (
            <span>{u.name}</span>
          )}
          <span className={u.state === "running" ? styles.chipOn : styles.chip}>{u.state || "unknown"}</span>
        </li>
      ))}
    </ul>
  );
}

function TagsCard({ api, image, adding, onChanged }: { api: ImageDetailApi; image: ImageFacts; adding: number; onChanged(): Promise<void> }) {
  const [tag, setTag] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [error, setError] = useState("");
  const [asked, setAsked] = useState<{ tag: string; question: ImageTagQuestion } | null>(null);
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (adding) input.current?.focus();
  }, [adding]);

  const change = async (action: ImageTagAction, name: string) => {
    setAsked(null);
    setBusy(true);
    setNote("");
    setError("");
    try {
      const r = await api.tag(action, name);
      if (r.ok) {
        setNote(r.note ?? "");
        if (action === "add" || action === "move") setTag("");
        await onChanged();
      } else if ("confirm" in r && r.confirm) setAsked({ tag: name, question: r });
      else setError(refusalText(r));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const add = (e: FormEvent) => {
    e.preventDefault();
    if (tag.trim()) void change("add", tag.trim());
  };

  return (
    <section className={styles.card} aria-label="Tags">
      <h4 className={styles.heading}>Tags</h4>
      <ul className={styles.tags}>
        {image.tags.map((name) => (
          <li key={name} className={styles.chip}>
            <span title={name}>{plainImage(name)}</span>
            {!image.own && (
              <button type="button" className="icon-btn" disabled={busy} aria-label={`Remove tag ${name}`} title="Remove this tag; the image stays" onClick={() => void change("remove", name)}>
                <Icons.Trash />
              </button>
            )}
          </li>
        ))}
        {!image.tags.length && <li className={styles.muted}>No tag: this image has no name.</li>}
      </ul>
      <form className={styles.row} onSubmit={add}>
        <input ref={input} aria-label="New tag" value={tag} disabled={busy} placeholder="ghcr.io/me/api:1.4" onChange={(e) => setTag(e.target.value)} />
        <button type="submit" disabled={busy || !tag.trim()}>
          Add tag
        </button>
      </form>
      {note && (
        <p role="status" className={styles.muted}>
          {note}
        </p>
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {asked && (
        <ConfirmBox
          title={asked.question.confirm === "move" ? `Move ${asked.tag} to this image?` : `Remove the tag ${asked.tag}?`}
          confirmLabel={asked.question.confirm === "move" ? "Move" : "Remove"}
          onCancel={() => setAsked(null)}
          onConfirm={() => void change(asked.question.confirm, asked.tag)}
        >
          {asked.question.error}
        </ConfirmBox>
      )}
    </section>
  );
}

function Detail({ api }: { api: ImageDetailApi }) {
  const [image, setImage] = useState<ImageFacts | null>(null);
  const [error, setError] = useState("");
  const [tab, setTab] = useState("info");
  /** Clicks on Tag since a tab was picked: each one focuses the new tag's field. */
  const [adding, setAdding] = useState(0);
  const [asking, setAsking] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const tabs = useRef<HTMLDivElement>(null);
  const alive = useRef(true);
  // The adapter may be a new object on each render; only a new image reads again.
  const calls = useRef(api);
  calls.current = api;

  const load = useCallback(async () => {
    try {
      const r = await calls.current.detail();
      if (!alive.current) return;
      if (r.ok) setImage(r.image);
      setError(r.ok ? "" : refusalText(r));
    } catch (e) {
      if (alive.current) setError(errorText(e));
    }
  }, []);
  useEffect(() => {
    alive.current = true;
    void load();
    return () => void (alive.current = false);
  }, [load]);

  const remove = async (id: string) => {
    setAsking(false);
    setDeleting(true);
    setError("");
    try {
      await api.remove?.(id);
      api.back?.();
    } catch (e) {
      if (alive.current) setError(errorText(e));
    } finally {
      if (alive.current) setDeleting(false);
    }
  };

  const back = api.back && (
    <button type="button" onClick={() => api.back?.()}>
      All images
    </button>
  );
  const alert = error && (
    <p role="alert" className={styles.error}>
      {error}
    </p>
  );
  if (!image) {
    return (
      <section className={styles.page} aria-label="Image">
        <div className={styles.row}>
          {back}
          {error && (
            <button type="button" onClick={() => void load()}>
              Try again
            </button>
          )}
        </div>
        {alert || <p role="status" className={styles.muted}>Reading the image…</p>}
      </section>
    );
  }

  const users = image.used_by;
  const userNames = users.map((u) => u.name).join(", ");
  const panes = [
    { id: "info", label: "Info", content: <InfoTab image={image} tags={<TagsCard api={api} image={image} adding={adding} onChanged={load} />} /> },
    { id: "layers", label: "Layers", content: <LayersTab image={image} /> },
    { id: "used", label: `Used by (${users.length})`, content: <UsedByTab users={users} openRow={api.openRow} /> },
    ...(api.scan ? [{ id: "scan", label: "Vulnerabilities", content: <ScanPane api={api.scan} /> }] : []),
    ...(api.panes ?? []),
  ];
  const at = Math.max(0, panes.findIndex((p) => p.id === tab));
  const choose = (id: string) => {
    setTab(id);
    setAdding(0);
  };
  const onTabKey = (e: KeyboardEvent) => {
    const next = rovingIndex(e.key, at, panes.length);
    if (next === null) return;
    e.preventDefault();
    choose(panes[next].id);
    tabs.current?.querySelectorAll<HTMLElement>('[role="tab"]')[next]?.focus();
  };

  return (
    <section className={styles.page} aria-label={`Image ${image.name}`}>
      <header className={styles.head}>
        {back}
        <span className="sandbox-tab__kind">{image.own ? <Icons.Shield /> : <Icons.Layers />}</span>
        <h3 className={styles.title} title={image.name}>
          {shortName(image.name)}
        </h3>
        <CopyButton what="name" text={image.name} />
        <span className={styles.chip}>{image.size ? sizeText(image.size) : "—"}</span>
        {image.platform && (
          <span className={image.foreign ? styles.chipWarn : styles.chip} title={image.foreign ? "Built for another CPU type than this PC's" : image.platform}>
            {image.platform.split("/").pop()}
          </span>
        )}
        <span className={users.length ? styles.chipOn : styles.chip}>{users.length ? `used by ${userNames}` : "not in use"}</span>
        {api.signature && <SignatureChip api={api.signature} />}
        <span className={styles.actions}>
          {api.run && (
            <button type="button" onClick={() => api.run?.(image.name)}>
              Run
            </button>
          )}
          {api.push && (
            <button type="button" disabled={!image.tags.length} title={image.tags.length ? undefined : "Give it a tag first"} onClick={() => api.push?.(image.name)}>
              Push
            </button>
          )}
          <button
            type="button"
            disabled={image.own}
            onClick={() => {
              setTab("info");
              setAdding((n) => n + 1);
            }}
          >
            Tag
          </button>
          {api.export && (
            <button type="button" onClick={() => api.export?.(image.name)}>
              Export
            </button>
          )}
          {api.remove && (
            <button type="button" disabled={users.length > 0 || deleting} title={users.length ? `Stays while ${userNames} uses it` : undefined} onClick={() => setAsking(true)}>
              {deleting ? "Deleting…" : "Delete"}
            </button>
          )}
        </span>
      </header>
      {alert}
      {asking && (
        <ConfirmBox title={`Delete image ${shortName(image.name)}?`} confirmLabel="Delete" onCancel={() => setAsking(false)} onConfirm={() => void remove(image.id)}>
          {image.size ? `It is ${sizeText(image.size)}; layers other images share stay. ` : ""}A sandbox that needs it builds or pulls it again.
        </ConfirmBox>
      )}
      <div ref={tabs} role="tablist" aria-label="Image details" className={styles.tabs} onKeyDown={onTabKey}>
        {panes.map((p, i) => (
          <button key={p.id} type="button" role="tab" aria-selected={i === at} tabIndex={i === at ? 0 : -1} className={i === at ? styles.tabActive : styles.tab} onClick={() => choose(p.id)}>
            {p.label}
          </button>
        ))}
      </div>
      <div role="tabpanel" aria-label={panes[at].label} className={styles.panel}>
        {panes[at].content}
      </div>
    </section>
  );
}

/** Another image starts afresh, so no fact shows under the wrong name. */
export default function ImageDetail({ api }: { api: ImageDetailApi }) {
  return <Detail key={api.image} api={api} />;
}
