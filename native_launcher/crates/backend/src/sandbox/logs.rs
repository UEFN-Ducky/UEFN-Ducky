//! `sandbox_logs` (S8.14): an app's, a run's or a container's output for the tab's Logs pane.
//! The first read gives the end; each next read passes the answer's `next` (`since` for a
//! container) and gets only what is new.
//!
//! Answer: `{ok, text, next, since, restarted, running}`; a refusal is `{ok: false, error}`.

use std::io::{Read as _, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::vm::logs::{self as vm_logs, ContainerRow};
use super::vm::{Engine, OwnerKey};
use super::{fail, number, paths, programs, text, Fields};
use crate::terminals::output::{plain_terminal_text, tail_chars};

/// The most one answer holds, in characters (and bytes read past an offset).
pub const PAGE: usize = 20_000;
pub const NO_SAVED_OUTPUT: &str = "No saved output for this run.";

fn answer(raw: &str, next: u64, since: &str, restarted: bool, running: bool) -> Value {
    let text = plain_terminal_text(raw);
    json!({"ok": true, "text": tail_chars(&text, PAGE), "next": next, "since": since, "restarted": restarted, "running": running})
}

/// `offset < 0`: the last `PAGE` characters. Else up to `PAGE` bytes from `offset`, cut back
/// to a whole character; a file shorter than `offset` was started over (its 2 MB cap) and is
/// read from 0. Gives (text, next, restarted).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn read_log(log: &Path, offset: i64) -> std::io::Result<(String, u64, bool)> {
    let mut file = std::fs::File::open(log)?;
    let len = file.metadata()?.len();
    let (start, restarted) = match u64::try_from(offset) {
        Err(_) => (len.saturating_sub(PAGE as u64 * 4), false),
        Ok(at) if at > len => (0, true),
        Ok(at) => (at, false),
    };
    let end = if offset < 0 { len } else { (start + PAGE as u64).min(len) };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((end - start) as usize);
    file.take(end - start).read_to_end(&mut bytes)?;
    let mut keep = bytes.len();
    if end < len {
        // Don't split a character: its rest comes with the next read.
        while keep > 0 && (bytes[keep - 1] & 0xC0) == 0x80 {
            keep -= 1;
        }
        if keep > 0 && bytes[keep - 1] >= 0xC0 {
            keep -= 1;
        }
        if keep == 0 {
            keep = bytes.len();
        }
    }
    let skip = if offset < 0 { bytes.iter().take_while(|b| (**b & 0xC0) == 0x80).count() } else { 0 };
    let text = String::from_utf8_lossy(&bytes[skip..keep]).into_owned();
    Ok((text, start + keep as u64, restarted))
}

/// An app's log: the running program's (`running` = its log and whether it lives), else the
/// newest launch record's `log` in this sandbox.
pub fn app_log(sandbox: &Path, running: Option<(PathBuf, bool)>, name: &str, offset: i64) -> Value {
    let (log, alive) = match running {
        Some(found) => found,
        None => {
            let events = paths::events(sandbox);
            let Some(event) = events.iter().rev().find(|e| e["kind"] == "launch" && e["name"] == name) else {
                return fail(format!("No app named '{name}' was launched in this sandbox."));
            };
            let file = event["log"].as_str().unwrap_or_default();
            // Only a bare file name in this sandbox's logs folder.
            if file.is_empty() || Path::new(file).file_name().is_none_or(|own| own != file) {
                return fail(NO_SAVED_OUTPUT);
            }
            (sandbox.join("logs").join(file), false)
        }
    };
    match read_log(&log, offset) {
        Ok((text, next, restarted)) => answer(&text, next, "", restarted, alive),
        Err(_) => fail(NO_SAVED_OUTPUT),
    }
}

