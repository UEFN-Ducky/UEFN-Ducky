import { Icons } from "../../../icons/Icons";
import { targetRef } from "../../../ui-targets/registry";
import type { DuckyOSStoreItemDto } from "../../../types/panel";
import { asLabelList, itemCategories } from "../storeFilters";
import { StoreActions, type StoreItemHandlers } from "./StoreActions";
import { PluginDataPanel } from "./PluginDataPanel";
import { StoreInstallOverlay } from "./StoreInstallOverlay";
import { StorePatchNotes } from "./StorePatchNotes";
import { authorLabelFor, formatInstalls, itemInitials, type CardBusy } from "./storeData";

/** Shown before enabling, and on the detail page, for plugins that ship appearance effects or skins. */
export const APP_CODE_WARNING = "This plugin runs code inside Ducky with full access to the app.";

/** Appearance effects and skins load as scripts in the main window (AppearanceFxBridge /
 *  AppearanceSkinBridge), not in a sandboxed panel.
 *  ponytail: the catalog's "skin" label also covers CSS-only skins, so those get the warning too. */
export function runsAppCode(item: DuckyOSStoreItemDto): boolean {
  const includes = item.contributes_summary || [];
  return includes.includes("effects") || includes.includes("skin");
}

type Props = {
  item: DuckyOSStoreItemDto | null;
  /** Deep-link slug while the catalog row is still missing — never a blank pane. */
  pendingSlug?: string | null;
  /** Catalog fetch finished — show a not-found pane instead of infinite loading. */
  catalogReady?: boolean;
  /** Concurrent install/update jobs keyed by slug. */
  jobs: Record<string, CardBusy>;
  actionBusy: Record<string, true>;
  handlers: StoreItemHandlers;
  onBack: () => void;
};

/** Slide-in detail pane: identity + actions on the left, stats/about/tags on the right. */
export function StoreDetailView({ item, pendingSlug, catalogReady, jobs, actionBusy, handlers, onBack }: Props) {
  if (!item) {
    if (!pendingSlug) return null;
    return (
      <div className="ds-detail">
        <div className="ds-viewbar">
          <button type="button" className="ds-back" onClick={onBack}>
            <span className="ds-back-chevron" aria-hidden>
              <Icons.ChevronLeft />
            </span>
            <span>Back</span>
          </button>
        </div>
        <p className="ds-panel-desc">
          {catalogReady ? `No Plugins listing for ${pendingSlug}.` : `Loading ${pendingSlug}…`}
        </p>
      </div>
    );
  }
  const slug = item.slug || "";
  const installBusy = jobs[slug] ?? null;
  const busy = Boolean(actionBusy[slug] || actionBusy.__local__ || installBusy);
  const cats = itemCategories(item);
  const tags = asLabelList(item.tags);
  const includes = item.contributes_summary || [];
  const state = item.state || "available";
  const showUpdateBadge = state === "update" && !installBusy && !busy;

  return (
    <div className="ds-detail">
      <div className="ds-viewbar">
        <button type="button" className="ds-back" onClick={onBack}>
          <span className="ds-back-chevron" aria-hidden>
            <Icons.ChevronLeft />
          </span>
          <span>Back</span>
        </button>
      </div>

      <div className="ds-detail-cols">
        <aside ref={targetRef("settings.store.detail", { route: "settings.store", label: item.name || slug })} className={`ds-detail-side${installBusy ? " ds-detail-side--busy" : ""}`} data-store-slug={slug}>
          <div className="ds-detail-icon" aria-hidden>
            {item.icon_data_url ? (
              <img src={item.icon_data_url} alt="" draggable={false} />
            ) : (
              <span className="ds-detail-icon-fallback">{itemInitials(item)}</span>
            )}
          </div>
          <h2 className="ds-detail-name">{item.name || slug}</h2>
          <p className="ds-detail-author">{authorLabelFor(item)}</p>
          {item.platform_badge?.trim() ? (
            <span className="ds-audience-chip ds-platform-chip">{item.platform_badge.trim()}</span>
          ) : null}
          <div ref={targetRef("settings.store.detail.actions", { route: "settings.store", label: "Install, update, turn on or off" })} className="ds-detail-side-actions">
            <StoreActions item={item} handlers={handlers} busy={busy} size="detail" />
            {item.repo_url ? (
              <a
                className="ds-link"
                href={item.repo_url}
                target="_blank"
                rel="noopener noreferrer"
              >
                View repository
              </a>
            ) : null}
          </div>
          {installBusy ? <StoreInstallOverlay busy={installBusy} variant="detail" /> : null}
        </aside>

        <div className="ds-detail-main">
          {showUpdateBadge ? (
            <div className="ds-detail-update">
              Update available
              {item.installed_version != null
                ? ` · installed v${item.installed_version} → v${item.latest_version || "?"}`
                : item.latest_version
                  ? ` · v${item.latest_version}`
                  : ""}
            </div>
          ) : null}

          <div className="ds-statbar">
            <div className="ds-stat">
              <span className="ds-stat-label">
                <Icons.Box /> Version
              </span>
              <span className="ds-stat-value">v{item.latest_version || "—"}</span>
            </div>
            <div className="ds-stat">
              <span className="ds-stat-label">
                <Icons.Download /> Installs
              </span>
              <span className="ds-stat-value">
                {typeof item.install_count === "number"
                  ? formatInstalls(item.install_count)
                  : "—"}
              </span>
            </div>
            <div className="ds-stat">
              <span className="ds-stat-label">
                <Icons.Store /> Source
              </span>
              <span className="ds-stat-value">{authorLabelFor(item)}</span>
            </div>
          </div>

          <div className="ds-panel">
            <h3 className="ds-panel-title">
              {item.kind === "skill" ? "About this skill pack" : "About this plugin"}
            </h3>
            <p className="ds-panel-desc">{item.description || "No description."}</p>
            {runsAppCode(item) ? (
              <p className="ds-panel-desc" role="note" data-testid="store-app-code-warning">
                <strong>{APP_CODE_WARNING}</strong>
              </p>
            ) : null}
          </div>

          {item.kind !== "skill" && (state === "installed" || state === "update") ? (
            <PluginDataPanel pluginId={slug} name={item.name || slug} />
          ) : null}

          <div className="ds-panel">
            <h3 className="ds-panel-title">Tags &amp; categories</h3>
            <div className="ds-pills">
              {cats.map((c) => (
                <span key={`c:${c}`} className="ds-pill ds-pill--accent">
                  {c}
                </span>
              ))}
              {tags.map((t) => (
                <span key={`t:${t}`} className="ds-pill">
                  {t}
                </span>
              ))}
              {includes.map((c) => (
                <span key={`i:${c}`} className="ds-pill ds-pill--blue">
                  includes {c}
                </span>
              ))}
              {state === "installed" || state === "update" ? (
                <span className="ds-pill ds-pill--green">
                  installed{item.enabled != null ? (item.enabled ? " · on" : " · off") : ""}
                </span>
              ) : null}
            </div>
          </div>

          <StorePatchNotes slug={slug} latestVersion={item.latest_version} />
        </div>
      </div>
    </div>
  );
}
