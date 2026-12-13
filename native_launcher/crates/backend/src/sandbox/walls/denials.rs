//! What the walls denied (S3.9). A `sandbox_run(trace=true)` on Windows with native walls
//! has MXC record what it blocked (`captureDenials`) into `logs/denials-<ms>.json`; this file
//! reads that report into the answer's `denied` list. Elsewhere the answer says it is not
//! available. The report can name the person's paths: it stays in `logs` and is sent nowhere.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// At most this many distinct denied targets go into an answer.
pub const MAX: usize = 40;
pub const NOT_AVAILABLE: &str = "Not available on this OS.";
/// Added to a failed walled run without `trace` whose output says access was denied.
pub const HINT: &str = "Run it again with trace=true to see what the walls blocked.";

/// Where a traced run's report goes: `<sandbox>/logs/denials-<ms>.json`.
pub fn report_in(sandbox: &Path, ms: u64) -> PathBuf {
    sandbox.join("logs").join(format!("denials-{ms}.json"))
}

/// Distinct denied paths or network targets in a report's `denials`, in order, at most [`MAX`].
/// An entry is a string, or an object naming its target in `path`, `target`, `resource`,
/// `objectName` or `remote`.
pub fn denied_from(report: &Value) -> Vec<String> {
    entries(report).map(|(t, _)| t.to_string()).collect()
}

/// The report's distinct entries as (target, entry), at most [`MAX`].
fn entries(report: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let mut seen: Vec<&str> = Vec::new();
    report
        .get("denials")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let target = match entry {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => ["path", "target", "resource", "objectName", "remote"]
                    .iter()
                    .find_map(|k| o.get(*k).and_then(Value::as_str)),
                _ => None,
            };
            Some((target.map(str::trim).filter(|t| !t.is_empty())?, entry))
        })
        .filter(move |(t, _)| {
            let new = !seen.contains(t);
            if new {
                seen.push(*t);
            }
            new
        })
        .take(MAX)
}

/// The newest `logs/denials-<ms>.json` in `sandbox` and its ms.
pub fn newest_report(sandbox: &Path) -> Option<(u64, PathBuf)> {
    std::fs::read_dir(sandbox.join("logs"))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ms = name.strip_prefix("denials-")?.strip_suffix(".json")?.parse::<u64>().ok()?;
            Some((ms, e.path()))
        })
        .max_by_key(|(ms, _)| *ms)
}

/// The person's home folder shown as `~`, so the access pane never prints it.
pub fn redact(path: &str, home: Option<&Path>) -> String {
    let Some(home) = home.map(|h| h.to_string_lossy().into_owned()).filter(|h| h.len() > 1) else {
        return path.to_string();
    };
    let (p, h) = if cfg!(windows) { (path.to_lowercase(), home.to_lowercase()) } else { (path.to_string(), home.clone()) };
    let h = h.trim_end_matches(['/', '\\']);
    match p.strip_prefix(h) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => match path.get(h.len()..) {
            Some(tail) => format!("~{tail}"),
            None => path.to_string(),
        },
        _ => path.to_string(),
    }
}

/// The access pane's `blocked`: the newest report's entries as `{target, at, op?, program?}`
/// (`at` in Unix seconds), home redacted, at most [`MAX`]. No report: empty.
pub fn blocked(sandbox: &Path, home: Option<&Path>) -> Vec<Value> {
    let Some((ms, path)) = newest_report(sandbox) else { return Vec::new() };
    let Some(report) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return Vec::new();
    };
    entries(&report)
        .map(|(target, entry)| {
            let mut out = Map::new();
            out.insert("target".into(), json!(redact(target, home)));
            out.insert("at".into(), json!(ms / 1000));
            for (key, from) in [("op", ["op", "access"]), ("program", ["program", "process"])] {
                if let Some(v) = from.iter().find_map(|k| entry.get(*k).and_then(Value::as_str)) {
                    out.insert(key.into(), json!(redact(v, home)));
                }
            }
            Value::Object(out)
        })
        .collect()
}

/// [`denied_from`] a report file; a missing or broken report is an empty list.
pub fn read_report(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|v| denied_from(&v))
        .unwrap_or_default()
}

/// Adds `denied` (+ `denied_report`) to a run's answer. `report` is `Some` only when the run
/// was traced on Windows with native walls; otherwise `denied: []` with `denied_note`.
pub fn add_to_answer(answer: &mut Map<String, Value>, report: Option<&Path>) {
    match report {
        Some(path) => {
            answer.insert("denied".into(), json!(read_report(path)));
            answer.insert("denied_report".into(), json!(path.display().to_string()));
        }
        None => {
            answer.insert("denied".into(), json!([]));
            answer.insert("denied_note".into(), json!(NOT_AVAILABLE));
        }
    }
}

