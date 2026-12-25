// The images one project's containers may run. An empty list is no limit; the first entry turns
// the limit on, so the card says so before and after. What the list refused can be allowed here.
import { useCallback, useEffect, useState, type FormEvent } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export type AllowedImagesAnswer = SandboxAnswer<{
  images: string[];
  /** Images the list refused lately and still doesn't allow, the newest first. */
  refused?: string[];
}>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * project's chat: `sandbox_allowed_images(action, pattern, chat_id)`. */
export interface AllowedImagesCardApi {
  list(): Promise<AllowedImagesAnswer>;
  add(pattern: string): Promise<AllowedImagesAnswer>;
  remove(pattern: string): Promise<AllowedImagesAnswer>;
}

const words = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function AllowedImagesCard({ api }: { api: AllowedImagesCardApi }) {
  const [images, setImages] = useState<string[] | null>(null);
  const [refused, setRefused] = useState<string[]>([]);
  const [text, setText] = useState("");
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: AllowedImagesAnswer) => {
    if (r.ok) {
      setImages(r.images);
      setRefused(r.refused ?? []);
      setError("");
    } else if (r.code === "unsupported") setHidden(true);
    else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    return r.ok;
  }, []);

  useEffect(() => {
    let alive = true;
    setImages(null);
    setRefused([]);
    setHidden(false);
    setError("");
    api.list().then(
      (r) => void (alive && take(r)),
      (e: unknown) => alive && setError(words(e)),
    );
    return () => void (alive = false);
  }, [api, take]);

  async function change(call: () => Promise<AllowedImagesAnswer>) {
    setBusy(true);
    try {
      return take(await call());
    } catch (e) {
      setError(words(e));
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function add(e: FormEvent) {
    e.preventDefault();
    const pattern = text.trim();
    if (pattern && (await change(() => api.add(pattern)))) setText("");
  }

  if (hidden) return null;
  return (
    <section className={styles.card} aria-label="Allowed images">
      <header className={styles.head}>
        <span className={styles.name}>Allowed images</span>
        {images && <span className={styles.badge}>{images.length ? "only these" : "any image"}</span>}
      </header>
      {!images && !error && <p className={styles.muted}>Loading the list…</p>}
      {images && (
        <>
          <p className={styles.muted}>
            {images.length
              ? "This project's containers run these images only. A * stands for one part of a name."
              : "This project may run any image. Add one, and only the images on the list run."}{" "}
            It holds for what a build starts from too, and for the files and charts put into a cluster; what a program inside a cluster starts later can't be seen.
          </p>
          {images.length > 0 && (
            <ul className={styles.binds}>
              {images.map((image) => (
                <li key={image} className={styles.actions}>
                  <span className={styles.name}>{image}</span>
                  <button type="button" aria-label={`Remove ${image}`} disabled={busy} onClick={() => void change(() => api.remove(image))}>
                    Remove
                  </button>
                </li>
              ))}
            </ul>
          )}
          {refused.length > 0 && (
            <ul className={styles.binds} aria-label="Refused images">
              {refused.map((image) => (
                <li key={image} className={styles.actions}>
                  <span>{image} was refused</span>
                  <button type="button" aria-label={`Allow this image: ${image}`} disabled={busy} onClick={() => void change(() => api.add(image))}>
                    Allow this image
                  </button>
                </li>
              ))}
            </ul>
          )}
          <form className={styles.actions} onSubmit={(e) => void add(e)}>
            <input aria-label="Image to allow" placeholder="node:22 or ghcr.io/org/*" value={text} disabled={busy} onChange={(e) => setText(e.target.value)} />
            <button type="submit" disabled={busy || !text.trim()}>Add</button>
          </form>
        </>
      )}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}
