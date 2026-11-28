//! `workspace_list_dir` (`tools/core/system.py`) and `workspace_file_outline`
//! (`tools/core/workspace_code.py`).

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{answer, arg_bool, arg_str, tool_json, Access};

/// Never listed: heavy, binary or derived UEFN folders.
const SKIP_NAMES: [&str; 8] = ["Saved", "Intermediate", "DerivedDataCache", "Binaries", ".git", "__pycache__", ".vs", ".idea"];
const SKIP_SUFFIXES: [&str; 5] = [".uasset", ".umap", ".dll", ".pdb", ".exe"];
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

fn entry_allowed(name: &str) -> bool {
    let lower = name.to_lowercase();
    !SKIP_NAMES.contains(&name) && !SKIP_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn list_dir(access: &Access, args: &Value) -> Result<String, String> {
    let mut rel = arg_str(args, "relative_path").trim().to_string();
    let path = arg_str(args, "path");
    if (rel.is_empty() || rel == ".") && !path.trim().is_empty() {
        rel = path.trim().to_string();
    }
    if rel.is_empty() {
        rel = ".".into();
    }
    let pretty = arg_bool(args, "pretty");
    let dir = access.resolve(&rel)?;
    let shown = dir.to_string_lossy().into_owned();
    if !dir.exists() {
        access.writer.ignore.require(&dir)?;
        let payload = json!({"path": shown, "exists": false, "entries": [], "hint": "Nothing here yet. Writing a file under it creates the folder."});
        return Ok(tool_json(&payload, pretty));
    }
    if !dir.is_dir() {
        return Err(format!("Not a directory: {shown} is a file; read it with workspace_read_file"));
    }
    access.writer.ignore.require(&dir)?;
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| entry_allowed(n) && !access.writer.ignore.denied(&dir.join(n)))
        .collect();
    names.sort();
    let base = shown.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or_default();
    let has = |name: &str| names.iter().any(|n| n == name);
    let root_ish = ["Content", "Saved", "Intermediate"].iter().any(|n| has(n)) || names.is_empty();
    let mut payload = Map::new();
    payload.insert("path".into(), json!(shown));
    payload.insert("entries".into(), json!(names));
    if !base.is_empty() && base != "Verse" && base != "Content" && !has("Verse") && root_ish {
        payload.insert("hint".into(), json!("Prefer Content/Verse for Verse searches — never grep *.uasset or Saved/."));
    }
    Ok(tool_json(&Value::Object(payload), pretty))
}

pub async fn workspace_list_dir(args: Value, identity: Value) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => tokio::task::spawn_blocking(move || list_dir(&access, &args)).await.unwrap_or_else(|e| Err(e.to_string())),
        Err(err) => Err(err),
    };
    answer("workspace_list_dir", out)
}

/// Definitions per language: (extensions, [(pattern, kind)]). The name is group 2.
static OUTLINE_RULES: LazyLock<Vec<(Vec<&'static str>, Vec<(Regex, &'static str)>)>> = LazyLock::new(|| {
    let rules = |exts: &[&'static str], rows: &[(&str, &'static str)]| {
        (exts.to_vec(), rows.iter().map(|(rx, kind)| (Regex::new(rx).expect("an outline pattern"), *kind)).collect::<Vec<_>>())
    };
    vec![
        rules(&[".py"], &[(r"^(\s*)class\s+(\w+)", "class"), (r"^(\s*)(?:async\s+)?def\s+(\w+)", "function")]),
        rules(&[".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"], &[
            (r"^(\s*)(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+(\w+)", "class"),
            (r"^(\s*)(?:export\s+)?(?:default\s+)?(?:async\s+)?function\*?\s+(\w+)", "function"),
            (r"^(\s*)(?:export\s+)?(?:declare\s+)?(?:interface|type|enum)\s+(\w+)", "type"),
            (r"^()(?:export\s+)?(?:const|let)\s+(\w+)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\([^)]*\)|\w+)\s*=>", "function"),
            (r"^(\s+)(?:public\s+|private\s+|protected\s+|static\s+|async\s+|readonly\s+)*(\w+)\s*\([^)]*\)\s*(?::[^{]+)?\{\s*$", "method"),
        ]),
        rules(&[".rs"], &[
            (r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)", "function"),
            (r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|union|type)\s+(\w+)", "type"),
            (r"^(\s*)impl(?:<[^>]*>)?\s+(?:[\w:<>, ]+\s+for\s+)?([\w:]+)", "impl"),
            (r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)", "module"),
        ]),
        rules(&[".go"], &[(r"^()func\s+(?:\([^)]*\)\s*)?(\w+)", "function"), (r"^()type\s+(\w+)", "type")]),
        rules(&[".cs", ".java", ".kt", ".swift"], &[
            (r"^(\s*)(?:[\w\[\]]+\s+)*(?:class|interface|enum|struct|record|object)\s+(\w+)", "class"),
            (r"^(\s+)(?:public|private|protected|internal|static|override|virtual|async|fun|func|final)\s[^=;(]*?(\w+)\s*\(", "method"),
        ]),
        rules(&[".c", ".h", ".cpp", ".hpp", ".cc"], &[
            (r"^()(?:class|struct|enum|union)\s+(\w+)", "type"),
            (r"^()[\w:<>*&\s]+?\b(\w+)\s*\([^;]*\)\s*(?:const\s*)?\{?\s*$", "function"),
        ]),
        rules(&[".verse"], &[
            (r"^(\s*)(\w+)(?:<[^>]*>)?\s*:=\s*(?:class|struct|interface|enum|module)\b", "type"),
            (r"^(\s*)(\w+)(?:<[^>]*>)?\s*\([^)]*\)\s*(?:<[^>]*>\s*)*:\s*[\w\[\]?]+\s*=", "function"),
        ]),
        rules(&[".md", ".markdown"], &[(r"^()#{1,6}\s+(.+?)\s*#*\s*$", "heading")]),
    ]
});

