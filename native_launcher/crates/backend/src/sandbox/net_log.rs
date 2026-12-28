//! Which names each sandbox connected to, and what was blocked.
//!
//! One row per address, port and outcome, with the rule, a count and the last time: never a
//! path, a query or content. The gates call [`note`]; what the walls blocked is read from their
//! own report. What nobody can see on this system is said ([`unseen`]), not left blank.
//!
//! Kept beside the sandbox's own records, outside every folder a program in it may write, so
//! Clear takes it along.

#![allow(clippy::disallowed_methods)] // sync code only: async callers wrap it in spawn_blocking

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::net_rules::{self, gate};
use super::panel::refusal;
use super::walls::denials;
use crate::api::Api;

type Fields = Map<String, Value>;

const FILE: &str = "connections.json";
/// Past this many rows the oldest [`THIN`] go.
const MAX_ROWS: usize = 1000;
const THIN: usize = 100;
const PAGE: usize = 200;
/// A busy sandbox writes its file at most this often; a read writes what is open.
const SAVE_EVERY: Duration = Duration::from_secs(5);

pub const NOT_YOURS: &str = "That connection log belongs to another chat; a chat reads only its own.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    address: String,
    port: u16,
    allowed: bool,
    /// Why: `allowed by *.npmjs.org`, `blocked by you`, `key OPENAI_API_KEY`.
    rule: String,
    count: u64,
    /// Unix seconds.
    first: u64,
    last: u64,
}

#[derive(Default)]
struct Book {
    rows: Vec<Row>,
    /// Its file was there once: when it is gone, the sandbox was cleared.
    kept: bool,
    saved_at: Option<Instant>,
    open: bool,
}

static BOOKS: LazyLock<Mutex<HashMap<String, Book>>> = LazyLock::new(Mutex::default);

/// The name or address and the port of `raw`: no scheme, login, path or query stays.
fn address(raw: &str) -> (String, Option<u16>) {
    let rest = raw.trim().split_once("://").map_or(raw.trim(), |(_, rest)| rest);
    let rest = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    let rest = rest.rsplit('@').next().unwrap_or_default();
    let (host, port) = match rest.rsplit_once(':') {
        // An IPv6 address without brackets has colons of its own.
        Some((host, port)) if !host.contains(':') || host.ends_with(']') => (host, port.parse().ok()),
        _ => (rest, None),
    };
    let host = host.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase();
    (host.chars().take(253).collect(), port)
}

impl Book {
    /// `chat`'s book, read from `file` the first time and empty again after a Clear.
    fn of<'a>(books: &'a mut HashMap<String, Book>, chat: &str, file: Option<&Path>) -> &'a mut Book {
        let book = books.entry(chat.to_string()).or_default();
        if let Some(file) = file {
            if book.kept && !file.exists() {
                *book = Book::default();
            }
            if !book.kept {
                if let Some(rows) = std::fs::read(file).ok().and_then(|b| serde_json::from_slice::<Vec<Row>>(&b).ok()) {
                    book.rows.extend(rows);
                    book.kept = true;
                }
            }
        }
        book
    }

    fn add(&mut self, address: String, port: u16, allowed: bool, rule: &str, now: u64) {
        self.open = true;
        if let Some(row) = self.rows.iter_mut().find(|r| r.port == port && r.allowed == allowed && r.address == address) {
            row.count += 1;
            row.last = now;
            row.rule = rule.to_string();
            return;
        }
        self.rows.push(Row { address, port, allowed, rule: rule.to_string(), count: 1, first: now, last: now });
        if self.rows.len() > MAX_ROWS {
            self.rows.sort_by_key(|r| r.last);
            self.rows.drain(..THIN);
        }
    }

    /// Best effort: a log that can't be written stays in memory and never stops a connection.
    fn save(&mut self, file: Option<&Path>, now: bool) {
        // No sandbox folder: nothing to stand beside, and none is made for a log.
        let Some(file) = file.filter(|f| self.open && f.parent().is_some_and(Path::is_dir)) else { return };
        if !now && self.saved_at.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
            return;
        }
        self.saved_at = Some(Instant::now());
        let tmp = file.with_extension("json.tmp");
        let written = serde_json::to_vec(&self.rows).map_err(|e| e.to_string()).and_then(|b| std::fs::write(&tmp, b).and_then(|()| std::fs::rename(&tmp, file)).map_err(|e| e.to_string()));
        if written.is_ok() {
            (self.kept, self.open) = (true, false);
        }
    }
}

