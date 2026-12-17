//! `agent/tool_spills.py`: an oversized result goes to `<app data>/tool_spills/`, and the
//! agent gets a small stub it pages with `ducky_read_tool_spill`.

use std::path::Path;

use serde_json::{json, Value};

const PREVIEW_CHARS: usize = 800;
const FILE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// A spill is kept this long: every chat shares the folder, and pruning to the newest 20
/// deleted one agent's spill before it read page 2 while other seats spilled.
const KEEP_SECS: u64 = 3600;
/// Over this much, the oldest go first, but never one younger than [`FRESH_SECS`].
const DIR_MAX_BYTES: u64 = 128 * 1024 * 1024;
const FRESH_SECS: u64 = 600;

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

/// `_prune`: spills older than an hour go; past 128 MB the oldest go first, sparing the
/// last ten minutes' (an agent is still paging them).
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    let age = |at: std::time::SystemTime| now.duration_since(at).map_or(0, |d| d.as_secs());
    let mut files: Vec<(std::path::PathBuf, std::time::SystemTime, u64)> = entries
        .flatten()
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()).map(|m| (e.path(), m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len())))
        .collect();
    files.retain(|(stale, at, _)| age(*at) <= KEEP_SECS || std::fs::remove_file(stale).is_err());
    files.sort_by(|a, b| a.1.cmp(&b.1)); // oldest first
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    for (victim, at, size) in &files {
        if total <= DIR_MAX_BYTES || age(*at) < FRESH_SECS {
            break;
        }
        total -= size;
        let _ = std::fs::remove_file(victim);
    }
}

const READ_MAX_CHARS: i64 = 8_000;

/// `resolve_spill_path`: one `<name>.txt` straight under `dir`.
/// ponytail: only the last path segment is kept, so it can't leave `dir` (Python's
/// `relative_to` check has nothing left to catch).
fn spill_path(dir: &Path, name: &str) -> Result<std::path::PathBuf, String> {
    let raw = name.trim().replace('\\', "/");
    if raw.is_empty() || raw.split('/').any(|part| part == "..") || Path::new(name).is_absolute() {
        return Err("Invalid spill name".into());
    }
    let base = raw.rsplit('/').next().unwrap_or_default();
    if base.len() < 5 || !base.ends_with(".txt") || !base.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return Err("Invalid spill name".into());
    }
    let target = dir.join(base);
    if !target.is_file() {
        return Err("Not a file".into());
    }
    Ok(target)
}

/// `read_tool_spill`: one page of a spilled result. Blocking: call it inside spawn_blocking.
#[allow(clippy::disallowed_methods)]
fn read_page(dir: &Path, name: &str, offset: i64, max_chars: i64) -> Result<Value, String> {
    let path = spill_path(dir, name)?;
    let (offset, max_chars) = (offset.max(0), max_chars.clamp(1, READ_MAX_CHARS));
    let body = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let chars = body.chars().count() as i64;
    let chunk: String = body.chars().skip(offset as usize).take(max_chars as usize).collect();
    let truncated = offset + (chunk.chars().count() as i64) < chars;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(json!({"ok": true, "name": name, "offset": offset, "max_chars": max_chars, "chars": chars, "chunk": chunk, "truncated": truncated}))
}

/// `ducky_read_tool_spill`: a bad name is `{"ok": false, "error"}`.
pub async fn ducky_read_tool_spill(args: Value, _who: Value) -> Value {
    use crate::tools::core::{arg_bool, arg_int, arg_str, text, tool_json};
    let sent = args.get("max_chars").is_some_and(|v| !v.is_null());
    let max_chars = if sent { arg_int(&args, "max_chars").unwrap_or(READ_MAX_CHARS) } else { READ_MAX_CHARS };
    let (name, offset) = (arg_str(&args, "name"), arg_int(&args, "offset").unwrap_or(0));
    let dir = crate::app_data_dir().join("tool_spills");
    let out = tokio::task::spawn_blocking(move || read_page(&dir, &name, offset, max_chars)).await.unwrap_or_else(|e| Err(e.to_string()));
    let out = out.unwrap_or_else(|error| json!({"ok": false, "error": error}));
    text(tool_json(&out, arg_bool(&args, "pretty")))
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

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn many_spills_from_two_chats_leave_the_first_readable() {
        let dir = std::env::temp_dir().join(format!("ducky-spill-many-{}", crate::api::uuid4()));
        let names: Vec<String> = (0..25)
            .map(|n| {
                let stub: serde_json::Value = serde_json::from_str(&super::spill(if n % 2 == 0 { "chat_a" } else { "chat_b" }, &"y".repeat(1000), &dir)).unwrap();
                stub["name"].as_str().unwrap().to_string()
            })
            .collect();
        let page = super::read_page(&dir, &names[0], 0, 100).unwrap();
        assert_eq!((page["ok"].clone(), page["chars"].clone()), (serde_json::json!(true), serde_json::json!(1000)));
        // An hour-old spill goes at the next prune.
        let old = dir.join(&names[1]);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(super::KEEP_SECS + 60)).unwrap();
        super::prune(&dir);
        assert!(!old.exists() && dir.join(&names[0]).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
