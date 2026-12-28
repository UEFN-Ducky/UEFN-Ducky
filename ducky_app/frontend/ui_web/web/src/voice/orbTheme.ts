import { useEffect, useState } from "react";

function readOrbTheme(): "dark" | "light" {
  if (typeof document === "undefined" || typeof getComputedStyle !== "function") return "dark";
  const scheme = getComputedStyle(document.documentElement).colorScheme || "";
  return scheme.includes("light") && !scheme.includes("dark") ? "light" : "dark";
}

/** Match ThinkingOrb ink to UEFN-Ducky's active theme (`:root { color-scheme }`). */
export function useOrbTheme(): "dark" | "light" {
  const [theme, setTheme] = useState<"dark" | "light">(readOrbTheme);

  useEffect(() => {
    if (typeof document === "undefined" || typeof MutationObserver === "undefined") return;
    const sync = () => setTheme(readOrbTheme());
    sync();
    const obs = new MutationObserver(sync);
    obs.observe(document.documentElement, { attributes: true, attributeFilter: ["class", "style", "data-theme"] });
    if (document.head) obs.observe(document.head, { childList: true, subtree: true, characterData: true });
    return () => obs.disconnect();
  }, []);

  return theme;
}
