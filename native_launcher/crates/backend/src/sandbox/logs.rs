//! `sandbox_logs` (S8.14): an app's, a run's or a container's output for the tab's Logs pane.
//! The first read gives the end; each next read passes the answer's `next` (`since` for a
//! container) and gets only what is new.
//!
//! Answer: `{ok, text, next, since, restarted, running}`; a refusal is `{ok: false, error}`.
//!
//! [`panel_logs_within`] is the dashboard's `sandbox_logs(row_id, cursor, limit, since, until)`: the row is found
//! through the chat rows, and the cursor is opaque and bound to the row that issued it.
//! A container's lines carry the time the engine stamped them with; an app's and a run's log
//! keeps none, so their lines say `timed: false`. [`save`] writes a row's whole log to a file.

use std::collections::HashMap;
use std::io::{self, BufRead as _, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Value};

use super::inventory::Inventory;
use super::rows::container_rows;
use super::vm::engine::EngineCmd;
use super::vm::logs::{self as vm_logs, ContainerRow};
use super::vm::{Engine, EngineState, JobSpec, OperationKey, OwnerKey};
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

/// Where an app's log is, and whether the app lives: see [`app_log`].
fn app_log_file(sandbox: &Path, running: Option<(PathBuf, bool)>, name: &str) -> Result<(PathBuf, bool), String> {
    if let Some(found) = running {
        return Ok(found);
    }
    let events = paths::events(sandbox);
    let event = events.iter().rev().find(|e| e["kind"] == "launch" && e["name"] == name).ok_or_else(|| format!("No app named '{name}' was launched in this sandbox."))?;
    let file = event["log"].as_str().unwrap_or_default();
    // Only a bare file name in this sandbox's logs folder.
    if file.is_empty() || Path::new(file).file_name().is_none_or(|own| own != file) {
        return Err(NO_SAVED_OUTPUT.into());
    }
    Ok((sandbox.join("logs").join(file), false))
}

/// The chat's running program `name`: its log and whether it lives.
fn running_app(conv_id: &str, name: &str) -> Option<(PathBuf, bool)> {
    programs::of(conv_id).into_iter().find(|prog| prog.name == name).map(|prog| (prog.log.clone(), prog.alive()))
}

/// An app's log: the running program's (`running` = its log and whether it lives), else the
/// newest launch record's `log` in this sandbox.
pub fn app_log(sandbox: &Path, running: Option<(PathBuf, bool)>, name: &str, offset: i64) -> Value {
    let (log, alive) = match app_log_file(sandbox, running, name) {
        Ok(found) => found,
        Err(error) => return fail(error),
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
/// (`vm::production_for` is None) a container read answers that the VM is stopped.
#[allow(clippy::too_many_arguments)]
pub async fn sandbox_logs_with(conv_id: &str, name: &str, kind: &str, service: &str, offset: i64, since: &str, rows: &[ContainerRow], engine: Option<&dyn Engine>) -> Value {
    if name.is_empty() {
        return fail("name is required: the app's name, the run's session id or the container's name.");
    }
    match kind {
        "" | "app" => {
            let running = running_app(conv_id, name);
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
    let engine = super::vm::production_for(conv_id);
    sandbox_logs_with(conv_id, &text(args, "name"), &text(args, "kind"), &text(args, "service"), number(args, "offset", -1.0) as i64, &text(args, "since"), &container_rows(inv), engine.as_deref()).await
}

// ── times: a line's own, and the span a person asks for ─────────────────────────────────

pub const WHEN: &str = "Write a span like 42m or 1h30m, or a date with time and zone like 2026-12-24T11:02:00Z.";
pub const NO_TIMES: &str = "This log keeps no time for its lines, so it can't be cut by time. Clear From and Until.";

/// An RFC 3339 time (`2026-12-24T11:02:03.5+01:00`; the seconds may be left out) in seconds
/// since 1970. No zone: None, since nobody could say which one was meant.
pub fn stamp(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    if !text.is_ascii() || b.len() < 17 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| text.get(r).filter(|s| s.bytes().all(|c| c.is_ascii_digit()))?.parse::<i64>().ok();
    let (year, month, day, hour, minute) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?);
    let (mut at, mut secs) = (16, 0.0);
    if b[16] == b':' {
        secs = n(17..19)? as f64;
        at = 19;
        if b.get(19) == Some(&b'.') {
            at = 20 + b[20..].iter().take_while(|c| c.is_ascii_digit()).count();
            secs += format!("0{}", &text[19..at]).parse::<f64>().ok().filter(|_| at > 20)?;
        }
    }
    let zone = &b[at..];
    let offset = match zone {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => (n(at + 1..at + 3)? * 3600 + n(at + 4..at + 6)? * 60) * if *sign == b'-' { -1 } else { 1 },
        _ => return None,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let in_month = *days.get(usize::try_from(month - 1).ok()?)?;
    if !(1..=in_month).contains(&day) || hour > 23 || minute > 59 || secs >= 61.0 {
        return None;
    }
    // Days since 1970, counting years from March so a leap day is a year's last.
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let before = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    Some((before * 86_400 + hour * 3600 + minute * 60 - offset) as f64 + secs)
}

/// What a person wrote in From or Until, as seconds since 1970: a span back from `now`
/// (`42m`, `1h30m`, `2d`) or a date with time and zone. Empty: no bound.
pub fn when(text: &str, now: f64) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(at) = stamp(text) {
        return Ok(Some(at));
    }
    let bad = || format!("'{}' is no time. {WHEN}", text.chars().take(40).collect::<String>());
    let (mut back, mut digits) = (0.0, String::new());
    for c in text.chars() {
        let unit = match c {
            '0'..='9' if digits.len() < 8 => {
                digits.push(c);
                continue;
            }
            's' => 1.0,
            'm' => 60.0,
            'h' => 3600.0,
            'd' => 86_400.0,
            _ => return Err(bad()),
        };
        back += digits.parse::<f64>().map_err(|_| bad())? * unit;
        digits.clear();
    }
    if !digits.is_empty() {
        return Err(bad());
    }
    Ok(Some((now - back).max(0.0)))
}

/// The part of a log to read, both ends optional.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Span {
    pub since: Option<f64>,
    pub until: Option<f64>,
}

impl Span {
    /// `since` and `until` as the person wrote them, checked: a wrong one reads nothing.
    pub fn checked(since: &str, until: &str, now: f64) -> Result<Span, String> {
        let span = Span { since: when(since, now)?, until: when(until, now)? };
        match (span.since, span.until) {
            (Some(since), Some(until)) if since >= until => Err("From is not before Until, so no line fits.".into()),
            _ => Ok(span),
        }
    }

    pub fn is_all(&self) -> bool {
        *self == Span::default()
    }
}

/// One line as the tab shows it. `timed` false: its log keeps no times, `at` is when it was read.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub at: f64,
    pub timed: bool,
    pub stream: &'static str,
    pub text: String,
}

impl Line {
    pub fn json(&self) -> Value {
        let mut out = json!({"at": self.at, "stream": self.stream, "text": self.text});
        if !self.timed {
            out["timed"] = false.into();
        }
        out
    }

    /// `raw` as the engine printed it: `<time> <text>`, or a line of the engine's own.
    fn stamped(raw: &str, stream: &'static str, now: f64) -> Line {
        let (head, rest) = raw.split_once(' ').unwrap_or((raw, ""));
        match stamp(head) {
            Some(at) => Line { at, timed: true, stream, text: shown(&whole(rest, at)) },
            None => Line { at: now, timed: false, stream, text: shown(raw) },
        }
    }
}

/// `text` of the line of `at` without the times inside it: a line that reached the engine in
/// pieces (a long one, or one with a break in it) is given with a time before each piece, stuck to
/// the piece before (seen live: eight in a line of 40,000 letters). A program's own time stays: it
/// was written before the engine got its piece, so it is older than the engine's time before it.
/// After a space or a sign like `=`, where a program's times stand, only the next moment counts:
/// a time to come (`expires=`) stays too.
fn whole(text: &str, at: f64) -> std::borrow::Cow<'_, str> {
    static PIECE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{9}(?:Z|[+-]\d\d:\d\d)) ").expect("a time"));
    let mut last = at;
    PIECE.replace_all(text, |found: &regex::Captures| {
        let before = text[..found.get(0).map_or(0, |m| m.start())].chars().next_back();
        let apart = before.is_none_or(|c| c.is_whitespace() || "=:,;\"'[({<|".contains(c));
        match stamp(&found[1]) {
            Some(piece) if piece >= last && piece - last < if apart { 1.0 } else { 60.0 } => {
                last = piece;
                String::new()
            }
            _ => found[0].to_string(),
        }
    })
}

