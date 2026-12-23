//! The UEFN window workflow steps (`backend/automations/uefn.py`, `runner.py` `_uefn_node`):
//! Open UEFN project, Launch UEFN, Close UEFN, Restart UEFN, Wait for UEFN and Wait for UEFN
//! window. `play.rs`'s `workflow_uefn_step` hands them here.
//!
//! The work is the UEFN tools' own (`panel_rest/editor_tools.rs`, `tools/core/window.rs`),
//! called below their agent gateway: a person pressed play on the workflow, so no card
//! asks them a second time, as in the old app. Close is the tools' close: Save is pressed
//! while UEFN closes, and it is only forced once the wait is over.
//!
//! The runner's `until_stopped` drops a step that is stopped, which ends its wait at once
//! and lets go of the open lock.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::panel_rest::editor_tools;
use crate::store::pyjson::{pystr, repr, truthy};
use crate::workflows::services::{self, NOT_HERE};

pub const TYPES: [&str; 6] = ["uefn.open_project", "uefn.launch", "uefn.close", "uefn.restart", "uefn.wait_ready", "uefn.wait_window"];
const DEFAULT_TIMEOUT_S: f64 = 180.0;
const TIMEOUT_CAP_S: f64 = 300.0;

type Fields = Map<String, Value>;
pub type Later<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the steps ask of UEFN and the selected project; [`Live`] is the app's, the tests
/// bring a stand-in.
pub trait Editor: Send + Sync {
    /// The island's `.uefnproject` for a folder or the file itself; "" is the selected island.
    fn island(&self, project: &str) -> Later<'_, Result<String, String>>;
    fn running(&self) -> Later<'_, bool>;
    /// The selected project becomes this island folder (`switch_panel_project`).
    fn select(&self, folder: String) -> Later<'_, Result<(), String>>;
    fn launch(&self, island: String) -> Later<'_, Value>;
    fn close(&self) -> Later<'_, Value>;
    fn restart(&self, island: Option<String>, timeout: f64) -> Later<'_, Value>;
    fn wait_ready(&self, island: Option<String>, timeout: f64) -> Later<'_, Value>;
    fn wait_window(&self, title_regex: String, timeout: f64) -> Later<'_, Value>;
}

/// The app's UEFN: `editor_tools`' launch, close, restart and wait, `ducky_set_project`
/// and `uefn_wait_window`.
pub struct Live(pub Arc<Api>);

fn failed(why: impl Into<String>) -> Value {
    json!({"ok": false, "error": why.into()})
}

/// A tool's JSON answer as a value; a plain text answer (an error) as `{ok: false, error}`.
pub fn tool_answer(result: &Value) -> Value {
    match services::tool_value(result) {
        Value::String(said) => serde_json::from_str::<Value>(&said).ok().filter(Value::is_object).unwrap_or_else(|| failed(said)),
        other => other,
    }
}

impl Editor for Live {
    fn island(&self, project: &str) -> Later<'_, Result<String, String>> {
        let project = project.trim().to_string();
        Box::pin(async move {
            let root = if project.is_empty() {
                let settings = crate::api::settings::load(&self.0).await?;
                settings.fields.get("uefn_project_root").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
            } else {
                project
            };
            let found = tokio::task::spawn_blocking(move || editor_tools::uefnproject_path(&root)).await.map_err(|e| e.to_string())?;
            found.map(|file| file.to_string_lossy().into_owned())
        })
    }

    fn running(&self) -> Later<'_, bool> {
        Box::pin(async { tokio::task::spawn_blocking(editor_tools::uefn_running).await.unwrap_or(false) })
    }

    fn select(&self, folder: String) -> Later<'_, Result<(), String>> {
        // The person's own switch: an empty identity, as a project picked in the header.
        let called = crate::tools::run("ducky_set_project", &json!({"path": folder}), &json!({}));
        Box::pin(async move {
            let Some(called) = called else { return Err("ducky_set_project is not in this build".to_string()) };
            let said = called.await;
            if said["isError"] == true {
                return Err(pystr(&services::tool_value(&said)));
            }
            Ok(())
        })
    }

    fn launch(&self, island: String) -> Later<'_, Value> {
        Box::pin(async move { editor_tools::launch_uefn_project(&self.0, Some(island)).await.unwrap_or_else(failed) })
    }

    fn close(&self) -> Later<'_, Value> {
        Box::pin(editor_tools::close_uefn())
    }

    fn restart(&self, island: Option<String>, timeout: f64) -> Later<'_, Value> {
        Box::pin(async move { editor_tools::restart_uefn_project(&self.0, island, timeout).await.unwrap_or_else(failed) })
    }

    fn wait_ready(&self, island: Option<String>, timeout: f64) -> Later<'_, Value> {
        Box::pin(async move { editor_tools::wait_uefn_ready(&self.0, timeout, island.as_deref()).await })
    }

    fn wait_window(&self, title_regex: String, timeout: f64) -> Later<'_, Value> {
        Box::pin(async move { tool_answer(&crate::tools::core::window::uefn_wait_window(json!({"title_regex": title_regex, "timeout": timeout}), Value::Null).await) })
    }
}

