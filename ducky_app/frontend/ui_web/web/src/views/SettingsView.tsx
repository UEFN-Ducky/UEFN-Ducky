import type { JSX } from "react";
// Settings-only rules ride in this lazy chunk; rules other screens use are in settings-shared.css.
import "../theme/styles/settings.css";
import { lazy, memo, Suspense, useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import {
  readLastSettingsSections,
  readLastSettingsTab,
  registerSettingsTabConsumer,
  rememberSettingsSections,
  rememberSettingsTab,
  resolveSettingsTab,
  takePendingSettingsSection,
} from "../navigation/openSettingsTab";
import {
  publishSettingsDrillApply,
  registerSettingsHistoryApplier,
  type SettingsNavLocation,
} from "../navigation/settingsHistory";
import { peekStoreInstallRequest, requestOpenStore } from "../navigation/deepLinks";
import { useRecordSettingsLocation } from "../navigation/useSettingsHistory";
import { CtrlWheelZoomRoot } from "../components/CtrlWheelZoomRoot";
import { SplitResizeHandle } from "../components/SplitResizeHandle";
import { Icons } from "../icons/Icons";
import { getApi } from "../hooks/usePanelApi";
import {
  usePluginContributions,
  type PluginSettingsTab,
} from "../hooks/usePluginContributions";
import { burstConfettiFromElement } from "../utils/confettiBurst";
import { ScopedCss, useScopedClass } from "../utils/scopedCss";
import { useAppearance } from "../theme/AppearanceContext";
import { AddToUefnTab } from "./settings/AddToUefnTab";
import { AppDataTab } from "./settings/AppDataTab";
import { MoveToLinux } from "../settings/MoveToLinux";
import { PermissionsTab } from "./settings/PermissionsTab";
import { AgentTab } from "./settings/AgentTab";
import { LanguagesTab } from "./settings/LanguagesTab";
import { DuckiesTab } from "./settings/DuckiesTab";
import { PlansTab, type PlansSectionTab } from "./settings/PlansTab";
import { MemoryTab, type MemorySectionTab } from "./settings/MemoryTab";
import { LogErrorsTab, type LogErrorsSectionTab } from "./settings/LogErrorsTab";
import { AppearanceProfileHeader } from "./settings/AppearanceProfileBar";
import type { AudioSectionTab } from "./settings/AudioTab";
import { SupportTab } from "./settings/SupportTab";
import { PluginSettingsSections } from "./settings/PluginSettingsSections";
import { PluginAllowedModels } from "./settings/PluginAllowedModels";
import { INSTALLED_CATEGORY } from "./settings/storeFilters";
import {
  countWorkingStoreJobs,
  formatStoreJobBadge,
  useStoreInstallJobs,
} from "../hooks/storeInstallJobs";
import { useStoreUpdateBadge } from "../hooks/useStoreUpdateBadge";
import { useAppUpdateBadge } from "../hooks/useAppUpdateBadge";
import { PluginSettingsEmbed } from "../plugin-ui/PluginSettingsEmbed";
import { PANEL_ACTION_PREFIX } from "../plugin-ui/constants";
import { resolvePluginHeaderIcon } from "../hooks/pluginHeaderActions";
import { useSettingsSidebarWidth } from "./settings/useSettingsSidebarWidth";
import { settingsTabTargetId, targetRef, useUiTarget } from "../ui-targets/registry";
import { settingsTabTone } from "../components/quick-open/quickOpenRecents";
import { SetupReminder } from "../components/GatewaySetupNotice";
import { DuckyParadeOverlay } from "../components/DuckyParade";

const AppearanceTab = lazy(() => import("./settings/AppearanceTab").then((m) => ({ default: m.AppearanceTab })));
const AudioTab = lazy(() => import("./settings/AudioTab").then((m) => ({ default: m.AudioTab })));
const VideosTab = lazy(() => import("./settings/VideosTab").then((m) => ({ default: m.VideosTab })));
const SkillsMcpTab = lazy(() => import("./settings/SkillsMcpTab").then((m) => ({ default: m.SkillsMcpTab })));
const StoreTab = lazy(() => import("./settings/StoreTab").then((m) => ({ default: m.StoreTab })));

/** Re-enable when URC / urc.exe wiring is ready. */

/** Host-owned Settings tabs (not gated by plugins). */
const CORE_TABS = [
  "Store",
  "General",
  "Duckies",
  "Plans",
  "LLMs",
  "Appearance",
  "Audio",
  "Videos",
] as const;

export type SettingsTab = string;

/** Header sections under Settings → LLMs. */
export type LlmsSectionTab = "llms" | "skills" | "mcps" | "memory";

/** Header sections under Settings → General. */
export type GeneralSectionTab = "general" | "app_data" | "permissions" | "log_errors";

/** Monochrome line icons for the Settings rail. */
const CORE_TAB_ICONS: Record<(typeof CORE_TABS)[number], () => JSX.Element> = {
  Store: Icons.Puzzle,
  General: Icons.Gear,
  Duckies: Icons.Duck,
  Plans: Icons.Plan,
  LLMs: Icons.Brain,
  Appearance: Icons.Sparkles,
  Audio: Icons.Speaker,
  Videos: Icons.Play,
};

/** The Feedback tab's icon: a speech bubble with a heart, drawn in a gradient. */
function FeedbackIcon() {
  return (
    <svg
      className="settings-feedback-icon"
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
    >
      <defs>
        <linearGradient id="settings-feedback-gradient" x1="0" y1="0" x2="1" y2="1">
          <stop offset="0%" className="settings-feedback-stop-start" />
          <stop offset="100%" className="settings-feedback-stop-end" />
        </linearGradient>
      </defs>
      <path stroke="url(#settings-feedback-gradient)" d="M21 11.5a8.5 8.5 0 0 1-12.4 7.6L3.5 20.5l1.4-4.6A8.5 8.5 0 1 1 21 11.5z" />
      <path
        fill="url(#settings-feedback-gradient)"
        d="M12 15.2c-2.2-1.4-3.4-2.7-3.4-4a1.8 1.8 0 0 1 3.4-.9 1.8 1.8 0 0 1 3.4.9c0 1.3-1.2 2.6-3.4 4z"
      />
    </svg>
  );
}

/** Sidebar label — Store tab is the Plugins page (catalog + installed). */
function coreTabLabel(tab: (typeof CORE_TABS)[number]): string {
  return tab === "Store" ? "Plugins" : tab;
}

/** Host React forms still wired via builtin: ui ids from plugins. */
const BUILTIN_SETTINGS_UI: Record<string, () => JSX.Element> = {
  "builtin:languages-settings": () => <LanguagesTab />,
};

const LLMS_SECTION_TABS: { id: LlmsSectionTab; label: string }[] = [
  { id: "llms", label: "LLMs" },
  { id: "skills", label: "Skills" },
  { id: "mcps", label: "MCPs" },
  { id: "memory", label: "Memory" },
];

const GENERAL_SECTION_TABS: { id: GeneralSectionTab; label: string }[] = [
  { id: "general", label: "General" },
  { id: "app_data", label: "App Data" },
  { id: "permissions", label: "Permissions and rules" },
  { id: "log_errors", label: "Log & Errors" },
];

const LOG_ERRORS_SECTION_TABS: { id: LogErrorsSectionTab; label: string }[] = [
  { id: "log", label: "Log" },
  { id: "errors", label: "Errors" },
];

const PLANS_SECTION_TABS: { id: PlansSectionTab; label: string }[] = [
  { id: "templates", label: "Templates" },
  { id: "working", label: "Project Plans" },
];

function readInitialLlmsSection(): LlmsSectionTab {
  const s = readLastSettingsSections();
  if (s.llms === "skills" || s.llms === "mcps" || s.llms === "memory" || s.llms === "llms") {
    return s.llms;
  }
  // Former LLMs → Plans nesting; Plans is its own sidebar tab now.
  if (s.llms === "plans") return "llms";
  // Migrate pre-nest skillsMcp persistence.
  if (s.skillsMcp === "mcps") return "mcps";
  if (s.skillsMcp === "skills") return "skills";
  // Migrated from former sidebar "Memory" tab (raw key before normalize).
  try {
    const raw = (localStorage.getItem("uefn-panel-settings-active-tab") || "").trim();
    if (raw === "Memory") return "memory";
  } catch {
    /* ignore */
  }
  return "llms";
}

function readInitialGeneralSection(): GeneralSectionTab {
  const s = readLastSettingsSections();
  if (s.general === "log_errors") return "log_errors";
  if (s.general === "app_data") return "app_data";
  if (s.general === "permissions") return "permissions";
  // Migrated from former sidebar "Log & Errors" tab (raw key before normalize).
  try {
    const raw = (localStorage.getItem("uefn-panel-settings-active-tab") || "").trim();
    if (raw === "Log & Errors") return "log_errors";
  } catch {
    /* ignore */
  }
  return "general";
}

/** Apply a leaf section id onto LLMs header + Memory sub-row state. */
function applyLlmsLeafSection(
  section: string,
  setLlms: (v: LlmsSectionTab) => void,
  setMemory: (v: MemorySectionTab) => void,
): boolean {
  if (section === "llms" || section === "skills" || section === "mcps" || section === "memory") {
    setLlms(section);
    return true;
  }
  if (section === "entries" || section === "context") {
    setLlms("memory");
    setMemory(section);
    return true;
  }
  return false;
}

/** Apply a leaf section id onto Plans header (Templates | Project Plans). */
function applyPlansLeafSection(
  section: string,
  setPlans: (v: PlansSectionTab) => void,
): boolean {
  if (section === "templates" || section === "working") {
    setPlans(section);
    return true;
  }
  return false;
}

/** Apply a leaf section id onto General header + Log/Errors sub-row state. */
function applyGeneralLeafSection(
  section: string,
  setGeneral: (v: GeneralSectionTab) => void,
  setLogErrors: (v: LogErrorsSectionTab) => void,
): boolean {
  if (section === "general" || section === "app_data" || section === "permissions" || section === "log_errors") {
    setGeneral(section);
    return true;
  }
  if (section === "log" || section === "errors") {
    setGeneral("log_errors");
    setLogErrors(section);
    return true;
  }
  return false;
}

const MEMORY_SECTION_TABS: { id: MemorySectionTab; label: string }[] = [
  { id: "entries", label: "Entries" },
  { id: "context", label: "Context" },
];

const AUDIO_SECTION_TABS: { id: AudioSectionTab; label: string }[] = [
  { id: "input", label: "Input" },
  { id: "output", label: "Output" },
  { id: "voice", label: "AI Voice" },
];

function parsePanelUi(ui: string | undefined): { pluginIdHint?: string; panelId: string } | null {
  const raw = (ui || "").trim();
  if (!raw.startsWith(PANEL_ACTION_PREFIX)) return null;
  const panelId = raw.slice(PANEL_ACTION_PREFIX.length).trim().toLowerCase();
  return panelId ? { panelId } : null;
}

const PLUGINS_NAV_OPEN_KEY = "uefn-panel-settings-plugins-nav-open";

function readPluginsNavOpen(): boolean {
  try {
    const raw = localStorage.getItem(PLUGINS_NAV_OPEN_KEY);
    if (raw === "0" || raw === "false") return false;
    if (raw === "1" || raw === "true") return true;
  } catch {
    /* ignore */
  }
  return true;
}

function rememberPluginsNavOpen(open: boolean): void {
  try {
    localStorage.setItem(PLUGINS_NAV_OPEN_KEY, open ? "1" : "0");
  } catch {
    /* ignore */
  }
}

interface SettingsViewProps {
  version?: string;
}

export const SettingsView = memo(function SettingsView({ version }: SettingsViewProps) {
  const [activeTab, setActiveTab] = useState<SettingsTab>(
    () => readLastSettingsTab() || "General",
  );
  const [llmsSection, setLlmsSection] = useState<LlmsSectionTab>(readInitialLlmsSection);
  const [generalSection, setGeneralSection] = useState<GeneralSectionTab>(readInitialGeneralSection);
  const [logErrorsSection, setLogErrorsSection] = useState<LogErrorsSectionTab>(() => {
    const s = readLastSettingsSections().logErrors;
    return s === "errors" ? "errors" : "log";
  });
  const [plansSection, setPlansSection] = useState<PlansSectionTab>(() => {
    const s = readLastSettingsSections().plans;
    return s === "templates" ? "templates" : "working";
  });
  const [memorySection, setMemorySection] = useState<MemorySectionTab>(() => {
    const s = readLastSettingsSections().memory;
    return s === "context" ? "context" : "entries";
  });
  const [audioSection, setAudioSection] = useState<AudioSectionTab>(() => {
    const s = readLastSettingsSections().audio;
    if (s === "output" || s === "voice") return s;
    return "input";
  });
  const [resolvedVersion, setResolvedVersion] = useState(version ?? "…");
  const { guardUnsavedChanges } = useAppearance();
  const sidebarScopeClass = useScopedClass("settings-view-sidebar-shell");
  const {
    width: sidebarWidth,
    iconsOnly: sidebarIconsOnly,
    onResize: onSidebarResize,
    persistWidth: persistSidebarWidth,
  } = useSettingsSidebarWidth();
  const pluginContrib = usePluginContributions();
  const { hasUpdates: hasStoreUpdates } = useStoreUpdateBadge();
  const hasAppUpdate = useAppUpdateBadge();
  const { jobs: storeJobs } = useStoreInstallJobs();
  const storeJobCount = useMemo(() => countWorkingStoreJobs(storeJobs), [storeJobs]);
  const storeJobBadge = formatStoreJobBadge(storeJobCount);
  const [pluginsNavOpen, setPluginsNavOpen] = useState(readPluginsNavOpen);
  /** Store detail slug — highlights the matching row under Plugins. */
  const [storePluginFocus, setStorePluginFocus] = useState<string | null>(null);

  useEffect(() => {
    const onFocus = (e: Event) => {
      const slug = (e as CustomEvent<{ slug?: string | null }>).detail?.slug;
      setStorePluginFocus(typeof slug === "string" && slug.trim() ? slug.trim().toLowerCase() : null);
    };
    window.addEventListener("ducky:store-focus", onFocus);
    return () => window.removeEventListener("ducky:store-focus", onFocus);
  }, []);

  const pluginTabs = pluginContrib.settings_tabs;
  const activeIsPluginTab = pluginTabs.some((t) => t.id === activeTab);
  const storeIsPluginsPage = activeTab === "Store";
  // Unique installed plugins that contribute a settings tab (matches the accordion list).
  const installedPluginCount = useMemo(() => {
    const ids = new Set(
      pluginTabs.map((t) => (t.plugin_id || t.id || "").trim().toLowerCase()).filter(Boolean),
    );
    return ids.size;
  }, [pluginTabs]);
  const installedPluginCountLabel =
    installedPluginCount > 9 ? "9+" : String(installedPluginCount);

  const visibleCoreTabs = CORE_TABS;

  const showHeaderSubTabs =
    activeTab === "LLMs" ||
    activeTab === "Plans" ||
    activeTab === "General" ||
    activeTab === "Audio";
  const showAppearanceProfileHeader = activeTab === "Appearance";

  const activePluginTab: PluginSettingsTab | undefined = useMemo(
    () => pluginTabs.find((t) => t.id === activeTab),
    [pluginTabs, activeTab],
  );

  // Open the Plugins accordion when landing on a plugin tab or the Plugins (Store) page.
  // Depend on activeTab only — including pluginsNavOpen re-opens it the moment the user collapses.
  useEffect(() => {
    if (!activeIsPluginTab && !storeIsPluginsPage) return;
    setPluginsNavOpen(true);
    rememberPluginsNavOpen(true);
  }, [activeTab, activeIsPluginTab, storeIsPluginsPage]);

  const openPluginsPage = () => {
    setPluginsNavOpen(true);
    rememberPluginsNavOpen(true);
    try {
      sessionStorage.setItem("uefn-store-category", INSTALLED_CATEGORY);
    } catch {
      /* ignore */
    }
    void (async () => {
      if (activeTab !== "Store") {
        if (!(await guardUnsavedChanges())) return;
        setActiveTab("Store");
        rememberSettingsTab("Store");
      }
      window.dispatchEvent(new CustomEvent("ducky:store-navigate"));
    })();
  };

  const onPluginsHeaderClick = () => {
    // Always open the Plugins page (Installed). Expand the list so rows stay clickable.
    setPluginsNavOpen(true);
    rememberPluginsNavOpen(true);
    openPluginsPage();
  };

  const onPluginsChevronClick = (e: MouseEvent) => {
    e.stopPropagation();
    setPluginsNavOpen((prev) => {
      const next = !prev;
      rememberPluginsNavOpen(next);
      return next;
    });
  };

  useEffect(() => {
    // Wait for plugin contributions — bouncing "Discord"/etc to Store while
    // settings_tabs is still empty made Manage bots open Store + thrashed the sidebar.
    if (!pluginContrib.ready) return;
    if (pluginTabs.some((t) => t.id === activeTab)) return;
    // "discord" for the tab "Discord", "Feedback" for "Support": the tab that is meant.
    const known = resolveSettingsTab(activeTab, pluginTabs);
    if (known && known !== activeTab) {
      setActiveTab(known);
      rememberSettingsTab(known);
      return;
    }
    if (activeTab === "Skills & MCP" || activeTab === "Memory") {
      if (activeTab === "Memory") setLlmsSection("memory");
      setActiveTab("LLMs");
      rememberSettingsTab("LLMs");
      return;
    }
    if (activeTab === "Log & Errors") {
      setActiveTab("General");
      setGeneralSection("log_errors");
      rememberSettingsTab("General");
      return;
    }
    if ((CORE_TABS as readonly string[]).includes(activeTab) || activeTab === "Support") return;
    // Missing plugin settings tab (Account before install, anyone else's slug) →
    // Plugins details, never a blank pane.
    const slug = String(activeTab || "")
      .trim()
      .toLowerCase();
    if (/^[a-z0-9][a-z0-9._-]*$/.test(slug)) {
      if (!peekStoreInstallRequest()) requestOpenStore({ slug });
      setActiveTab("Store");
      rememberSettingsTab("Store");
      return;
    }
    setActiveTab("Store");
    rememberSettingsTab("Store");
  }, [activeTab, pluginTabs, pluginContrib.ready]);

  useEffect(() => {
    if (version) {
      setResolvedVersion(version);
      return;
    }
    let cancelled = false;
    void getApi()
      ?.get_version()
      .then((v) => {
        if (!cancelled && typeof v === "string" && v.trim()) setResolvedVersion(v);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [version]);

  const requestTab = async (tab: SettingsTab) => {
    if (tab === activeTab) return;
    if (!(await guardUnsavedChanges())) return;
    setActiveTab(tab);
    rememberSettingsTab(tab);
  };

  useEffect(() => {
    rememberSettingsTab(activeTab);
  }, [activeTab]);

  useEffect(() => {
    rememberSettingsSections({
      llms: llmsSection,
      general: generalSection,
      logErrors: logErrorsSection,
      plans: plansSection,
      memory: memorySection,
      audio: audioSection,
    });
  }, [
    llmsSection,
    generalSection,
    logErrorsSection,
    plansSection,
    memorySection,
    audioSection,
  ]);

  /** Leaf section for history: llms|skills|mcps|templates|working|entries|context|… */
  const sectionTab = useMemo(() => {
    if (activeTab === "LLMs") {
      if (llmsSection === "memory") return memorySection;
      return llmsSection;
    }
    if (activeTab === "Plans") return plansSection;
    if (activeTab === "General") {
      return generalSection === "log_errors" ? logErrorsSection : generalSection;
    }
    if (activeTab === "Audio") return audioSection;
    return undefined;
  }, [
    activeTab,
    llmsSection,
    plansSection,
    generalSection,
    logErrorsSection,
    memorySection,
    audioSection,
  ]);

  // Tabs with master/detail slides record themselves (incl. root) so a tab-only
  // record here can't clobber a drill entry after back/forward apply.
  const drillOwnedTab =
    activeTab === "Store" ||
    activeTab === "Duckies" ||
    activeTab === "Plans" ||
    activeTab === "LLMs";
  const settingsNavLoc = useMemo<SettingsNavLocation | null>(() => {
    if (drillOwnedTab) return null;
    return {
      kind: "settings",
      tab: activeTab,
      sectionTab,
      name: sectionTab ? `${activeTab} · ${sectionTab}` : activeTab,
    };
  }, [activeTab, sectionTab, drillOwnedTab]);
  useRecordSettingsLocation(settingsNavLoc);

  const applyHistoryLoc = useCallback(
    async (loc: SettingsNavLocation) => {
      // Old history stored Plans under LLMs (sectionTab templates|working).
      const nestedPlans =
        loc.tab === "LLMs" &&
        (loc.sectionTab === "templates" || loc.sectionTab === "working" || loc.drill?.type === "plans");
      const tab =
        loc.tab === "Skills & MCP" || loc.tab === "Memory"
          ? "LLMs"
          : loc.tab === "Log & Errors"
            ? "General"
            : nestedPlans
              ? "Plans"
              : loc.tab;
      if (tab !== activeTab) {
        if (!(await guardUnsavedChanges())) return;
        setActiveTab(tab);
        rememberSettingsTab(tab);
      }
      if (tab === "Plans") {
        if (loc.sectionTab === "templates" || loc.sectionTab === "working") {
          setPlansSection(loc.sectionTab);
        } else if (loc.drill?.type === "plans") {
          setPlansSection("working");
        }
      } else if (tab === "LLMs" || loc.tab === "Skills & MCP" || loc.tab === "Memory") {
        if (loc.tab === "Skills & MCP" && (loc.sectionTab === "skills" || loc.sectionTab === "mcps")) {
          setLlmsSection(loc.sectionTab);
        } else if (loc.tab === "Memory" && (loc.sectionTab === "entries" || loc.sectionTab === "context")) {
          setLlmsSection("memory");
          setMemorySection(loc.sectionTab);
        } else if (loc.tab === "Memory") {
          setLlmsSection("memory");
        } else if (loc.sectionTab) {
          applyLlmsLeafSection(loc.sectionTab, setLlmsSection, setMemorySection);
        }
      } else if (tab === "General" || loc.tab === "Log & Errors") {
        if (loc.sectionTab) {
          applyGeneralLeafSection(loc.sectionTab, setGeneralSection, setLogErrorsSection);
        } else if (loc.tab === "Log & Errors") {
          setGeneralSection("log_errors");
        }
      } else if (
        loc.tab === "Audio" &&
        (loc.sectionTab === "input" || loc.sectionTab === "output" || loc.sectionTab === "voice")
      ) {
        setAudioSection(loc.sectionTab);
      }
      // Child tabs may mount on this tick — publish after paint.
      const publishLoc: SettingsNavLocation =
        tab === loc.tab ? loc : { ...loc, tab, name: loc.name };
      queueMicrotask(() => publishSettingsDrillApply(publishLoc));
    },
    [activeTab, guardUnsavedChanges],
  );

  const applyHistoryLocRef = useRef(applyHistoryLoc);
  applyHistoryLocRef.current = applyHistoryLoc;

  useEffect(() => {
    return registerSettingsHistoryApplier((loc) => {
      void applyHistoryLocRef.current(loc);
    });
  }, []);

  const requestTabRef = useRef(requestTab);
  requestTabRef.current = requestTab;

  useEffect(() => {
    return registerSettingsTabConsumer((tab) => {
      void requestTabRef.current(tab);
    });
  }, []);

  // Guided-UI navigate can deep-link into a tab's inner section.
  // SettingsView owns that section state, so apply it here.
  useEffect(() => {
    const apply = (detail: { tab?: string; section?: string } | null | undefined) => {
      if (!detail?.section) return;
      if (detail.tab === "Plans") {
        applyPlansLeafSection(detail.section, setPlansSection);
        return;
      }
      if (detail.tab === "LLMs" || detail.tab === "Skills & MCP" || detail.tab === "Memory") {
        applyLlmsLeafSection(detail.section, setLlmsSection, setMemorySection);
        return;
      }
      if (detail.tab === "General" || detail.tab === "Log & Errors") {
        applyGeneralLeafSection(detail.section, setGeneralSection, setLogErrorsSection);
        return;
      }
      if (
        detail.tab === "Audio" &&
        (detail.section === "input" || detail.section === "output" || detail.section === "voice")
      ) {
        setAudioSection(detail.section as AudioSectionTab);
      }
    };
    const onSection = (event: Event) => {
      takePendingSettingsSection();  // heard here: nothing to keep
      apply((event as CustomEvent).detail as { tab?: string; section?: string } | undefined);
    };
    apply(takePendingSettingsSection());  // asked for while Settings was still closed
    window.addEventListener("ducky:settings-section", onSection);
    return () => window.removeEventListener("ducky:settings-section", onSection);
  }, []);

  const handleSupportClick = async (event: MouseEvent<HTMLButtonElement>) => {
    const button = event.currentTarget;
    if (!(await guardUnsavedChanges())) return;
    burstConfettiFromElement(button);
    setActiveTab("Support");
    rememberSettingsTab("Support");
  };

  const contentTargetRef = useUiTarget("settings.content", {
    kind: "settings_field",
    label: "Settings content",
    route: "settings",
  });

  // Keep expensive forms stable while resizing the rail or updating navigation badges.
  const content = useMemo(() => {
    const renderPluginTabBody = (tab: PluginSettingsTab) => {
      const ui = (tab.ui || "").trim();
      const resolvedUi = ui === "builtin:account-settings" ? "panel:account-settings" : ui;
      const Builtin = BUILTIN_SETTINGS_UI[resolvedUi];
      if (Builtin) return <Builtin />;
      const panel = parsePanelUi(resolvedUi);
      if (panel && tab.plugin_id) {
        return (
          <div className="general-tab-shell plugin-settings-tab-shell">
            <PluginSettingsSections tabId={tab.id} />
            <PluginAllowedModels pluginId={tab.plugin_id} />
            <PluginSettingsEmbed pluginId={tab.plugin_id} panelId={panel.panelId} />
          </div>
        );
      }
      return (
        <div className="general-tab-shell">
          <PluginSettingsSections tabId={tab.id} />
          {tab.plugin_id ? <PluginAllowedModels pluginId={tab.plugin_id} /> : null}
        </div>
      );
    };

    return (
      <>
        {activeTab === "Support" && <SupportTab />}
        <div
          className="store-tab-host"
          hidden={activeTab !== "Store"}
          aria-hidden={activeTab !== "Store"}
        >
          <StoreTab />
        </div>
        {activeTab === "General" && generalSection === "general" && <AddToUefnTab />}
        {activeTab === "General" && generalSection === "app_data" && <AppDataTab />}
        {activeTab === "General" && generalSection === "app_data" && <MoveToLinux />}
        {activeTab === "General" && generalSection === "permissions" && <PermissionsTab />}
        {activeTab === "General" && generalSection === "log_errors" && (
          <LogErrorsTab sectionTab={logErrorsSection} />
        )}
        {activeTab === "Duckies" && <DuckiesTab />}
        {activeTab === "Plans" && <PlansTab sectionTab={plansSection} />}
        {activeTab === "LLMs" && llmsSection === "llms" && <AgentTab />}
        {activeTab === "LLMs" && (llmsSection === "skills" || llmsSection === "mcps") && (
          <SkillsMcpTab sectionTab={llmsSection} />
        )}
        {activeTab === "LLMs" && llmsSection === "memory" && (
          <MemoryTab sectionTab={memorySection} />
        )}
        {activeTab === "Appearance" && <AppearanceTab />}
        {activeTab === "Audio" && <AudioTab sectionTab={audioSection} />}
        {activeTab === "Videos" && <VideosTab />}
        {activePluginTab ? renderPluginTabBody(activePluginTab) : null}
      </>
    );
  }, [activeTab, generalSection, logErrorsSection, plansSection, llmsSection, memorySection, audioSection, activePluginTab]);

  // What is open now, for Show me: it looks for a setting only once its page is here.
  const openNames = [activeTab, activePluginTab?.label, activePluginTab?.plugin_id, activeTab === "Support" ? "Feedback" : ""]
    .map((name) => (name || "").trim().toLowerCase())
    .filter(Boolean)
    .join("|");

  return (
    <div className="settings-view no-drag" data-settings-tab={openNames} data-settings-section={sectionTab || ""}>
      <div className="settings-view-body no-drag">
        <ScopedCss
          selector={`.${sidebarScopeClass}`}
          rules={{ "--settings-sidebar-width": `${sidebarWidth}px` }}
        />
        <div
          className={`settings-view-sidebar-shell ${sidebarScopeClass}${sidebarIconsOnly ? " is-icons-only" : ""}`}
        >
          <CtrlWheelZoomRoot className="settings-view-sidebar" storageKey="uefn-panel-settings-sidebar-zoom">
            <nav className="settings-view-sidebar-nav" aria-label="Configuration">
              <button
                type="button"
                className={`settings-view-sidebar-tab settings-view-sidebar-tab--support${activeTab === "Support" ? " is-active" : ""}`}
                onClick={handleSupportClick}
                title={sidebarIconsOnly ? "Feedback" : undefined}
              >
                <FeedbackIcon />
                <span>Feedback</span>
              </button>
              {visibleCoreTabs.map((tab) => {
                const TabIcon = CORE_TAB_ICONS[tab];
                const label = coreTabLabel(tab);
                // General holds App Info, where UEFN Ducky updates itself.
                const showUpdateDot = (tab === "Store" && hasStoreUpdates) || (tab === "General" && hasAppUpdate);
                const showJobBadge = tab === "Store" && Boolean(storeJobBadge);
                return (
                  <button
                    key={tab}
                    ref={targetRef(settingsTabTargetId(tab), { kind: "tab", label, route: "settings" })}
                    type="button"
                    className={`settings-view-sidebar-tab${activeTab === tab ? " is-active" : ""}${showUpdateDot ? " has-store-update" : ""}${showJobBadge ? " has-store-jobs" : ""}`}
                    data-chrome-tone={settingsTabTone(tab)}
                    onClick={() => void requestTab(tab)}
                    title={
                      sidebarIconsOnly
                        ? showJobBadge
                          ? `${label} · ${storeJobCount} updating`
                          : label
                        : undefined
                    }
                  >
                    {TabIcon ? <TabIcon /> : null}
                    <span>{label}</span>
                    {showJobBadge || showUpdateDot ? (
                      <span className="store-tab-badges" aria-hidden={false}>
                        {showJobBadge ? (
                          <span
                            className="store-job-badge"
                            aria-label={`${storeJobCount} store job${storeJobCount === 1 ? "" : "s"} running`}
                          >
                            {storeJobBadge}
                          </span>
                        ) : null}
                        {showUpdateDot ? (
                          <span
                            className="store-update-dot store-update-dot--inline"
                            aria-label={tab === "General" ? "UEFN Ducky update available" : "Updates available"}
                          />
                        ) : null}
                      </span>
                    ) : null}
                  </button>
                );
              })}
              {!pluginContrib.ready || pluginTabs.length > 0 ? (
                <div
                  className={`settings-view-sidebar-plugins${pluginsNavOpen || !pluginContrib.ready ? " is-open" : ""}`}
                >
                  <button
                    type="button"
                    className={`settings-view-sidebar-tab settings-view-sidebar-plugins-toggle${activeIsPluginTab || storeIsPluginsPage ? " is-active-group" : ""}${storeIsPluginsPage && !storePluginFocus ? " is-active" : ""}`}
                    data-chrome-tone="purple"
                    onClick={onPluginsHeaderClick}
                    aria-expanded={pluginsNavOpen || !pluginContrib.ready}
                    title={
                      sidebarIconsOnly
                        ? pluginContrib.ready
                          ? `Plugins (${installedPluginCountLabel})`
                          : "Loading plugins…"
                        : undefined
                    }
                  >
                    <Icons.Puzzle />
                    <span>Installed</span>
                    <span
                      className="settings-view-sidebar-plugins-count"
                      aria-label={
                        pluginContrib.ready
                          ? `${installedPluginCount} plugins installed`
                          : "Loading plugins"
                      }
                    >
                      {pluginContrib.ready ? installedPluginCountLabel : "…"}
                    </span>
                    <span
                      className="settings-view-sidebar-plugins-chevron"
                      aria-hidden
                      onClick={onPluginsChevronClick}
                    >
                      {pluginsNavOpen || !pluginContrib.ready ? (
                        <Icons.ChevronDown />
                      ) : (
                        <Icons.ChevronRight />
                      )}
                    </span>
                  </button>
                  {pluginsNavOpen || !pluginContrib.ready ? (
                    <div className="settings-view-sidebar-plugins-list" role="group" aria-label="Installed plugins">
                      {!pluginContrib.ready && pluginTabs.length === 0 ? (
                        <div
                          className="settings-view-sidebar-tab settings-view-sidebar-tab--plugin is-loading"
                          aria-live="polite"
                        >
                          <span>Loading plugins…</span>
                        </div>
                      ) : null}
                      {pluginTabs.map((tab) => {
                        const label = tab.label || tab.id;
                        const pluginId = (tab.plugin_id || "").trim().toLowerCase();
                        // Row is a settings.tabs contribution — highlight when that tab is open
                        // (or when viewing its Store detail via Plugins header / browse).
                        const isActive =
                          activeTab === tab.id ||
                          (storeIsPluginsPage && Boolean(storePluginFocus) && storePluginFocus === pluginId);
                        return (
                          <button
                            key={`${tab.plugin_id}:${tab.id}`}
                            ref={targetRef(settingsTabTargetId(label), {
                              kind: "tab",
                              label,
                              route: "settings",
                            })}
                            type="button"
                            className={`settings-view-sidebar-tab settings-view-sidebar-tab--plugin${isActive ? " is-active" : ""}`}
                            onClick={() => void requestTab(tab.id)}
                            title={sidebarIconsOnly ? label : undefined}
                          >
                            {resolvePluginHeaderIcon(tab.icon)}
                            <span>{label}</span>
                          </button>
                        );
                      })}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </nav>
            <div className="settings-view-sidebar-footer">
              <span className="settings-view-sidebar-version" title={`UEFN Ducky v${resolvedVersion}`}>
                UEFN Ducky v{resolvedVersion}
              </span>
            </div>
          </CtrlWheelZoomRoot>
          <SplitResizeHandle
            className="settings-view-sidebar-resize-handle"
            onDrag={onSidebarResize}
            onDragEnd={persistSidebarWidth}
            ariaLabel="Resize settings sidebar"
          />
        </div>

        <CtrlWheelZoomRoot className="settings-view-main" storageKey="uefn-panel-settings-zoom">
          {showAppearanceProfileHeader ? <AppearanceProfileHeader /> : null}

          {showHeaderSubTabs ? (
            activeTab === "Plans" ? (
              <nav className="settings-view-header-tabs no-drag" aria-label="Plans sections">
                <div className="settings-view-header-tabs-scroll">
                  {PLANS_SECTION_TABS.map((tab) => (
                    <button
                      key={tab.id}
                      ref={targetRef(`settings.plans.section.${tab.id}`, {
                        kind: "tab",
                        label: tab.label,
                        route: "settings.plans",
                      })}
                      type="button"
                      className={`settings-view-header-tab${plansSection === tab.id ? " is-active" : ""}`}
                      onClick={() => setPlansSection(tab.id)}
                    >
                      {tab.label}
                    </button>
                  ))}
                </div>
              </nav>
            ) : activeTab === "LLMs" ? (
              <div className="settings-view-header-tabs-stack no-drag">
                <nav className="settings-view-header-tabs" aria-label="LLMs sections">
                  <div className="settings-view-header-tabs-scroll">
                    {LLMS_SECTION_TABS.map((tab) => (
                      <button
                        key={tab.id}
                        ref={targetRef(`settings.llms.section.${tab.id}`, {
                          kind: "tab",
                          label: tab.label,
                          route:
                            tab.id === "skills"
                              ? "settings.skills"
                              : tab.id === "mcps"
                                ? "settings.mcp"
                                : tab.id === "memory"
                                  ? "settings.memory"
                                  : "settings.llms",
                        })}
                        type="button"
                        className={`settings-view-header-tab${llmsSection === tab.id ? " is-active" : ""}`}
                        onClick={() => setLlmsSection(tab.id)}
                      >
                        {tab.label}
                      </button>
                    ))}
                  </div>
                </nav>
                {llmsSection === "memory" ? (
                  <nav className="settings-view-header-tabs" aria-label="Memory sections">
                    <div className="settings-view-header-tabs-scroll">
                      {MEMORY_SECTION_TABS.map((tab) => (
                        <button
                          key={tab.id}
                          ref={targetRef(`settings.memory.section.${tab.id}`, {
                            kind: "tab",
                            label: tab.label,
                            route: "settings.memory",
                          })}
                          type="button"
                          className={`settings-view-header-tab settings-view-header-tab--sub${memorySection === tab.id ? " is-active" : ""}`}
                          onClick={() => setMemorySection(tab.id)}
                        >
                          {tab.label}
                        </button>
                      ))}
                    </div>
                  </nav>
                ) : null}
              </div>
            ) : activeTab === "General" ? (
              <div className="settings-view-header-tabs-stack no-drag">
                <nav className="settings-view-header-tabs" aria-label="General sections">
                  <div className="settings-view-header-tabs-scroll">
                    {GENERAL_SECTION_TABS.map((tab) => (
                      <button
                        key={tab.id}
                        ref={targetRef(`settings.general.section.${tab.id}`, {
                          kind: "tab",
                          label: tab.label,
                          route:
                            tab.id === "log_errors"
                              ? "settings.log_errors"
                              : tab.id === "app_data"
                                ? "settings.app_data"
                                : "settings.general",
                        })}
                        type="button"
                        className={`settings-view-header-tab${generalSection === tab.id ? " is-active" : ""}`}
                        onClick={() => setGeneralSection(tab.id)}
                      >
                        {tab.label}
                      </button>
                    ))}
                  </div>
                </nav>
                {generalSection === "log_errors" ? (
                  <nav className="settings-view-header-tabs" aria-label="Log & Errors sections">
                    <div className="settings-view-header-tabs-scroll">
                      {LOG_ERRORS_SECTION_TABS.map((tab) => (
                        <button
                          key={tab.id}
                          ref={targetRef(`settings.log.section.${tab.id}`, {
                            kind: "tab",
                            label: tab.label,
                            route: "settings.log_errors",
                          })}
                          type="button"
                          className={`settings-view-header-tab settings-view-header-tab--sub${logErrorsSection === tab.id ? " is-active" : ""}`}
                          onClick={() => setLogErrorsSection(tab.id)}
                        >
                          {tab.label}
                        </button>
                      ))}
                    </div>
                  </nav>
                ) : null}
              </div>
            ) : (
              <nav className="settings-view-header-tabs no-drag" aria-label="Section">
                <div className="settings-view-header-tabs-scroll">
                  {activeTab === "Audio"
                    ? AUDIO_SECTION_TABS.map((tab) => (
                        <button
                          key={tab.id}
                          ref={targetRef(`settings.audio.section.${tab.id}`, {
                            kind: "tab",
                            label: tab.label,
                            route: "settings.audio",
                          })}
                          type="button"
                          className={`settings-view-header-tab${audioSection === tab.id ? " is-active" : ""}`}
                          onClick={() => setAudioSection(tab.id)}
                        >
                          {tab.label}
                        </button>
                      ))
                    : null}
                </div>
              </nav>
            )
          ) : null}

          <section ref={contentTargetRef} className="settings-view-content selectable-text no-drag">
            <SetupReminder />
            <Suspense fallback={<DuckyParadeOverlay size="sm" label="Loading settings…" />}>
              {content}
            </Suspense>
          </section>
        </CtrlWheelZoomRoot>
      </div>
    </div>
  );
});