/// [`HINT`] for a walled run without `trace` that exited non-zero saying access was denied.
pub fn hint(walled: bool, trace: bool, exit_code: Option<i32>, output: &str) -> Option<&'static str> {
    let failed = exit_code != Some(0);
    let said = output.contains("Access is denied") || output.contains("Permission denied");
    (walled && !trace && failed && said).then_some(HINT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shaped like MXC's `captureDenials` report; swap for S1.7's sample when it lands.
    fn sample() -> Value {
        json!({
            "denials": [
                {"path": "C:\\Users\\you\\.rustup\\settings.toml", "access": "read"},
                {"path": "C:\\Users\\you\\.rustup\\settings.toml", "access": "read"},
                {"remote": "140.82.112.3:443", "op": "connect"},
                "C:\\Users\\you\\Documents",
                {"access": "read"},
                42
            ]
        })
    }

    #[test]
    fn denied_paths_are_read_from_a_report_once_each() {
        let dir = std::env::temp_dir().join(format!("ducky-denials-{}", crate::api::uuid4()));
        let report = report_in(&dir, 1700000000000);
        assert_eq!(report, dir.join("logs").join("denials-1700000000000.json"));
        std::fs::create_dir_all(report.parent().unwrap()).unwrap();
        std::fs::write(&report, sample().to_string()).unwrap();

        let mut answer = Map::new();
        add_to_answer(&mut answer, Some(&report));
        assert_eq!(
            answer["denied"],
            json!(["C:\\Users\\you\\.rustup\\settings.toml", "140.82.112.3:443", "C:\\Users\\you\\Documents"])
        );
        assert_eq!(answer["denied_report"], json!(report.display().to_string()));
        assert!(answer.get("denied_note").is_none());

        assert!(read_report(&dir.join("logs").join("missing.json")).is_empty(), "no report: nothing denied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_most_forty_denied_entries_are_returned() {
        let many: Vec<String> = (0..100).map(|i| format!("C:\\d\\{i}")).collect();
        let got = denied_from(&json!({ "denials": many }));
        assert_eq!(got.len(), MAX);
        assert_eq!(got[39], "C:\\d\\39");
    }

    #[test]
    fn a_failed_run_that_says_access_denied_gets_the_hint() {
        assert_eq!(hint(true, false, Some(1), "error: Access is denied. (os error 5)"), Some(HINT));
        assert_eq!(hint(true, false, None, "bash: ./x: Permission denied"), Some(HINT));
        assert_eq!(hint(true, true, Some(1), "Access is denied"), None, "already traced");
        assert_eq!(hint(true, false, Some(0), "Access is denied"), None, "it succeeded");
        assert_eq!(hint(false, false, Some(1), "Access is denied"), None, "not walled");
        assert_eq!(hint(true, false, Some(1), "file not found"), None);
    }

    #[test]
    fn the_pane_gets_the_newest_report_with_home_hidden() {
        let dir = std::env::temp_dir().join(format!("ducky-blocked-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::fs::write(report_in(&dir, 1000), json!({"denials": ["C:\\old"]}).to_string()).unwrap();
        std::fs::write(report_in(&dir, 5000), sample().to_string()).unwrap();
        std::fs::write(dir.join("logs").join("denials-x.json"), "{}").unwrap();

        let home = Path::new("C:\\Users\\you");
        let got = blocked(&dir, Some(home));
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], json!({"target": "~\\.rustup\\settings.toml", "at": 5, "op": "read"}));
        assert_eq!(got[1], json!({"target": "140.82.112.3:443", "at": 5, "op": "connect"}));
        assert!(!serde_json::to_string(&got).unwrap().contains("Users"), "the home folder is never shown");
        assert_eq!(redact("C:\\Users\\younger\\x", Some(home)), "C:\\Users\\younger\\x", "only the whole folder");

        assert!(blocked(&dir.join("none"), Some(home)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_off_windows_says_not_available() {
        let mut answer = Map::new();
        add_to_answer(&mut answer, None);
        assert_eq!(answer["denied"], json!([]));
        assert_eq!(answer["denied_note"], json!(NOT_AVAILABLE));
        assert!(answer.get("denied_report").is_none());
    }
}
