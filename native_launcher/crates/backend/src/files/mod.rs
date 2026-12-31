//! Changes to the person's project files: the write pipeline ([`writer`]), write lanes
//! ([`lanes`]), the AI ignore rules ([`ignore`]), the path rules ([`paths`]), the line
//! diff ([`diff`]), the change journal with revert ([`journal`]) and the watcher that
//! journals the person's own edits ([`watch`]) and the Content pane's file changes
//! ([`project_ops`]). Only the pipeline changes a project file.

pub mod access;
pub mod diff;
pub mod editor;
pub mod editor_revert;
pub mod generated_media;
pub mod ignore;
pub mod journal;
pub mod lane_git;
pub mod lanes;
pub mod media;
pub mod panel;
pub mod paths;
pub mod project_ops;
pub mod reply_media;
pub mod serve;
pub mod session_files;
pub mod site_icon;
pub mod tick_gate;
pub mod tool_record;
pub mod tools;
pub mod verse_templates;
pub mod watch;
pub mod writer;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::Path as Segment;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method};

/// The panel methods this module answers: the Content pane's file changes ([`panel`]).
pub fn methods() -> HashMap<&'static str, Method> {
    panel::methods()
}

/// Its own routes: only the parity tests' probe, under their environment.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = move |Segment(what): Segment<String>, Json(body): Json<Value>| {
        let api = api.clone();
        async move { Json(probe(&api, &what, &body).await) }
    };
    Router::new().route("/__rs/files/{what}", post(probe))
}

fn text(body: &Value, name: &str) -> String {
    body[name].as_str().unwrap_or_default().to_string()
}

fn ctx_from(body: &Value) -> Option<writer::Ctx> {
    body["ctx"].as_object().map(|ctx| writer::Ctx {
        source: ctx.get("source").and_then(Value::as_str).unwrap_or(writer::SOURCE_AGENT).to_string(),
        conv_id: ctx.get("conv_id").and_then(Value::as_str).unwrap_or_default().to_string(),
        run_id: ctx.get("run_id").and_then(Value::as_str).unwrap_or_default().to_string(),
        lane: lanes::stored_lane(ctx.get("lane")),
        leader_conv_id: ctx.get("leader_conv_id").and_then(Value::as_str).unwrap_or_default().to_string(),
        coding_agent: "ducky".into(),
        ..writer::Ctx::default()
    })
}

fn change_from(body: &Value) -> writer::Change {
    let (content, from) = (text(body, "content"), text(body, "from"));
    let op = match body["op"].as_str().unwrap_or("write") {
        "create" => writer::Op::Create { content },
        "rename" => writer::Op::Rename { from },
        "move" => writer::Op::Move { from },
        "copy" => writer::Op::Copy { from },
        "import" => writer::Op::Import { from: PathBuf::from(from) },
        "import_over" => writer::Op::ImportOver { from: PathBuf::from(from) },
        _ => writer::Op::Write { content, expected_hash: body["expected_hash"].as_str().map(str::to_string) },
    };
    writer::Change { op, path: text(body, "path"), tool: text(body, "tool"), ctx: ctx_from(body), writer: Default::default() }
}

