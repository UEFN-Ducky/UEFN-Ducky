//! Panel calls that hand their work on: to a Store plugin (Discord, the media makers), to
//! another panel method on a background job (`bridge_job_start`), or to a Rust tool
//! (`set_skill_pack_enabled`, `memory_report`).

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use serde_json::{json, Map, Value};

use super::{flag, plugin_on, text, tool, Fields, Out};
use crate::api::Api;
use crate::plugins::host_llm::{job_poll, job_start_notifying};
use crate::port_window::pick;
use crate::store::pyjson::repr;

// --------------------------------------------------------------------------- Discord

const DISCORD_OFF: &str = "Discord plugin is disabled — enable it in Settings → Store";

/// `_discord_plugin_call`: the Discord plugin's own panel RPC.
/// ponytail: Python retries an "Unknown panel RPC" in-process (a plugin whose register()
/// skipped its RPCs); here that answer is the caller's.
async fn discord(api: Arc<Api>, method: &str, params: Value) -> Out {
    if !plugin_on(&api, "discord").await {
        return Ok(json!({"ok": false, "plugin_disabled": true, "bots": [], "groups": [], "configured": false, "error": DISCORD_OFF}));
    }
    let call = Map::from_iter([("plugin_id".into(), json!("discord")), ("method".into(), json!(method)), ("params".into(), params)]);
    crate::plugins::plugin_call(api, call).await
}

pub(super) async fn discord_list_bots(api: Arc<Api>, _args: Fields) -> Out {
    discord(api, "list_bots", json!({})).await
}

pub(super) async fn discord_list_channels(api: Arc<Api>, args: Fields) -> Out {
    discord(api, "list_channels", json!({"bot_id": text(&args, "bot_id")})).await
}

pub(super) async fn discord_list_members(api: Arc<Api>, args: Fields) -> Out {
    discord(api, "list_members", json!({"bot_id": text(&args, "bot_id")})).await
}

// --------------------------------------------------------------------------- media makers

/// `list_media_makers`: `{ok, makers: {video, music}}`, each host's `{id, label, ready}`
/// rows (the makers live in the plugin hosts that registered them).
pub(super) async fn list_media_makers(_api: Arc<Api>, _args: Fields) -> Out {
    let mut makers = Map::new();
    for kind in ["video", "music"] {
        let mut rows = Vec::new();
        if let Some(pool) = crate::plugins::pool() {
            let ask = json!({"method": "media_makers", "args": {"kind": kind}});
            for answer in pool.broadcast("panel_method", ask, crate::plugins::PANEL_LIMIT).await {
                match answer {
                    Ok(reply) => rows.extend(reply["rows"].as_array().cloned().unwrap_or_default()),
                    Err(error) => return Ok(json!({"ok": false, "error": error, "makers": {}})),
                }
            }
        }
        makers.insert(kind.into(), Value::Array(rows));
    }
    Ok(json!({"ok": true, "makers": makers}))
}

// --------------------------------------------------------------------------- jobs

/// The methods a page may run as a background job (`bridge_job_start`'s allowlist).
const JOB_METHODS: &[&str] = &[
    "duckyos_store_download", "ensure_starter_llm_gateways", "draft_skill_pack", "draft_subskill", "test_key",
    "get_context_usage", "compile_verse_project", "get_mcp_tools_catalog", "get_mcp_server_tools",
    "get_workflow_tools_catalog", "run_workflow", "run_workflow_node", "keep_workflow_preview", "test_workflow_node",
    "test_mcp_plugin", "voice_whisper_install", "voice_whisper_transcribe", "voice_transcribe_audio",
    "voice_create_realtime_token", "voice_summarize_reply", "tester_list_devices", "tester_run_tests", "tester_results",
    "tester_simulate", "tester_create_chat", "apply_update",
];

/// Every panel method this backend answers.
static KNOWN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| crate::api::methods().into_keys().collect());

/// `bridge_job_start(name, args)`: the method on its own task, `{ok, job_id, pending}` at
/// once; `bridge_job_poll` gives its answer, and `bridge_job_progress` tells the page when.
pub(super) async fn bridge_job_start(api: Arc<Api>, args: Fields) -> Out {
    let method = text(&args, "name").trim().to_string();
    if !JOB_METHODS.contains(&method.as_str()) {
        return Ok(json!({"ok": false, "error": format!("bridge job not allowed: {}", repr(&json!(method)))}));
    }
    if !KNOWN.contains(method.as_str()) {
        return Ok(json!({"ok": false, "error": format!("unknown method: {}", repr(&json!(method)))}));
    }
    let given = args.get("args").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!([]));
    let named = crate::api::router::named(&method, Some(&given));
    Ok(job_start_notifying(Arc::clone(&api), async move {
        let failed = |error: String| json!({"ok": false, "error": if error.is_empty() { "job failed".to_string() } else { error }});
        match named {
            Ok(fields) => crate::workflows::services::method(&api, &method, Value::Object(fields)).await.unwrap_or_else(failed),
            Err(error) => failed(error),
        }
    }))
}