fn folder(chat: &str) -> Option<PathBuf> {
    super::paths::sandbox_dir_in_place(chat).ok()
}

fn seconds() -> u64 {
    super::paths::now() as u64
}

/// A gate decided about one connection of `chat`. Sync code; `rule` is a short sentence part
/// without anything of the request in it.
pub fn note(chat: &str, host: &str, port: u16, allowed: bool, rule: &str) {
    if chat.is_empty() {
        return;
    }
    let file = folder(chat).map(|dir| dir.join(FILE));
    let mut books = super::locked(&BOOKS);
    note_in(Book::of(&mut books, chat, file.as_deref()), file.as_deref(), (host, port, allowed, rule), seconds());
}

fn note_in(book: &mut Book, file: Option<&Path>, (host, port, allowed, rule): (&str, u16, bool, &str), now: u64) {
    let (host, _) = address(host);
    if host.is_empty() {
        return;
    }
    book.add(host, port, allowed, rule, now);
    book.save(file, false);
}

/// The network targets in the walls' newest report; its files are not connections.
fn from_walls(sandbox: &Path) -> Vec<Row> {
    denials::blocked(sandbox, None)
        .iter()
        .filter_map(|entry| {
            let target = entry["target"].as_str()?;
            let (address, port) = address(target);
            let port = port.filter(|_| !target.contains(['\\', '/']) && !address.is_empty())?;
            let at = entry["at"].as_u64().unwrap_or(0);
            Some(Row { address, port, allowed: false, rule: "blocked by the sandbox walls".into(), count: 1, first: at, last: at })
        })
        .collect()
}

/// What a project's gate wrote down. A blocked name shows by its lookup (it gets no address, so
/// no connection follows); a passed lookup is followed by its connection, which is the row.
fn from_gate(tries: &[gate::Try]) -> Vec<Row> {
    tries
        .iter()
        .filter(|t| t.port != 53 || !t.passed)
        .map(|t| {
            let at = super::vm::engine::started_at(&json!(t.last)).unwrap_or(0);
            let rule = if t.passed { "allowed by the network rule".to_string() } else { t.why.clone() };
            let (name, _) = address(&t.name);
            // The gate keeps the last time only.
            Row { address: if name == "-" { "(no name)".into() } else { name }, port: t.port, allowed: t.passed, rule, count: t.count, first: at, last: at }
        })
        .collect()
}

/// The gate's rows of `chat`; a project without a gate is not asked for one.
fn gate_rows(chat: &str) -> Vec<Row> {
    match net_rules::rules_for(chat) {
        Ok(rules) if !rules.is_open() => from_gate(&net_rules::tried(chat)),
        _ => Vec::new(),
    }
}

/// What this log can't know on `os`, one sentence each.
fn unseen(os: &str) -> Vec<&'static str> {
    let programs = match os {
        "windows" => "Programs outside a container: Windows tells Ducky only what the walls blocked in a run with trace=true. What they reached is not seen.",
        "macos" => "Programs outside a container: macOS tells Ducky nothing about their connections, so they are not listed.",
        _ => "Programs outside a container: the walls on Linux tell Ducky nothing about their connections, so they are not listed.",
    };
    vec!["Containers: seen only when the project has network rules or a hidden key. An open project's containers connect directly and are not listed. A changed rule or a restarted VM begins the rule's list again.", programs]
}

fn shown(row: &Row) -> Value {
    json!({
        "address": row.address, "port": row.port, "verdict": if row.allowed { "allowed" } else { "blocked" },
        "rule": row.rule, "count": row.count, "first": row.first, "last": row.last,
    })
}

/// Newest first; the walls' rows join the gates' unless the same address is there already.
fn all(chat: &str, sandbox: Option<&Path>) -> Vec<Row> {
    let file = sandbox.map(|dir| dir.join(FILE));
    let mut rows = {
        let mut books = super::locked(&BOOKS);
        let book = Book::of(&mut books, chat, file.as_deref());
        book.save(file.as_deref(), true);
        book.rows.clone()
    };
    for row in gate_rows(chat).into_iter().chain(sandbox.map(from_walls).unwrap_or_default()) {
        if !rows.iter().any(|r| r.allowed == row.allowed && r.port == row.port && r.address == row.address) {
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.address.cmp(&b.address)));
    rows
}

