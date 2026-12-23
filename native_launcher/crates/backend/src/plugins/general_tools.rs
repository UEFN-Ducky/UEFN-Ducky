//! The agents' General storage tools (`ducky_storage_*`), `ducky_find` and
//! `ducky_generate_image`. General storage, the find index and the picture makers live in
//! the plugin host, so each tool asks its panel method ([`super::panel_methods`]); a file
//! `ducky_storage_get` saves into a project goes through the project writer here, as every
//! agent write does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Map, Value};

use super::panel_methods::{forward, Route};
use crate::api::Api;
use crate::bridge::island_host;
use crate::files::writer::{apply, Change, Op};
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::edit::Writing;
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

type Fields = Map<String, Value>;
type Out = Result<Value, String>;

const NOT_HERE_YET: &str = "That file hasn't reached this PC yet. Try again after a sync.";

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

/// The storage tools answer a failure as `{ok: false, error}`, never as a tool error.
fn caught(out: Out) -> Out {
    Ok(out.unwrap_or_else(|message| json!({"ok": false, "error": message})))
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        tool!("ducky_find", find),
        tool!("ducky_storage_list", storage_list),
        tool!("ducky_storage_get", storage_get),
        tool!("ducky_storage_put", storage_put),
        tool!("ducky_storage_delete", storage_delete),
        ("ducky_generate_image", (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                match generate_image(&args, &who).await {
                    Ok(made) => with_picture(made, &args).await,
                    Err(message) => error("ducky_generate_image", message),
                }
            })
        }) as Run),
    ])
}

/// Everything the person can open that matches: the find index checks each plugin's own
/// rule, so nothing they can't open comes back.
async fn find(args: &Value, _who: &Value) -> Out {
    let asked = arg_int(args, "limit")?;
    let limit = if asked == 0 { 10 } else { asked };
    let asked = fields([("query", json!(arg_str(args, "query"))), ("plugin", json!(arg_str(args, "plugin"))), ("limit", json!(limit))]);
    forward(app()?, "ducky_find_items", Route::Shared, asked).await
}

async fn storage_list(args: &Value, _who: &Value) -> Out {
    let asked = fields([("folder", json!(arg_str(args, "folder"))), ("query", json!(arg_str(args, "query")))]);
    caught(async { forward(app()?, "general_storage_list", Route::Shared, asked).await }.await)
}

async fn storage_put(args: &Value, _who: &Value) -> Out {
    let asked = fields(["name", "folder", "text", "json_value", "source_path", "b64"].map(|name| (name, json!(arg_str(args, name)))));
    caught(async { forward(app()?, "general_storage_put", Route::Shared, asked).await }.await)
}

async fn storage_delete(args: &Value, _who: &Value) -> Out {
    let asked = fields([("id", json!(arg_str(args, "id")))]);
    caught(async { forward(app()?, "general_storage_delete", Route::Shared, asked).await }.await)
}

/// One item; with `save_to`, a file's bytes are written there (a folder, or a path ending in
/// a slash, gets the item's own name).
async fn storage_get(args: &Value, who: &Value) -> Out {
    caught(read_or_save(args, who).await)
}

async fn read_or_save(args: &Value, who: &Value) -> Out {
    let save_to = arg_str(args, "save_to");
    let asked = fields([
        ("id", json!(arg_str(args, "id"))), ("name", json!(arg_str(args, "name"))),
        ("folder", json!(arg_str(args, "folder"))), ("with_data", json!(!save_to.is_empty())),
    ]);
    let mut found = forward(app()?, "general_storage_get", Route::Shared, asked).await?;
    let data = found.get_mut("item").and_then(Value::as_object_mut).and_then(|item| item.remove("data_b64"));
    if !truthy(&found["ok"]) || save_to.is_empty() || found["item"]["kind"] != "file" {
        return Ok(found);
    }
    let Some(data) = data.filter(Value::is_string) else { return Err(NOT_HERE_YET.into()) };
    let bytes = base64::engine::general_purpose::STANDARD.decode(pystr(&data)).map_err(|e| e.to_string())?;
    let name = pystr(&found["item"]["name"]);
    let dest = tokio::task::spawn_blocking(move || destination(&save_to, &name)).await.map_err(|e| e.to_string())?;
    save(who, &dest, bytes).await?;
    found["item"]["saved"] = json!(dest.to_string_lossy());
    Ok(found)
}