/// A line as the screen and a saved file have it: no escape codes, no secrets or personal data.
pub fn shown(raw: &str) -> String {
    crate::api::privacy::scrub(&plain_terminal_text(raw))
}

/// `podman logs`, with each line's time if `times`, for the last `tail` lines (None: all) within `span`.
fn log_args(container: &str, tail: Option<usize>, span: Span, times: bool) -> Vec<String> {
    let mut args = vec!["logs".to_string()];
    if times {
        args.push("--timestamps".into());
    }
    if let Some(tail) = tail {
        args.extend(["--tail".into(), tail.to_string()]);
    }
    for (flag, at) in [("--since", span.since), ("--until", span.until)] {
        if let Some(at) = at {
            args.extend([flag.to_string(), format!("{at:.3}")]);
        }
    }
    args.push(container.to_string());
    args
}

/// The engine when it can answer a log read now; it is never woken for one.
fn awake(engine: Option<&dyn Engine>) -> Result<&dyn Engine, String> {
    let engine = engine.ok_or(vm_logs::STOPPED)?;
    match engine.state() {
        EngineState::Ready | EngineState::Starting => Ok(engine),
        EngineState::Refused { reason, fix } => Err(format!("The sandbox VM can't run here: {reason}. Fix: {fix}.")),
        EngineState::Stale => Err("The sandbox VM is out of date: update it in Settings.".into()),
        EngineState::Absent | EngineState::Sleeping | EngineState::Stopping => Err(vm_logs::STOPPED.into()),
    }
}