pub(super) async fn bridge_job_poll(_api: Arc<Api>, args: Fields) -> Out {
    Ok(job_poll(&text(&args, "job_id")))
}

// --------------------------------------------------------------------------- skills, memory

/// `set_skill_pack_enabled`: the global deny-list (`set_pack_scoped(scope="global")`).
pub(super) async fn set_skill_pack_enabled(_api: Arc<Api>, args: Fields) -> Out {
    let result = tool("ducky_skills_set_pack", json!({"pack_id": text(&args, "pack_id"), "enabled": flag(&args, "enabled"), "scope": "global"})).await?;
    if result["ok"] == true {
        return Ok(result);
    }
    let error = result.get("error").filter(|e| crate::store::pyjson::truthy(e)).map(crate::store::pyjson::pystr).unwrap_or_else(|| "enable failed".into());
    let mut out = Map::from_iter([("ok".into(), json!(false)), ("error".into(), json!(error))]);
    out.extend(result.as_object().cloned().unwrap_or_default());
    Ok(Value::Object(out))
}

/// `import_skill_pack` (an old page's call): the page picks the file itself and imports it
/// with `import_skill_pack_bytes`.
pub(super) async fn import_skill_pack(_api: Arc<Api>, _args: Fields) -> Out {
    Ok(json!({"ok": false, "cancelled": true}))
}

/// `prompt_save_skill_pack_export(filename, data_base64)`: the window's save box for an
/// exported pack, then the file (always `.ducky-skill-pack` unless a `.zip` was asked for).
pub(super) async fn prompt_save_skill_pack_export(_api: Arc<Api>, args: Fields) -> Out {
    let (filename, data) = (text(&args, "filename"), text(&args, "data_base64"));
    // A filter's extension is only letters and digits: `*.ducky-skill-pack` is none.
    let asked = json!([pick::SAVE, "", false, filename, ["Skill packs (*.zip)", pick::ALL_FILES]]);
    let Some(dest) = pick::dialog(asked).await.unwrap_or_default().into_iter().next() else {
        return Ok(json!({"ok": false, "cancelled": true}));
    };
    tokio::task::spawn_blocking(move || save_pack(dest.into(), &filename, &data)).await.map_err(|e| e.to_string())
}

#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn save_pack(dest: std::path::PathBuf, filename: &str, data_base64: &str) -> Value {
    use base64::Engine;
    let ext = dest.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut out = dest;
    if ext != "zip" && ext != "ducky-skill-pack" || ext == "zip" && filename.ends_with(".ducky-skill-pack") {
        out.set_extension("ducky-skill-pack");
    }
    // Python's `b64decode` drops every character outside the alphabet before decoding.
    let kept: String = data_base64.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')).collect();
    let written = base64::engine::general_purpose::STANDARD.decode(kept).map_err(|e| e.to_string()).and_then(|bytes| {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&out, bytes).map_err(|e| e.to_string())
    });
    match written {
        Ok(()) => json!({"ok": true, "path": out.to_string_lossy(), "filename": out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()}),
        Err(e) => json!({"ok": false, "error": format!("Save failed: {e}")}),
    }
}

/// `memory_report`: this process's memory (`ducky_memory_report`).
/// ponytail: Python's gc / tracemalloc sections are its own heap's; this process has none.
pub(super) async fn memory_report(_api: Arc<Api>, _args: Fields) -> Out {
    tool("ducky_memory_report", json!({})).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job the page may start is one this backend answers (setup's starter install once
    /// failed with "unknown method: 'ensure_starter_llm_gateways'").
    #[test]
    fn every_job_method_is_known() {
        let missing: Vec<_> = JOB_METHODS.iter().filter(|name| !KNOWN.contains(**name)).collect();
        assert!(missing.is_empty(), "bridge jobs this backend doesn't answer: {missing:?}");
    }

    #[test]
    fn an_exported_pack_keeps_its_own_extension_unless_a_zip_was_asked_for() {
        let dir = std::env::temp_dir().join(format!("ducky-pack-{}", std::process::id()));
        for (picked, asked, written) in [
            ("mine.zip", "mine.ducky-skill-pack", "mine.ducky-skill-pack"),
            ("mine", "mine.ducky-skill-pack", "mine.ducky-skill-pack"),
            ("all.zip", "all.zip", "all.zip"),
        ] {
            let out = save_pack(dir.join(picked), asked, "aGk=");
            assert_eq!((&out["ok"], &out["filename"]), (&json!(true), &json!(written)), "{out}");
            assert_eq!(std::fs::read(dir.join(written)).unwrap(), b"hi");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
