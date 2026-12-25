// The Settings page with everything that opens from it: each field another dialog saves, and the
// larger jobs beside the page (moving a project, cleanup and start rules, the person's own distros).
import { Suspense, lazy, useCallback, useMemo, useRef, useState } from "react";
import { confirmFromHost } from "../../contexts/ConfirmModalContext";
import type { SandboxOverview } from "../../types/panel";
import dialogStyles from "./CheckDialog.module.css";
import { CardDialog } from "./CardDialog";
import SettingsPage, { type SettingsDialog, type SettingsPageApi } from "./SettingsPage";
import { PageBoundary } from "./detailCards";
import { captureFocusReturn, type SandboxPageId } from "./pageContract";
import { CallError, distroApi, moveApi, placeApi, proxyApi, refused, resetApi, scheduleApi, settingsApi, slowVmApi, toolsApi } from "./sandboxApi";

const LocationDialog = lazy(() => import("./LocationDialog"));
const MoveDialog = lazy(() => import("./MoveDialog").then((m) => ({ default: m.MoveDialog })));
const ScheduleCard = lazy(() => import("./ScheduleCard"));
const DistroPicker = lazy(() => import("./DistroPicker"));
const SlowVmNotice = lazy(() => import("./SlowVmNotice"));
const ProxyCard = lazy(() => import("./ProxyCard"));
const DevToolsCard = lazy(() => import("./DevToolsCard"));
const ResetDialog = lazy(() => import("./ResetDialog"));

type Opened = "location" | "move" | "schedule" | "distros" | "slow" | "proxy" | "tools" | "reset";

/** Which dialog saves each field; the disk's size stands on the Storage page. */
const DIALOG_OF: Partial<Record<SettingsDialog, Opened>> = {
  sandbox_data_dir: "location",
  sandbox_slow_vm: "slow",
  sandbox_proxy: "proxy",
  sandbox_certs: "proxy",
  sandbox_mirrors: "proxy",
  sandbox_engine_door: "tools",
};

/** The two ways in that are one switch: what turning each on opens. */
const SWITCHES = {
  sandbox_home_ports: {
    title: "Allow ports on the home network?",
    message: "You can then open a container's port to other devices on your home network, one port at a time, for an hour each. Nothing opens by itself.",
  },
  sandbox_own_kubectl: {
    title: "Allow your own kubectl?",
    message: "You can then copy a cluster's access file or add it to your kubectl. Any program of yours that reads the file can change that cluster.",
  },
} as const;

/** Turns one of `SWITCHES` over: on asks first, off is one click. */
async function flip(field: keyof typeof SWITCHES): Promise<void> {
  const now = await settingsApi.settings_get();
  if (!now.ok) throw new CallError(now);
  const on = !now.settings[field];
  if (on && (await confirmFromHost({ ...SWITCHES[field], confirmLabel: "Allow", danger: true }).catch(() => false)) !== true) return;
  const saved = await settingsApi.settings_set({ [field]: on }, now.generation);
  if (refused(saved)) throw new CallError(saved);
}

export interface SettingsShellProps {
  os?: SandboxOverview["os"];
  goTo(page: SandboxPageId): void;
  /** A reset ended: the shell lists again. */
  onReset?(): void;
  narrow?: boolean;
}

export default function SettingsShell({ os, goTo, onReset, narrow }: SettingsShellProps) {
  const [opened, setOpened] = useState<Opened | null>(null);
  /** Tells the Settings page that its dialog closed: it reads again. */
  const closed = useRef<(() => void) | null>(null);
  const go = useRef(goTo);
  go.current = goTo;

  /** Puts focus back on the button that opened the dialog. */
  const back = useRef<(() => void) | null>(null);
  const open = useCallback((which: Opened) => {
    back.current = captureFocusReturn();
    setOpened(which);
  }, []);
  const close = useCallback(() => {
    setOpened(null);
    back.current?.();
    closed.current?.();
    closed.current = null;
  }, []);

  // One object for the page's life: it loads in an effect keyed on `api`.
  const api = useMemo<SettingsPageApi>(() => ({
    ...settingsApi,
    async open_dialog(field) {
      if (field === "sandbox_vm_disk_gb") return go.current("storage");
      if (field === "sandbox_home_ports" || field === "sandbox_own_kubectl") return flip(field);
      const dialog = DIALOG_OF[field];
      if (!dialog) return;
      open(dialog);
      await new Promise<void>((done) => (closed.current = done));
    },
  }), [open]);

  const dialog = (() => {
    switch (opened) {
      case "location":
        return <LocationDialog api={placeApi} onClose={close} />;
      case "move":
        return <MoveDialog api={moveApi} onClose={close} />;
      case "schedule":
        return <CardDialog title="Cleanup and start" onClose={close}><ScheduleCard api={scheduleApi} /></CardDialog>;
      case "distros":
        return <CardDialog title="Your WSL distros" onClose={close}><DistroPicker api={distroApi} /></CardDialog>;
      case "slow":
        return (
          <CardDialog title="Slow VM" onClose={close}>
            <SlowVmNotice api={slowVmApi} />
            <p className={dialogStyles.note}>Only a Linux PC without virtualization needs it. On any other PC there is nothing to change here.</p>
          </CardDialog>
        );
      case "proxy":
        return <CardDialog title="Proxy, certificates and mirrors" onClose={close}><ProxyCard api={proxyApi} /></CardDialog>;
      case "tools":
        return <CardDialog title="Own tools on the engine" onClose={close}><DevToolsCard api={toolsApi} /></CardDialog>;
      case "reset":
        return <ResetDialog api={resetApi} onClose={close} onDone={onReset} />;
      default:
        return null;
    }
  })();

  return (
    <>
      <div role="group" aria-label="More settings" style={{ display: "flex", flexWrap: "wrap", gap: 8, padding: "12px 16px" }}>
        <button type="button" onClick={() => open("schedule")}>Cleanup and start…</button>
        <button type="button" onClick={() => open("move")}>Export or import a project…</button>
        {os === "windows" ? <button type="button" onClick={() => open("distros")}>Your WSL distros…</button> : null}
        <button type="button" onClick={() => open("reset")}>Reset…</button>
      </div>
      <SettingsPage api={api} narrow={narrow} />
      {dialog ? <PageBoundary name="The dialog"><Suspense fallback={null}>{dialog}</Suspense></PageBoundary> : null}
    </>
  );
}
