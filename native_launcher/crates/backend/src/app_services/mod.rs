//! The app's own services from `ducky_app/frontend/*.py` that had no Rust port (gap audit
//! G6): each file names the Python module it replaces. The desktop shell's modules (window,
//! tray, capture, installer, the Python process itself) stay Python.

pub mod agent_crash_log;
pub mod busy_pc;
pub mod ducky_sync;
pub mod feedback;
pub mod low_memory;
pub mod ship_newest;
pub mod skill_deploy;
pub mod starter;
pub mod store_admin;
pub mod support_dump;
pub mod uefn_beta;
pub mod uefn_events;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{float, int, pystr, truthy};

/// This area's panel methods, by their names in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($module:ident :: $name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    let mut methods = table! {
        feedback::submit_feedback,
        starter::starter_setup_status,
        starter::save_first_run_progress,
        support_dump::copy_support_dump,
        store_admin::store_overview,
        store_admin::store_table_preview,
        store_admin::store_action,
        ducky_sync::ducky_sync_list,
        ducky_sync::ducky_sync_copy,
        ducky_sync::ducky_sync_now,
        ducky_sync::ducky_sync_forget,
    };
    // `OFF_PC_DENY`: a phone or the website never uses this Ducky as a relay to the others.
    // `store_action` clears tables, deletes snapshots and stages a restore: this PC only too.
    for name in ["ducky_sync_list", "ducky_sync_copy", "ducky_sync_now", "ducky_sync_forget", "store_action"] {
        if let Some(method) = methods.get_mut(name) {
            method.reach = Reach::ThisPc;
        }
    }
    methods
}

/// The services every app start runs (`session_services.start_session_services` and the
/// ship it is preceded by): the ship of the newest bits, the Ducky sync loop, the PC memory
/// warnings and the busy-PC window care (each on its own timer).
/// ponytail: the other session services (ready mark, update swap, usage stats, UEFN watch,
/// uninstaller link, crash dumps, heartbeat) are the launcher shell's and their owners'.
pub fn start(api: Arc<Api>) {
    let shipper = api.clone();
    tokio::spawn(async move {
        for line in ship_newest::ship(&shipper, false, true).await {
            tracing::info!("ship_newest: {line}");
        }
    });
    low_memory::start(api.clone());
    busy_pc::start(api.clone());
    ducky_sync::start(api);
}

