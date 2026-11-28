//! `verse_template_verify` (`backend/tools/verse/template_verify.py`): build every installed
//! plugin's Verse templates in the open project. Each `verse.templates` pack or file is
//! staged under `Content/Verse/<folder>/` through the write pipeline, the real Verse build
//! runs (`workspace_compile_verse`), its errors are mapped back per template file, and only
//! what was copied is removed. Nothing already in the project is overwritten.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::files::paths::{pyrepr, real_path};
use crate::files::writer::Op;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::edit::Writing;
use crate::tools::core::{answer, arg_bool, arg_str, tool_json};

pub const SINGLES_FOLDER: &str = "DuckyVerifySingles";
const TOOL: &str = "verse_template_verify";

static ERR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<path>.+?\.verse)\((?P<line>\d+),\d+, \d+,\d+\) : Script (?P<kind>error|warning) (?P<code>\d+): (?P<msg>.*)$").expect("error pattern")
});

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// `_files_for`: (path under the pack folder, content) of one template row.
pub fn files_for(row: &Map<String, Value>) -> Vec<(String, String)> {
    if let Some(files) = row.get("files").and_then(Value::as_array).filter(|f| !f.is_empty()) {
        let text = |f: &Map<String, Value>, k: &str| f.get(k).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        return files.iter().filter_map(Value::as_object).filter(|f| f.get("path").is_some_and(truthy)).map(|f| (text(f, "path"), text(f, "content"))).collect();
    }
    let file = row.get("file").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| format!("{}.verse", row.get("id").map(pystr).unwrap_or_else(|| "None".into())));
    let name = file.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string();
    vec![(name, row.get("content").filter(|v| truthy(v)).map(pystr).unwrap_or_default())]
}

/// `parse_compile_message`: compiler lines on the staged files (keyed `template:folder/rel`),
/// and the other error lines.
pub fn parse_compile_message(message: &str, written: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut per_file = Map::new();
    let mut other = Vec::new();
    for line in crate::files::diff::splitlines(message) {
        let Some(m) = ERR.captures(line.trim()) else { continue };
        let key = m["path"].replace('\\', "/").to_lowercase();
        let entry = json!({"line": m["line"].parse::<i64>().unwrap_or_default(), "kind": &m["kind"], "code": &m["code"], "message": cut(&m["msg"], 300)});
        match written.get(&key).map(pystr) {
            Some(label) => per_file.entry(label).or_insert_with(|| json!([])).as_array_mut().expect("a list").push(entry),
            None => other.push(cut(line.trim(), 300)),
        }
    }
    (per_file, other)
}

/// What `_stage` wrote.
#[derive(Default)]
pub struct Staged {
    /// Full lower-case path of each staged file to `template_id:folder/rel`.
    pub written: Map<String, Value>,
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    pub skipped: Vec<String>,
}

/// `_stage`: the template files written under `verse_root`, none over an existing file.
async fn stage(writing: &Writing, verse_root: &Path, rows: &[Map<String, Value>]) -> Result<Staged, String> {
    let project_root = verse_root.parent().and_then(Path::parent).unwrap_or(verse_root);
    let mut out = Staged::default();
    for row in rows {
        let tid = row.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        let raw = row.get("folder").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        let trimmed = raw.trim().replace('\\', "/");
        let folder = Some(trimmed.trim_matches('/').to_string()).filter(|f| !f.is_empty()).unwrap_or_else(|| SINGLES_FOLDER.into());
        if folder.split('/').any(|p| p == "..") {
            out.skipped.push(format!("{tid}: unsafe folder {}", pyrepr(&folder)));
            continue;
        }
        let pack = verse_root.join(&folder);
        for (rel, body) in files_for(row) {
            let rel = rel.replace('\\', "/").trim_matches('/').to_string();
            if rel.is_empty() || rel.split('/').any(|p| p == "..") {
                out.skipped.push(format!("{tid}: unsafe path {}", pyrepr(&rel)));
                continue;
            }
            let target = pack.join(&rel);
            if exists(&target) {
                out.skipped.push(format!("{tid}: {folder}/{rel} already exists in the project — left untouched"));
                continue;
            }
            // The folders made here, so cleanup removes only these.
            let mut chain = Vec::new();
            let mut parent = target.parent().map(Path::to_path_buf);
            while let Some(dir) = parent.filter(|d| !exists(d) && d != verse_root) {
                parent = dir.parent().map(Path::to_path_buf);
                chain.push(dir);
            }
            out.dirs.extend(chain.into_iter().rev());
            let project_rel = target.strip_prefix(project_root).unwrap_or(&target).to_string_lossy().replace('\\', "/");
            writing.write(&project_rel, Op::Create { content: body }, TOOL).await?;
            out.written.insert(real_path(&target).to_string_lossy().to_lowercase().replace('\\', "/"), json!(format!("{tid}:{folder}/{rel}")));
            out.files.push(target);
        }
    }
    Ok(out)
}