fn page(rows: &[Row], cursor: &str, os: &str) -> Value {
    let from = cursor.parse::<usize>().unwrap_or(0).min(rows.len());
    let to = (from + PAGE).min(rows.len());
    let next = if to < rows.len() { to.to_string() } else { String::new() };
    json!({"ok": true, "items": rows[from..to].iter().map(shown).collect::<Vec<_>>(), "next_cursor": next, "total": rows.len(), "unseen": unseen(os)})
}

fn answer(chat: &str, cursor: &str) -> Value {
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id).".into(), None);
    }
    page(&all(chat, folder(chat).as_deref()), cursor, std::env::consts::OS)
}

/// 'Would this be allowed?' for a typed address: the project's rules answer, nothing connects.
fn would(chat: &str, typed: &str) -> Value {
    let (host, _) = address(typed);
    if chat.is_empty() || host.is_empty() {
        return refusal("invalid", "Type an address like registry.npmjs.org.".into(), None);
    }
    // The rule itself, not `may_reach`: a question must not count as a blocked connection.
    let rule = net_rules::rules_for(chat).and_then(|rules| rules.may(&host));
    json!({"ok": true, "address": host, "allowed": rule.is_ok(), "why": rule.err().unwrap_or_default()})
}

/// The chat an agent's call comes from.
pub(super) fn asker(who: &Value) -> String {
    [&who["conv_id"], &who["chat_id"], who].into_iter().find_map(Value::as_str).unwrap_or_default().to_string()
}

/// `sandbox_connections(chat_id, cursor, check)`: the list, or with `check` the answer to
/// 'would this address be allowed?'.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("net_log") {
        return later;
    }
    let (chat, cursor, check) = (super::text(&args, "chat_id"), super::text(&args, "cursor"), super::text(&args, "check"));
    tokio::task::spawn_blocking(move || if check.is_empty() { answer(&chat, &cursor) } else { would(&chat, &check) }).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent reads its own sandbox's log.