/// A container's last `tail` lines within `span`, its two streams in the order they were
/// written. `after` (what [`read_on`] answered before) leaves out the lines already given.
pub fn read_container(engine: Option<&dyn Engine>, row: &ContainerRow, tail: usize, span: Span, after: Option<f64>) -> Result<Vec<Line>, String> {
    let engine = awake(engine)?;
    let now = paths::now();
    // The engine reads from the last line's millisecond on; its own lines are dropped below.
    let from = Span { since: after.map(|at| at - 0.001).or(span.since), until: span.until };
    let job = JobSpec { program: "podman".into(), args: log_args(&row.container, Some(tail), from, true), cwd: None, env: Vec::new(), timeout: vm_logs::TIMEOUT };
    let op = OperationKey(format!("logs-{}", crate::api::uuid4()));
    let out = engine.run(&op, &OwnerKey::new(row.conv_id.as_str(), row.conv_id.as_str()), &job).map_err(|error| error.to_string())?;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.exit_code != 0 && stdout.is_empty() {
        return Err(shown(stderr.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("The engine could not read this log.")));
    }
    let mut lines: Vec<Line> = stdout.lines().map(|l| Line::stamped(l, "stdout", now)).chain(stderr.lines().map(|l| Line::stamped(l, "stderr", now))).collect();
    // A stable sort: lines of one moment keep their order.
    lines.sort_by(|a, b| a.at.total_cmp(&b.at));
    if let Some(after) = after {
        lines.retain(|l| !l.timed || l.at > after + 1e-6);
    }
    Ok(lines)
}

/// Where the next read goes on: after the last line that has a time, else where this one did.
pub fn read_on(lines: &[Line], before: Option<f64>, began: f64) -> f64 {
    lines.iter().rev().find(|l| l.timed).map(|l| l.at).or(before).unwrap_or(began)
}

// ── the dashboard's `sandbox_logs(row_id, cursor, limit)` ───────────────────────────────

pub const PANEL_LIMIT_DEFAULT: usize = 500;
pub const PANEL_LIMIT_MAX: usize = 5000;
pub const FOREIGN_CURSOR: &str = "This cursor was not issued for this row; ask again without one.";

/// What a panel row id names: `app:<chat>/<name>`, `run:<chat>/<session id>`, a stack's or a
/// Kubernetes-file pod's own row (`stack:<chat>/<project>`, `pod:<chat>/<pod>`; with `/<service>`
/// after it that one container), else a container by its inventory id, its container name,
/// `<group>/<service>` or a lone group.
enum Target {
    Program { conv_id: String, kind: &'static str, name: String },
    Container(ContainerRow),
    /// Two or more containers of one stack or pod.
    Group(Vec<ContainerRow>),
}

impl Target {
    fn conv_id(&self) -> &str {
        match self {
            Target::Program { conv_id, .. } => conv_id,
            Target::Container(row) => &row.conv_id,
            Target::Group(rows) => rows.first().map_or("", |row| row.conv_id.as_str()),
        }
    }
}

fn target(inv: Option<&Inventory>, rows: &[ContainerRow], row_id: &str) -> Option<Target> {
    for (prefix, kind) in [("app:", "app"), ("run:", "run")] {
        if let Some(rest) = row_id.strip_prefix(prefix) {
            let (conv_id, name) = rest.split_once('/')?;
            return paths::valid_conv(conv_id).ok().filter(|_| !name.is_empty()).map(|conv_id| Target::Program { conv_id, kind, name: name.to_string() });
        }
    }
    for (prefix, kind) in [("stack:", "stack"), ("pod:", "kube")] {
        if let Some(rest) = row_id.strip_prefix(prefix) {
            let mut words = rest.splitn(3, '/');
            let (chat, group, service) = (words.next().filter(|chat| !chat.is_empty())?, words.next()?, words.next());
            let mut found: Vec<ContainerRow> = rows.iter().filter(|r| r.conv_id == chat && r.kind == kind && r.name == group && service.is_none_or(|s| r.service == s)).cloned().collect();
            return match found.len() {
                0 => None,
                1 => found.pop().map(Target::Container),
                _ => Some(Target::Group(found)),
            };
        }
    }
    let by_id = inv.and_then(|inv| inv.snapshot("service")).and_then(|snap| snap.rows.into_iter().find(|r| r.id == row_id)).map(|r| r.name);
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

/// The value inside a cursor this row issued (`o<offset>` or `s<since>`, one `<since>` per
/// container of a group with `:` between them); anything else is refused.
fn cursor_value(row_id: &str, cursor: &str, mark: char) -> Result<Option<String>, ()> {
    if cursor.is_empty() {
        return Ok(None);
    }
    let value = cursor.strip_prefix(&tag(row_id)).and_then(|rest| rest.strip_prefix('.')).and_then(|rest| rest.strip_prefix(mark)).ok_or(())?;
    let digits = !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || (mark == 's' && matches!(c, '.' | ':')));
    if digits { Ok(Some(value.to_string())) } else { Err(()) }
}

/// [`panel_logs_within`] for the whole log.
#[cfg(test)]
async fn panel_logs(inv: &Inventory, engine: Option<&dyn Engine>, caller_conv: &str, row_id: &str, cursor: &str, limit: usize) -> Value {
    panel_logs_within(inv, engine, caller_conv, row_id, cursor, limit, "", "").await
}

/// `sandbox_logs(row_id, cursor='', limit=500, since='', until='')` for the dashboard. No cursor:
/// the end (the last `limit` lines); a cursor this row issued: only what came after.
/// `caller_conv` (when the tab is a chat's) refuses another chat's row. `since` and `until`, as
/// the person wrote them ([`when`]), take a part of the log. Answers `SandboxReply<SandboxPage<
/// SandboxLogLine>>` plus `restarted` and `running`.
#[allow(clippy::too_many_arguments)]
pub async fn panel_logs_within(inv: &Inventory, engine: Option<&dyn Engine>, caller_conv: &str, row_id: &str, cursor: &str, limit: usize, since: &str, until: &str) -> Value {
    use super::panel::refusal;
    let rows = container_rows(inv);
    let Some(target) = target(Some(inv), &rows, row_id) else {
        return refusal("not_found", format!("No app, run or container '{row_id}'."), None);
    };
    if !caller_conv.is_empty() && target.conv_id() != caller_conv {
        return refusal("forbidden", "This row belongs to another chat.".into(), Some("Open the Sandbox tab from that chat."));
    }
    let mark = if matches!(target, Target::Program { .. }) { 'o' } else { 's' };
    let Ok(value) = cursor_value(row_id, cursor, mark) else {
        return refusal("invalid", FOREIGN_CURSOR.into(), None);
    };
    let span = match Span::checked(since, until, paths::now()) {
        Ok(span) => span,
        Err(error) => return refusal("invalid", error, None),
    };
    let limit = if limit == 0 { PANEL_LIMIT_DEFAULT } else { limit.min(PANEL_LIMIT_MAX) };
    let read = match &target {
        Target::Program { conv_id, kind, name } => read_program(conv_id, kind, name, value.as_deref(), span).await,
        Target::Container(row) => read_row(engine, row, value.as_deref(), limit, span),
        Target::Group(rows) => read_group(engine, rows, value.as_deref(), limit, span),
    };
    let mut part = match read {
        Ok(part) => part,
        Err(error) => return refusal(read_code(&error), error, None),
    };
    if value.is_none() {
        part.lines.drain(..part.lines.len().saturating_sub(limit));
    }
    json!({
        // Logs carry no revision of their own.
        "ok": true, "generation": 0, "items": part.lines.iter().map(Line::json).collect::<Vec<_>>(),
        "next_cursor": format!("{}.{mark}{}", tag(row_id), part.next),
        "restarted": part.restarted, "running": part.running,
    })
}

/// The refusal code for a read's error.
fn read_code(error: &str) -> &'static str {
    match error {
        vm_logs::STOPPED => "disconnected",
        NO_TIMES => "invalid",
        _ => "unknown",
    }
}

