// The platforms of an image build: one chip each, this PC's on. Both on = one image for both.
import styles from "./PlatformsField.module.css";

export type BuildPlatform = "linux/amd64" | "linux/arm64";

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export type PlatformsFieldApi = object;

export interface PlatformsFieldProps {
  api: PlatformsFieldApi;
  /** The build's `platforms`; empty = this PC's own. */
  value: readonly string[];
  onChange(platforms: BuildPlatform[]): void;
  /** What Ducky's VM runs without emulation. */
  host?: BuildPlatform;
}

const CHIPS: readonly { id: BuildPlatform; label: string }[] = [
  { id: "linux/amd64", label: "x64" },
  { id: "linux/arm64", label: "ARM64" },
];

export default function PlatformsField({ value, onChange, host = "linux/amd64" }: PlatformsFieldProps) {
  const picked = CHIPS.map((c) => c.id).filter((id) => value.includes(id));
  const on = picked.length ? picked : [host];
  const emulated = CHIPS.find((c) => c.id !== host && on.includes(c.id));

  const toggle = (id: BuildPlatform) => {
    const next = CHIPS.map((c) => c.id).filter((c) => (c === id ? !on.includes(c) : on.includes(c)));
    if (next.length) onChange(next);
  };

  return (
    <div className={styles.field} role="group" aria-label="Platforms">
      <span className={styles.label}>Platforms</span>
      <div className={styles.chips}>
        {CHIPS.map(({ id, label }) => {
          const last = on.length === 1 && on[0] === id;
          return (
            <button
              key={id}
              type="button"
              className={styles.chip}
              aria-pressed={on.includes(id)}
              aria-disabled={last || undefined}
              title={last ? "A build needs at least one platform." : id}
              onClick={() => toggle(id)}
            >
              {label}
              {id === host && <span className={styles.note}> this PC</span>}
            </button>
          );
        })}
      </div>
      {emulated && (
        <p className={styles.note} role="status">
          {emulated.label}: emulated, several times slower. The first time, Ducky sets up QEMU&apos;s {emulated.label} emulator in its own Linux
          VM. On Windows your own WSL distros can then run {emulated.label} programs too, until WSL restarts.
        </p>
      )}
    </div>
  );
}
