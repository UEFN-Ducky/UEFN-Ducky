import { useEffect, useState } from "react";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import { isMacWindow, isNativeWindowChrome } from "../utils/nativeWindowChrome";
import { setZen, useZen } from "../utils/zen";

interface WindowControlsProps {
  onClose: () => void;
  closeTitle: string;
  /** Adds the zen button left of Minimize (focus windows). */
  zenButton?: boolean;
}

/** This window's maximized state, from the launcher's class on <html> or, elsewhere, the API. */
function useWindowMaximized(): [boolean, (next: boolean) => void] {
  const [isMaximized, setIsMaximized] = useState(false);

  // Native chrome publishes this window's OS state. Observe it locally instead of
  // spawning API workers and JS replies throughout every resize gesture.
  // Other platforms retain the resize-based fallback.
  useEffect(() => {
    let cancelled = false;
    let throttle: ReturnType<typeof setTimeout> | null = null;

    const sync = () => {
      if (isRemote()) return;
      if (isNativeWindowChrome()) {
        setIsMaximized(document.documentElement.classList.contains("window-maximized"));
        return;
      }
      const api = getApi();
      if (!api?.is_window_maximized) return;
      void api.is_window_maximized()
        .then((max) => {
          if (!cancelled && !isNativeWindowChrome()) setIsMaximized(!!max);
        })
        .catch(() => {});
    };

    const onResize = () => {
      if (isNativeWindowChrome()) return;
      if (throttle) return; // coalesce a resize-drag burst
      sync(); // leading edge → instant flip on double-click maximise/restore
      throttle = setTimeout(() => {
        throttle = null;
        sync(); // trailing edge → settle to the final state
      }, 150);
    };

    const observer = new MutationObserver(() => {
      if (isNativeWindowChrome()) sync();
    });
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
    sync(); // initial: window may already be maximised (e.g. restored session)
    window.addEventListener("pywebviewready", sync);
    window.addEventListener("resize", onResize);
    return () => {
      cancelled = true;
      if (throttle) clearTimeout(throttle);
      observer.disconnect();
      window.removeEventListener("pywebviewready", sync);
      window.removeEventListener("resize", onResize);
    };
  }, []);

  return [isMaximized, setIsMaximized];
}

/** Minimize, maximize and close of this window. A phone has none; macOS keeps its traffic lights. */
export function WindowControls({ onClose, closeTitle, zenButton = false }: WindowControlsProps) {
  const [isMaximized, setIsMaximized] = useWindowMaximized();
  const zen = useZen();
  const mac = isMacWindow();

  const handleMinimize = () => {
    const api = getApi();
    if (api) void api.minimize_window();
  };

  const handleMaximize = async () => {
    // Out of zen first: the window goes back to the size it had.
    if (zen) {
      setZen(false);
      return;
    }
    const api = getApi();
    if (!api) return;
    setIsMaximized(await api.toggle_maximize());
  };

  if (isRemote() || (mac && !zenButton)) return null;
  const restore = zen || isMaximized;
  return (
    <div className="window-controls">
      {zenButton ? (
        <button
          type="button"
          onClick={() => setZen(!zen)}
          className="window-control-btn no-drag"
          title={zen ? "Leave zen mode (F11)" : "Zen mode (F11)"}
          aria-pressed={zen}
        >
          {zen ? <Icons.ExitFullScreen /> : <Icons.FullScreen />}
        </button>
      ) : null}
      {mac ? null : (
        <>
          <button type="button" onClick={handleMinimize} className="window-control-btn no-drag" title="Minimize">
            <Icons.Minimize />
          </button>
          <button
            type="button"
            onClick={() => void handleMaximize()}
            className="window-control-btn no-drag"
            title={restore ? "Restore" : "Maximize"}
          >
            {restore ? <Icons.WindowRestore /> : <Icons.Maximize />}
          </button>
          <button type="button" onClick={onClose} className="window-control-btn is-close no-drag" title={closeTitle}>
            <Icons.Close />
          </button>
        </>
      )}
    </div>
  );
}
