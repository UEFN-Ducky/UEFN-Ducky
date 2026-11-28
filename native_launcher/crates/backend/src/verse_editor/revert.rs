//! What a changeset revert asks of Verse (`workspace/verse_cleanup.py`,
//! `journal._compile_verse_now`): rebuild after a revert touched `.verse` files, rebuild
//! before a redo re-creates a device whose class a restored file defines, and drop the
//! class and device UEFN built from a `.verse` file the revert deleted.
//!
//! Every part is best-effort: a revert never fails because UEFN is closed or the build
//! has errors.
//!
//! ponytail: the build here is the bare `compileProject` (save-first step included); the
//! agent tool's popup / still-building answers and its Problems scan are not run, as no
//! revert reads them.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::workflow;
use crate::api::Api;
use crate::bridge::listener::BridgeError;
use crate::bridge::save_first;
use crate::files::editor::Editor;
use crate::files::paths::island_root;

const NOT_CONNECTED: &str = "Verse Workflow Server not connected";

/// `_compile_verse_now`: build Verse and wait for it (a redo needs the class before it
/// re-spawns the device). Err when UEFN's workflow server can't be reached.
pub async fn compile_verse_now(api: &Arc<Api>) -> Result<Value, String> {
    if !workflow::connected() {
        workflow::connect(api).await;
    }
    if !workflow::connected() {
        return Err(NOT_CONNECTED.into());
    }
    let built = save_first::around("compileProject", workflow::request(api, "compileProject", json!({}), workflow::LIMIT)).await?;
    workflow::after_build().await;
    Ok(built)
}

/// `kick_verse_compile`: start a build after a revert that touched `.verse` (UEFN drops
/// the classes of deleted files) and return at once.
pub fn kick_verse_compile(api: &Arc<Api>) {
    let api = Arc::clone(api);
    tokio::spawn(async move {
        let _ = compile_verse_now(&api).await;
    });
}

/// `_verse_device_names`: the `class <name>_device` declarations at a line's start.
pub fn device_names(source: &str) -> Vec<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    source
        .lines()
        .filter_map(|line| line.strip_prefix("class"))
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(|rest| rest.trim_start().chars().take_while(|c| word(*c)).collect::<String>())
        .filter(|name| name.len() > "_device".len() && name.ends_with("_device"))
        .collect()
}

/// `revert_uefn_for_deleted_verse`: the `.verse` file at `rel_path` (under the writer's
/// `writer_root`) is gone; ask UEFN to delete the asset and the placed device of each
/// device class it held. Blocking (the editor's calls are).
pub fn revert_uefn_for_deleted_verse(editor: &dyn Editor, rel_path: &str, source: &str, writer_root: &Path) {
    let names = device_names(source);
    if names.is_empty() {
        return;
    }
    let island = island_root(writer_root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let rel = rel_path.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let rel = if rel.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("content/")) { &rel[8..] } else { rel };
    let folder = rel.rsplit_once('/').map(|(folder, _)| folder).unwrap_or_default();
    let drop = |kind: &str, id: String| {
        let _ = editor.program_tool("uefn", "ducky_revert_creation", json!({"kind": kind, "id": id, "guid": ""}));
    };
    for name in names {
        drop("asset", if folder.is_empty() { format!("/{island}/{name}") } else { format!("/{island}/{folder}/{name}") });
        drop("actor", name.clone());
        drop("actor", name.replace('_', ""));
    }
}

/// The steps a revert would send, recorded instead of sent.
#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl Editor for Recorder {
    fn open_island(&self) -> String {
        String::new()
    }

    fn verse_tool(&self, _tool: &str, _arguments: Value, _timeout_s: f64) -> Result<String, String> {
        Err("not under the tests".into())
    }

    fn listener(&self, command: &str, params: Value, _timeout_s: f64) -> Result<Value, BridgeError> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(json!({"command": command, "params": params}));
        Ok(json!({}))
    }
}

/// Parity probe (`POST /__rs/verse_revert/{what}`): `compile_now` against the test's
/// workflow server, `kick` (answers at once), and `deleted_verse` with its steps recorded.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    match what {
        "compile_now" => match compile_verse_now(api).await {
            Ok(built) => json!({"ok": true, "result": built}),
            Err(error) => json!({"ok": false, "error": error}),
        },
        "kick" => {
            kick_verse_compile(api);
            json!({"ok": true})
        }
        "deleted_verse" => {
            let (rel, source, root) = (text("rel_path"), text("source"), text("writer_root"));
            let steps = tokio::task::spawn_blocking(move || {
                let recorder = Recorder::default();
                revert_uefn_for_deleted_verse(&recorder, &rel, &source, Path::new(&root));
                recorder.0.into_inner().unwrap_or_else(|e| e.into_inner())
            })
            .await
            .unwrap_or_default();
            json!({"ok": true, "steps": steps})
        }
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_classes_are_found_as_pythons_regex_finds_them() {
        let source = "class snake_game_device:\nclass\tother_device<public>:\n  class nested_device:\nclass not_a_thing:\nclassy_device:\nclass _device:\n";
        assert_eq!(device_names(source), ["snake_game_device", "other_device"]);
    }

    #[test]
    fn a_deleted_device_file_drops_its_asset_and_actor() {
        let recorder = Recorder::default();
        revert_uefn_for_deleted_verse(&recorder, "Content\\Verse/SnakeGame/game.verse", "class snake_game_device:\n", Path::new("/islands/ExampleProject1"));
        let steps = recorder.0.into_inner().unwrap();
        let ids: Vec<(String, String)> = steps.iter().map(|s| (s["params"]["kind"].as_str().unwrap().into(), s["params"]["id"].as_str().unwrap().into())).collect();
        assert_eq!(ids[0], ("asset".into(), "/ExampleProject1/Verse/SnakeGame/snake_game_device".into()));
        assert_eq!(&ids[1..], [("actor".into(), "snake_game_device".into()), ("actor".into(), "snakegamedevice".into())]);
        let quiet = Recorder::default();
        revert_uefn_for_deleted_verse(&quiet, "Content/Verse/a.verse", "x := 1\n", Path::new("/islands/P"));
        assert!(quiet.0.into_inner().unwrap().is_empty());
    }
}