pub async fn agent(args: Value, who: Value) -> Value {
    let chat = asker(&who);
    if args["chat_id"].as_str().is_some_and(|asked| !asked.is_empty() && asked != chat) {
        return refusal("forbidden", NOT_YOURS.into(), None);
    }
    let cursor = args["cursor"].as_str().unwrap_or_default().to_string();
    tokio::task::spawn_blocking(move || answer(&chat, &cursor)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
pub(super) fn rows_of(chat: &str) -> Value {
    all(chat, None).iter().map(shown).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-net-log-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        dir
    }

    #[test]
    fn the_same_address_is_one_row() {
        let mut book = Book::default();
        for at in 1..=212 {
            note_in(&mut book, None, ("registry.npmjs.org", 443, true, "allowed by *.npmjs.org"), at);
        }
        note_in(&mut book, None, ("Registry.npmjs.org.", 443, true, "allowed by *.npmjs.org"), 300);
        assert_eq!(book.rows.len(), 1);
        assert_eq!((book.rows[0].count, book.rows[0].first, book.rows[0].last), (213, 1, 300));
        note_in(&mut book, None, ("registry.npmjs.org", 80, true, ""), 301);
        note_in(&mut book, None, ("registry.npmjs.org", 443, false, "blocked by you"), 302);
        assert_eq!(book.rows.len(), 3, "another port and another outcome are their own rows");
    }

    #[test]
    fn a_block_names_its_rule() {
        let mut book = Book::default();
        note_in(&mut book, None, ("telemetry.example.com", 443, false, "blocked by you"), 5);
        let out = page(&book.rows, "", "windows");
        assert_eq!(out["items"][0], json!({"address": "telemetry.example.com", "port": 443, "verdict": "blocked", "rule": "blocked by you", "count": 1, "first": 5, "last": 5}));
        // The walls' own blocks come from their report: network targets, not files.
        let dir = scratch();
        let report = json!({"denials": [{"remote": "140.82.112.3:443", "op": "connect"}, {"path": "C:\\Users\\you\\x:1"}, {"path": "/etc/shadow"}]});
        std::fs::write(denials::report_in(&dir, 9000), report.to_string()).unwrap();
        let rows = from_walls(&dir);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].address.as_str(), rows[0].port, rows[0].last), ("140.82.112.3", 443, 9));
        assert!(rows[0].rule.contains("walls"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_gates_connections_are_listed() {
        let log = "2026-12-24T10:00:01Z ok 53 github.com passed\n2026-12-24T10:00:02Z ok 443 github.com passed\n2026-12-24T10:00:03Z no 53 ads.example not on the list\n2026-12-24T10:00:04Z no 443 - no name\n";
        let rows = from_gate(&gate::tries(log));
        let shown: Vec<(&str, u16, bool)> = rows.iter().map(|r| (r.address.as_str(), r.port, r.allowed)).collect();
        assert_eq!(shown, [("github.com", 443, true), ("ads.example", 53, false), ("(no name)", 443, false)], "a passed lookup is no row of its own");
        assert_eq!((rows[0].last, rows[1].rule.as_str()), (1_798_106_402, "not on the list"));
        assert!(gate_rows("no-rule-chat").is_empty());
    }

    #[test]
    fn no_path_or_query_is_kept() {
        for (raw, want) in [
            ("https://api.example.com/v1/users?token=abc#x", ("api.example.com", None)),
            ("me:secret@api.example.com:8443/private", ("api.example.com", Some(8443))),
            ("api.example.com?token=abc", ("api.example.com", None)),
            ("[2606:4700::1111]:443", ("2606:4700::1111", Some(443))),
            ("2606:4700::1111", ("2606:4700::1111", None)),
        ] {
            assert_eq!(address(raw), (want.0.to_string(), want.1), "{raw}");
        }
        let mut book = Book::default();
        note_in(&mut book, None, ("https://me:secret@api.example.com/private?token=abc", 443, true, "open"), 1);
        let text = page(&book.rows, "", "linux").to_string();
        assert!(!["secret", "private", "token", "abc"].iter().any(|bad| text.contains(bad)), "{text}");
    }

    #[test]
    fn the_log_is_thinned_and_paged() {
        let mut book = Book::default();
        for at in 0..=(MAX_ROWS as u64) {
            note_in(&mut book, None, (&format!("h{at}.example.com"), 443, true, ""), at);
        }
        assert_eq!(book.rows.len(), MAX_ROWS + 1 - THIN);
        assert!(book.rows.iter().all(|r| r.last >= THIN as u64), "the oldest go");
        let first = page(&book.rows, "", "linux");
        assert_eq!((first["items"].as_array().unwrap().len(), first["next_cursor"].as_str()), (PAGE, Some("200")));
        let last = page(&book.rows, "800", "linux");
        assert_eq!((last["items"].as_array().unwrap().len(), last["next_cursor"].as_str()), (101, Some("")));
    }

    #[test]
    fn a_clear_takes_the_log_along() {
        let dir = scratch();
        let file = dir.join(FILE);
        let mut books = HashMap::new();
        note_in(Book::of(&mut books, "c", Some(&file)), Some(&file), ("a.example.com", 443, true, ""), 1);
        assert!(file.exists(), "the first row is written at once");
        // After a restart the file is read again, and the count goes on.
        let mut again = HashMap::new();
        note_in(Book::of(&mut again, "c", Some(&file)), Some(&file), ("a.example.com", 443, true, ""), 2);
        assert_eq!(again["c"].rows[0].count, 2);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(Book::of(&mut again, "c", Some(&file)).rows.is_empty(), "gone with the folder");
        note_in(Book::of(&mut again, "c", Some(&file)), Some(&file), ("b.example.com", 443, true, ""), 3);
        assert!(!dir.exists(), "a log never makes a cleared sandbox's folder again");
    }

    #[test]
    fn what_is_not_seen_is_said() {
        for os in ["windows", "linux", "macos"] {
            let said = unseen(os);
            assert!(said.len() == 2 && said[0].starts_with("Containers:") && said[1].starts_with("Programs"), "{os}");
        }
        assert!(unseen("windows")[1].contains("trace=true"));
    }

    #[test]
    fn the_check_answers_for_the_name_alone() {
        let out = would("no-rules", "https://registry.npmjs.org/express?x=1");
        assert_eq!((out["ok"].clone(), out["address"].clone(), out["allowed"].clone()), (json!(true), json!("registry.npmjs.org"), json!(true)));
        assert_eq!(would("no-rules", " ")["ok"], false);
        assert_eq!(rows_of("no-rules"), json!([]), "a question is no connection");
    }

    #[tokio::test]
    async fn an_agent_reads_only_its_own() {
        let out = agent(json!({"chat_id": "other"}), json!({"conv_id": "mine"})).await;
        assert_eq!((out["ok"].clone(), out["error"].clone()), (json!(false), json!(NOT_YOURS)));
        assert_eq!(answer("", "")["ok"], false);
        assert_eq!((asker(&json!({"conv_id": "a"})), asker(&json!("b")), asker(&json!(null))), ("a".into(), "b".into(), String::new()));
    }
}
