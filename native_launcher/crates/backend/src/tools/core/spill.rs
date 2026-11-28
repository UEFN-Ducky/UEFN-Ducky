//! `agent/tool_spills.py`: an oversized result goes to `<app data>/tool_spills/`, and the
//! agent gets a small stub it pages with `ducky_read_tool_spill`.

use std::path::Path;

use serde_json::{json, Value};

const PREVIEW_CHARS: usize = 800;
const FILE_MAX_BYTES: usize = 2 * 1024 * 1024;
const KEEP_FILES: usize = 20;
const DIR_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// `inline_or_spill`. Blocking: call it inside spawn_blocking.
pub fn inline_or_spill(tool: &str, text: String, limit: usize) -> String {
    if text.len() <= limit || text.chars().count() <= limit {
        return text;
    }
    spill(tool, &text, &crate::app_data_dir().join("tool_spills"))
}

/// `_safe_tool`.
fn safe_tool(name: &str) -> String {
    // `re.sub(r"[^A-Za-z0-9_-]+", "_", ...)`: each run of other characters is one "_".
    let (mut out, mut in_run) = (String::new(), false);
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let cut: String = out.chars().take(60).collect();
    if cut.is_empty() { "tool".into() } else { cut }
}

/// `spill_tool_result`: the stub, `json.dumps`'d with Python's default separators.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn spill(tool: &str, text: &str, dir: &Path) -> String {
    let capped = text.len() > FILE_MAX_BYTES;
    let mut end = text.len().min(FILE_MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let name = format!("{}_{stamp}_{}.txt", safe_tool(tool), &crate::api::uuid4()[..8]);
    let path = dir.join(&name);
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(&path, &text[..end]);
    prune(dir);
    let rows = [
        ("truncated", json!(true)),
        ("tool", json!(tool)),
        ("chars", json!(text.chars().count())),
        ("preview", json!(text.chars().take(PREVIEW_CHARS).collect::<String>())),
        ("path", json!(path.to_string_lossy())),
        ("name", json!(name)),
        ("capped", json!(capped)),
        ("hint", json!("Full result spilled. Read with ducky_read_tool_spill(name, offset, max_chars) or re-call the tool with tighter args.")),
    ];
    let body: Vec<String> = rows.iter().map(|(key, value): &(&str, Value)| format!("\"{key}\": {value}")).collect();
    format!("{{{}}}", body.join(", "))
}

/// `_prune`: the newest 20 files, and no more than 32 MB of them.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::path::PathBuf, std::time::SystemTime, u64)> = entries
        .flatten()
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()).map(|m| (e.path(), m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len())))
        .collect();
    files.sort_by(|a, b| b.1.cmp(&a.1));
    for (stale, _, _) in files.iter().skip(KEEP_FILES) {
        let _ = std::fs::remove_file(stale);
    }
    files.truncate(KEEP_FILES);
    files.reverse(); // oldest first
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    for (victim, _, size) in &files {
        if total <= DIR_MAX_BYTES {
            break;
        }
        total -= size;
        let _ = std::fs::remove_file(victim);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tool_name_is_made_safe() {
        assert_eq!(super::safe_tool("workspace_read_files"), "workspace_read_files");
        assert_eq!(super::safe_tool("a b//c"), "a_b_c");
        assert_eq!(super::safe_tool("  "), "tool");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_long_result_spills_and_a_short_one_does_not() {
        assert_eq!(super::inline_or_spill("t", "short".into(), 10), "short");
        let dir = std::env::temp_dir().join(format!("ducky-spill-test-{}", std::process::id()));
        let stub: serde_json::Value = serde_json::from_str(&super::spill("my tool", &"x".repeat(2000), &dir)).unwrap();
        assert_eq!(stub["truncated"], true);
        assert_eq!(stub["chars"], 2000);
        assert_eq!(stub["preview"].as_str().unwrap().len(), 800);
        assert!(stub["name"].as_str().unwrap().starts_with("my_tool_"));
        assert_eq!(std::fs::read_to_string(stub["path"].as_str().unwrap()).unwrap().len(), 2000);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
