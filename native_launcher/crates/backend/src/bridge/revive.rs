//! `bridge/revive.py`: bring the UEFN listener back without restarting UEFN.
//!
//! Switching island in UEFN often opens it with Python off, so the init scripts that start
//! Ducky never run. Epic UEFN MCP (:8000) is up by then and can turn Python on for the open
//! project, or run the listener's boot in the open editor.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::listener::listener;
use crate::api::{Api, Method, Reach};
use crate::mcp::nested::{pool, EPIC_MCP_DEFAULT_URL, EPIC_MCP_SERVER_ID};

/// Epic's Python switch tools sit in one toolset, found live. The boot runs through Epic's
/// unsandboxed `execute_python` (its script is a `{content, language}` block).
const PYTHON_SWITCH: [&str; 2] = ["IsPythonReadyForMainProject", "EnablePythonForMainProject"];
const EPIC_CALL_TIMEOUT_S: f64 = 20.0;
/// A cold or Verse-building editor can take well past 20 s to answer health after the boot.
pub const BOOT_WAIT: Duration = Duration::from_secs(60);
const SESSION_RETRY: Duration = Duration::from_secs(2);
const HEALTH_TIMEOUT_S: f64 = 1.0;

const LAUNCH_HINT: &str = "In UEFN: Tools → Execute Python Script → %LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py, or restart UEFN.";

static RETURN_VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"returnValue\\?"\s*:\s*(true|false)"#).expect("return value"));

/// `_call_epic_tool`: Epic's `call_tool` on the live toolset that has `tool` and `with`. A
/// pooled session can be dead while Epic answers TCP (UEFN switched island under it): drop it
/// and try once more.
async fn call_epic(url: &str, tool: &str, with: &[&str], arguments: Value) -> Result<String, String> {
    let with: Vec<&str> = with.iter().copied().filter(|t| *t != tool).collect();
    let args = json!({"tool_name": tool, "ducky_with": with, "arguments": arguments});
    match pool().call_tool(EPIC_MCP_SERVER_ID, url, "call_tool", &args, true, Some(EPIC_CALL_TIMEOUT_S)).await {
        Err(e) if crate::api::usage::words::kind_of(&e) == "session_dead" => {}
        done => return done,
    }
    pool().forget(EPIC_MCP_SERVER_ID);
    tokio::time::sleep(SESSION_RETRY).await;
    pool().call_tool(EPIC_MCP_SERVER_ID, url, "call_tool", &args, true, Some(EPIC_CALL_TIMEOUT_S)).await
}

/// A stand-in Epic MCP answers on its port.
async fn epic_online(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    let (Some(host), Some(port)) = (parsed.host_str().map(String::from), parsed.port_or_known_default()) else { return false };
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(tokio::time::timeout(Duration::from_secs(1), connect).await, Ok(Ok(_)))
}