/// `Path(save_to).expanduser()`, then the item's name inside it when it is a folder.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn destination(save_to: &str, name: &str) -> PathBuf {
    let home = || std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
    let dest = match save_to.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => match home() {
            Some(home) => home.join(rest.trim_start_matches(['/', '\\'])),
            None => PathBuf::from(save_to),
        },
        _ => PathBuf::from(save_to),
    };
    if dest.is_dir() || save_to.ends_with(['/', '\\']) { dest.join(name) } else { dest }
}

/// The bytes land in OS temp, then the writer imports them: policy, lanes, locks and the
/// journal as for any agent write. A file already there is replaced, as Python's was.
async fn save(who: &Value, dest: &Path, bytes: Vec<u8>) -> Result<(), String> {
    let writing = Writing::of(who).await?;
    let file_name = dest.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| "file".into());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let stage = std::env::temp_dir().join(format!("ducky-storage-{}-{nanos}", std::process::id()));
    let staged = stage.join(file_name);
    let (dir, file) = (stage.clone(), staged.clone());
    let written = tokio::task::spawn_blocking(move || stage_bytes(&dir, &file, &bytes)).await;
    let done = match written {
        Ok(Ok(())) => {
            let change = Change { op: Op::ImportOver { from: staged }, path: dest.to_string_lossy().into_owned(), tool: "ducky_storage_get".into(), ctx: writing.ctx.clone(), writer: Map::new() };
            apply(writing.writer.clone(), change).await.map(|_| ()).map_err(|e| e.to_string())
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let _ = tokio::task::spawn_blocking(move || unstage(&stage)).await;
    done
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn stage_bytes(dir: &Path, file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(file, bytes)
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn unstage(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// The picture maker's answer `{path, media_url, backend, maker, cost}`, or `{made: false,
/// ask_person}` when the person picks the maker first (a question, not an error); a refusal
/// or a failed maker is the error the agent reads.
async fn generate_image(args: &Value, who: &Value) -> Out {
    let prompt = arg_str(args, "prompt").trim().to_string();
    if prompt.is_empty() {
        return Err("Say what the picture shows (prompt).".into());
    }
    let asked = fields([
        ("prompt", json!(prompt)), ("confirm_spend", json!(arg_bool(args, "confirm_spend"))),
        ("backend", json!(arg_str(args, "backend"))), ("size", json!(arg_str(args, "size"))),
        ("conv_id", json!(arg_str(who, "conv_id").trim())),
    ]);
    let mut made = forward(app()?, "generate_image", Route::Shared, asked).await?;
    if !truthy(&made["ok"]) {
        let why = made.get("error").filter(|e| truthy(e)).map(pystr);
        return Err(why.unwrap_or_else(|| "No picture came back.".into()));
    }
    if let Some(made) = made.as_object_mut() {
        made.remove("ok");
    }
    Ok(made)
}

/// The JSON, plus the picture as the model sees it (`model_picture`).
async fn with_picture(made: Value, args: &Value) -> Value {
    let body = shown(tool_json(&made, arg_bool(args, "pretty")));
    if !truthy(&made["path"]) {
        return body; // made: false, nothing to show
    }
    let path = PathBuf::from(pystr(&made["path"]));
    let picture = tokio::task::spawn_blocking(move || crate::sandbox::capture::model_picture(&path)).await.ok().flatten();
    match picture {
        Some(picture) => json!({"content": [body["content"][0], picture], "isError": false}),
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_or_a_trailing_slash_gets_the_items_name() {
        let dir = std::env::temp_dir().join(format!("ducky-storage-dest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_text = dir.to_string_lossy().into_owned();
        assert_eq!(destination(&dir_text, "a.png"), dir.join("a.png"));
        assert_eq!(destination(&format!("{dir_text}/new/"), "a.png"), dir.join("new").join("a.png"));
        assert_eq!(destination(&format!("{dir_text}/b.png"), "a.png"), dir.join("b.png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
