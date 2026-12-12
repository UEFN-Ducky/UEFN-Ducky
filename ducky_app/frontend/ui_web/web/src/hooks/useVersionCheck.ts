import { useCallback, useEffect, useRef, useState } from "react";
import { onApiReady } from "./onApiReady";
import { getApi } from "./usePanelApi";
import type { AppUpdateStatus } from "../types/panel";
import { noteAppUpdateStatus } from "./useAppUpdateBadge";

const POLL_MS = 600_000; // 10 minutes

export function useVersionCheck() {
  const [status, setStatus] = useState<AppUpdateStatus | null>(null);
  const [dismissed, setDismissed] = useState(false);
  const inFlightRef = useRef(false);

  const refresh = useCallback(() => {
    const api = getApi();
    if (inFlightRef.current || typeof api?.get_app_update_status !== "function") return;
    inFlightRef.current = true;
    void api
      .get_app_update_status()
      .then((next) => {
        setStatus(next);
        noteAppUpdateStatus(next);
      })
      .catch(() => {})
      .finally(() => {
        inFlightRef.current = false;
      });
  }, []);

  useEffect(() => {
    let pollId: number | undefined;
    let started = false;

    const cleanupWait = onApiReady(() => {
      if (started) return;
      started = true;
      refresh();
      pollId = window.setInterval(refresh, POLL_MS);
    });

    return () => {
      cleanupWait();
      if (pollId !== undefined) window.clearInterval(pollId);
    };
  }, [refresh]);

  // An installed copy gets a release with an update pack in the background and switches on
  // its own (frontend/update_swap.py): never the Setup popup or banner, which reinstalled.
  const inBackground = !!status?.update_pack && status?.channel === "installed";
  const showModal = !!status?.update_available && status.channel === "installed" && !inBackground && !dismissed;

  return {
    status,
    showModal,
    inBackground,
    refresh,
    dismiss: () => setDismissed(true),
  };
}