/// What one read of one row gave; `next` goes back in as `value` for what comes after.
pub struct Part {
    pub lines: Vec<Line>,
    pub next: String,
    pub restarted: bool,
    pub running: bool,
}

/// A container row's lines: its end, or what came after `value` (an earlier `next`).
pub fn read_row(engine: Option<&dyn Engine>, row: &ContainerRow, value: Option<&str>, limit: usize, span: Span) -> Result<Part, String> {
    let (began, after) = (paths::now(), value.and_then(|v| v.parse::<f64>().ok()));
    // What is new is given whole, up to the most one answer holds.
    let tail = if after.is_some() { PANEL_LIMIT_MAX } else { limit };
    let lines = read_container(engine, row, tail, span, after)?;
    let next = format!("{:.6}", read_on(&lines, after, began));
    Ok(Part { lines, next, restarted: false, running: row.running })
}

/// Every container of a stack or pod, read side by side (one after the other took longer than
/// the tab waits) and put in the order of their times; each line starts with its service.
fn read_group(engine: Option<&dyn Engine>, rows: &[ContainerRow], value: Option<&str>, limit: usize, span: Span) -> Result<Part, String> {
    let places: Vec<&str> = value.map(|v| v.split(':').collect()).unwrap_or_default();
    // A service that came or went since moved the places: all go on from the earliest one.
    let time = |place: &str| place.parse::<f64>().unwrap_or(0.0);
    let earliest = places.iter().copied().min_by(|a, b| time(a).total_cmp(&time(b)));
    let parts: Vec<Result<Part, String>> = std::thread::scope(|scope| {
        let reads: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let place = if places.len() == rows.len() { Some(places[i]) } else { earliest };
                scope.spawn(move || read_row(engine, row, place, limit, span))
            })
            .collect();
        reads.into_iter().map(|read| read.join().unwrap_or_else(|_| Err("Reading this log stopped unexpectedly.".into()))).collect()
    });
    let (mut lines, mut next, mut running) = (Vec::new(), Vec::new(), false);
    for (row, part) in rows.iter().zip(parts) {
        let part = part?;
        lines.extend(part.lines.into_iter().map(|line| Line { text: format!("{} | {}", row.service, line.text), ..line }));
        next.push(part.next);
        running |= part.running;
    }
    lines.sort_by(|a, b| a.at.total_cmp(&b.at));
    Ok(Part { lines, next: next.join(":"), restarted: false, running })
}

/// An app's or a run's lines, the same way. Its log keeps no times, so a span is refused.
pub async fn read_program(conv_id: &str, kind: &str, name: &str, value: Option<&str>, span: Span) -> Result<Part, String> {
    if !span.is_all() {
        return Err(NO_TIMES.into());
    }
    let offset = value.map_or(-1, |v| v.parse().unwrap_or(-1));
    let out = sandbox_logs_with(conv_id, name, kind, "", offset, "", &[], None).await;
    if out["ok"] != true {
        return Err(out["error"].as_str().unwrap_or_default().to_string());
    }
    let at = paths::now();
    let lines = out["text"].as_str().unwrap_or_default().lines().map(|line| Line { at, timed: false, stream: "stdout", text: shown(line) }).collect();
    Ok(Part { lines, next: out["next"].to_string(), restarted: out["restarted"] == true, running: out["running"] == true })
}

// ── `sandbox_log_save(row_id, options)`: a log in a file the person picks ─────────────

/// The longest piece of one line held at a time; a longer line is written in pieces.
const LINE_BYTES: u64 = 1 << 20;
const NO_WINDOW: &str = "No window to open the save box from.";

/// What a save wrote.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub lines: u64,
    pub bytes: u64,
    /// The last line as written: a failed read's own words.
    last: String,
}

