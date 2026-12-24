import { useEffect, useRef, type RefObject } from "react";

/** Load a plugin page again in place: the same src, so its theme and bridge listeners stay bound. */
export function reloadIframe(iframe: HTMLIFrameElement | null): void {
  const current = iframe?.getAttribute("src");
  if (iframe && current) iframe.setAttribute("src", current);
}

/** What a panel's page runs: its version and the install it came from (`build`, new each time). */
export function pageBuild(panel: { version?: string | number; build?: string } | null | undefined): string | undefined {
  return panel && (panel.version !== undefined || panel.build) ? `${panel.version ?? ""}+${panel.build ?? ""}` : undefined;
}

/**
 * An open plugin page keeps running the code it loaded. When its plugin's version changes
 * (a Store update or reinstall), load the page again so it runs the new files (served
 * no-cache). The first version seen is the one the page loaded with, so mounting never reloads.
 * A reload takes the plugin off the list for a moment: no version then is not a new one.
 */
export function useReloadOnPluginUpdate(
  iframeRef: RefObject<HTMLIFrameElement | null>,
  version: string | number | undefined,
): void {
  const loaded = useRef(version);
  useEffect(() => {
    if (version === undefined) return;
    const was = loaded.current;
    loaded.current = version;
    if (was === undefined || was === version) return;
    reloadIframe(iframeRef.current);
  }, [iframeRef, version]);
}
