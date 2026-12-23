/**
 * What Ducky does on this PC by itself: its two switches, in Settings > General and on Setup's
 * last page. Apart from the General tab, whose tour list Setup must not load.
 */
import { useEffect, useState } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { onApiReady } from "../../hooks/onApiReady";
import { SettingsToggleRow } from "./SettingsToggleRow";

/**
 * Start with Windows: hidden in the tray at sign-in, so opening Ducky is instant. On unless switched off.
 * `bare` drops the card frame, for a page that frames it itself (Setup's last page).
 */
export function StartWithWindowsSwitch({ bare = false }: { bare?: boolean } = {}) {
  const [on, setOn] = useState(true);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => onApiReady(() => {
    void Promise.resolve(getApi()?.get_settings?.()).then((settings) => {
      setOn((settings as { start_with_windows?: boolean } | undefined)?.start_with_windows !== false);
      setLoaded(true);
    }).catch(() => setLoaded(true));
  }), []);
  const row = (
      <SettingsToggleRow
        id="toggle-start-with-windows"
        label="Start with Windows"
        description={
          <>
            Ducky opens hidden in the tray when you sign in, so opening it is instant.
            {error ? <><br /><span role="alert">{error}</span></> : null}
          </>
        }
        checked={on}
        disabled={!loaded}
        onChange={(value) => {
          setOn(value);
          setError("");
          // Windows refused the change: the setting kept its old value, so the switch goes back.
          // ponytail: typed `string` for the other callers; a refused apply answers {ok: false, error}.
          void Promise.resolve(getApi()?.save_agent_settings({ start_with_windows: value })).then((reply) => {
            const res = reply as unknown as { ok?: boolean; error?: string } | string | undefined;
            if (res && typeof res === "object" && res.ok === false) {
              setOn(!value);
              setError(res.error || "Could not change start with Windows");
            }
          });
        }}
      />
  );
  return bare ? row : <div className="general-tab-toggle-card">{row}</div>;
}

/** Low RAM / graphics memory notifications while Ducky runs. On unless switched off. `bare` as above. */
export function PcMemoryWarningsSwitch({ bare = false }: { bare?: boolean } = {}) {
  const [on, setOn] = useState(true);
  const [loaded, setLoaded] = useState(false);
  useEffect(() => onApiReady(() => {
    void Promise.resolve(getApi()?.get_settings?.()).then((settings) => {
      setOn((settings as { pc_memory_warnings?: boolean } | undefined)?.pc_memory_warnings !== false);
      setLoaded(true);
    }).catch(() => setLoaded(true));
  }), []);
  const row = (
      <SettingsToggleRow
        id="toggle-pc-memory-warnings"
        label="PC memory warnings"
        description="Tell me when this PC is low on RAM or graphics memory while Ducky runs."
        checked={on}
        disabled={!loaded}
        onChange={(value) => {
          setOn(value);
          void getApi()?.save_agent_settings({ pc_memory_warnings: value });
        }}
      />
  );
  return bare ? row : <div className="general-tab-toggle-card">{row}</div>;
}
