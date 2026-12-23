import { useEffect, useState } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { onApiReady } from "../../hooks/onApiReady";
import type {
  AppUpdateStatus,
  AutoUpdateStatus,
  DuckyOSStorePatchNote,
  NetworkDownloadLeg,
  NetworkTest,
} from "../../types/panel";
import {
  getAppUpdateState,
  startAppUpdate,
  subscribeAppUpdate,
  type AppUpdateState,
} from "../../update/appUpdate";
import { useUiTarget } from "../../ui-targets/registry";
import { noteAppUpdateStatus, noteAutoUpdateStatus } from "../../hooks/useAppUpdateBadge";
import { openWhatsNew } from "../../components/WhatsNewHost";
import { UEFN_DUCKY_DOWNLOAD_PAGE } from "../../components/ErrorBoundary";
import { GeneralSectionHeader } from "./GeneralSectionHeader";
import { formatPatchDate } from "./store/storeData";

type AppActionPhase = "idle" | "checking" | "uninstalling";
/** The backend's `offer_setup`: three tries in a row failed, or the new version is marked bad. */
type AutoUpdateOffer = AutoUpdateStatus & { offer_setup?: boolean };
/** Result of the last manual update check. */
type CheckResult = "idle" | "latest" | "no_release" | "update" | "error" | "paused";

function AppInfoIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden>
      <path d="M21 16V8a2 2 0 00-1-1.73l-7-4a2 2 0 00-2 0l-7 4A2 2 0 003 8v8a2 2 0 001 1.73l7 4a2 2 0 002 0l7-4A2 2 0 0021 16z" />
      <path d="M3.27 6.96L12 12.01l8.73-5.05M12 22.08V12" />
    </svg>
  );
}

function classifyCheck(next: AppUpdateStatus): CheckResult {
  if (next.error || next.feed_status === "error") return "error";
  if (next.feed_status === "paused") return "paused";
  if (next.update_available || next.feed_status === "update_available") return "update";
  if (next.feed_status === "no_release") return "no_release";
  if (next.feed_status === "up_to_date" || next.remote_version) return "latest";
  return "no_release";
}

function step(label: string, r: { ok: boolean | null; ms?: number; error?: string }): string {
  if (r.ok === null) return `${label}: not offered`;
  return r.ok ? `${label}: ok${r.ms != null ? ` (${r.ms} ms)` : ""}` : `${label}: failed${r.error ? ` (${r.error})` : ""}`;
}

/** The storage host the update downloads come from: the site answering says nothing about it. */
function downloadLines(label: string, leg: NetworkDownloadLeg | undefined): string[] {
  if (!leg) return [];
  if (leg.error) return [`${label}: failed (${leg.error})`];
  return [
    `${label} (${leg.host}): ${leg.ok ? "reachable" : "NOT reachable"}`,
    ...(leg.ipv4 ? [`  ${step("IPv4", leg.ipv4)}`] : []),
    ...(leg.ipv6 ? [`  ${step("IPv6", leg.ipv6)}`] : []),
  ];
}

/** One line per check, plain enough to paste into a support message. */
export function networkTestLines(t: NetworkTest): string[] {
  return [
    `${t.host}: ${t.ok ? "reachable" : "NOT reachable"} from UEFN Ducky`,
    step("DNS", t.dns) + (t.dns.ok ? ` · ${t.dns.ipv4 ?? 0} IPv4, ${t.dns.ipv6 ?? 0} IPv6` : ""),
    step("IPv4", t.ipv4),
    step("IPv6", t.ipv6),
    `Proxy: ${t.proxy_mode === "none" ? "none" : `${t.proxy_mode} → ${t.proxy}`}`,
    t.https.ok ? `HTTPS: ok (${t.https.status}, ${t.https.ms} ms)` : `HTTPS: failed at ${t.https.stage} · ${t.https.error ?? ""}`,
    ...downloadLines("Update downloads", t.download),
    ...downloadLines("Second download server", t.download_alt),
  ];
}

