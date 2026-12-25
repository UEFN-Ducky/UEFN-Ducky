// The build form's shared cache: a registry repository a build reads layers from and, once the
// person said yes for that one repository, writes them to.
import { useCallback, useEffect, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./BuildsPage.module.css";

/** `write`: the repositories this project's builds may write to. */
export type BuildCacheAnswer = SandboxAnswer<{ write: string[] }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * build's chat: `sandbox_build_cache(action, repo, chat_id)`. */
export interface BuildCacheFieldApi {
  list(): Promise<BuildCacheAnswer>;
  allow(repo: string): Promise<BuildCacheAnswer>;
  takeBack(repo: string): Promise<BuildCacheAnswer>;
}

/** What goes into the build request; '' = no shared cache. */
export interface BuildCacheChoice {
  cache_repo: string;
  cache_write: boolean;
}

export interface BuildCacheFieldProps {
  api: BuildCacheFieldApi;
  value: BuildCacheChoice;
  onChange(value: BuildCacheChoice): void;
  /** Opens the Images page, where a registry login is connected. */
  onConnect?(): void;
  /** The last build's cache use, when it is known. */
  last?: { hits: number; misses: number } | null;
}

const PART = "[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*";
const LABEL = "[a-z0-9](?:[a-z0-9-]*[a-z0-9])?";
const REPO_RE = new RegExp(`^(?:${LABEL}(?:\\.${LABEL})+(?::\\d{1,5})?|${LABEL}:\\d{1,5})(?:/${PART})+$`);

/** What is wrong with a cache repository, as the backend's `check_repo` says it; '' = fine or empty. */
export function cacheRepoError(repo: string): string {
  if (!repo) return "";
  if (repo.includes("@") || (repo.includes("/") && repo.slice(repo.lastIndexOf("/")).includes(":")))
    return "Leave out the tag or digest: the build makes its own tags in the repository.";
  if (repo.length > 255 || !REPO_RE.test(repo)) return "Give the registry and the name in lowercase, like ghcr.io/me/shop-cache.";
  return "";
}

export default function BuildCacheField({ api, value, onChange, onConnect, last }: BuildCacheFieldProps) {
  const { confirm } = useConfirmModal();
  const [allowed, setAllowed] = useState<readonly string[]>([]);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const repo = value.cache_repo;
  const wrong = cacheRepoError(repo);
  const ready = repo !== "" && !wrong;

  const take = useCallback((r: BuildCacheAnswer): boolean => {
    if (r.ok) {
      setAllowed(r.write);
      setError("");
    } else if (r.code === "unsupported") setHidden(true);
    else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    return r.ok;
  }, []);

  useEffect(() => {
    let alive = true;
    setAllowed([]);
    setHidden(false);
    setError("");
    api.list().then(
      (r) => void (alive && take(r)),
      (e: unknown) => void (alive && setError(e instanceof Error ? e.message : String(e))),
    );
    return () => void (alive = false);
  }, [api, take]);

  async function run(call: () => Promise<BuildCacheAnswer>): Promise<boolean> {
    setBusy(true);
    try {
      return take(await call());
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function choose(write: boolean) {
    if (write && !allowed.includes(repo)) {
      const yes = await confirm({
        title: `Write the build cache to ${repo}?`,
        message: `Each build you start with 'read and write' sends the layers it made to ${repo}. They hold the files the Dockerfile copies in, such as your source code, and what its steps make. Everyone who can read that repository can read them. The yes is for this project and this repository only; an agent's build never writes.`,
        confirmLabel: "Allow writing",
        danger: true,
      });
      if (yes !== true || !(await run(() => api.allow(repo)))) return;
    }
    onChange({ cache_repo: repo, cache_write: write });
  }

  async function takeBack() {
    if (await run(() => api.takeBack(repo))) onChange({ cache_repo: repo, cache_write: false });
  }

  if (hidden) return null;
  return (
    <div role="group" aria-label="Shared build cache">
      <label>
        Cache repository
        <input
          value={repo}
          placeholder="ghcr.io/me/shop-cache"
          spellCheck={false}
          disabled={busy}
          aria-invalid={wrong ? true : undefined}
          // Another repository starts at reading: a yes is for one repository.
          onChange={(e) => onChange({ cache_repo: e.target.value.trim(), cache_write: false })}
        />
        {wrong && <span className={styles.fieldError}>{wrong}</span>}
      </label>
      {ready && (
        <>
          <label>
            Cache use
            <select value={value.cache_write ? "write" : "read"} disabled={busy} onChange={(e) => void choose(e.target.value === "write")}>
              <option value="read">read</option>
              <option value="write">read and write</option>
            </select>
          </label>
          <p className={styles.muted} data-testid="cache-summary">
            {repo} · {value.cache_write ? "read and write" : "read"}
            {last && ` · last build: ${last.hits} cached, ${last.misses} rebuilt`}
          </p>
          <p className={styles.muted}>
            {value.cache_write ? "Writing needs" : "A private repository needs"} a login for {repo.split("/")[0]}.{" "}
            {onConnect ? (
              <button type="button" className={styles.link} onClick={onConnect}>
                Connect one on the Images page
              </button>
            ) : (
              "Connect one on the Images page."
            )}
          </p>
          {allowed.includes(repo) && (
            <button type="button" className={styles.link} disabled={busy} onClick={() => void takeBack()}>
              Take back writing
            </button>
          )}
        </>
      )}
      {error && <p role="alert" className={styles.error}>{error}</p>}
    </div>
  );
}