/// Copies a log line by line, each as the screen shows it ([`shown`]); one line is in memory
/// at a time. `times`: each line starts with the engine's time.
pub fn write_log(from: impl Read, to: impl Write, times: bool) -> io::Result<Saved> {
    let (mut from, mut to, mut out) = (io::BufReader::new(from), io::BufWriter::new(to), Saved::default());
    let (mut raw, mut starts) = (Vec::new(), true);
    loop {
        raw.clear();
        if (&mut from).take(LINE_BYTES).read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        let ended = raw.last() == Some(&b'\n');
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\n', '\r']);
        let (head, rest) = line.split_once(' ').unwrap_or((line, ""));
        let mut text = match stamp(head).filter(|_| times && starts) {
            Some(at) => format!("{head} {}", shown(&whole(rest, at))),
            None => shown(line),
        };
        out.lines += u64::from(starts);
        out.last.clone_from(&text);
        if ended {
            text.push('\n');
        }
        to.write_all(text.as_bytes())?;
        out.bytes += text.len() as u64;
        starts = ended;
    }
    to.flush()?;
    Ok(out)
}

/// Fills `dest` through a file beside it, so a save that fails leaves what was there.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn to_file(dest: &Path, fill: impl FnOnce(&std::fs::File) -> Result<Saved, String>) -> Result<Saved, String> {
    let part = dest.with_file_name(format!(".{}.part", crate::api::uuid4()));
    let why = |error: io::Error| format!("The file could not be written: {error}");
    let file = std::fs::File::create(&part).map_err(why)?;
    let filled = fill(&file);
    drop(file);
    let done = filled.and_then(|saved| std::fs::rename(&part, dest).map(|()| saved).map_err(why));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// A container's log from the engine into `dest`. Both streams go through one pipe, so their
/// lines keep the order they were written in, and nothing but one line is held here. Without
/// `times` the engine is asked for none: it puts a line's pieces together itself.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn save_container(podman: &EngineCmd, container: &str, span: Span, times: bool, dest: &Path) -> Result<Saved, String> {
    let why = |error: io::Error| format!("The engine's log could not be read: {error}");
    to_file(dest, |file| {
        let (reader, writer) = io::pipe().map_err(why)?;
        let mut cmd = podman.command(&log_args(container, None, span, times));
        cmd.stdin(std::process::Stdio::null()).stdout(writer.try_clone().map_err(why)?).stderr(writer);
        let mut child = cmd.spawn().map_err(why)?;
        drop(cmd); // it holds the pipe's writing end: the read would never end
        let saved = write_log(reader, file, times);
        if saved.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(why)?;
        let saved = saved.map_err(|error| format!("The file could not be written: {error}"))?;
        if status.success() { Ok(saved) } else { Err(format!("The engine stopped reading this log: {}", saved.last)) }
    })
}

/// A run's kept output as one stream, page by page.
struct RunPages {
    conv_id: String,
    name: String,
    next: u64,
    page: io::Cursor<Vec<u8>>,
}

impl Read for RunPages {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let got = self.page.read(buf)?;
        if got > 0 || buf.is_empty() {
            return Ok(got);
        }
        let out = super::output(&self.conv_id, &self.name, i64::try_from(self.next).unwrap_or(i64::MAX));
        let next = out["next_offset"].as_u64().unwrap_or(self.next);
        if out["ok"] != true || next <= self.next {
            return Ok(0);
        }
        self.next = next;
        self.page = io::Cursor::new(out["output"].as_str().unwrap_or_default().as_bytes().to_vec());
        self.page.read(buf)
    }
}

/// What a save writes.
enum Source {
    Container { podman: EngineCmd, container: String, span: Span, hold: Option<Box<dyn std::any::Any + Send>> },
    File(PathBuf),
    Run(RunPages),
    /// The lines on screen, as the page wrote them.
    Shown(String),
}

impl Source {
    #[allow(clippy::disallowed_methods)] // called in spawn_blocking
    fn write(self, times: bool, dest: &Path) -> Result<Saved, String> {
        let why = |error: io::Error| format!("The file could not be written: {error}");
        match self {
            Source::Container { podman, container, span, hold } => {
                let saved = save_container(&podman, &container, span, times, dest);
                drop(hold); // the machine may sleep again
                saved
            }
            Source::File(log) => {
                let from = std::fs::File::open(log).map_err(|_| NO_SAVED_OUTPUT.to_string())?;
                to_file(dest, |to| write_log(from, to, false).map_err(why))
            }
            Source::Run(pages) => to_file(dest, |to| write_log(pages, to, false).map_err(why)),
            Source::Shown(text) => to_file(dest, |to| write_log(text.as_bytes(), to, false).map_err(why)),
        }
    }
}

/// `name` as a file name for the save box.
fn file_name(name: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || "._- ".contains(c) { c } else { '-' }).take(80).collect();
    let safe = safe.trim_matches(['.', ' ', '-']);
    format!("{}.log", if safe.is_empty() { "sandbox" } else { safe.strip_suffix(".log").unwrap_or(safe) })
}

/// The saves under way and the ended ones nobody asked about yet: `{id, state, path, lines, bytes, error}`.
static SAVES: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Default::default);

fn saves() -> std::sync::MutexGuard<'static, HashMap<String, Value>> {
    SAVES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `sandbox_log_save(row_id, options)`: asks the person for a file and writes the row's whole
