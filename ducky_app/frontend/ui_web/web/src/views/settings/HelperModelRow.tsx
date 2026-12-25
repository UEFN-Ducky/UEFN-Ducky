/**
 * Settings → LLMs → Default models: the model of the quick helpers (sub-agents) a Claude Code
 * chat sends. The choices and the saved value are the Anthropic plugin's own setting
 * (`quickHelpers`, `quickHelperModel`), so this row and the plugin's page always agree; without
 * that setting (plugin off or older) there is no row.
 */
import { useEffect } from "react";
import { ChoiceDropdown } from "../../components/ChoiceDropdown";
import { usePluginContributions } from "../../hooks/usePluginContributions";
import { refreshPluginUiPrefsFromDisk, usePluginUiPrefs } from "../../hooks/usePluginUiPrefs";

const PLUGIN = "anthropic";
const OFF = "off";
const LABEL = "Sub-agents (quick helpers)";

export function HelperModelRow() {
  const { settings_sections: sections } = usePluginContributions();
  const { prefs, setPrefs, getBool } = usePluginUiPrefs(PLUGIN);
  useEffect(() => refreshPluginUiPrefsFromDisk(), []);

  const prop = sections
    .filter((section) => (section.plugin_id || "").trim().toLowerCase() === PLUGIN)
    .flatMap((section) => section.properties)
    .find((p) => p.id === "quickHelperModel");
  if (!prop?.options?.length) return null;

  const saved = prefs.quickHelperModel;
  const known = prop.options.some((option) => option.value === saved);
  const model = known ? String(saved) : String(prop.default ?? "");
  return (
    <li className="llms-defaults-row" aria-label={LABEL}>
      <span
        className="llms-defaults-label"
        title="The small agents a Claude Code chat sends to look something up. A new pick counts from the chat's next message."
      >
        {LABEL}
      </span>
      <span className="media-maker-picker">
        <ChoiceDropdown
          size="compact"
          mode="radio"
          aria-label={LABEL}
          value={getBool("quickHelpers", true) ? model : OFF}
          options={[
            ...prop.options.map((option) => ({ value: option.value, label: option.label || option.value })),
            { value: OFF, label: "Off (the chat looks things up itself)" },
          ]}
          onChange={(next) => setPrefs(next === OFF ? { quickHelpers: false } : { quickHelpers: true, quickHelperModel: next })}
        />
      </span>
    </li>
  );
}