const NOT_NAMES: [&str; 8] = ["if", "for", "while", "switch", "return", "catch", "elif", "else"];

/// `str.expandtabs(4)`'s length.
fn indent_width(lead: &str) -> usize {
    lead.chars().fold(0, |col, c| if c == '\t' { col + 4 - col % 4 } else { col + 1 })
}

fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The outline's symbols of `lines` with `rules`, ends filled in, at most 400.
pub fn outline(lines: &[&str], rules: &[(Regex, &'static str)]) -> Vec<Value> {
    let mut found: Vec<(usize, &str, String, usize, String)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        for (rx, kind) in rules {
            let Some(m) = rx.captures(line) else { continue };
            let name = m.get(2).map_or("", |g| g.as_str());
            if NOT_NAMES.contains(&name) {
                continue;
            }
            let lead = m.get(1).map_or("", |g| g.as_str());
            found.push((i + 1, kind, cut(name.trim(), 120), indent_width(lead), cut(line.trim(), 160)));
            break;
        }
    }
    let mut out = Vec::new();
    for (i, (line, kind, name, indent, signature)) in found.iter().enumerate() {
        let mut end = lines.len();
        if let Some(next) = found[i + 1..].iter().find(|next| next.3 <= *indent) {
            end = next.0 - 1;
        }
        while end > *line && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        out.push(json!({"line": line, "kind": kind, "name": name, "signature": signature, "end_line": end}));
    }
    out.truncate(400);
    out
}

/// `_read_text`: a text file's contents, or None for binary or over 2 MB.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn read_text(full: &Path) -> Option<String> {
    if std::fs::metadata(full).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let raw = std::fs::read(full).ok()?;
    if raw[..raw.len().min(8192)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn file_outline(access: &Access, args: &Value) -> Result<String, String> {
    let path = arg_str(args, "path");
    let pretty = arg_bool(args, "pretty");
    let full = super::read::require_file(access, &path)?;
    let ext = full.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    let rules = OUTLINE_RULES.iter().find(|(exts, _)| exts.contains(&ext.as_str())).map(|(_, rules)| rules);
    let text = read_text(&full).ok_or_else(|| format!("{path} is binary or over 2 MB"))?;
    let lines = crate::files::diff::splitlines(&text);
    let shown = access.shown(&full);
    let Some(rules) = rules else {
        let what = if ext.is_empty() { "this file type".to_string() } else { ext };
        let payload = json!({"path": shown, "total_lines": lines.len(), "symbols": [], "note": format!("No outline for {what}: use workspace_search or read a line range.")});
        return Ok(tool_json(&payload, pretty));
    };
    Ok(tool_json(&json!({"path": shown, "total_lines": lines.len(), "symbols": outline(&lines, rules)}), pretty))
}

pub async fn workspace_file_outline(args: Value, identity: Value) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => tokio::task::spawn_blocking(move || file_outline(&access, &args)).await.unwrap_or_else(|e| Err(e.to_string())),
        Err(err) => Err(err),
    };
    answer("workspace_file_outline", out)
}

#[cfg(test)]
mod tests {
    use super::{entry_allowed, indent_width, outline, OUTLINE_RULES};

    #[test]
    fn every_pattern_compiles_and_python_finds_its_symbols() {
        let py = &OUTLINE_RULES[0].1;
        let lines = ["class A:", "    def f(self):", "        pass", "", "def g():", "    return 1", ""];
        let symbols = outline(&lines, py);
        let rows: Vec<(i64, &str, &str, i64)> = symbols.iter().map(|s| (s["line"].as_i64().unwrap(), s["kind"].as_str().unwrap(), s["name"].as_str().unwrap(), s["end_line"].as_i64().unwrap())).collect();
        assert_eq!(rows, vec![(1, "class", "A", 3), (2, "function", "f", 3), (5, "function", "g", 6)]);
        assert_eq!(OUTLINE_RULES.len(), 8);
    }

    #[test]
    fn control_words_are_not_symbols_and_tabs_count_four() {
        let ts = &OUTLINE_RULES[1].1;
        assert!(outline(&["  if (x) {"], ts).is_empty());
        assert_eq!(indent_width("\t "), 5);
        assert_eq!(indent_width(" \t"), 4);
    }

    #[test]
    fn heavy_folders_and_binaries_are_not_listed() {
        assert!(!entry_allowed("Saved"));
        assert!(!entry_allowed("Map.UMAP"));
        assert!(entry_allowed("Verse"));
    }
}