/// A container's (a stack's service's) last lines from the VM; `rows` are this chat's (`chat_rows`).
pub fn container_log(conv_id: &str, kind: &str, name: &str, service: &str, since: &str, rows: &[ContainerRow], engine: Option<&dyn Engine>) -> Value {
    let row = match vm_logs::find(rows, conv_id, kind, name, service) {
        Ok(row) => row,
        Err(error) => return fail(error),
    };
    match vm_logs::read(engine, &OwnerKey::new(conv_id, conv_id), &row.container, since, paths::now()) {
        Ok(read) => answer(&read.text, 0, &read.since, false, row.running),
        Err(error) => fail(error),
    }
}

/// The whole call. `rows` and `engine` come from the container side; until it is wired
/// (`vm::production()` is None) a container read answers that the VM is stopped.
#[allow(clippy::too_many_arguments)]
pub async fn sandbox_logs_with(conv_id: &str, name: &str, kind: &str, service: &str, offset: i64, since: &str, rows: &[ContainerRow], engine: Option<&dyn Engine>) -> Value {
    if name.is_empty() {
        return fail("name is required: the app's name, the run's session id or the container's name.");
    }
    match kind {
        "" | "app" => {
            let running = programs::of(conv_id).into_iter().find(|prog| prog.name == name).map(|prog| (prog.log.clone(), prog.alive()));
            let (cid, name) = (conv_id.to_string(), name.to_string());
            let read = tokio::task::spawn_blocking(move || match paths::sandbox_dir(&cid, false) {
                Ok(dir) => app_log(&dir, running, &name, offset),
                Err(error) => fail(error),
            });
            read.await.unwrap_or_else(|error| fail(error.to_string()))
        }
        "run" => {
            // ponytail: a run's kept output is read from its start; a tail-first read needs output() to take -1.
            let out = super::output(conv_id, name, offset.max(0));
            if out["ok"] != true {
                return out;
            }
            answer(out["output"].as_str().unwrap_or_default(), out["next_offset"].as_u64().unwrap_or_default(), "", false, out["running"] == true)
        }
        _ => container_log(conv_id, kind, name, service, since, rows, engine),
    }
}

