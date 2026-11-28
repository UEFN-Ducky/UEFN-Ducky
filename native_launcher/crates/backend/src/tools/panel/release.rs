//! A plugin repo's `release.py` / `release.sh` waits while another release workflow holds
//! that plugin (`release_refusal` in `ducky_panel_terminal.py`, `release_busy` in
//! `panel_ai_plugins.py`): [`ducky_terminal_run`] wraps the terminals seat's run with it.
//!
//! ponytail: a release workflow's own step (`_REGISTRY_RUNS`) is Python runner state that an
//! MCP call never carries, so it never passes here. A record whose run has ended reads as
//! free; Python's next `release_busy` (a release start, `release_check`) writes its notes and
//! frees it, as it does today when nobody runs release.py.
#![allow(clippy::disallowed_methods)] // the file reads run inside spawn_blocking

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::plugins::store::normalize_plugin_id;
use crate::store::pyjson::{pystr, truthy};
use crate::terminals::manager::MANAGER;
use crate::terminals::tools::hides_output;
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::Run;
use crate::workflows::runner::live_runs;

static RELEASE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)([^\s"'&|;]*?)[\\/]?\brelease\.(?:py|sh)\b"#).expect("release script"));
static TERMINAL_RUN: LazyLock<Run> = LazyLock::new(|| crate::terminals::tools::tools()["ducky_terminal_run"]);

/// The id in the `plugin.json` at `folder` or up to two folders above it ('' when none).
fn plugin_id_near(folder: &str) -> String {
    if folder.is_empty() {
        return String::new();
    }
    for candidate in Path::new(folder).ancestors().take(3) {
        let Some(Value::Object(manifest)) = std::fs::read(candidate.join("plugin.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()) else {
            continue;
        };
        return manifest.get("id").filter(|id| truthy(id)).map(pystr).unwrap_or_default().trim().to_string();
    }
    String::new()
}

/// Why `command` must not run now ('' when it may): another release run holds its plugin.
pub fn release_refusal(command: &str, cwd: &str, data_dir: &Path) -> String {
    let Some(found) = RELEASE_SCRIPT.captures(command) else { return String::new() };
    let mut script_dir = found[1].trim_matches(['"', '\'']).to_string();
    if !script_dir.is_empty() && !cwd.is_empty() && !Path::new(&script_dir).is_absolute() {
        script_dir = Path::new(cwd).join(&script_dir).display().to_string();
    }
    let mut plugin = plugin_id_near(&script_dir);
    if plugin.is_empty() {
        plugin = plugin_id_near(cwd);
    }
    let Ok(pid) = normalize_plugin_id(&plugin) else { return String::new() };
    let record = data_dir.join("ai_plugins").join(".releases").join(format!("{pid}.json"));
    let Some(Value::Object(rec)) = std::fs::read(record).ok().and_then(|b| serde_json::from_slice(&b).ok()) else {
        return String::new();
    };
    let workflow = rec.get("workflow_id").filter(|w| truthy(w)).map(pystr).unwrap_or_default();
    let running = live_runs::runs(data_dir, &workflow).iter().find(|d| d.get("run") == rec.get("run_id")).is_some_and(|d| d["state"] == "started");
    if !running {
        return String::new();
    }
    let run = rec.get("run_id").map(pystr).unwrap_or_else(|| "None".into());
    format!("Not run: {plugin}: release workflow {run} is running. Wait for it to finish (or stop it), then run the release again.")
}

/// `ducky_terminal_run`, refused while another release workflow holds a release script's plugin.
pub async fn ducky_terminal_run(args: Value, who: Value) -> Value {
    let command = arg_str(&args, "command");
    if RELEASE_SCRIPT.is_match(&command) && hides_output(&command).is_empty() {
        let session = arg_str(&args, "session_id").trim().to_string();
        let cwd = MANAGER.get(&session).map(|s| s.cwd.clone()).unwrap_or_default();
        let busy = tokio::task::spawn_blocking(move || release_refusal(&command, &cwd, &crate::app_data_dir())).await.unwrap_or_default();
        if !busy.is_empty() {
            return text(tool_json(&json!({"ok": false, "error": busy, "session_id": session}), arg_bool(&args, "pretty")));
        }
    }
    (*TERMINAL_RUN)(args, who).await
}

#[cfg(test)]
mod tests {
    use super::release_refusal;
    use serde_json::json;

    fn hold(data: &std::path::Path, state: &str) {
        let releases = data.join("ai_plugins").join(".releases");
        std::fs::create_dir_all(&releases).unwrap();
        std::fs::write(releases.join("island-media-kit.json"), json!({"plugin": "island-media-kit", "workflow_id": "wf", "run_id": "7f3a"}).to_string()).unwrap();
        crate::workflows::runner::live_runs::start(data, "wf", "7f3a");
        if state != "started" {
            let mut ended = json!({"type": "workflow_run", "id": "wf", "run": "7f3a", "state": state});
            crate::workflows::runner::live_runs::record(data, &mut ended);
        }
    }

    #[test]
    fn a_release_script_waits_for_the_release_run_holding_its_plugin() {
        let root = std::env::temp_dir().join(format!("ducky-release-{}", crate::api::uuid4()));
        let (data, repo) = (root.join("data"), root.join("island-media-kit"));
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::write(repo.join("plugin.json"), r#"{"id": "island-media-kit"}"#).unwrap();
        let scripts = repo.join("scripts").display().to_string();
        assert_eq!(release_refusal("python release.py", &scripts, &data), ""); // nothing holds it
        hold(&data, "started");
        let msg = release_refusal("python release.py", &scripts, &data);
        assert!(msg.contains("island-media-kit: release workflow 7f3a is running"), "{msg}");
        let absolute = format!(r#"py -3 "{}/scripts/release.py" --publish"#, repo.display().to_string().replace('\\', "/"));
        assert_eq!(release_refusal(&absolute, "", &data), msg);
        let repo_dir = repo.display().to_string();
        assert_eq!(release_refusal("bash ./scripts/release.sh --docker", &repo_dir, &data), msg);
        assert_eq!(release_refusal("py -3 -m pytest -q", &repo_dir, &data), ""); // not a release
        assert_eq!(release_refusal("python prerelease.py", &repo_dir, &data), "");
        assert_eq!(release_refusal("python release.py", &root.display().to_string(), &data), ""); // not a plugin repo
        hold(&data, "done");
        assert_eq!(release_refusal("python release.py", &scripts, &data), ""); // the run ended
        let _ = std::fs::remove_dir_all(&root);
    }
}