/// log there. `options`: `times`, `since`, `until`, `name` (the file name to suggest) and
/// `lines` (write these shown lines instead). Answers `{job}` at once, since the save box may
/// stay open for minutes; `options {job}` asks how it goes. `asking`: the tab's chat, or "".
pub async fn save(inv: Option<Arc<Inventory>>, asking: &str, row_id: &str, options: &Value) -> Value {
    use super::panel::refusal;
    if let Some(id) = options["job"].as_str() {
        let mut saves = saves();
        let Some(job) = saves.get(id).cloned() else { return refusal("not_found", format!("No save '{id}'."), None) };
        if job["state"] != "running" {
            saves.remove(id);
        }
        return json!({"ok": true, "job": job});
    }
    let word = |key: &str| options[key].as_str().unwrap_or_default().to_string();
    let (source, name) = match save_source(inv.as_deref(), asking, row_id, options).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let suggested = file_name(&Some(word("name")).filter(|n| !n.is_empty()).unwrap_or(name));
    let times = options["times"] == true;
    let id = crate::api::uuid4();
    let running = json!({"id": id, "state": "running"});
    saves().insert(id.clone(), running.clone());
    tokio::spawn(async move {
        let mut job = finish_save(source, times, &suggested).await;
        job["id"] = json!(id);
        saves().insert(id, job);
    });
    json!({"ok": true, "job": running})
}

/// The save box, then the writing; how it ended.
async fn finish_save(source: Source, times: bool, suggested: &str) -> Value {
    use crate::port_window::pick;
    let failed = |error: String| json!({"state": "failed", "error": error});
    let picked = pick::dialog(json!([pick::SAVE, "", false, suggested, ["Log files (*.log;*.txt)", pick::ALL_FILES]])).await;
    let Some(picked) = picked else { return failed(NO_WINDOW.into()) };
    let Some(path) = picked.into_iter().next() else { return json!({"state": "cancelled"}) };
    let dest = PathBuf::from(&path);
    match tokio::task::spawn_blocking(move || source.write(times, &dest)).await {
        Ok(Ok(saved)) => json!({"state": "done", "path": path, "lines": saved.lines, "bytes": saved.bytes}),
        Ok(Err(error)) => failed(error),
        Err(error) => failed(error.to_string()),
    }
}