/// `sandbox_logs(conv_id, name, kind, service="", offset=-1, since="")` for a checked chat.
pub async fn sandbox_logs(conv_id: &str, args: &Fields) -> Value {
    let engine = super::vm::production();
    // ponytail: no rows until `chat_rows` lands; the container side passes them then.
    sandbox_logs_with(conv_id, &text(args, "name"), &text(args, "kind"), &text(args, "service"), number(args, "offset", -1.0) as i64, &text(args, "since"), &[], engine.as_deref()).await
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::super::vm::FakeEngine;
    use super::*;

    fn sandbox() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-box-logs-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        dir
    }

    fn append(path: &Path, text: &str) {
        std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn an_apps_log_is_read_from_its_end_then_followed() {
        let dir = sandbox();
        let log = dir.join("logs").join("1.log");
        let early: String = (0..3000).map(|i| format!("line {i}\n")).collect();
        append(&log, &early);
        append(&log, "\x1b[32mVITE ready\x1b[0m\n");
        let first = app_log(&dir, Some((log.clone(), true)), "vite", -1);
        let text = first["text"].as_str().unwrap();
        assert!(text.ends_with("VITE ready\n") && !text.contains("line 0\n") && text.chars().count() <= PAGE, "{first}");
        assert_eq!(first["next"], std::fs::metadata(&log).unwrap().len());
        assert_eq!((first["running"].clone(), first["restarted"].clone()), (json!(true), json!(false)));
        append(&log, "page reload\n");
        let next = app_log(&dir, Some((log.clone(), true)), "vite", first["next"].as_i64().unwrap());
        assert_eq!(next["text"], "page reload\n");
        assert_eq!(next["next"], std::fs::metadata(&log).unwrap().len());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_log_started_over_is_read_from_zero() {
        let dir = sandbox();
        let log = dir.join("logs").join("1.log");
        append(&log, "fresh start\n");
        let out = app_log(&dir, Some((log, true)), "vite", 18_234);
        assert_eq!((out["text"].clone(), out["next"].clone(), out["restarted"].clone()), (json!("fresh start\n"), json!(12), json!(true)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_page_never_splits_a_character() {
        let dir = sandbox();
        let log = dir.join("logs").join("1.log");
        append(&log, &format!("{}é tail", "a".repeat(PAGE - 1)));
        let (text, next, _) = read_log(&log, 0).unwrap();
        assert_eq!((text.len(), next), (PAGE - 1, PAGE as u64 - 1));
        assert_eq!(read_log(&log, next as i64).unwrap().0, "é tail");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stopped_apps_last_log_is_found_by_its_record() {
        let dir = sandbox();
        append(&dir.join("logs").join("1.log"), "old run\n");
        append(&dir.join("logs").join("2.log"), "last run\n");
        paths::record(&dir, "launch", json!({"name": "vite", "log": "1.log"}));
        paths::record(&dir, "launch", json!({"name": "api", "log": "9.log"}));
        paths::record(&dir, "launch", json!({"name": "vite", "log": "2.log"}));
        paths::record(&dir, "launch", json!({"name": "old"}));
        paths::record(&dir, "launch", json!({"name": "sly", "log": "../manifest.json"}));
        let out = app_log(&dir, None, "vite", -1);
        assert_eq!((out["text"].clone(), out["running"].clone()), (json!("last run\n"), json!(false)));
        assert_eq!(app_log(&dir, None, "old", -1)["error"], NO_SAVED_OUTPUT);
        assert_eq!(app_log(&dir, None, "sly", -1)["error"], NO_SAVED_OUTPUT);
        assert_eq!(app_log(&dir, None, "nope", -1)["ok"], false);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn rows() -> Vec<ContainerRow> {
        vec![ContainerRow { conv_id: "chat-a".into(), kind: "container".into(), name: "web".into(), container: "box-chat-a-web".into(), running: true, ..Default::default() }]
    }

    #[tokio::test]
    async fn container_logs_follow_with_since() {
        let fake = FakeEngine::ready();
        let first = sandbox_logs_with("chat-a", "web", "container", "", -1, "", &rows(), Some(&fake)).await;
        // The fake echoes the job's arguments as its output.
        assert_eq!(first["text"], "logs --tail 500 box-chat-a-web", "{first}");
        assert_eq!(first["running"], true);
        let since = first["since"].as_str().unwrap().to_string();
        assert!(since.parse::<f64>().unwrap() > 0.0);
        let next = sandbox_logs_with("chat-a", "web", "container", "", -1, &since, &rows(), Some(&fake)).await;
        assert_eq!(next["text"], format!("logs --tail 500 --since {since} box-chat-a-web"));
        let asleep = FakeEngine::sleeping();
        let out = sandbox_logs_with("chat-a", "web", "container", "", -1, "", &rows(), Some(&asleep)).await;
        assert_eq!(out["error"], vm_logs::STOPPED);
        assert_eq!(asleep.starts(), 0);
    }

    #[tokio::test]
    async fn another_chats_container_is_refused() {
        let fake = FakeEngine::ready();
        let out = sandbox_logs_with("chat-b", "web", "container", "", -1, "", &rows(), Some(&fake)).await;
        assert_eq!(out["ok"], false);
        assert_eq!(fake.executions(), 0, "nothing ran for another chat's container");
    }

    #[tokio::test]
    async fn the_answer_has_the_contract_fields() {
        let fake = FakeEngine::ready();
        let out = sandbox_logs_with("chat-a", "web", "container", "", -1, "", &rows(), Some(&fake)).await;
        let mut keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["next", "ok", "restarted", "running", "since", "text"]);
        assert!(out["next"].is_u64() && out["since"].is_string() && out["restarted"].is_boolean());
        let missing = sandbox_logs_with("chat-a", "", "app", "", -1, "", &[], None).await;
        assert_eq!(missing["ok"], false);
    }
}