#[allow(clippy::disallowed_methods)] // a stat, as Python's Path.exists
fn exists(path: &Path) -> bool {
    path.exists()
}

#[allow(clippy::disallowed_methods)]
fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

/// `_cleanup`: only what [`stage`] made, files through the pipeline (the journal sees them).
#[allow(clippy::disallowed_methods)]
async fn cleanup(writing: &Writing, verse_root: &Path, staged: &Staged) {
    let project_root = verse_root.parent().and_then(Path::parent).unwrap_or(verse_root);
    for file in &staged.files {
        let rel = file.strip_prefix(project_root).unwrap_or(file).to_string_lossy().replace('\\', "/");
        let _ = writing.write(&rel, Op::Delete { to_trash: None, trash_token: String::new() }, TOOL).await;
    }
    let mut dirs: Vec<&PathBuf> = staged.dirs.iter().collect::<BTreeSet<_>>().into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
    for dir in dirs {
        if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none()) {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// The installed plugins' `verse_templates` rows (every host, once loaded), the ids asked
/// for only.
async fn templates(ids: &BTreeSet<String>) -> Vec<Map<String, Value>> {
    let ask = || async {
        let pool = crate::plugins::pool()?;
        let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
        Some(pool.broadcast("panel_method", asked, std::time::Duration::from_secs(10)).await)
    };
    let contrib = crate::plugins::panel_methods::loaded_contributions(ask, std::time::Duration::from_millis(250)).await;
    let rows = contrib.get("verse_templates").and_then(Value::as_array).cloned().unwrap_or_default();
    rows.into_iter()
        .filter_map(|r| r.as_object().cloned())
        .filter(|r| ids.is_empty() || ids.contains(&r.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default()))
        .collect()
}

/// `workspace_compile_verse`'s `compile` object, as the build tool answers it.
async fn compile(who: &Value) -> Result<Value, String> {
    let called = crate::tools::run("workspace_compile_verse", &json!({}), who).ok_or("workspace_compile_verse is not a Rust tool")?;
    let out = called.await;
    let body = out["content"][0]["text"].as_str().unwrap_or_default().to_string();
    if out["isError"] == true {
        return Err(body);
    }
    let payload: Value = serde_json::from_str(&body).map_err(|err| err.to_string())?;
    Ok(payload.get("compile").filter(|c| c.is_object()).cloned().unwrap_or(json!({})))
}

fn int(value: &Value) -> i64 {
    value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)).or_else(|| value.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

/// The build's answer on the staged files, merged into `result` in Python's key order.
pub fn report(result: &mut Map<String, Value>, compiled: &Value, written: &Map<String, Value>) {
    let (per_file, other) = parse_compile_message(&compiled.get("message").filter(|v| truthy(v)).map(pystr).unwrap_or_default(), written);
    let errors = int(&compiled["numErrors"]);
    let failing: BTreeSet<String> = per_file
        .iter()
        .filter(|(_, rows)| rows.as_array().is_some_and(|r| r.iter().any(|e| e["kind"] == "error")))
        .map(|(label, _)| label.split_once(':').map_or(label.as_str(), |(t, _)| t).to_string())
        .collect();
    result.insert("ok".into(), json!(errors == 0));
    result.insert("numErrors".into(), json!(errors));
    result.insert("numWarnings".into(), json!(int(&compiled["numWarnings"])));
    result.insert("failing_templates".into(), json!(failing));
    result.insert("per_file".into(), Value::Object(per_file));
    result.insert("errors_outside_templates".into(), json!(other));
    if !failing.is_empty() {
        result.insert("next".into(), json!("Fix the listed template files in the plugin source (skill_read_subskill('verse','compile_errors') explains each code), rebuild the plugin, re-run verse_template_verify."));
    }
}

pub async fn verse_template_verify(args: Value, who: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let ids: BTreeSet<String> = arg_str(&args, "template_ids").split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        let rows = templates(&ids).await;
        if rows.is_empty() {
            return Ok(tool_json(&json!({"ok": false, "error": "no verse templates found for the given ids"}), pretty));
        }
        let writing = Writing::of(&who).await?;
        // ponytail: the caller's write root, which Python checks its project against.
        let root = writing.writer.root.clone();
        let verse_root = root.join("Content").join("Verse");
        if !is_dir(&verse_root) {
            return Err(format!("No Content/Verse folder under {} — open a UEFN project first.", root.display()));
        }
        let staged = stage(&writing, &verse_root, &rows).await?;
        if staged.written.is_empty() {
            return Ok(tool_json(&json!({"ok": false, "error": "nothing staged", "skipped": staged.skipped}), pretty));
        }
        let names: BTreeSet<String> = rows.iter().map(|r| r.get("id").map(pystr).unwrap_or_default()).collect();
        let mut result = Map::new();
        result.insert("staged".into(), json!(staged.written.len()));
        result.insert("skipped".into(), json!(staged.skipped));
        result.insert("templates".into(), json!(names));
        match compile(&who).await {
            Ok(compiled) => report(&mut result, &compiled, &staged.written),
            Err(err) => {
                result.insert("ok".into(), json!(false));
                result.insert("error".into(), json!(format!("compile failed to run: {err}")));
            }
        }
        if args.get("cleanup").is_none_or(truthy) {
            cleanup(&writing, &verse_root, &staged).await;
            result.insert("cleaned_up".into(), json!(staged.files.len()));
        } else {
            let left: BTreeSet<String> = staged.written.values().map(pystr).collect();
            result.insert("left_in_project".into(), json!(left));
        }
        Ok(tool_json(&Value::Object(result), pretty))
    };
    answer(TOOL, out.await)
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Map, Value};

    fn row(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_row_names_its_files_or_one_file() {
        assert_eq!(super::files_for(&row(json!({"files": [{"path": "a.verse", "content": "x"}, {"content": "no path"}]}))), [("a.verse".to_string(), "x".to_string())]);
        assert_eq!(super::files_for(&row(json!({"id": "t", "file": "packs\\one.verse", "content": "y"}))), [("one.verse".to_string(), "y".to_string())]);
        assert_eq!(super::files_for(&row(json!({"id": "t"}))), [("t.verse".to_string(), String::new())]);
    }

    #[test]
    fn compiler_lines_land_on_their_template() {
        let written = row(json!({"c:/p/content/verse/pack/a.verse": "t1:pack/a.verse"}));
        let message = "C:\\P\\Content\\Verse\\Pack\\a.verse(3,1, 3,9) : Script error 3506: Unknown identifier `x`.\n  C:/P/Content/Verse/other.verse(1,1, 1,2) : Script warning 1: w\nnoise";
        let (per_file, other) = super::parse_compile_message(message, &written);
        assert_eq!(Value::Object(per_file.clone()), json!({"t1:pack/a.verse": [{"line": 3, "kind": "error", "code": "3506", "message": "Unknown identifier `x`."}]}));
        assert_eq!(other, ["C:/P/Content/Verse/other.verse(1,1, 1,2) : Script warning 1: w"]);
        let mut result = Map::new();
        super::report(&mut result, &json!({"message": message, "numErrors": 1, "numWarnings": 1}), &written);
        assert_eq!(result["failing_templates"], json!(["t1"]));
        assert_eq!(result.keys().map(String::as_str).collect::<Vec<_>>(), ["ok", "numErrors", "numWarnings", "failing_templates", "per_file", "errors_outside_templates", "next"]);
    }
}