/// Parity probe (`POST /__rs/app_services/{what}`): the rules on their own.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let field = |key: &str| body.get(key).map(pystr).unwrap_or_default();
    let number = |key: &str| body.get(key).and_then(float).unwrap_or(0.0);
    match what {
        "release_of" => {
            let exe = field("exe");
            tokio::task::spawn_blocking(move || uefn_events::release_of(std::path::Path::new(&exe))).await.unwrap_or_default().into()
        }
        // The event each helper would send, without sending it.
        "event" => uefn_events::shown(match field("helper").as_str() {
            "deadline" => vec![uefn_events::deadline(&field("reason"), truthy(&body["heavy"]), int(&body["steps"]))],
            "popup" => vec![uefn_events::popup(&field("title"), &field("during"))],
            "verse_build" => vec![uefn_events::verse_build(&field("result"), number("took_s"))],
            "memory" => vec![uefn_events::memory(body.get("grown_gb").filter(|v| !v.is_null()).and_then(float), number("freed_gb"))],
            "lease" => uefn_events::lease(number("waited_s"), truthy(&body["gave_up"])).into_iter().collect(),
            "answer" => uefn_events::answer(&field("tool"), &field("text")),
            _ => Vec::new(),
        }),
        "epic_status" => uefn_events::shown(uefn_events::epic_status(api, &field("reason")).await),
        "record_crash" => {
            let (conv_id, provider, model, error) = (field("conv_id"), field("provider"), field("model"), field("error"));
            let crash = agent_crash_log::Crash {
                conv_id: &conv_id, provider: &provider, model: &model, error: &error,
                thinking_chars: field("thinking").chars().count(), answer_chars: field("answer").chars().count(),
                elapsed_s: number("elapsed_s"), first_token_s: body.get("first_token_s").filter(|v| !v.is_null()).and_then(float),
            };
            agent_crash_log::record_crash(api, crash).await;
            Value::Null
        }
        "read_crashes" => agent_crash_log::read_crashes(api, body.get("limit").map(int).unwrap_or(agent_crash_log::MAX_ENTRIES)).await.into(),
        "uefn_beta" => {
            let root = field("root");
            tokio::task::spawn_blocking(move || uefn_beta::read(&root)).await.unwrap_or(Value::Null)
        }
        "feedback_payload" => feedback::payload(&field("message"), &field("email"), &field("error_log"), &field("app_log"), &field("app_version"), &field("platform")),
        "redact" => feedback::redact(&field("text")).into(),
        "slim_rows" => ducky_sync::slim_rows(&body["rows"]).into(),
        // A link call another Ducky would make of this one.
        "sync_answer" => match ducky_sync::answer(api, &field("name"), &body["args"]).await {
            Some(Ok(result)) => json!({"ok": true, "result": result}),
            Some(Err(error)) => json!({"ok": false, "error": error}),
            None => json!({"ok": false, "error": "not a sync call"}),
        },
        "support_dump" => support_dump::dump(api, body.get("max_chars").map(int).unwrap_or(0).max(0) as usize).await.into(),
        "starter_plugins" => {
            let root = std::path::PathBuf::from(field("root"));
            tokio::task::spawn_blocking(move || json!({"gateway_ids": starter::gateway_ids(&root), "plugins": starter::bundle(&root)})).await.unwrap_or(Value::Null)
        }
        "skill_md" => {
            let pack = field("pack_id");
            crate::skills::on_pass(api, move |pass| skill_deploy::deployed_skill_md(pass, &pack)).await.ok().flatten().map_or(Value::Null, Value::from)
        }
        "deploy_skills" => {
            let root = std::path::PathBuf::from(field("root"));
            crate::skills::on_pass(api, move |pass| skill_deploy::deploy_skill_folders(pass, &root)).await.map_or(Value::Null, Value::from)
        }
        "ship_stamp" => {
            let dir = std::path::PathBuf::from(field("dir"));
            json!({"fresh": ship_newest::stamp_fresh(&dir, &field("version"), &field("exe"), number("at"))})
        }
        "finish_setup" => match starter::finish_setup(api).await {
            Ok(made) => json!({"ok": true, "make_welcome": made}),
            Err(error) => json!({"ok": false, "error": error}),
        },
        "start_first_run_tour" => match starter::start_first_run_tour(api, &field("chat_id")).await {
            Ok(()) => json!({"ok": true}),
            Err(error) => json!({"ok": false, "error": error}),
        },
        "welcome_ducky" => json!({"title": starter::WELCOME_DUCKY_TITLE, "text": starter::WELCOME_DUCKY_TEXT, "tours": starter::WELCOME_DUCKY_TOURS}),
        "ship" => ship_newest::ship(api, truthy(&body["force_skills"]), truthy(&body["skip_if_recent"])).await.into(),
        "ship_skip_reason" => ship_newest::skip_reason().into(),
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

/// `POST /__rs/app_services/{what}`.
pub fn routes(api: Arc<Api>) -> Router {
    let run = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &what, &body).await) };
    Router::new().route("/__rs/app_services/{what}", post(run)).with_state(api)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_method_here_is_in_the_contract() {
        for name in super::methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }

    /// The old window's heartbeat listeners, each called again from the loop that replaced
    /// it: a port that nothing calls is the same dead feature, and no test of the port sees it.
    #[test]
    fn every_ported_window_callback_is_called_from_its_loop() {
        let source = |file: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(file)).unwrap();
        let body = |text: &str, start: &str| -> String {
            let at = text.find(start).unwrap_or_else(|| panic!("no {start}"));
            text[at..at + text[at..].find("\n}\n").expect("the function's end")].to_string()
        };
        for (file, function, call) in [
            // busy_pc.gpu_back: a window drawn without the card hears when it may have it back.
            ("app_services/busy_pc.rs", "pub fn start(", "room.back("),
            // busy_pc.pc_now: the sample freeze reports carry.
            ("app_services/busy_pc.rs", "pub fn start(", "PC_NOW.lock()"),
            // low_memory._free_own_leftovers: Ducky frees its own memory before it warns.
            ("app_services/low_memory.rs", "pub fn start(", "leftovers.due("),
            ("app_services/low_memory.rs", "pub fn start(", "freed_text(&freed)"),
            // memory_history.append, from boot_report.heartbeat.
            ("api/reports_boot.rs", "pub fn heartbeat(", "append_memory_history("),
            // The commit charge in each beat.
            ("api/reports_boot.rs", "pub fn memory_sample(", "commit_gb()"),
        ] {
            assert!(body(&source(file), function).contains(call), "{file}: {function} no longer calls {call}");
        }
    }
}
