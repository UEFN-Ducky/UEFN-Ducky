//! Changes to the person's project files: the write pipeline ([`writer`]), write lanes
//! ([`lanes`]), the AI ignore rules ([`ignore`]), the path rules ([`paths`]) and the line
//! diff ([`diff`]). Only [`writer::apply`] changes a project file.

pub mod diff;
pub mod ignore;
pub mod lanes;
pub mod paths;
pub mod writer;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::Path as Segment;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

/// The panel methods this module answers (none yet: the callers move in R3.1b-d).
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Its own routes: only the parity tests' probe, under their environment.
pub fn routes(_api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = |Segment(what): Segment<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body).await) };
    Router::new().route("/__rs/files/{what}", post(probe))
}

fn text(body: &Value, name: &str) -> String {
    body[name].as_str().unwrap_or_default().to_string()
}

/// One change through the pipeline on the root and with the rules a test names:
/// `{"root", "path", "op", "content", "from", "expected_hash", "tool", "mode", "rules",
/// "ctx": {"conv_id", "lane", "leader_conv_id", "source"}}`.
pub async fn probe(what: &str, body: &Value) -> Value {
    if what != "apply" {
        return json!({"ok": false, "error": format!("no probe {what}")});
    }
    let root = PathBuf::from(text(body, "root"));
    let env = lanes::Env::new([root.to_string_lossy().into_owned()], &paths::sandboxes_root().to_string_lossy());
    let rules = ignore::BUILTIN_RULES.iter().map(|r| r.to_string()).chain(body["rules"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)).collect();
    let mode = body["mode"].as_str().unwrap_or(lanes::MODE_ENFORCE).to_string();
    let writer = writer::Writer {
        policies: vec![Arc::new(lanes::LanePolicy { mode, env })],
        ignore: ignore::IgnorePolicy::new(rules, vec![root.clone()], false),
        ..writer::Writer::for_root(&root)
    };
    let ctx = body["ctx"].as_object().map(|ctx| writer::Ctx {
        source: ctx.get("source").and_then(Value::as_str).unwrap_or(writer::SOURCE_AGENT).to_string(),
        conv_id: ctx.get("conv_id").and_then(Value::as_str).unwrap_or_default().to_string(),
        lane: lanes::stored_lane(ctx.get("lane")),
        leader_conv_id: ctx.get("leader_conv_id").and_then(Value::as_str).unwrap_or_default().to_string(),
        coding_agent: "ducky".into(),
        ..writer::Ctx::default()
    });
    let (content, from) = (text(body, "content"), text(body, "from"));
    let op = match body["op"].as_str().unwrap_or("write") {
        "create" => writer::Op::Create { content },
        "rename" => writer::Op::Rename { from },
        "move" => writer::Op::Move { from },
        "copy" => writer::Op::Copy { from },
        _ => writer::Op::Write { content, expected_hash: body["expected_hash"].as_str().map(str::to_string) },
    };
    let change = writer::Change { op, path: text(body, "path"), tool: text(body, "tool"), ctx, writer: Default::default() };
    match writer::apply(Arc::new(writer), change).await {
        Ok(result) => json!({"ok": true, "result": result.to_payload()}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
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

    /// The one sanctioned writer.
    const SANCTIONED: &str = "files/writer.rs";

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
            if rel == SANCTIONED {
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
