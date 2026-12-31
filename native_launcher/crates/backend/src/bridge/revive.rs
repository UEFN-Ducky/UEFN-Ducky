//! `bridge/revive.py`: bring the UEFN listener back without restarting UEFN.
//!
//! Switching island in UEFN often opens it with Python off, so the init scripts that start
//! Ducky never run. Epic UEFN MCP (:8000) is up by then and can turn Python on for the open
//! project, or run the listener's boot in the open editor.

use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::listener::listener;
use crate::api::usage::words::kind_of;
use crate::api::{Api, Method, Reach};
use crate::mcp::nested::{pool, EPIC_MCP_DEFAULT_URL, EPIC_MCP_SERVER_ID};

/// Epic's Python switch tools sit in one toolset, found live. The boot runs through Epic's
/// unsandboxed `execute_python` (its script is a `{content, language}` block).
const PYTHON_SWITCH: [&str; 2] = ["IsPythonReadyForMainProject", "EnablePythonForMainProject"];
const EPIC_CALL_TIMEOUT_S: f64 = 20.0;
/// A cold or Verse-building editor can take well past 20 s to answer health after the boot.
pub const BOOT_WAIT: Duration = Duration::from_secs(60);
/// UEFN opening another island can take several seconds to give Epic's MCP a new session,
/// longer than one 2 s wait. One reconnect gets these waits once for all its calls, so it
/// adds at most 17 s.
const SESSION_RETRIES: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];
const HEALTH_TIMEOUT_S: f64 = 1.0;
/// The waits before the boot script is sent again after UEFN refused it: right after an island
/// opens, Epic's MCP answers before it lists its tools (`not_found`) or while the editor is
/// still busy. Dec 30 2026: 22 starts ended at the first refusal.
const REFUSED_RETRIES: [Duration; 3] = [Duration::from_secs(3), Duration::from_secs(8), Duration::from_secs(15)];

const LAUNCH_HINT: &str = "In UEFN: Tools → Execute Python Script → %LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py, or restart UEFN.";

static RETURN_VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"returnValue\\?"\s*:\s*(true|false)"#).expect("return value"));

/// What is left of one reconnect's waits for a dead Epic session.
struct Ladder {
    /// The next wait last.
    waits: Vec<Duration>,
}

impl Ladder {
    fn new(waits: &[Duration]) -> Self {
        Ladder { waits: waits.iter().rev().copied().collect() }
    }

    fn take_wait(&mut self) -> Option<Duration> {
        self.waits.pop()
    }
}

/// Run `call` again after each wait left on `ladder` while Epic's session is dead (`forget`
/// drops the dead one first). Any other answer, good or bad, is the answer: a call that may
/// have run is never sent twice.
async fn retry_dead_session<C, F>(ladder: &mut Ladder, mut forget: impl FnMut(), mut call: C) -> Result<String, String>
where
    C: FnMut() -> F,
    F: Future<Output = Result<String, String>>,
{
    loop {
        match call().await {
            Err(e) if kind_of(&e) == "session_dead" => {
                forget();
                let Some(wait) = ladder.take_wait() else { return Err(e) };
                tokio::time::sleep(wait).await;
            }
            done => return done,
        }
    }
}