/// Python's `repr` of a path (single quotes, backslashes doubled).
fn py_repr(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// What `launch_listener.py` does, as top-level code for `execute_python`. `fresh`: forget
/// which code the running listener was started from, so the boot replaces it instead of
/// keeping it (`_running_this_code`): a listener whose thread lives but never answers.
pub fn boot_script(listener_dir: &str, fresh: bool) -> String {
    let forget = if fresh { "import unreal\nunreal._mcp_loaded_stamp = None\n" } else { "" };
    format!(
        "import sys\nd = {}\nif d not in sys.path:\n    sys.path.insert(0, d)\n{forget}from listener.bootstrap import run as boot\nboot()\nprint('started')\n",
        py_repr(listener_dir)
    )
}

/// `_start_listener_in_editor`: run the boot in the open editor and wait for health. `""` when
/// it started, `refused: <kind>` when Epic refused the script, `no_health` when it stays quiet
/// even after a second boot that replaces a listener that runs but never answers.
async fn start_in_editor(url: &str, boot_wait: Duration) -> String {
    let dir = crate::app_data_dir().join("listener");
    for (fresh, wait) in [(false, boot_wait), (true, boot_wait / 2)] {
        let script = json!({"script": {"content": boot_script(&dir.to_string_lossy(), fresh), "language": "Python"}});
        if call_epic(url, "execute_python", &[], script).await.is_err() {
            // Python names the exception's type; a tool's refusal there is a RuntimeError.
            return "refused: RuntimeError".into();
        }
        // At least one ping per boot: a boot that is up at once (or a zero wait) is not no_health.
        let deadline = Instant::now() + wait;
        loop {
            if listener().ping_port(listener().port(), HEALTH_TIMEOUT_S).await {
                return String::new();
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    "no_health".into()
}

fn started() -> Value {
    json!({"ok": true, "action": "listener_started", "message": "Listener started in the open UEFN."})
}

/// `revive_listener`: reload the listener when it answers, else turn Python on in UEFN through
/// Epic MCP at `epic_url`. `reload_if_online=false` (the automatic restart) leaves a listener
/// that answers alone. `action`: reloaded | already_online | python_enabled | listener_started
/// | python_already_on | uefn_offline | failed.
pub async fn revive(epic_url: &str, reload_if_online: bool, boot_wait: Duration) -> Value {
    let client = listener();
    if client.ping_port(client.port(), HEALTH_TIMEOUT_S).await {
        if !reload_if_online {
            return json!({"ok": true, "action": "already_online", "message": "Listener is online."});
        }
        return match client.send("", "reload_listener", &json!({}), 120.0).await {
            Ok(_) => json!({"ok": true, "action": "reloaded", "message": "Listener restarted."}),
            Err(e) => json!({"ok": false, "action": "failed", "message": format!("Listener restart failed: {}", e.message())}),
        };
    }
    // Epic's own address means UEFN's MCP as the probe finds it now: never Unreal Editor's or
    // another program on that port, which would be handed the listener's boot script. Any
    // other address is a test's stand-in.
    let uefn = if epic_url == EPIC_MCP_DEFAULT_URL { crate::mcp::epic::uefn_target(true).await } else { epic_online(epic_url).await.then(|| epic_url.to_string()) };
    let Some(epic_url) = uefn.as_deref() else {
        return json!({"ok": false, "action": "uefn_offline", "message": format!("UEFN MCP is offline — open a project in UEFN first. {LAUNCH_HINT}")});
    };
    // Fortnite updates wipe the EditorToolset hook: put it back before Python starts.
    let _ = tokio::task::spawn_blocking(|| (super::deploy::install_toolset_boot().ok(), super::deploy::install_user_init().ok())).await;
    // ponytail: no `_port_held_by_uefn` (stale_socket) yet; it comes with a port-owner lookup.
    let tried = async {
        let text = call_epic(epic_url, "IsPythonReadyForMainProject", &PYTHON_SWITCH, json!({})).await?;
        let enabled = RETURN_VALUE.captures(&text).map(|m| &m[1] == "true");
        if enabled == Some(true) {
            let why = start_in_editor(epic_url, boot_wait).await;
            if why.is_empty() {
                return Ok(started());
            }
            let step = why.split(':').next().unwrap_or_default().to_string();
            let message = format!("Python is on in UEFN but the listener did not start ({why}). {LAUNCH_HINT}");
            return Ok(json!({"ok": false, "action": "python_already_on", "step": step, "message": message}));
        }
        call_epic(epic_url, "EnablePythonForMainProject", &PYTHON_SWITCH, json!({})).await?;
        Ok::<Value, String>(json!({"ok": true, "action": "python_enabled", "message": "Python enabled in UEFN — the listener starts in a few seconds."}))
    };
    match tried.await {
        Ok(done) => done,
        // UEFN at its project browser has no "main project": both calls say Python is not
        // ready while Python runs and the listener can start.
        Err(e) => {
            if start_in_editor(epic_url, boot_wait).await.is_empty() {
                return started();
            }
            json!({"ok": false, "action": "failed", "message": format!("Could not enable Python in UEFN: {e}. {LAUNCH_HINT}")})
        }
    }
}

/// `error_source`: the error code naming how a revive ended (`listener_restart.stale_socket`).
pub fn error_source(prefix: &str, result: &Value) -> String {
    let action = result["action"].as_str().filter(|a| !a.is_empty()).unwrap_or("failed");
    let step = result["step"].as_str().filter(|s| !s.is_empty()).map(|s| format!(".{s}")).unwrap_or_default();
    format!("{prefix}.{action}{step}")
}

/// The panel's Restart listener: a failure is filed under the step that failed.
async fn restart_listener(api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let result = revive(EPIC_MCP_DEFAULT_URL, true, BOOT_WAIT).await;
    if result["ok"] != true {
        let message = result["message"].as_str().filter(|m| !m.is_empty()).unwrap_or("Listener restart failed");
        crate::api::reports::record_error(&api, &error_source("listener_restart", &result), message).await;
    }
    super::status::refresh(api, EPIC_MCP_DEFAULT_URL);
    Ok(result)
}

pub fn methods() -> Vec<(&'static str, Method)> {
    vec![("restart_listener", Method { run: |api, args| Box::pin(restart_listener(api, args)), reach: Reach::Anyone })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_code_names_the_step() {
        let out = json!({"ok": false, "action": "python_already_on", "step": "no_health"});
        assert_eq!(error_source("listener_restart", &out), "listener_restart.python_already_on.no_health");
        assert_eq!(error_source("listener_revive", &json!({"ok": false})), "listener_revive.failed");
    }

    #[test]
    fn the_boot_script_quotes_a_windows_path() {
        let script = boot_script(r"C:\Users\a\UEFN-Ducky\listener", false);
        assert!(script.contains(r"d = 'C:\\Users\\a\\UEFN-Ducky\\listener'"), "{script}");
        assert!(script.ends_with("boot()\nprint('started')\n") && !script.contains("_mcp_loaded_stamp"));
        // The second try makes the boot replace a running listener that never answered.
        let fresh = boot_script("L", true);
        assert!(fresh.contains("unreal._mcp_loaded_stamp = None\nfrom listener.bootstrap import run as boot\n"), "{fresh}");
    }

    #[test]
    fn python_ready_is_read_from_the_escaped_answer() {
        let text = r#"{"result":"{\"returnValue\":true}"}"#;
        assert_eq!(RETURN_VALUE.captures(text).map(|m| m[1].to_string()), Some("true".into()));
    }
}