fn answer(done: Result<writer::WriteResult, writer::WriteError>) -> Value {
    match done {
        Ok(result) => json!({"ok": true, "result": result.to_payload()}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

/// The parity tests' probes. `apply`: one change through the pipeline on the root and
/// with the rules a test names: `{"root", "path", "op", "content", "from",
/// "expected_hash", "tool", "mode", "rules", "ctx": {"conv_id", "run_id", "lane",
/// "leader_conv_id", "source"}}`. `journal`: `{"root", "steps": [<apply bodies>],
/// "then": [{"what": revert_run|revert_entry|archive|contents|end_run|delete_entries|prune,
/// "run_id", "seq", "seqs", "status", "force", "step", "max_age_days", "keep_runs"}]}` journaled in ducky.db, answering every step, every `then` and the runs.
/// `diff`: `{"before", "after"}` answers `[added, removed]`. `ops`: `{"root", "folder",
/// "calls": [{"method", "args"}]}` answers each panel call (a `trash_token` of `$last`
/// is the one the latest delete answered). `tool`: `{"name", "args", "identity"}` runs one
/// of [`tools::tools`] and answers its result. `lane_git`: `{"roots", "lane", "since"}`
/// answers the lane's `dirty` files and `commits`.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    match what {
        "apply" => apply_probe(body).await,
        "ops" => ops_probe(body.clone()).await,
        "journal" => journal_probe(api, body).await.unwrap_or_else(|err| json!({"error": err})),
        "lane_git" => {
            let roots: Vec<String> = body["roots"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let env = lanes::Env::new(roots, "");
            let lane: Vec<String> = body["lane"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let since = body["since"].as_f64().unwrap_or(0.0);
            json!({"dirty": lane_git::lane_dirty_files(&env, &lane).await, "commits": lane_git::lane_commits(&env, &lane, since).await})
        }
        "tick_gate" => {
            let roots: Vec<String> = body["roots"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let lane: Option<Vec<String>> = body["lane"].as_array().map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect());
            // `host`: the plugin host's answer to stand in (`{"issues": [...]}` or `{"error": ...}`);
            // without it the real host is asked. `sent`: the files the gate asked about.
            let env = lanes::Env::new(roots, "");
            let sent = std::sync::Mutex::new(Vec::<String>::new());
            let tick = match body.get("host").filter(|h| h.is_object()) {
                Some(host) => {
                    let answer = match host["error"].as_str() {
                        Some(err) => Err(err.to_string()),
                        None => Ok(host["issues"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()),
                    };
                    tick_gate::check_with(&env, lane.as_deref(), |files| {
                        sent.lock().unwrap().extend(files.iter().map(|f| f.to_string_lossy().replace('\\', "/")));
                        async move { answer }
                    })
                    .await
                }
                None => tick_gate::check_tick(&env, lane.as_deref()).await,
            };
            let tick = match tick {
                tick_gate::Tick::Pass => Value::Null,
                tick_gate::Tick::Refuse(why) => json!(why),
            };
            json!({"tick": tick, "sent": sent.into_inner().unwrap()})
        }
        "tool" => match tools::tools().get(body["name"].as_str().unwrap_or_default()) {
            Some(run) => run(body["args"].clone(), body["identity"].clone()).await,
            None => json!({"ok": false, "error": "no such tool"}),
        },
        "diff" => json!(diff::line_delta_async(text(body, "before"), text(body, "after")).await),
        // `session_files`: `{messages}` answers each message's stats, the chat's and its files.
        "generated_media" => tokio::task::spawn_blocking({
            let body = body.clone();
            move || generated_probe(&body)
        })
        .await
        .unwrap_or_else(|err| json!({"error": err.to_string()})),
        "media" => tokio::task::spawn_blocking({
            let body = body.clone();
            move || media_probe(&body)
        })
        .await
        .unwrap_or_else(|err| json!({"error": err.to_string()})),
        "session_files" => {
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            let per: Vec<Value> = messages.iter().map(|m| json!(session_files::message_stats(m))).collect();
            json!({"per": per, "stats": session_files::session_stats(&messages), "files": session_files::session_files(&messages)})
        }
        // `tool_record`: `{name, args, text, run_id, program}` answers `{command, params, sidecar}` or null.
        "tool_record" => match tool_record::plan(&text(body, "name"), &body["args"], &text(body, "text"), &text(body, "run_id"), &text(body, "program")) {
            Some((command, params, sidecar)) => json!({"command": command, "params": params, "sidecar": sidecar}),
            None => Value::Null,
        },
        _ => json!({"ok": false, "error": format!("no probe {what}")}),
    }
}

/// `generated_media`: `{what, ...}`: `save` (`raw_b64`, `prompt`, `gateway`, `model`, `filename`,
/// `mime`, `conv_id`), `list`, `resolve` (`name`), `turn` (`conv_id`, `since`), `hydrate` (`raw`),
/// `note` (`tool`, `result`, `conv_id`), `kind` (`name`), `is_image_tool` (`name`).
fn generated_probe(body: &Value) -> Value {
    use base64::Engine;
    let t = |k: &str| text(body, k);
    match body["what"].as_str().unwrap_or_default() {
        "save" => {
            let raw = base64::engine::general_purpose::STANDARD.decode(t("raw_b64")).unwrap_or_default();
            let (prompt, gateway, model, filename, mime, conv_id) = (t("prompt"), t("gateway"), t("model"), t("filename"), t("mime"), t("conv_id"));
            generated_media::save(&raw, &generated_media::Meta { prompt: &prompt, gateway: &gateway, model: &model, filename: &filename, mime: &mime, conv_id: &conv_id, source: "" })
        }
        "list" => json!(generated_media::list()),
        "resolve" => match generated_media::resolve(&t("name")) {
            Ok(path) => json!({"path": path.to_string_lossy()}),
            Err(err) => json!({"error": err}),
        },
        "turn" => json!(generated_media::turn_attachments(&t("conv_id"), body["since"].as_f64().unwrap_or(0.0))),
        "hydrate" => generated_media::hydrate(&body["raw"]),
        "note" => json!(generated_media::note_tool_images(&t("tool"), &body["result"], &t("conv_id"))),
        "kind" => json!(generated_media::media_kind(&t("name"))),
        "is_image_tool" => json!(generated_media::is_image_tool(&t("name"))),
        other => json!({"error": format!("no step {other}")}),
    }
}

/// `media`: `{what, ...}`: `safe` (`name`), `persist` (`conv_id`, `ts`, `attachments`),
/// `hydrate` (`raw`, `conv_id`, `display`, `may_open`), `resolve_chat` (`conv_id`, `name`,
/// `may_open`), `save_file` (`conv_id`, `name`, `raw_b64`), `resolve_capture` (`name`),
/// `project_media` (`root`, `token`), `model_file` (`root`, `dir`, `name`). The policy is the
/// built-in rules; `project_media` / `model_file` resolve tree paths inside `root` only.
fn media_probe(body: &Value) -> Value {
    use base64::Engine;
    let t = |k: &str| text(body, k);
    let policy = ignore::IgnorePolicy::new(ignore::BUILTIN_RULES.iter().map(|r| r.to_string()).collect(), Vec::new(), false);
    let may_open = body["may_open"].as_bool().unwrap_or(true);
    let path_or = |done: Result<PathBuf, String>| match done {
        Ok(path) => json!({"path": path.to_string_lossy()}),
        Err(err) => json!({"error": err}),
    };
    let root = paths::real_path(&PathBuf::from(t("root")));
    let inside = move |p: &str| {
        let target = paths::real_path(&root.join(p.trim_matches('/')));
        if target.starts_with(&root) { Ok(target) } else { Err(format!("Path escapes project root: {p}")) }
    };
    match body["what"].as_str().unwrap_or_default() {
        "safe" => json!(media::safe_attachment_filename(&t("name"))),
        "persist" => {
            let atts = body["attachments"].as_array().cloned().unwrap_or_default();
            match media::persist_message_attachments(&t("conv_id"), body["ts"].as_f64().unwrap_or(0.0), &atts, &policy) {
                Ok((rows, failed)) => json!({"rows": rows, "failed": failed, "line": media::failed_attachments_line(&failed)}),
                Err(err) => json!({"error": err}),
            }
        }
        "hydrate" => media::hydrate_attachment(&body["raw"], &t("conv_id"), body["display"].as_bool().unwrap_or(false), may_open, &policy),
        "resolve_chat" => path_or(media::resolve_chat_attachment(&t("conv_id"), &t("name"), may_open)),
        "save_file" => media::save_chat_file(&t("conv_id"), &t("name"), &base64::engine::general_purpose::STANDARD.decode(t("raw_b64")).unwrap_or_default(), &policy),
        "resolve_capture" => path_or(media::resolve_tool_capture(&t("name"))),
        "project_media" => path_or(media::resolve_project_media(&t("token"), &inside)),
        "model_file" => path_or(media::resolve_model_file(&t("dir"), &t("name"), &inside)),
        other => json!({"error": format!("no step {other}")}),
    }
}

async fn journal_probe(api: &Arc<Api>, body: &Value) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(|err| err.to_string())?.clone();
    let root = paths::real_path(&PathBuf::from(text(body, "root")));
    let ledger = journal::Ledger::new(store, tokio::runtime::Handle::current());
    // The app's Verse builds go to the workflow server the test runs on 127.0.0.1.
    let writer = Arc::new(writer::Writer { journal: Some(ledger.clone()), app: Some(api.clone()), ..writer::Writer::for_root(&root) });
    let mut steps = Vec::new();
    for step in body["steps"].as_array().into_iter().flatten() {
        steps.push(answer(writer::apply(writer.clone(), change_from(step)).await));
    }
    let asks = body["then"].as_array().cloned().unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let actor = Map::new();
        let then: Vec<Value> = asks
            .iter()
            .map(|ask| {
                let (run_id, seq, force) = (ask["run_id"].as_str().unwrap_or_default(), ask["seq"].as_i64().unwrap_or(0), ask["force"].as_bool().unwrap_or(false));
                let done = match ask["what"].as_str().unwrap_or_default() {
                    "revert_run" => ledger.revert_run(&writer, &root, run_id, force, &actor, ask["program"].as_str().unwrap_or_default()),
                    "export" => ledger.export_run(&root, run_id),
                    "revert_entry" => ledger.revert_entry(&writer, &root, run_id, seq, force, &actor, ask["step"].as_bool().unwrap_or(false)),
                    "archive" => ledger.set_archived(&root, "", &[], run_id, true),
                    "contents" => ledger.entry_contents(&root, run_id, seq),
                    "end_run" => ledger.end_run(&root, run_id, ask["status"].as_str().unwrap_or(journal::STATUS_DONE)).map(|()| Value::Null),
                    "delete_entries" => ledger.delete_entries(&root, run_id, &ask["seqs"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect::<Vec<_>>()),
                    "prune" => ledger.prune(&root, ask["max_age_days"].as_i64().unwrap_or(30), ask["keep_runs"].as_u64().unwrap_or(300) as usize),
                    other => Err(format!("no step {other}")),
                };
                done.unwrap_or_else(|err| json!({"error": err}))
            })
            .collect();
        let runs = ledger.list_runs(&root, "", &[], 50, None, false)?;
        Ok(json!({"steps": steps, "then": then, "runs": runs}))
    })
    .await
    .map_err(|err| err.to_string())?
}

async fn ops_probe(body: Value) -> Value {
    let run = move || {
        let writer = writer::Writer::for_root(&PathBuf::from(text(&body, "root")));
        let ops = project_ops::Ops::new(&writer, body["folder"].as_bool().unwrap_or(false), None);
        let mut last = String::new();
        let answers: Vec<Value> = body["calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|call| {
                let mut args = call["args"].as_object().cloned().unwrap_or_default();
                if args.get("trash_token").and_then(Value::as_str) == Some("$last") {
                    args.insert("trash_token".into(), json!(last));
                }
                let done = ops.call(call["method"].as_str().unwrap_or_default(), &args).unwrap_or_else(|err| json!({"error": err}));
                if let Some(token) = done["trash_token"].as_str() {
                    last = token.to_string();
                }
                done
            })
            .collect();
        json!(answers)
    };
    tokio::task::spawn_blocking(run).await.unwrap_or_else(|err| json!({"error": err.to_string()}))
}

async fn apply_probe(body: &Value) -> Value {
    let root = PathBuf::from(text(body, "root"));
    let env = lanes::Env::new([root.to_string_lossy().into_owned()], &paths::sandboxes_root().to_string_lossy());
    let rules = ignore::BUILTIN_RULES.iter().map(|r| r.to_string()).chain(body["rules"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)).collect();
    let mode = body["mode"].as_str().unwrap_or(lanes::MODE_ENFORCE).to_string();
    let writer = writer::Writer {
        policies: vec![Arc::new(lanes::LanePolicy { mode, env })],
        ignore: ignore::IgnorePolicy::new(rules, vec![root.clone()], false),
        ..writer::Writer::for_root(&root)
    };
    answer(writer::apply(Arc::new(writer), change_from(body)).await)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// Calls that change files. Spelled in two halves so this list does not find itself.
    const WRITES: [&str; 9] = [
        concat!("fs::", "write("),
        concat!("fs::", "rename("),
        concat!("fs::", "remove_file("),
        concat!("fs::", "remove_dir_all("),
        concat!("fs::", "remove_dir("),
        concat!("fs::", "copy("),
        concat!("File::", "create("),
        concat!("OpenOptions::", "new()"),
        concat!(".write_", "all("),
    ];

    /// The one sanctioned writer, and the template, generated-media and chat-attachment
    /// stores, which write only their own files in app data, never a project file.
    // paths.rs writes only Ducky's own list of files the person opened (in App Data), never a
    // project file.
    const SANCTIONED: [&str; 5] =
        ["files/writer.rs", "files/verse_templates.rs", "files/generated_media.rs", "files/media.rs", "files/paths.rs"];

    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// The code outside `#[cfg(test)]` that changes a file.
    fn hits(text: &str) -> Vec<(usize, &'static str)> {
        let live = text.split(concat!("#[cfg(", "test)]")).next().unwrap_or_default();
        live.lines().enumerate().flat_map(|(n, line)| WRITES.iter().filter(move |w| line.contains(**w)).map(move |w| (n + 1, *w))).collect()
    }

    /// Port of `workspace/test_no_direct_writes.py`: the code that touches project files
    /// never changes one except through the pipeline.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn project_files_are_written_only_by_the_pipeline() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        for dir in ["files", "api/project_files"] {
            sources(&src.join(dir), &mut files);
        }
        files.push(src.join("api/project_files.rs"));
        let mut found = Vec::new();
        for file in files.iter().filter(|f| f.exists()) {
            let rel = file.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
            if SANCTIONED.contains(&rel.as_str()) {
                continue;
            }
            for (line, call) in hits(&std::fs::read_to_string(file).unwrap()) {
                found.push(format!("{rel}:{line} {call}"));
            }
        }
        assert!(found.is_empty(), "file changes outside files/writer.rs; route them through writer::apply:\n{}", found.join("\n"));
    }

    #[test]
    fn the_scan_finds_raw_writes_and_skips_tests() {
        let raw = format!("fn f() {{ std::{}\"a\", \"b\"); }}", concat!("fs::", "write("));
        assert_eq!(hits(&raw).len(), 1);
        assert!(hits("fn f() { let _ = std::fs::read(\"a\"); }").is_empty());
        let in_test = format!("fn f() {{}}\n{}\nmod tests {{ fn g() {{ std::{}\"a\", \"b\"); }} }}", concat!("#[cfg(", "test)]"), concat!("fs::", "write("));
        assert!(hits(&in_test).is_empty());
    }
}
