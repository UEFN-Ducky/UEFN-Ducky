import { useEffect, useState } from "react";
import { ScopedCss, useScopedClass } from "../../utils/scopedCss";
import { useDuckyCatalogOptional } from "./DuckyCatalogContext";

export const DUCKY_AVATAR_SIZES = {
  sidebar: 36,
  tab: 16,
  compact: 18,
  history: 18,
  emptyPane: 200,
  picker: 48,
} as const;

const DUCKY_SIZE_CLASS: Record<number, string> = {
  18: "ducky-avatar--18",
  22: "ducky-avatar--22",
  30: "ducky-avatar--30",
  36: "ducky-avatar--36",
  48: "ducky-avatar--48",
  56: "ducky-avatar--56",
};

const MAX_RETRIES = 3;
const RETRY_MS = 500;

interface DuckyAvatarProps {
  styleId?: string | null;
  size?: number;
  className?: string;
  title?: string;
}

export function DuckyAvatar({
  styleId,
  size = DUCKY_AVATAR_SIZES.compact,
  className,
  title,
}: DuckyAvatarProps) {
  const catalog = useDuckyCatalogOptional();
  const url = catalog?.resolveUrl(styleId) ?? "";
  const label = title ?? catalog?.labelFor(styleId) ?? "Ducky";
  const presetClass = DUCKY_SIZE_CLASS[size];
  const scopeClass = useScopedClass("ducky-avatar");
  // A picture that failed (the page server restarting, a file briefly locked) is asked for
  // again a few times; the browser never retries a failed <img> by itself.
  const [attempt, setAttempt] = useState(0);
  useEffect(() => setAttempt(0), [url]);
  const src = attempt ? `${url}${url.includes("?") ? "&" : "?"}retry=${attempt}` : url;
  const retry = () => window.setTimeout(() => setAttempt((n) => n + 1), RETRY_MS * (attempt + 1));

  const sizeRules = presetClass
    ? null
    : {
        width: `${size}px`,
        height: `${size}px`,
        maxWidth: `${size}px`,
        maxHeight: `${size}px`,
        "--ducky-avatar-size": `${size}px`,
      };

  const avatarClass = `ducky-avatar ${presetClass ?? scopeClass} ${className ?? ""}`.trim();

  if (!url || attempt > MAX_RETRIES) {
    return (
      <>
        {sizeRules ? <ScopedCss selector={`.${scopeClass}`} rules={sizeRules} /> : null}
        <span className={avatarClass} role="img" aria-label={label} />
      </>
    );
  }

  return (
    <>
      {sizeRules ? <ScopedCss selector={`.${scopeClass}`} rules={sizeRules} /> : null}
      <img
        className={avatarClass}
        src={src}
        onError={retry}
        width={size}
        height={size}
        alt={label}
        title={title}
        draggable={false}
      />
    </>
  );
}

export { randomDuckyStyleFromCatalog, useDuckyCatalog } from "./DuckyCatalogContext";