/// `float(cfg.get("timeout") or 180)`, kept between 1 s and 5 min.
fn timeout_of(cfg: &Fields) -> f64 {
    super::play::number(cfg.get("timeout"), DEFAULT_TIMEOUT_S).clamp(1.0, TIMEOUT_CAP_S)
}

/// None for the selected island, else the island the typed project names.
async fn island_of(editor: &dyn Editor, project: &str) -> Result<Option<String>, String> {
    if project.is_empty() {
        return Ok(None);
    }
    editor.island(project).await.map(Some)
}

/// One opening at a time, so two runs never start two editors.
static OPEN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `open_project`: an editor already up must have this island open (it is never closed
/// or launched twice); else the island is selected, UEFN starts on it and, for Open UEFN
/// project, the step waits until it is ready.
async fn open_project(editor: &dyn Editor, project: &str, timeout: f64, wait: bool) -> Value {
    // Resolved before anything is selected or started.
    let island = match editor.island(project).await {
        Ok(island) => island,
        Err(why) => return failed(why),
    };
    let folder = Path::new(&island).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let _one_at_a_time = OPEN.lock().await;
    if editor.running().await {
        let ready = editor.wait_ready(Some(island.clone()), if wait { timeout } else { 1.0 }).await;
        if ready["ok"] != true {
            let live = pystr(&ready["project_name"]).trim().to_string();
            let have = if live.is_empty() { "no island map is open yet".to_string() } else { format!("it has {} open", repr(&json!(live))) };
            let why = Some(pystr(&ready["error"])).filter(|e| !e.trim().is_empty()).unwrap_or_else(|| "not ready".into());
            let mut out = ready.clone();
            out["ok"] = json!(false);
            out["error"] = json!(format!(
                "UEFN is already running but {have}, not the requested project ({why}). Use Restart UEFN to switch projects, or check the editor's login / loading screen."
            ));
            return out;
        }
        if let Err(why) = editor.select(folder).await {
            return failed(why);
        }
        return json!({"ok": true, "path": island, "already_running": true, "ready": ready});
    }
    if let Err(why) = editor.select(folder).await {
        return failed(why);
    }
    let launched = editor.launch(island.clone()).await;
    if launched["ok"] != true || !wait {
        return launched;
    }
    let ready = editor.wait_ready(Some(island), timeout).await;
    let mut out = launched;
    let good = ready["ok"] == true;
    out["ok"] = json!(good);
    if !good {
        out["error"] = Some(ready["error"].clone()).filter(truthy).unwrap_or_else(|| json!("UEFN did not become ready"));
    }
    out["ready"] = ready;
    out
}

/// One window step's result (`{ok, error?, …}`); `cfg` is the node's config, its project
/// already a path or empty.
pub async fn step(editor: &dyn Editor, ntype: &str, cfg: &Fields) -> Value {
    let timeout = timeout_of(cfg);
    let project = cfg.get("project").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    match ntype {
        "uefn.open_project" => open_project(editor, &project, timeout, true).await,
        "uefn.launch" => open_project(editor, &project, timeout, false).await,
        "uefn.close" => editor.close().await,
        "uefn.restart" => match island_of(editor, &project).await {
            Ok(island) => editor.restart(island, timeout).await,
            Err(why) => failed(why),
        },
        "uefn.wait_ready" => match island_of(editor, &project).await {
            Ok(island) => editor.wait_ready(island, timeout).await,
            Err(why) => failed(why),
        },
        "uefn.wait_window" => {
            let pattern = cfg.get("title_regex").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
            editor.wait_window(pattern, timeout).await
        }
        other => failed(format!("{NOT_HERE}: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A UEFN that answers from its fields and notes every call.
    #[derive(Default)]
    struct StandIn {
        running: bool,
        no_island: bool,
        stuck: bool,
        launched: Option<Value>,
        ready: Option<Value>,
        calls: Mutex<Vec<String>>,
    }

    impl StandIn {
        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Editor for StandIn {
        fn island(&self, project: &str) -> Later<'_, Result<String, String>> {
            self.note(format!("island {project}"));
            let out = if self.no_island { Err("No project selected".to_string()) } else { Ok(format!("{}/Isle.uefnproject", if project.is_empty() { "Selected" } else { project })) };
            Box::pin(async move { out })
        }
        fn running(&self) -> Later<'_, bool> {
            self.note("running".into());
            Box::pin(async move { self.running })
        }
        fn select(&self, folder: String) -> Later<'_, Result<(), String>> {
            self.note(format!("select {folder}"));
            Box::pin(async { Ok(()) })
        }
        fn launch(&self, island: String) -> Later<'_, Value> {
            self.note(format!("launch {island}"));
            let out = self.launched.clone().unwrap_or_else(|| json!({"ok": true, "exe": "UEFN", "path": island}));
            Box::pin(async move { out })
        }
        fn close(&self) -> Later<'_, Value> {
            self.note("close".into());
            Box::pin(async { json!({"ok": true, "graceful": true, "killed": false}) })
        }
        fn restart(&self, island: Option<String>, timeout: f64) -> Later<'_, Value> {
            self.note(format!("restart {island:?} {timeout}"));
            Box::pin(async { json!({"ok": true, "ready": {"ok": true}}) })
        }
        fn wait_ready(&self, island: Option<String>, timeout: f64) -> Later<'_, Value> {
            self.note(format!("wait_ready {island:?} {timeout}"));
            let out = self.ready.clone().unwrap_or_else(|| json!({"ok": true, "seconds": 1.0, "project_name": "Isle", "project_match": true}));
            let stuck = self.stuck;
            Box::pin(async move {
                if stuck {
                    std::future::pending::<()>().await;
                }
                out
            })
        }
        fn wait_window(&self, title_regex: String, timeout: f64) -> Later<'_, Value> {
            self.note(format!("wait_window {title_regex} {timeout}"));
            Box::pin(async { json!({"ok": true, "hwnd": 7, "title": "Save Content"}) })
        }
    }

    fn cfg(value: Value) -> Fields {
        value.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn opening_a_closed_island_selects_it_starts_uefn_and_waits_up_to_five_minutes() {
        let uefn = StandIn::default();
        let out = step(&uefn, "uefn.open_project", &cfg(json!({"project": "islands/Isle", "timeout": 900}))).await;
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["ready"]["project_name"], "Isle");
        assert_eq!(
            uefn.calls(),
            ["island islands/Isle", "running", "select islands/Isle", "launch islands/Isle/Isle.uefnproject", "wait_ready Some(\"islands/Isle/Isle.uefnproject\") 300"]
        );
    }

    #[tokio::test]
    async fn an_island_already_open_goes_straight_on_without_a_second_editor() {
        let uefn = StandIn { running: true, ..StandIn::default() };
        let out = step(&uefn, "uefn.open_project", &cfg(json!({}))).await;
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["already_running"], true);
        assert_eq!(out["path"], "Selected/Isle.uefnproject");
        assert_eq!(uefn.calls(), ["island ", "running", "wait_ready Some(\"Selected/Isle.uefnproject\") 180", "select Selected"]);
    }

    #[tokio::test]
    async fn uefn_open_on_another_island_says_so_and_closes_or_starts_nothing() {
        let ready = json!({"ok": false, "error": "timed out waiting for UEFN", "project_name": "Other", "project_match": false});
        let uefn = StandIn { running: true, ready: Some(ready), ..StandIn::default() };
        let out = step(&uefn, "uefn.open_project", &cfg(json!({"project": "islands/Isle", "timeout": 5}))).await;
        assert_eq!(out["ok"], false);
        let said = out["error"].as_str().unwrap();
        assert!(said.starts_with("UEFN is already running but it has 'Other' open, not the requested project (timed out waiting for UEFN)."), "{said}");
        assert!(uefn.calls().iter().all(|c| !c.starts_with("launch") && !c.starts_with("select") && c != "close"), "{:?}", uefn.calls());
    }

    #[tokio::test]
    async fn launch_starts_uefn_and_does_not_wait() {
        let uefn = StandIn::default();
        let out = step(&uefn, "uefn.launch", &cfg(json!({"project": "islands/Isle"}))).await;
        assert_eq!(out, json!({"ok": true, "exe": "UEFN", "path": "islands/Isle/Isle.uefnproject"}));
        assert!(!uefn.calls().iter().any(|c| c.starts_with("wait_ready")), "{:?}", uefn.calls());
    }

    #[tokio::test]
    async fn a_launch_that_fails_ends_the_step_with_its_reason() {
        let uefn = StandIn { launched: Some(json!({"ok": false, "error": "Unreal Editor for Fortnite not found."})), ..StandIn::default() };
        let out = step(&uefn, "uefn.open_project", &cfg(json!({"project": "islands/Isle"}))).await;
        assert_eq!(out["ok"], false);
        assert_eq!(out["error"], "Unreal Editor for Fortnite not found.");
        assert!(!uefn.calls().iter().any(|c| c.starts_with("wait_ready")));
    }

    #[tokio::test]
    async fn uefn_that_never_gets_ready_fails_the_open_with_the_wait_s_reason() {
        let uefn = StandIn { ready: Some(json!({"ok": false, "error": "timed out waiting for UEFN", "project_name": ""})), ..StandIn::default() };
        let out = step(&uefn, "uefn.open_project", &cfg(json!({"project": "islands/Isle"}))).await;
        assert_eq!(out["ok"], false);
        assert_eq!(out["error"], "timed out waiting for UEFN");
        assert_eq!(out["ready"]["ok"], false);
        let bare = StandIn { ready: Some(json!({"ok": false})), ..StandIn::default() };
        assert_eq!(step(&bare, "uefn.open_project", &cfg(json!({}))).await["error"], "UEFN did not become ready");
    }

    #[tokio::test]
    async fn an_island_that_cannot_be_found_stops_before_anything_starts() {
        let uefn = StandIn { no_island: true, ..StandIn::default() };
        let out = step(&uefn, "uefn.open_project", &cfg(json!({}))).await;
        assert_eq!(out, json!({"ok": false, "error": "No project selected"}));
        assert_eq!(uefn.calls(), ["island "]);
        assert_eq!(step(&uefn, "uefn.restart", &cfg(json!({"project": "x"}))).await["error"], "No project selected");
    }

    #[tokio::test]
    async fn close_is_the_close_that_presses_save() {
        let uefn = StandIn { running: true, ..StandIn::default() };
        let out = step(&uefn, "uefn.close", &cfg(json!({"project": "islands/Isle"}))).await;
        assert_eq!(out, json!({"ok": true, "graceful": true, "killed": false}));
        assert_eq!(uefn.calls(), ["close"]);
    }

    #[tokio::test]
    async fn restart_and_the_waits_get_the_island_and_their_timeout() {
        let uefn = StandIn::default();
        assert_eq!(step(&uefn, "uefn.restart", &cfg(json!({}))).await["ok"], true);
        assert_eq!(step(&uefn, "uefn.wait_ready", &cfg(json!({"project": "islands/Isle", "timeout": "900"}))).await["ok"], true);
        assert_eq!(step(&uefn, "uefn.wait_window", &cfg(json!({"title_regex": "Save.*", "timeout": 0}))).await["hwnd"], 7);
        assert_eq!(uefn.calls(), ["restart None 180", "island islands/Isle", "wait_ready Some(\"islands/Isle/Isle.uefnproject\") 300", "wait_window Save.* 180"]);
    }

    #[tokio::test]
    async fn no_window_step_answers_not_here() {
        for ntype in TYPES {
            let uefn = StandIn::default();
            let out = step(&uefn, ntype, &cfg(json!({"title_regex": "x"}))).await;
            assert!(!pystr(&out["error"]).starts_with(NOT_HERE), "{ntype}: {out}");
            assert_eq!(out["ok"], true, "{ntype}: {out}");
        }
        assert!(pystr(&step(&StandIn::default(), "uefn.unknown", &Fields::new()).await["error"]).starts_with(NOT_HERE));
    }

    #[tokio::test]
    async fn a_stopped_open_ends_its_wait_at_once_and_lets_the_next_one_in() {
        let stuck = StandIn { running: true, stuck: true, ..StandIn::default() };
        let stopped = tokio::time::timeout(std::time::Duration::from_millis(100), step(&stuck, "uefn.open_project", &cfg(json!({})))).await;
        assert!(stopped.is_err(), "the wait never ends by itself");
        let next = StandIn { running: true, ..StandIn::default() };
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), step(&next, "uefn.open_project", &cfg(json!({})))).await;
        assert_eq!(out.expect("the open lock was let go")["ok"], true);
    }

    #[test]
    fn a_tool_s_json_text_reads_as_its_value_and_other_text_as_an_error() {
        let said = crate::tools::core::text(r#"{"ok":true,"hwnd":7}"#);
        assert_eq!(tool_answer(&said), json!({"ok": true, "hwnd": 7}));
        let raised = crate::tools::core::error("uefn_wait_window", "boom");
        assert_eq!(tool_answer(&raised), json!({"ok": false, "error": "Error executing tool uefn_wait_window: boom"}));
    }
}
