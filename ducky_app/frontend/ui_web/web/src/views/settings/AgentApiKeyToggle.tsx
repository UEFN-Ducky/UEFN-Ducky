import { useEffect, useState } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { onApiReady } from "../../hooks/onApiReady";
import { SettingsToggleRow } from "./SettingsToggleRow";

const errText = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** Whether agents may start chats on this provider's API key. Off: a chat an agent seats
 *  or spawns runs on a subscription (Codex, Claude Code…) or a local model, never this key. */
export function AgentApiKeyToggle({ providerId }: { providerId: string }) {
  const id = (providerId || "").trim().toLowerCase();
  const [allowed, setAllowed] = useState<string[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => onApiReady((api) => {
    api.get_settings().then(
      (settings) => {
        setAllowed((settings.agent_api_keys || []).map((p) => p.trim().toLowerCase()));
        setLoaded(true);
      },
      (e) => setError(`Couldn't read this setting: ${errText(e)}`),
    );
  }), []);
  if (!id) return null;
  const on = allowed.includes(id);
  return (
    <div className="general-tab-toggle-card">
      <SettingsToggleRow
        id={`toggle-agent-api-key-${id}`}
        label="Let agents start chats on this key"
        checked={on}
        disabled={!loaded}
        onChange={(value) => {
          const before = allowed;
          const next = value ? [...new Set([...allowed, id])] : allowed.filter((p) => p !== id);
          setAllowed(next);
          setError("");
          const saving = getApi()?.save_agent_settings({ agent_api_keys: next });
          void Promise.resolve(saving).catch((e) => {
            setAllowed(before);
            setError(`Couldn't save: ${errText(e)}`);
          });
        }}
      />
      {error ? <p className="general-tab-toggle-desc general-tab-section-note--error" role="alert">{error}</p> : null}
      <p className="general-tab-toggle-desc">
        Billed per token. Off: duckies an agent creates or seats in a team run on a subscription
        (Codex, Claude Code…) or a local model instead, so a team never spends this key without you.
        Your own chats can always use it.
      </p>
    </div>
  );
}