/// `_call_epic_tool`: Epic's `call_tool` on the live toolset that has `tool` and `with`. A
/// pooled session can be dead while Epic answers TCP (UEFN switched island under it): drop it
/// and try again after the waits left on `ladder`.
async fn call_epic(url: &str, tool: &str, with: &[&str], arguments: Value, ladder: &mut Ladder) -> Result<String, String> {
    let with: Vec<&str> = with.iter().copied().filter(|t| *t != tool).collect();
    let args = json!({"tool_name": tool, "ducky_with": with, "arguments": arguments});
    let call = || pool().call_tool(EPIC_MCP_SERVER_ID, url, "call_tool", &args, true, Some(EPIC_CALL_TIMEOUT_S));
    retry_dead_session(ladder, || pool().forget(EPIC_MCP_SERVER_ID), call).await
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

/// Which step of a reconnect failed (`python_check`, `python_enable`, `boot_refused`,
/// `no_health`, `reload`) and why in one word: Epic's own `fail` word when Epic answered with
/// an error, else the kind of the error's text.
#[derive(Debug, Clone, PartialEq)]
struct Failed {
    step: &'static str,
    reason: String,
}

impl Failed {
    fn new(step: &'static str, error: &str) -> Self {
        let epic = crate::mcp::gates::fail_of(error);
        let reason = if epic.is_empty() { kind_of(error).to_string() } else { epic };
        Failed { step, reason }
    }

    /// The listener never answered health: nothing refused, so there is no reason word.
    fn quiet() -> Self {
        Failed { step: "no_health", reason: String::new() }
    }

    /// `step` or `step: reason`, for the person's message.
    fn named(&self) -> String {
        if self.reason.is_empty() { self.step.to_string() } else { format!("{}: {}", self.step, self.reason) }
    }

    fn result(&self, action: &str, message: String) -> Value {
        json!({"ok": false, "action": action, "step": self.step, "reason": self.reason, "message": message})
    }
}

/// How long to wait before the boot is sent again after its `refusals`-th refusal (from 0), if
/// that can help: UEFN may still be opening. The boot only imports and starts the listener, so
/// sending it twice is safe; a wrong call (`args`) stays wrong, and a dead session has its own
/// waits ([`Ladder`]).
fn wait_after(refused: &Failed, refusals: usize) -> Option<Duration> {
    let passes = ["not_found", "busy", "editor_error", "timeout"].contains(&refused.reason.as_str());
    REFUSED_RETRIES.get(refusals).copied().filter(|_| passes)
}

/// `_start_listener_in_editor`: run the boot in the open editor and wait for health.
/// `boot_refused` when Epic kept refusing the script, `no_health` when it stays quiet even after a
/// second boot that replaces a listener that runs but never answers.
async fn start_in_editor(url: &str, boot_wait: Duration, ladder: &mut Ladder) -> Result<(), Failed> {
    let dir = crate::app_data_dir().join("listener");
    let mut refusals = 0;
    for (fresh, wait) in [(false, boot_wait), (true, boot_wait / 2)] {
        let script = json!({"script": {"content": boot_script(&dir.to_string_lossy(), fresh), "language": "Python"}});
        while let Err(e) = call_epic(url, "execute_python", &[], script.clone(), ladder).await {
            let refused = Failed::new("boot_refused", &e);
            let Some(wait) = wait_after(&refused, refusals) else { return Err(refused) };
            refusals += 1;
            tokio::time::sleep(wait).await;
        }
        // At least one ping per boot: a boot that is up at once (or a zero wait) is not no_health.
        let deadline = Instant::now() + wait;
        loop {
            if listener().ping_port(listener().port(), HEALTH_TIMEOUT_S).await {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Err(Failed::quiet())
}

fn started() -> Value {
    json!({"ok": true, "action": "listener_started", "message": "Listener started in the open UEFN."})
}

/// `revive_listener`: reload the listener when it answers, else turn Python on in UEFN through
/// Epic MCP at `epic_url`. `reload_if_online=false` (the automatic restart) leaves a listener
/// that answers alone. `action`: reloaded | already_online | python_enabled | listener_started
/// | python_already_on | uefn_offline | failed. A failure also says its `step` and `reason`.
pub async fn revive(epic_url: &str, reload_if_online: bool, boot_wait: Duration) -> Value {
    let client = listener();
    if client.ping_port(client.port(), HEALTH_TIMEOUT_S).await {
        if !reload_if_online {
            return json!({"ok": true, "action": "already_online", "message": "Listener is online."});
        }
        return match client.send("", "reload_listener", &json!({}), 120.0).await {
            Ok(_) => json!({"ok": true, "action": "reloaded", "message": "Listener restarted."}),
            Err(e) => {
                let said = e.message().to_string();
                Failed::new("reload", &said).result("failed", format!("Listener restart failed: {said}"))
            }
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
    // A person or a tool call waits on this reconnect; the automatic restart runs with nobody
    // waiting, so it asks UEFN again only once.
    let mut ladder = Ladder::new(if reload_if_online { &SESSION_RETRIES[..] } else { &SESSION_RETRIES[..1] });
    // ponytail: no `_port_held_by_uefn` (stale_socket) yet; it comes with a port-owner lookup.
    let tried = async {
        let text = call_epic(epic_url, "IsPythonReadyForMainProject", &PYTHON_SWITCH, json!({}), &mut ladder).await.map_err(|e| (Failed::new("python_check", &e), e))?;
        let enabled = RETURN_VALUE.captures(&text).map(|m| &m[1] == "true");
        if enabled == Some(true) {
            return Ok(match start_in_editor(epic_url, boot_wait, &mut ladder).await {
                Ok(()) => started(),
                Err(why) => {
                    let message = format!("Python is on in UEFN but the listener did not start ({}). {LAUNCH_HINT}", why.named());
                    why.result("python_already_on", message)
                }
            });
        }
        call_epic(epic_url, "EnablePythonForMainProject", &PYTHON_SWITCH, json!({}), &mut ladder).await.map_err(|e| (Failed::new("python_enable", &e), e))?;
        Ok::<Value, (Failed, String)>(json!({"ok": true, "action": "python_enabled", "message": "Python enabled in UEFN — the listener starts in a few seconds."}))
    };
    let outcome = tried.await;
    match outcome {
        Ok(done) => done,
        // UEFN at its project browser has no "main project": both calls say Python is not
        // ready while Python runs and the listener can start.
        Err((first, e)) => match start_in_editor(epic_url, boot_wait, &mut ladder).await {
            Ok(()) => started(),
            // The boot is the last try, so its step is the one filed; the Python step stays beside it.
            Err(last) => {
                let message = format!("Could not enable Python in UEFN: {e}. The listener did not start either ({}). {LAUNCH_HINT}", last.named());
                let mut out = last.result("failed", message);
                out["first_step"] = first.step.into();
                out["first_reason"] = first.reason.into();
                out
            }
        },
    }
}

/// `error_source`: the error code naming how a revive ended, at which step and why
/// (`listener_revive.failed.boot_refused.not_found`).
pub fn error_source(prefix: &str, result: &Value) -> String {
    let action = result["action"].as_str().filter(|a| !a.is_empty()).unwrap_or("failed");
    let part = |key: &str| result[key].as_str().filter(|s| !s.is_empty()).map(|s| format!(".{s}")).unwrap_or_default();
    format!("{prefix}.{action}{}{}", part("step"), part("reason"))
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

    /// What the pool says when Epic answers TCP but its MCP session is gone.
    const DEAD: &str = "Nested MCP 'unreal' session unavailable for tool 'call_tool': closed. The server may answer TCP";

    /// Epic's error answer as the pool hands it on, with Epic's own `fail` word.
    fn epic_refused(fail: &str) -> String {
        json!({"ok": false, "fail": fail, "error": "unreal call_tool failed: x"}).to_string()
    }

    #[test]
    fn the_error_code_names_the_step() {
        let out = json!({"ok": false, "action": "python_already_on", "step": "no_health"});
        assert_eq!(error_source("listener_restart", &out), "listener_restart.python_already_on.no_health");
        assert_eq!(error_source("listener_revive", &json!({"ok": false})), "listener_revive.failed");
    }

    #[test]
    fn each_failed_step_is_named_in_the_error_code_with_its_reason() {
        let cases = [
            (Failed::new("python_check", DEAD), "listener_revive.failed.python_check.session_dead"),
            (Failed::new("python_enable", &epic_refused("busy")), "listener_revive.failed.python_enable.busy"),
            // Epic's own word, not the kind of its text (which reads as "other").
            (Failed::new("boot_refused", &epic_refused("not_found")), "listener_revive.failed.boot_refused.not_found"),
            (Failed::new("reload", "timed out waiting for the listener"), "listener_revive.failed.reload.timeout"),
            (Failed::quiet(), "listener_revive.failed.no_health"),
        ];
        for (failed, code) in cases {
            let out = failed.result("failed", String::new());
            assert_eq!(out["ok"], false);
            assert_eq!(error_source("listener_revive", &out), code);
        }
        assert_eq!(Failed::new("boot_refused", &epic_refused("args")).named(), "boot_refused: args");
        assert_eq!(Failed::quiet().named(), "no_health");
    }

    #[test]
    fn a_dead_session_waits_2_then_5_then_10_seconds() {
        let mut ladder = Ladder::new(&SESSION_RETRIES);
        let waits: Vec<u64> = std::iter::from_fn(|| ladder.take_wait()).map(|w| w.as_secs()).collect();
        assert_eq!(waits, [2, 5, 10]);
        // The waits are shared by the whole reconnect, so it still ends in about a minute and a half.
        assert_eq!(SESSION_RETRIES.iter().sum::<Duration>(), Duration::from_secs(17));
    }

    #[tokio::test]
    async fn a_session_that_comes_back_on_the_third_try_succeeds() {
        let mut ladder = Ladder::new(&[Duration::ZERO; 3]);
        let (mut calls, mut forgotten) = (0, 0);
        let answer = retry_dead_session(
            &mut ladder,
            || forgotten += 1,
            || {
                calls += 1;
                let up = calls == 3;
                async move { if up { Ok("done".to_string()) } else { Err(DEAD.to_string()) } }
            },
        )
        .await;
        assert_eq!(answer, Ok("done".to_string()));
        assert_eq!((calls, forgotten), (3, 2), "each dead session is dropped before the next try");
        // One wait is left for the rest of the reconnect; after it a dead session is the answer.
        let mut tries = 0;
        let answer = retry_dead_session(&mut ladder, || {}, || {
            tries += 1;
            async { Err::<String, String>(DEAD.to_string()) }
        })
        .await;
        assert_eq!((answer, tries), (Err(DEAD.to_string()), 2));
    }

    #[tokio::test]
    async fn only_a_dead_session_is_tried_again() {
        let mut ladder = Ladder::new(&SESSION_RETRIES);
        let refused = epic_refused("args");
        let mut tries = 0;
        let answer = retry_dead_session(&mut ladder, || {}, || {
            tries += 1;
            let said = refused.clone();
            async move { Err::<String, String>(said) }
        })
        .await;
        assert_eq!((answer, tries), (Err(refused.clone()), 1));
        assert_eq!(ladder.waits.len(), 3, "no wait was used");
    }

    #[test]
    fn a_boot_uefn_refuses_while_it_opens_is_sent_again() {
        for word in ["not_found", "busy", "editor_error"] {
            let refused = Failed::new("boot_refused", &epic_refused(word));
            let waits: Vec<u64> = (0..).map_while(|n| wait_after(&refused, n)).map(|wait| wait.as_secs()).collect();
            assert_eq!(waits, [3, 8, 15], "{word}: then the refusal is the answer");
        }
        // A wrong call stays wrong, and a dead session was already waited for.
        for error in [epic_refused("args"), DEAD.to_string()] {
            assert_eq!(wait_after(&Failed::new("boot_refused", &error), 0), None, "{error}");
        }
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