/// What `row_id` and `options` name, checked before the save box opens, and its own name.
async fn save_source(inv: Option<&Inventory>, asking: &str, row_id: &str, options: &Value) -> Result<(Source, String), Value> {
    use super::panel::refusal;
    if let Some(lines) = options["lines"].as_array() {
        let text: String = lines.iter().filter_map(Value::as_str).flat_map(|line| [line, "\n"]).collect();
        return Ok((Source::Shown(text), "logs".into()));
    }
    let rows = inv.map(container_rows).unwrap_or_default();
    let target = target(inv, &rows, row_id).ok_or_else(|| refusal("not_found", format!("No app, run or container '{row_id}'."), None))?;
    if !asking.is_empty() && target.conv_id() != asking {
        return Err(refusal("forbidden", "This row belongs to another chat.".into(), Some("Open the Sandbox tab from that chat.")));
    }
    let word = |key: &str| options[key].as_str().unwrap_or_default();
    let span = Span::checked(word("since"), word("until"), paths::now()).map_err(|error| refusal("invalid", error, None))?;
    let read = |error: String| refusal(read_code(&error), error, None);
    if matches!(target, Target::Program { .. }) && !span.is_all() {
        return Err(read(NO_TIMES.into()));
    }
    match target {
        Target::Container(row) => {
            let engine = super::vm::production_for(&row.conv_id);
            let engine = awake(engine.as_deref()).map_err(read)?;
            let podman = super::vm::box_podman(&row.conv_id).map_err(read)?;
            let name = if row.service.is_empty() { row.name.clone() } else { format!("{}-{}", row.name, row.service) };
            Ok((Source::Container { podman, container: row.container, span, hold: engine.hold() }, name))
        }
        Target::Group(_) => Err(refusal("invalid", "Choose one service: a log is saved for one container at a time.".into(), None)),
        Target::Program { conv_id, kind: "run", name } => Ok((Source::Run(RunPages { conv_id, name: name.clone(), next: 0, page: io::Cursor::default() }), name)),
        Target::Program { conv_id, name, .. } => {
            let app = name.clone();
            let found = tokio::task::spawn_blocking(move || app_log_file(&paths::sandbox_dir(&conv_id, false)?, running_app(&conv_id, &app), &app));
            let (log, _) = found.await.unwrap_or_else(|error| Err(error.to_string())).map_err(read)?;
            Ok((Source::File(log), name))
        }
    }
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
        assert_eq!(first["items"][0]["text"], "logs --timestamps --tail 500 shop-db-1");
        assert_eq!(first["items"][0]["stream"], "stdout");
        assert_eq!(first["restarted"], false);
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let next = panel_logs(&inv, Some(&fake), "chat-a", "shop/db", &cursor, 500).await;
        let text = next["items"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("logs --timestamps --tail 5000 --since ") && text.ends_with(" shop-db-1"), "{next}");
        // The inventory id and the container name name the same row.
        let by_id = panel_logs(&inv, Some(&fake), "", "a2", "", 500).await;
        assert_eq!(by_id["items"][0]["text"], "logs --timestamps --tail 500 shop-db-1");
        // An app's cursor is a byte offset bound to its row.
        let app = tag("app:chat-a/vite");
        assert_eq!(cursor_value("app:chat-a/vite", &format!("{app}.o18234"), 'o'), Ok(Some("18234".into())));
        assert_eq!(cursor_value("app:chat-a/vite", &format!("{app}.o-1"), 'o'), Err(()));
        assert_eq!(panel_logs(&inv, Some(&fake), "", "nothing", "", 500).await["code"], "not_found");
    }

    #[tokio::test]
    async fn a_stacks_own_row_shows_its_services_lines() {
        let (inv, fake) = (inventory(), FakeEngine::ready());
        let texts = |out: &Value| {
            let mut all: Vec<String> = out["items"].as_array().unwrap_or_else(|| panic!("{out}")).iter().map(|l| l["text"].as_str().unwrap().to_string()).collect();
            all.sort();
            all
        };
        // The id the tab's row has (`rows::chat_rows`), no service picked.
        let first = panel_logs(&inv, Some(&fake), "chat-a", "stack:chat-a/shop", "", 500).await;
        assert_eq!(texts(&first), ["db | logs --timestamps --tail 500 shop-db-1", "web | logs --timestamps --tail 500 shop-web-1"], "{first}");
        // Followed: each service goes on from its own place.
        let cursor = first["next_cursor"].as_str().unwrap();
        assert_eq!(cursor.matches(':').count(), 1, "{cursor}");
        let next = panel_logs(&inv, Some(&fake), "chat-a", "stack:chat-a/shop", cursor, 500).await;
        assert!(texts(&next).iter().all(|text| text.contains(" --tail 5000 --since ")), "{next}");
        // The service the picker names.
        let db = panel_logs(&inv, Some(&fake), "chat-a", "stack:chat-a/shop/db", "", 500).await;
        assert_eq!(texts(&db), ["logs --timestamps --tail 500 shop-db-1"]);
        for gone in ["stack:chat-a/shop/none", "stack:chat-a/other", "stack:chat-b/shop", "stack:/shop", "stack:", "pod:chat-a/shop"] {
            assert_eq!(panel_logs(&inv, Some(&fake), "", gone, "", 500).await["code"], "not_found", "{gone}");
        }
        assert_eq!(panel_logs(&inv, Some(&fake), "chat-b", "stack:chat-a/shop", "", 500).await["code"], "forbidden");
        // A saved file is one container's log.
        assert_eq!(save(Some(inv), "", "stack:chat-a/shop", &json!({})).await["code"], "invalid");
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

    // ── times, spans and saving ──────────────────────────────────────────────────────────

    #[test]
    fn a_time_is_read_with_its_zone() {
        assert_eq!(stamp("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(stamp("2024-02-29T12:00Z"), Some(1_709_208_000.0));
        assert_eq!(stamp("2023-11-14T23:13:20.500000000+01:00"), Some(1_700_000_000.5));
        for bad in ["", "2023-11-14", "2023-11-14T22:13:20", "2023-02-29T00:00:00Z", "2023-13-01T00:00:00Z", "2023-11-14T25:00:00Z", "2023-11-14T22:13:20.Z", "GET /cart HTTP/1.1 200"] {
            assert_eq!(stamp(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn since_and_until_are_checked() {
        let now = 1_700_000_000.0;
        assert_eq!(when("42m", now), Ok(Some(now - 2520.0)));
        assert_eq!(when(" 1h30m ", now), Ok(Some(now - 5400.0)));
        assert_eq!(when("", now), Ok(None));
        for bad in ["42x", "42", "m", "--all", "123456789s", "yesterday"] {
            assert!(when(bad, now).unwrap_err().contains("42m"), "{bad}");
        }
        assert!(Span::checked("5m", "1h", now).is_err(), "From after Until");

        let (inv, fake) = (inventory(), FakeEngine::ready());
        let read = |since: &'static str, until: &'static str| panel_logs_within(&inv, Some(&fake), "", "shop/db", "", 500, since, until);
        assert_eq!(read("42x", "").await["code"], "invalid");
        assert_eq!(fake.executions(), 0, "a wrong time reads nothing");
        let out = read("2023-11-14T22:13:20Z", "2023-11-14T22:14:20Z").await;
        assert_eq!(out["items"][0]["text"], "logs --timestamps --tail 500 --since 1700000000.000 --until 1700000060.000 shop-db-1");
        let app = panel_logs_within(&inv, Some(&fake), "", "app:chat-a/vite", "", 500, "42m", "").await;
        assert_eq!((app["code"].clone(), app["error"].clone()), (json!("invalid"), json!(NO_TIMES)));
    }

    #[test]
    fn a_line_has_the_engines_own_time() {
        let line = Line::stamped("2023-11-14T22:13:20.25Z GET /cart", "stdout", 9.0);
        assert_eq!(line, Line { at: 1_700_000_000.25, timed: true, stream: "stdout", text: "GET /cart".into() });
        assert_eq!(line.json().get("timed"), None);
        let own = Line::stamped("Error: no such container", "stderr", 9.0);
        assert_eq!((own.at, own.timed, own.json()["timed"].clone()), (9.0, false, json!(false)));
        assert_eq!(Line::stamped("2023-11-14T22:13:20Z", "stdout", 9.0).text, "", "an empty line");
        assert_eq!(read_on(&[line, own], None, 5.0), 1_700_000_000.25);
        assert_eq!((read_on(&[], Some(3.0), 5.0), read_on(&[], None, 5.0)), (3.0, 5.0));
    }

    #[test]
    fn a_line_in_pieces_reads_as_one() {
        let text = |raw: &str| Line::stamped(raw, "stdout", 9.0).text;
        let (at, next) = ("2023-11-14T22:13:20.250000001+01:00", "2023-11-14T22:13:20.250400000+01:00");
        assert_eq!(text(&format!("{at} aaa{next} bbb{next} ccc")), "aaabbbccc");
        assert_eq!(text(&format!("{at} Grüße 📚{next} 2")), "Grüße 📚2");
        // A piece may end after a space or a sign.
        assert_eq!(text(&format!("{at} line 7 of {next} 7000")), "line 7 of 7000");
        assert_eq!(text(&format!("{at} a={next} 1 b{next} c")), "a=1 bc");
        // A program's own times: written before the engine got them, or of another moment.
        let (own, later) = ("2023-11-14T22:13:20.249900000+01:00", "2023-11-14T22:13:50.250400000+01:00");
        for own in [format!("{own} up"), format!("done at {own} ok"), format!("ts={own} level=info"), format!("[{own} x]"), format!("expires={later} ok"), "v12022-11-14T22:13:20.250400000Z old".to_string()] {
            assert_eq!(text(&format!("{at} {own}")), own);
        }
        // In a later piece too: older than that piece's time.
        assert_eq!(text(&format!("{at} aaa{next} at 2023-11-14T22:13:20.250300000+01:00 ok")), "aaaat 2023-11-14T22:13:20.250300000+01:00 ok");
        // The saved file has the same words.
        let mut out = Vec::new();
        write_log(format!("{at} aaa{next} bbb\n").as_bytes(), &mut out, true).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{at} aaabbb\n"));
        // Without times the engine is asked for none.
        let all = Span::default();
        assert_eq!(log_args("web", None, all, false), ["logs", "web"]);
        assert_eq!(log_args("web", None, all, true), ["logs", "--timestamps", "web"]);
    }

    /// `count` lines made as they are read: never all in memory.
    struct Many {
        next: u32,
        count: u32,
        line: io::Cursor<Vec<u8>>,
    }

    impl Read for Many {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let got = self.line.read(buf)?;
            if got > 0 || self.next == self.count {
                return Ok(got);
            }
            self.line = io::Cursor::new(format!("line {}\n", self.next).into_bytes());
            self.next += 1;
            self.line.read(buf)
        }
    }

    #[test]
    fn a_long_log_is_written_whole() {
        let dir = sandbox();
        let dest = dir.join("shop-api.log");
        std::fs::write(&dest, "an older save").unwrap();
        let many = Many { next: 0, count: 20_000, line: io::Cursor::default() };
        let saved = to_file(&dest, |to| write_log(many, to, false).map_err(|e| e.to_string())).unwrap();
        let text = std::fs::read_to_string(&dest).unwrap();
        assert_eq!((saved.lines, saved.bytes), (20_000, text.len() as u64));
        assert!(text.starts_with("line 0\nline 1\n") && text.ends_with("line 19999\n"));
        // With times, and a line longer than one piece stays one line.
        let mut out = Vec::new();
        let long = format!("2023-11-14T22:13:20Z {}\nend", "x".repeat(LINE_BYTES as usize + 10));
        assert_eq!(write_log(long.as_bytes(), &mut out, true).unwrap().lines, 2);
        assert_eq!(String::from_utf8(out).unwrap(), long);
        // A save that fails leaves the file and no scrap.
        assert!(to_file(&dest, |_| Err("stopped".into())).is_err());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), text);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "the logs folder and the save");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_secret_is_masked_in_the_file() {
        let raw = "2023-11-14T22:13:20Z login password=hunter22 ok\n\x1b[32mAuthorization: Bearer abcdefgh.12345\x1b[0m\n";
        let mut out = Vec::new();
        write_log(raw.as_bytes(), &mut out, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("hunter22") && !text.contains("abcdefgh") && !text.contains('\x1b'), "{text}");
        assert!(text.starts_with("2023-11-14T22:13:20Z login password="), "{text}");
        // The screen has the same words.
        let screen = Line::stamped(raw.lines().next().unwrap(), "stdout", 0.0).text;
        assert_eq!(text.lines().next().unwrap(), format!("2023-11-14T22:13:20Z {screen}"));
    }

    #[tokio::test]
    async fn a_save_is_checked_before_the_box_opens() {
        let inv = Some(inventory());
        let save = |asking: &'static str, row: &'static str, options: Value| save(inv.clone(), asking, row, Box::leak(Box::new(options)));
        assert_eq!(save("chat-b", "shop/db", json!({})).await["code"], "forbidden");
        assert_eq!(save("", "shop/db", json!({"since": "42x"})).await["code"], "invalid");
        assert_eq!(save("", "app:chat-a/vite", json!({"until": "1m"})).await["error"], NO_TIMES);
        assert_eq!(save("", "nothing", json!({})).await["code"], "not_found");
        assert_eq!(save("", "", json!({"job": "nope"})).await["code"], "not_found");
        // Shown lines need no row; with no window the job says so, once.
        let job = save("", "", json!({"lines": ["a", "b"]})).await["job"]["id"].as_str().unwrap().to_string();
        let began = std::time::Instant::now();
        let ended = loop {
            let out = save("", "", json!({"job": job})).await;
            if out["job"]["state"] != "running" {
                break out;
            }
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "the save still ran after 30 s");
            tokio::task::yield_now().await;
        };
        assert_eq!((ended["job"]["state"].clone(), ended["job"]["error"].clone()), (json!("failed"), json!(NO_WINDOW)));
        assert_eq!(save("", "", json!({"job": job})).await["code"], "not_found");
        assert_eq!(file_name("../shop api:1"), "shop api-1.log");
        assert_eq!(file_name(""), "sandbox.log");
    }
}