function formatBytes(n: number): string {
  if (!n || n < 0) return "0 B";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function updateProgressLabel(update: AppUpdateState): string {
  switch (update.stage) {
    case "stopping_agents":
      return "Stopping agents…";
    case "check":
      return "Preparing update…";
    case "download": {
      if (update.totalBytes > 0) {
        const pct = Math.min(100, Math.round((update.downloadedBytes / update.totalBytes) * 100));
        return `Downloading… ${pct}% (${formatBytes(update.downloadedBytes)} / ${formatBytes(update.totalBytes)})`;
      }
      return "Downloading update…";
    }
    case "verify":
      return "Verifying installer…";
    case "launch":
      return "Launching installer…";
    case "installing":
      return "Installing update… waiting for your permission";
    case "restarting":
      return "Installing update… UEFN Ducky will restart itself";
    default:
      return "Updating…";
  }
}

export function AppSection() {
  const [status, setStatus] = useState<AppUpdateStatus | null>(null);
  const [notes, setNotes] = useState<DuckyOSStorePatchNote[] | null>(null);
  const [localVersionOnly, setLocalVersionOnly] = useState<string | null>(null);
  const [phase, setPhase] = useState<AppActionPhase>("idle");
  const [checkResult, setCheckResult] = useState<CheckResult>("idle");
  const [errorText, setErrorText] = useState<string | null>(null);
  const [netTest, setNetTest] = useState<NetworkTest | "running" | null>(null);
  const [updateState, setUpdateState] = useState<AppUpdateState>(() => getAppUpdateState());
  const [auto, setAuto] = useState<AutoUpdateStatus | null>(null);

  useEffect(() => subscribeAppUpdate(setUpdateState), []);

  // The background self-update (frontend/update_swap.py), while this section is open.
  useEffect(() => {
    let stopped = false;
    let timer = 0;
    const poll = async () => {
      const api = getApi();
      if (api && typeof api.get_auto_update_status === "function") {
        try {
          const next = await api.get_auto_update_status();
          noteAutoUpdateStatus(next);
          if (!stopped) setAuto(next);
        } catch {
          // next poll
        }
      }
      if (!stopped) timer = window.setTimeout(() => void poll(), 3_000);
    };
    void poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, []);
  const autoOn = Boolean(auto && auto.phase !== "off");
  // Updating keeps failing on this PC: the web Setup from the download page does work.
  const offerSetup = Boolean((auto as AutoUpdateOffer | null)?.offer_setup);

  useEffect(() => {
    if (updateState.stage === "error" && updateState.error) {
      setErrorText(updateState.error);
    }
  }, [updateState.stage, updateState.error]);

  // An installer download that failed earlier is old news once the update is here and ready:
  // left on screen under "is downloaded", it read as the update still failing (Nov 13 2026).
  useEffect(() => {
    if (auto?.phase === "ready") setErrorText(null);
  }, [auto?.phase]);

  const refreshStatus = async () => {
    const api = getApi();
    if (!api || typeof api.get_app_update_status !== "function") return null;
    const next = await api.get_app_update_status();
    setStatus(next);
    noteAppUpdateStatus(next);
    return next;
  };

  /** Ask the feed (and the background download) now: never installs anything by itself. */
  const runCheck = async () => {
    setPhase("checking");
    setErrorText(null);
    try {
      const api = getApi();
      if (autoOn && api && typeof api.check_auto_update_now === "function") {
        void api.check_auto_update_now().then((next) => {
          setAuto(next);
          noteAutoUpdateStatus(next);
        }).catch(() => {});
      }
      const next = await refreshStatus();
      if (!next) {
        setCheckResult("error");
        setErrorText("Update check unavailable.");
        return;
      }
      const result = classifyCheck(next);
      setCheckResult(result);
      if (Array.isArray(next.versions)) setNotes(next.versions);
      if (result === "error") {
        setErrorText(next.error || "Could not reach the update feed.");
      }
    } catch {
      setCheckResult("error");
      setErrorText("Could not reach the update feed.");
    } finally {
      setPhase("idle");
    }
  };

  // Opening General checks by itself, so the button already says "Update to vX" or
  // "You're on the latest" (Dec 12 2026: an update sat unseen behind "Check for updates").
  useEffect(() => onApiReady(() => void runCheck()), []); // eslint-disable-line react-hooks/exhaustive-deps

  /** Local version + cached notes. */
  useEffect(() => {
    return onApiReady(() => {
      const api = getApi();
      if (api && typeof api.get_version === "function") {
        void api
          .get_version()
          .then((v) => {
            if (typeof v === "string" && v.trim()) setLocalVersionOnly(v.trim());
          })
          .catch(() => {});
      }
      if (api && typeof api.get_app_patch_notes === "function") {
        void api
          .get_app_patch_notes()
          .then((next) => {
            setNotes(Array.isArray(next.versions) ? next.versions : []);
          })
          .catch(() => setNotes([]));
      } else {
        setNotes([]);
      }
    });
  }, []);

  const handleUpdateNow = () => {
    if (!status) return;
    setErrorText(null);
    void startAppUpdate({
      localVersion: status.local_version,
      remoteVersion: status.remote_version,
    });
  };

  const handleApplyDownloaded = async () => {
    const api = getApi();
    if (!api || typeof api.apply_auto_update_now !== "function") return;
    setErrorText(null);
    const result = await api.apply_auto_update_now().catch(() => null);
    if (result && !result.ok) setErrorText(result.error || "The update could not start.");
  };

  const openDownloadPage = () => {
    void getApi()?.open_external_url?.(status?.download_url || UEFN_DUCKY_DOWNLOAD_PAGE);
  };

  const handleNetworkTest = async () => {
    const api = getApi();
    if (!api || typeof api.run_network_test !== "function") return;
    setNetTest("running");
    setNetTest(await api.run_network_test().catch(() => null));
  };

  const handleCheckForUpdates = async () => {
    if (auto?.phase === "ready") {
      await handleApplyDownloaded();
      return;
    }
    // A release with an update pack downloads in the background; Setup is for the rest.
    if (checkResult === "update" && status?.update_available && !(status.update_pack && autoOn)) {
      handleUpdateNow();
      return;
    }

    await runCheck();
  };

  // Opens UEFN Ducky's own uninstaller: it asks why, keep or delete your data, and has
  // "Keep UEFN Ducky", so no extra confirm here.
  const handleUninstall = async () => {
    const api = getApi();
    if (!api) return;
    setPhase("uninstalling");
    setErrorText(null);
    try {
      const result = await api.launch_uninstall();
      if (!result.ok) {
        setPhase("idle");
        setErrorText(result.error ?? `Uninstall failed (${result.stage}).`);
      } else if (result.stage === "opened") {
        setPhase("idle");
      }
    } catch {
      setPhase("idle");
      setErrorText("Uninstall failed to start.");
    }
  };

  const updating = updateState.active;
  const busy = phase !== "idle" || updating;
  const canSelfUpdate =
    !status ||
    status.channel === "installed" ||
    (Boolean(status.installed) && status.channel !== "dev");
  const localVersion = status?.local_version ?? localVersionOnly ?? "…";
  const remoteVersion = status?.remote_version;

  const updateBtnClass =
    checkResult === "latest"
      ? "settings-btn general-tab-btn-latest"
      : checkResult === "update"
        ? "settings-btn general-tab-btn-update"
        : "settings-btn";

  const autoVersion = auto?.version ?? "";
  const autoPercent =
    auto?.phase === "downloading" && Number(auto.total) > 0
      ? Math.min(100, Math.round(((Number(auto.done) || 0) / Number(auto.total)) * 100))
      : null;
  const updateBtnLabel =
    auto?.phase === "ready"
      ? `Update now to v${autoVersion}`
      : auto?.phase === "downloading" || auto?.phase === "switching"
        ? `Getting v${autoVersion}…`
        : phase === "checking"
      ? "Checking…"
      : checkResult === "latest"
        ? "You're on the latest"
        : checkResult === "paused"
          ? "Updates paused on the Store."
          : checkResult === "no_release"
          ? "No Store release yet"
          : checkResult === "update" && remoteVersion
            ? `Update to v${remoteVersion}`
            : checkResult === "update"
              ? "Update available"
              : checkResult === "error"
                ? "Check failed — retry"
                : "Check for updates";

  const downloadPct =
    updating && updateState.stage === "download" && updateState.totalBytes > 0
      ? Math.min(100, Math.round((updateState.downloadedBytes / updateState.totalBytes) * 100))
      : null;

  const versionLine = (() => {
    if (auto?.phase === "downloading" || auto?.phase === "switching") {
      return (
        <>
          v{localVersion} → getting <strong>v{autoVersion}</strong>
          {autoPercent != null ? ` · ${autoPercent}%` : ""} in the background
        </>
      );
    }
    if (auto?.phase === "ready") {
      const waiting = auto.waiting_for ?? [];
      return (
        <>
          <strong>v{autoVersion}</strong> is downloaded and switches when Ducky is idle
          {waiting.length ? ` (waits for ${waiting.join(", ")})` : ""}
        </>
      );
    }
    if (updating && remoteVersion) {
      return (
        <>
          v{localVersion} → <strong>v{remoteVersion}</strong>
        </>
      );
    }
    if (checkResult === "update" && remoteVersion) {
      return (
        <>
          v{localVersion} → <strong>v{remoteVersion}</strong> available
        </>
      );
    }
    if (checkResult === "latest") {
      return <>v{localVersion} — you&apos;re on the latest</>;
    }
    return <>v{localVersion}</>;
  })();

  const currentNote = notes?.find((n) => n.version === localVersion);
  const releasedOn = currentNote?.items?.length ? formatPatchDate(currentNote.created_at) : "";
  const whatsNewLine = notes?.some((n) => n.items?.length) ? (
    <span className="general-tab-whats-new">
      {releasedOn ? <>Updated to v{localVersion} on {releasedOn} · </> : null}
      <button type="button" className="general-tab-whats-new-link" onClick={openWhatsNew}>
        What&apos;s new
      </button>
    </span>
  ) : null;

  const appTargetRef = useUiTarget("settings.general.app", {
    kind: "settings_field",
    label: "App Info",
    route: "settings.general",
  });

  return (
    <section className="general-tab-section" ref={appTargetRef}>
      <div className="general-tab-app-info">
        <div className="general-tab-app-info-copy">
          <GeneralSectionHeader
            icon={<AppInfoIcon />}
            title="App Info"
            description={
              <>
                <span className="general-tab-app-version">{versionLine}</span>
                {whatsNewLine}
              </>
            }
          />
        </div>
        <div className="general-tab-app-info-actions">
          {canSelfUpdate && !updating ? (
            <div className="general-tab-btn-row">
              <button
                type="button"
                className={auto?.phase === "ready" ? "settings-btn general-tab-btn-update" : updateBtnClass}
                disabled={busy || auto?.phase === "downloading" || auto?.phase === "switching"}
                onClick={() => void handleCheckForUpdates()}
              >
                {updateBtnLabel}
              </button>
              <button
                type="button"
                className="settings-btn general-tab-btn-quiet"
                disabled={busy}
                onClick={() => void handleUninstall()}
              >
                {phase === "uninstalling" ? "Opening…" : "Uninstall"}
              </button>
            </div>
          ) : null}
        </div>
      </div>
      {updating ? (
        <div className="general-tab-update-progress">
          <div className="update-lock-bar" aria-hidden>
            {downloadPct != null ? (
              <div className="update-lock-bar-fill" style={{ width: `${downloadPct}%` }} />
            ) : (
              <div className="update-lock-bar-indeterminate" />
            )}
          </div>
          <p className="general-tab-update-progress-label">{updateProgressLabel(updateState)}</p>
        </div>
      ) : null}
      {offerSetup && !updating ? (
        <div className="general-tab-section-note" role="status">
          <p>
            Ducky couldn&apos;t update itself. Get the new version from the download page: your chats and
            settings stay.
          </p>
          <button type="button" className="settings-btn general-tab-btn-update" onClick={openDownloadPage}>
            Get the new version
          </button>
        </div>
      ) : null}
      {errorText && !updating ? (
        <p className="general-tab-section-note general-tab-section-note--error">{errorText}</p>
      ) : null}
      {/* Also after a download that failed: the check can pass while the download host is cut. */}
      {(checkResult === "error" || errorText) && !updating ? (
        <div className="general-tab-section-note">
          <button type="button" className="settings-btn" disabled={netTest === "running"} onClick={() => void handleNetworkTest()}>
            {netTest === "running" ? "Testing network…" : "Test network"}
          </button>
          {netTest && netTest !== "running" ? (
            <pre className="general-tab-section-note" style={{ whiteSpace: "pre-wrap", userSelect: "text" }}>
              {networkTestLines(netTest).join("\n")}
            </pre>
          ) : null}
        </div>
      ) : null}
    </section>
  );
}
