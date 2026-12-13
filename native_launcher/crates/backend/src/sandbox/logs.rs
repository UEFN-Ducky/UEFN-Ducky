//! `sandbox_logs` (S8.14): an app's, a run's or a container's output for the tab's Logs pane.
//! The first read gives the end; each next read passes the answer's `next` (`since` for a
//! container) and gets only what is new.
//!
//! Answer: `{ok, text, next, since, restarted, running}`; a refusal is `{ok: false, error}`.
//!
//! [`panel_logs`] is the dashboard's `sandbox_logs(row_id, cursor, limit)`: the row is found
//! through the chat rows, and the cursor is opaque and bound to the row that issued it.

use std::io::{Read as _, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::inventory::Inventory;
use super::rows::container_rows;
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

/// `sandbox_logs(conv_id, name, kind, service="", offset=-1, since="")` for a checked chat,
/// its containers found through `inv`'s chat rows (never the VM: a stopped one stays stopped).
pub async fn sandbox_logs(inv: &Inventory, conv_id: &str, args: &Fields) -> Value {
    let engine = super::vm::production();
    sandbox_logs_with(conv_id, &text(args, "name"), &text(args, "kind"), &text(args, "service"), number(args, "offset", -1.0) as i64, &text(args, "since"), &container_rows(inv), engine.as_deref()).await
}

// ── the dashboard's `sandbox_logs(row_id, cursor, limit)` ───────────────────────────────

pub const PANEL_LIMIT_DEFAULT: usize = 500;
pub const PANEL_LIMIT_MAX: usize = 5000;
pub const FOREIGN_CURSOR: &str = "This cursor was not issued for this row; ask again without one.";

/// What a panel row id names: `app:<chat>/<name>`, `run:<chat>/<session id>`, else a
/// container by its inventory id, its container name, `<group>/<service>` or a lone group.
enum Target {
    Program { conv_id: String, kind: &'static str, name: String },
    Container(ContainerRow),
}

impl Target {
    fn conv_id(&self) -> &str {
        match self {
            Target::Program { conv_id, .. } => conv_id,
            Target::Container(row) => &row.conv_id,
        }
    }
}

fn target(inv: &Inventory, rows: &[ContainerRow], row_id: &str) -> Option<Target> {
    for (prefix, kind) in [("app:", "app"), ("run:", "run")] {
        if let Some(rest) = row_id.strip_prefix(prefix) {
            let (conv_id, name) = rest.split_once('/')?;
            return paths::valid_conv(conv_id).ok().filter(|_| !name.is_empty()).map(|conv_id| Target::Program { conv_id, kind, name: name.to_string() });
        }
    }
    let by_id = inv.snapshot("service").and_then(|snap| snap.rows.into_iter().find(|r| r.id == row_id)).map(|r| r.name);
    let container = by_id.as_deref().unwrap_or(row_id);
    rows.iter()
        .find(|r| r.container == container || format!("{}/{}", r.name, r.service) == row_id || (r.service.is_empty() && r.name == row_id))
        .cloned()
        .map(Target::Container)
}

/// The cursor's tag: which row issued it. Opaque to the caller, stable within this backend.
fn tag(row_id: &str) -> String {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    format!("{:016x}", BuildHasherDefault::<DefaultHasher>::default().hash_one(row_id))
}

/// The value inside a cursor this row issued (`o<offset>` or `s<since>`); anything else is refused.
fn cursor_value(row_id: &str, cursor: &str, mark: char) -> Result<Option<String>, ()> {
    if cursor.is_empty() {
        return Ok(None);
    }
    let value = cursor.strip_prefix(&tag(row_id)).and_then(|rest| rest.strip_prefix('.')).and_then(|rest| rest.strip_prefix(mark)).ok_or(())?;
    let digits = !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || (mark == 's' && c == '.'));
    if digits { Ok(Some(value.to_string())) } else { Err(()) }
}

/// `sandbox_logs(row_id, cursor='', limit=500)` for the dashboard. No cursor: the end (the
/// last `limit` lines); a cursor this row issued: only what came after. `caller_conv` (when
/// the tab is a chat's) refuses another chat's row. Answers `SandboxReply<SandboxPage<
/// SandboxLogLine>>` plus `restarted` and `running`.
pub async fn panel_logs(inv: &Inventory, engine: Option<&dyn Engine>, caller_conv: &str, row_id: &str, cursor: &str, limit: usize) -> Value {
    use super::panel::refusal;
    let rows = container_rows(inv);
    let Some(target) = target(inv, &rows, row_id) else {
        return refusal("not_found", format!("No app, run or container '{row_id}'."), None);
    };
    if !caller_conv.is_empty() && target.conv_id() != caller_conv {
        return refusal("forbidden", "This row belongs to another chat.".into(), Some("Open the Sandbox tab from that chat."));
    }
    let mark = if matches!(target, Target::Container(_)) { 's' } else { 'o' };
    let Ok(value) = cursor_value(row_id, cursor, mark) else {
        return refusal("invalid", FOREIGN_CURSOR.into(), None);
    };
    let out = match &target {
        Target::Program { conv_id, kind, name } => {
            let offset = value.as_deref().map_or(-1, |v| v.parse().unwrap_or(-1));
            sandbox_logs_with(conv_id, name, kind, "", offset, "", &rows, engine).await
        }
        Target::Container(row) => sandbox_logs_with(&row.conv_id, &row.name, &row.kind, &row.service, -1, value.as_deref().unwrap_or(""), &rows, engine).await,
    };
    if out["ok"] != true {
        let error = out["error"].as_str().unwrap_or_default().to_string();
        return refusal(if error == vm_logs::STOPPED { "disconnected" } else { "unknown" }, error, None);
    }
    let at = paths::now();
    let mut lines: Vec<Value> = out["text"].as_str().unwrap_or_default().lines().map(|line| json!({"at": at, "stream": "stdout", "text": line})).collect();
    if value.is_none() {
        let limit = if limit == 0 { PANEL_LIMIT_DEFAULT } else { limit.min(PANEL_LIMIT_MAX) };
        lines.drain(..lines.len().saturating_sub(limit));
    }
    let next = if mark == 's' { format!("s{}", out["since"].as_str().unwrap_or_default()) } else { format!("o{}", out["next"]) };
    json!({
        // Logs carry no revision of their own.
        "ok": true, "generation": 0, "items": lines, "next_cursor": format!("{}.{next}", tag(row_id)),
        "restarted": out["restarted"], "running": out["running"],
    })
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

    // ── through the chat rows, and the panel's call ──────────────────────────────────────

    const PS: &str = r#"[
      {"Id":"a1","Names":["shop-web-1"],"Image":"node:22","State":"running","Created":1700000300,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"web"}},
      {"Id":"a2","Names":["shop-db-1"],"Image":"postgres:16","State":"running","Created":1700000200,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"b1","Names":["api"],"Image":"python:3.12","State":"running","Created":1700000400,"Labels":{"ducky.chat":"chat-b"}}
    ]"#;

    fn inventory() -> std::sync::Arc<Inventory> {
        let (inv, probe, _) = crate::sandbox::inventory::tests::setup(crate::sandbox::vm::EngineState::Ready, 0);
        *probe.rows.lock().unwrap() = crate::sandbox::rows::parse_ps(PS).unwrap();
        inv.refresh("service");
        inv
    }

    #[tokio::test]
    async fn a_containers_log_is_found_through_the_chats_rows() {
        let (inv, fake) = (inventory(), FakeEngine::ready());
        let rows = container_rows(&inv);
        let out = sandbox_logs_with("chat-a", "shop", "stack", "db", -1, "", &rows, Some(&fake)).await;
        assert_eq!(out["text"], "logs --tail 500 shop-db-1", "{out}");
        let lone = sandbox_logs_with("chat-b", "api", "container", "", -1, "", &rows, Some(&fake)).await;
        assert_eq!(lone["text"], "logs --tail 500 api", "{lone}");
        let asleep = FakeEngine::sleeping();
        let out = sandbox_logs_with("chat-a", "shop", "stack", "db", -1, "", &rows, Some(&asleep)).await;
        assert_eq!(out["error"], vm_logs::STOPPED);
        assert_eq!(asleep.starts(), 0, "a log read never starts the VM");
    }

    #[tokio::test]
    async fn the_panel_call_tails_then_follows_its_cursor() {
        let (inv, fake) = (inventory(), FakeEngine::ready());
        let first = panel_logs(&inv, Some(&fake), "", "shop/db", "", 500).await;
        assert_eq!((first["ok"].clone(), first["generation"].clone()), (json!(true), json!(0)), "{first}");
        assert_eq!(first["items"][0]["text"], "logs --tail 500 shop-db-1");
        assert_eq!(first["items"][0]["stream"], "stdout");
        assert_eq!(first["restarted"], false);
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let next = panel_logs(&inv, Some(&fake), "chat-a", "shop/db", &cursor, 500).await;
        let text = next["items"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("logs --tail 500 --since ") && text.ends_with(" shop-db-1"), "{next}");
        // The inventory id and the container name name the same row.
        let by_id = panel_logs(&inv, Some(&fake), "", "a2", "", 500).await;
        assert_eq!(by_id["items"][0]["text"], "logs --tail 500 shop-db-1");
        // An app's cursor is a byte offset bound to its row.
        let app = tag("app:chat-a/vite");
        assert_eq!(cursor_value("app:chat-a/vite", &format!("{app}.o18234"), 'o'), Ok(Some("18234".into())));
        assert_eq!(cursor_value("app:chat-a/vite", &format!("{app}.o-1"), 'o'), Err(()));
        assert_eq!(panel_logs(&inv, Some(&fake), "", "nothing", "", 500).await["code"], "not_found");
    }

    #[tokio::test]
    async fn a_cursor_from_another_row_is_refused() {
        let (inv, fake) = (inventory(), FakeEngine::ready());
        let cursor = panel_logs(&inv, Some(&fake), "", "shop/db", "", 500).await["next_cursor"].as_str().unwrap().to_string();
        let ran = fake.executions();
        for (row, cursor) in [("shop/web", cursor.as_str()), ("shop/db", "made-up"), ("shop/db", "")] {
            let out = panel_logs(&inv, Some(&fake), "", row, cursor, 500).await;
            if cursor.is_empty() {
                assert_eq!(out["ok"], true, "no cursor is always fine");
            } else {
                assert_eq!((out["ok"].clone(), out["code"].clone(), out["error"].clone()), (json!(false), json!("invalid"), json!(FOREIGN_CURSOR)), "{row} {cursor}");
            }
        }
        assert_eq!(fake.executions(), ran + 1, "a refused cursor reads nothing");
    }

    #[tokio::test]
    async fn another_chats_row_id_is_refused() {
        let (inv, fake) = (inventory(), FakeEngine::ready());
        for row in ["shop/db", "a1", "app:chat-a/vite", "run:chat-a/s1"] {
            let out = panel_logs(&inv, Some(&fake), "chat-b", row, "", 500).await;
            assert_eq!(out["code"], "forbidden", "{row}: {out}");
        }
        assert_eq!(fake.executions(), 0);
        assert_eq!(panel_logs(&inv, Some(&fake), "chat-b", "api", "", 500).await["ok"], true, "its own row is read");
    }
}
