//! Tells the person when a long job ended or a container keeps crashing.
//!
//! - [`judge`] reads one service's events and says what is wrong: died with an error, killed
//!   by its memory cap, crashing again and again, unhealthy, disk or budget nearly full. A stop
//!   someone asked for says nothing. One notice per cause and row, with a count.
//! - [`job_ended`] tells of jobs over [`LONG_JOB_S`]; jobs of one project that run together or
//!   right after each other are one notice, told once none has followed for [`GROUP_GAP`].
//! - [`tell`] keeps every notice for the tab's list and shows it as Ducky's own notification
//!   ([`notify::start_alert`]: this PC only, also while another part of Ducky is in front),
//!   unless the Sandbox tab is in front or the person switched its kind off. Errors stay on.
//! - [`watch_containers`]: the timeline only learns of an end when somebody looks. While
//!   containers run, one thread lists them every [`LOOK_EVERY`] and records the ends.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::events::{self, Draft, Event, Kind, Reason};
use super::inventory::Row;
use super::operations::{Job, JobState};
use super::panel::{refusal, unsupported, utc_ms};
use super::vm::Machine;
use crate::api::Api;
use crate::notify;

type Fields = Map<String, Value>;

/// A job shorter than this ends without a notice.
pub const LONG_JOB_S: f64 = 30.0;
/// A project's next job this soon after its last one belongs to the same notice.
const GROUP_GAP: Duration = Duration::from_secs(5);
/// This many crashes inside [`LOOP_WINDOW_MS`] are a crash loop.
pub const LOOP_COUNT: usize = 3;
pub const LOOP_WINDOW_MS: u64 = 10 * 60_000;
/// The same crash is said aloud again only after this long.
const SAY_AGAIN_MS: u64 = 60 * 60_000;
/// An end this soon after a stop was started is that stop's.
const STOP_MS: u64 = 60_000;
/// Peaks from this share of the cap on are "nearly full".
const NEARLY_FULL: f64 = 0.9;
/// The tab says it is in front every few seconds; without its word for this long it isn't.
const FRONT_FOR: Duration = Duration::from_secs(15);
const KEEP: usize = 100;
/// How often running containers are looked at.
pub const LOOK_EVERY: Duration = Duration::from_secs(30);
/// Looks in a row with nothing running (or the VM asleep) before the thread ends.
const IDLE_LOOKS: u32 = 4;

/// What the person can switch off, by a notice's `kind`; a kind not listed is `job`.
pub const SWITCHES: &[(&str, &str)] = &[
    ("build", "Builds"),
    ("pull", "Image downloads"),
    ("start", "Starts and updates"),
    ("backup", "Backups"),
    ("move", "Moves"),
    ("unhealthy", "Failing health checks"),
    ("full", "Disk or memory nearly full"),
    ("job", "Other long jobs"),
];

fn switch_of(kind: &str) -> &'static str {
    SWITCHES.iter().find(|(id, _)| *id == kind).map_or("job", |(id, _)| id)
}

/// One thing to tell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notice {
    pub chat: String,
    /// The row it is about; empty = none.
    pub row: String,
    /// `build`, `pull`, `backup`, `move`, `crash`, … : what a switch turns off.
    pub kind: &'static str,
    pub text: String,
    pub error: bool,
}

/// A notice as the tab lists it.
#[derive(Clone, Debug, Serialize)]
pub struct Kept {
    pub id: u64,
    pub chat: String,
    pub row: String,
    pub kind: &'static str,
    pub text: String,
    pub error: bool,
    /// How often its cause happened.
    pub count: usize,
    pub first_ms: u64,
    pub at_ms: u64,
    /// The job a click opens (`sandbox_jobs`' id); empty = none.
    pub job: String,
    #[serde(skip)]
    said_ms: u64,
    #[serde(skip)]
    looping: bool,
}

/// What [`judge`] made of the newest event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Judged {
    pub notice: Notice,
    pub count: usize,
    pub looping: bool,
}

/// One ended job, waiting for the others of its project.
#[derive(Clone, Debug)]
struct Done {
    id: u64,
    verb: String,
    resource: String,
    failed: Option<String>,
    seconds: f64,
}

#[derive(Default)]
struct Group {
    /// Waiting or running now.
    live: usize,
    ended: Vec<Done>,
    /// Rises with each end: only the newest one's timer closes the group.
    turn: u64,
}

#[derive(Default)]
struct Book {
    kept: VecDeque<Kept>,
    next: u64,
    /// Per (chat, project): the jobs not told yet.
    groups: HashMap<(String, String), Group>,
    front: Option<Instant>,
    off: HashSet<String>,
}

impl Book {
    fn in_front(&self) -> bool {
        self.front.is_some_and(|at| at.elapsed() < FRONT_FOR)
    }

    /// Keep `notice`; true when it is said aloud. `judged`: a crash, with its own count.
    fn keep(&mut self, notice: &Notice, judged: Option<(usize, bool)>, job: &str, now: u64) -> bool {
        let same = self.kept.iter().position(|k| k.chat == notice.chat && k.row == notice.row && k.kind == notice.kind);
        let before = same.and_then(|at| self.kept.remove(at));
        let (count, looping) = judged.unwrap_or((before.as_ref().map_or(1, |k| k.count + 1), false));
        let news = match (&before, judged) {
            (None, _) | (_, None) => true,
            // The same crash: aloud when it turns into a loop, or after a long quiet time.
            (Some(k), Some(_)) => (looping && !k.looping) || now.saturating_sub(k.said_ms) >= SAY_AGAIN_MS,
        };
        self.next += 1;
        self.kept.push_back(Kept {
            id: self.next,
            chat: notice.chat.clone(),
            row: notice.row.clone(),
            kind: notice.kind,
            text: notice.text.clone(),
            error: notice.error,
            count,
            first_ms: before.as_ref().map_or(now, |k| k.first_ms),
            at_ms: now,
            job: job.into(),
            said_ms: if news { now } else { before.as_ref().map_or(now, |k| k.said_ms) },
            // A loop that slides below the count for a moment is still that loop.
            looping: looping || before.is_some_and(|k| k.looping && now.saturating_sub(k.at_ms) < LOOP_WINDOW_MS),
        });
        while self.kept.len() > KEEP {
            self.kept.pop_front();
        }
        news && !self.in_front() && (notice.error || !self.off.contains(switch_of(notice.kind)))
    }

    fn started(&mut self, chat: &str, project: &str) {
        self.groups.entry((chat.into(), project.into())).or_default().live += 1;
    }

    /// A job ended (None: cancelled, nothing to say about it). The turn to [`Book::close`] the
    /// group with, once none of its jobs waits or runs.
    fn ended(&mut self, chat: &str, project: &str, done: Option<Done>) -> Option<u64> {
        let group = self.groups.entry((chat.into(), project.into())).or_default();
        group.live = group.live.saturating_sub(1);
        group.ended.extend(done);
        group.turn += 1;
        (group.live == 0).then_some(group.turn)
    }

    /// The one notice for a project's jobs and the job a click opens; None when another job
    /// followed, or none of them took long.
    fn close(&mut self, chat: &str, project: &str, turn: u64) -> Option<(Notice, String)> {
        let key = (chat.to_string(), project.to_string());
        self.groups.get(&key).filter(|g| g.live == 0 && g.turn == turn)?;
        let all = self.groups.remove(&key)?.ended;
        if !all.iter().any(|d| d.seconds >= LONG_JOB_S) {
            return None;
        }
        let failed: Vec<&Done> = all.iter().filter(|d| d.failed.is_some()).collect();
        let shown = failed.first().copied().or(all.last())?;
        let kind = kind_of(&shown.verb);
        // A chat's lone containers have the chat's id for a project: nothing to show a person.
        let place = if project == chat { String::new() } else { format!(" in {project}") };
        let text = match (all.len(), failed.len()) {
            (1, 0) => format!("{} {} finished", title_of(&shown.verb), shown.resource),
            (1, _) => format!("{} {} failed{}", title_of(&shown.verb), shown.resource, where_it_failed(shown.failed.as_deref().unwrap_or_default())),
            (n, 0) => format!("{n} jobs finished{place}"),
            (n, bad) => {
                let names: Vec<String> = failed.iter().take(3).map(|d| format!("{} {}", title_of(&d.verb).to_lowercase(), d.resource)).collect();
                format!("{bad} of {n} jobs failed{place}: {}", names.join(", "))
            }
        };
        // Jobs of several kinds answer to the switch for the rest.
        let kind = if all.iter().all(|d| kind_of(&d.verb) == kind) { kind } else { "job" };
        let row = if all.len() == 1 { shown.resource.clone() } else if project == chat { String::new() } else { project.to_string() };
        Some((Notice { chat: chat.into(), row, kind, text, error: !failed.is_empty() }, shown.id.to_string()))
    }

    fn list(&self, chat: Option<&str>) -> Vec<Value> {
        self.kept.iter().rev().filter(|k| chat.is_none_or(|chat| k.chat == chat)).map(|k| json!(k)).collect()
    }

    fn switches(&self) -> Vec<Value> {
        SWITCHES.iter().map(|(id, label)| json!({"id": id, "label": label, "on": !self.off.contains(*id)})).collect()
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Default::default);

fn book() -> MutexGuard<'static, Book> {
    BOOK.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

// ── the switches' setting ──────────────────────────────────────────────────

/// `{<switch>: bool}`; a switch it doesn't name is on.
const SETTING: &str = "sandbox_notices";

fn off_in(saved: &Fields) -> HashSet<String> {
    saved.iter().filter(|(id, on)| **on == false && SWITCHES.iter().any(|(known, _)| known == id)).map(|(id, _)| id.clone()).collect()
}

/// The saved switches count from now (`settings::take_effect`: at start-up and after a save).
pub fn set_switches(saved: &Fields) {
    book().off = off_in(saved);
}

async fn read_switches(api: &Api) -> Result<(), String> {
    let saved = crate::api::settings::load(api).await?;
    set_switches(saved.get(SETTING).as_object().unwrap_or(&Fields::new()));
    Ok(())
}

// ── telling ────────────────────────────────────────────────────────────────

/// Tell the person one thing. Callers with a job of their own (a backup, a move) decide whether
/// it took long enough ([`LONG_JOB_S`]).
pub fn tell(notice: Notice) {
    say(&notice, None, "");
}

/// A job that is in no journal (a backup, a move, a build) ended after `seconds`: told when it
/// ran for [`LONG_JOB_S`]. `what` names it ("Backup of db"), `error` why it failed.
pub fn long_job(chat: &str, kind: &'static str, what: &str, seconds: f64, error: Option<&str>) {
    if let Some(notice) = long_job_notice(chat, kind, what, seconds, error) {
        tell(notice);
    }
}

fn long_job_notice(chat: &str, kind: &'static str, what: &str, seconds: f64, error: Option<&str>) -> Option<Notice> {
    let text = match error {
        _ if seconds < LONG_JOB_S => return None,
        None => format!("{what} is done"),
        Some(why) => format!("{what} failed: {}", why.lines().next().unwrap_or_default().chars().take(200).collect::<String>()),
    };
    Some(Notice { chat: chat.into(), row: String::new(), kind, text, error: error.is_some() })
}

fn say(notice: &Notice, judged: Option<(usize, bool)>, job: &str) {
    let aloud = book().keep(notice, judged, job, now_ms());
    if !aloud || cfg!(test) {
        return;
    }
    // `start_alert`, not `alert`: container and project names stay on this PC, and the person
    // may be in another part of Ducky.
    let target = if job.is_empty() { format!("row:{}/{}", notice.chat, notice.row) } else { format!("job:{job}") };
    notify::start_alert(notify::Alert {
        status: "Sandbox".into(),
        detail: notice.text.clone(),
        level: if notice.error { "error" } else { "info" }.into(),
        kind: "sandbox".into(),
        target_id: target,
        ..notify::Alert::default()
    });
}

/// `Operations` took a job of this owner on; [`job_ended`] follows for each.
pub fn job_started(chat: &str, project: &str) {
    book().started(chat, project);
}

/// `Operations` ended `job`, which ran for `seconds`.
pub fn job_ended(job: &Job, verb: &str, seconds: f64) {
    let failed = match &job.state {
        JobState::Succeeded => None,
        JobState::Failed(why) => {
            let stderr = job.outcome.as_ref().map(|o| o.stderr.as_str()).unwrap_or_default();
            Some(format!("{why}\n{stderr}"))
        }
        // Cancelled by someone, or not known: nothing to tell, but the group may be complete.
        _ => return end_group(job, None),
    };
    end_group(job, Some(Done { id: job.id, verb: verb.into(), resource: job.resource.clone(), failed, seconds }));
}

#[allow(clippy::disallowed_methods)] // its own thread: the sleep holds nothing up
fn end_group(job: &Job, done: Option<Done>) {
    let (chat, project) = (job.owner.chat.clone(), job.owner.sandbox.clone());
    let Some(turn) = book().ended(&chat, &project, done) else { return };
    if cfg!(test) {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(GROUP_GAP);
        let told = book().close(&chat, &project, turn);
        if let Some((notice, id)) = told {
            say(&notice, None, &id);
        }
    });
}

fn kind_of(verb: &str) -> &'static str {
    match verb {
        "build" => "build",
        "pull" | "transfer" => "pull",
        "up" | "update" | "restart" | "start" | "create" | "cluster-start" => "start",
        "backup" | "restore" => "backup",
        "move" => "move",
        _ => "job",
    }
}

fn title_of(verb: &str) -> String {
    let word = match verb {
        "up" => "start",
        "down" => "remove",
        "cluster-start" => "cluster start",
        other => other,
    };
    let mut chars = word.chars();
    chars.next().map_or_else(|| "Job".into(), |first| first.to_uppercase().chain(chars).collect())
}

static AT_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:(?:docker|container)file[\w.-]*:|\bline )(\d+)").expect("line"));

/// " at line 12" when the failure names one, else ": " and its first line.
fn where_it_failed(why: &str) -> String {
    if let Some(line) = AT_LINE.captures(why) {
        return format!(" at line {}", &line[1]);
    }
    why.lines().map(str::trim).find(|l| !l.is_empty()).map_or_else(String::new, |line| format!(": {}", notify::clip(line, 120)))
}

// ── what the events say ────────────────────────────────────────────────────

/// `Store::append` hands over one service's events, the new one last.
pub(crate) fn on_events(chat: &str, events: &[Event]) {
    if events.last().is_some_and(|e| matches!(e.draft.kind, Kind::Lifecycle | Kind::Operation)) {
        watch_containers();
    }
    if let Some(judged) = judge(chat, events) {
        say(&judged.notice, Some((judged.count, judged.looping)), "");
    }
}

/// What the newest of one service's events means for the person; None = nothing to tell.
pub fn judge(chat: &str, events: &[Event]) -> Option<Judged> {
    let (last, before) = events.split_last()?;
    let d = &last.draft;
    let name = &d.service;
    let one = |kind: &'static str, text: String, error: bool| Judged { notice: Notice { chat: chat.into(), row: name.clone(), kind, text, error }, count: 1, looping: false };
    // A limit event without `mb` (a lowered priority) says nothing about the cap.
    let cap = || before.iter().rev().filter(|e| e.draft.kind == Kind::Limit).find_map(|e| e.draft.mb);
    match d.kind {
        Kind::Exit => {
            if !crashed(events, events.len() - 1) {
                return None;
            }
            if d.oom_confirmed {
                let cap = d.mb.or_else(cap).map_or_else(|| "its memory cap".to_string(), |mb| format!("its {mb} MB memory cap"));
                let code = d.exit_code.map(|code| format!(" (exit {code})")).unwrap_or_default();
                let mut out = one("memory", format!("{name} was ended because it reached {cap}{code}. Raise the cap or make it use less."), true);
                out.count = crashes(events, last);
                out.looping = out.count >= LOOP_COUNT;
                return Some(out);
            }
            let count = crashes(events, last);
            // A cause its last lines name (`cause_of`) says more than the exit code or the loop.
            let known = if let Some(file) = d.detail["crlf"].as_str() {
                Some(format!("{name} can't start: {file} has Windows line endings (CRLF). Save it with LF line endings and build again."))
            } else if d.detail["sudo"] == true {
                Some(format!("{name} stopped: it calls sudo, which is blocked in a sandbox. Run the command without sudo, or start the program as root in the image."))
            } else {
                None
            };
            if let Some(text) = known {
                return Some(Judged { count, ..one("crash", text, true) });
            }
            let looping = count >= LOOP_COUNT;
            let code = d.exit_code.map(|code| format!("exit {code}"));
            let text = match (looping, code) {
                (true, code) => format!("{name} keeps crashing: {count} times in {} minutes{}", LOOP_WINDOW_MS / 60_000, code.map(|c| format!(", {c}")).unwrap_or_default()),
                (false, Some(code)) => format!("{name} stopped with an error: {code}"),
                (false, None) if d.action == RESTARTED => format!("{name} ended and was started again"),
                (false, None) => notify::clip(&d.said(), 200),
            };
            Some(Judged { count, looping, ..one("crash", text, true) })
        }
        Kind::Health if d.ok == Some(false) => {
            // Said when it turns unhealthy, not at every check.
            let already = before.iter().rev().find(|e| e.draft.kind == Kind::Health).is_some_and(|e| e.draft.ok == Some(false));
            (!already).then(|| one("unhealthy", format!("{name} runs but its health check fails"), false))
        }
        Kind::Stats => {
            let (used, cap) = (d.mb?, cap().filter(|cap| *cap > 0)?);
            let full = |mb: u64| mb as f64 >= cap as f64 * NEARLY_FULL;
            let already = before.iter().rev().take_while(|e| e.draft.kind != Kind::Limit).find(|e| e.draft.kind == Kind::Stats).and_then(|e| e.draft.mb).is_some_and(full);
            (full(used) && !already).then(|| one("full", format!("{name} uses {used} of its {cap} MB memory"), false))
        }
        _ if d.reason == Some(Reason::Disk) => Some(one("full", format!("The sandbox disk is full: {name} could not go on. Clean up on the Storage page."), true)),
        _ => None,
    }
}

/// `events[at]` is an end nobody asked for.
fn crashed(events: &[Event], at: usize) -> bool {
    let d = &events[at].draft;
    if d.kind != Kind::Exit {
        return false;
    }
    if d.oom_confirmed {
        return true;
    }
    // 0 is a clean end; 130, 137 and 143 are Ctrl+C, SIGKILL and SIGTERM: what a stop leaves.
    if matches!(d.exit_code, Some(0 | 130 | 137 | 143)) {
        return false;
    }
    let ended = utc_ms(&events[at].at);
    let asked = events[..at].iter().rev().find(|e| matches!(e.draft.kind, Kind::Lifecycle | Kind::Operation));
    !asked.is_some_and(|e| match e.draft.action.as_str() {
        "stop" | "down" | "remove" | "delete" | "kill" => ended.saturating_sub(utc_ms(&e.at)) <= STOP_MS,
        // Its old container ends while the restart still runs; an end after that is a crash.
        "restart" | "update" => e.draft.ok.is_none() && ended.saturating_sub(utc_ms(&e.at)) <= STOP_MS,
        _ => false,
    })
}

/// The crashes up to `last` inside the loop window.
fn crashes(events: &[Event], last: &Event) -> usize {
    let from = utc_ms(&last.at).saturating_sub(LOOP_WINDOW_MS);
    (0..events.len()).filter(|&at| utc_ms(&events[at].at) >= from && crashed(events, at)).count()
}

/// The script a container's last lines say it can't run because of Windows line endings: a
/// `\r` inside a line, or "not found" for a script that is there (`has_crlf` looks). A fixed
/// rule: anything else is None.
pub fn windows_line_endings(output: &str, has_crlf: &dyn Fn(&str) -> bool) -> Option<String> {
    let lines: Vec<&str> = output.lines().collect();
    lines.iter().rev().take(20).find_map(|line| {
        let marked = line.trim_end_matches('\r').contains('\r') || line.contains("\\r'") || line.contains("^M");
        let lower = line.to_lowercase();
        let missing = lower.contains("not found") || lower.contains("no such file or directory");
        let script = script_in(line);
        if marked && (missing || lower.contains("bad interpreter") || lower.contains("invalid option") || lower.contains("syntax error")) {
            return Some(script.unwrap_or_else(|| "its start script".into()));
        }
        script.filter(|script| missing && has_crlf(script))
    })
}

/// Its last lines hold sudo's own words for the wall every sandbox container has
/// (no-new-privileges). A fixed rule: sudo that fails for another reason is not this.
///
/// The words are sudo's, from `sudo_check_suid` in
/// <https://github.com/sudo-project/sudo/blob/main/src/sudo.c>: `The "no new privileges" flag is
/// set, which prevents sudo from running as root.`, written after the program's name.
pub fn sudo_is_blocked(output: &str) -> bool {
    output.lines().rev().take(20).any(|line| line.contains("The \"no new privileges\" flag is set, which prevents sudo from running as root"))
}

/// The first word of `line` that is a script, not the interpreter that runs it.
fn script_in(line: &str) -> Option<String> {
    line.split(|c: char| c.is_whitespace() || "'\"`:,()[]".contains(c))
        .map(|word| word.trim_end_matches("^M").trim_end_matches("\\r"))
        .find(|word| {
            let interpreter = ["/bin/", "/usr/bin/", "/usr/local/bin/env", "/sbin/"].iter().any(|dir| word.starts_with(dir)) && !word.contains('.');
            let ends = [".sh", ".bash", ".py", ".rb", ".pl"].iter().any(|end| word.ends_with(end) && word.len() > end.len());
            !interpreter && (ends || (word.starts_with('/') && word.len() > 1))
        })
        .map(String::from)
}

// ── looking at the running containers ──────────────────────────────────────

/// An [`Kind::Exit`] whose container its restart policy started again.
const RESTARTED: &str = "restarted";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    /// It ended and stays down.
    Ended,
    /// Its restart policy started it again: the counts before and now.
    Restarted(u64, u64),
    Health(bool),
}

struct Seen {
    up: bool,
    restarts: u64,
    healthy: Option<bool>,
}

/// What changed from one listing to the next.
#[derive(Default)]
struct Watch {
    seen: HashMap<String, Seen>,
    /// When the last listing was taken (seconds); 0 = none yet.
    looked_s: u64,
}

impl Watch {
    fn step(&mut self, rows: &[Row], now_s: u64) -> Vec<(Row, Change)> {
        let mut out = Vec::new();
        let mut seen = HashMap::new();
        for row in rows {
            let d: Value = serde_json::from_str(&row.detail).unwrap_or_default();
            let now = Seen {
                up: matches!(row.state.as_str(), "running" | "paused" | "restarting" | "stopping"),
                restarts: d["restarts"].as_u64().unwrap_or(0),
                healthy: match d["health"].as_str() {
                    Some("healthy") => Some(true),
                    Some("unhealthy") => Some(false),
                    _ => None,
                },
            };
            let down = matches!(row.state.as_str(), "exited" | "dead" | "stopped");
            match self.seen.get(&row.id) {
                Some(was) => {
                    if now.restarts > was.restarts {
                        out.push((row.clone(), Change::Restarted(was.restarts, now.restarts)));
                    }
                    if was.up && down {
                        out.push((row.clone(), Change::Ended));
                    }
                    if let Some(ok) = now.healthy.filter(|_| now.healthy != was.healthy) {
                        out.push((row.clone(), Change::Health(ok)));
                    }
                }
                // Started and ended between two looks; an old one was down before this began.
                None if down && self.looked_s > 0 && d["started"].as_u64().unwrap_or(0) >= self.looked_s => out.push((row.clone(), Change::Ended)),
                None => {}
            }
            seen.insert(row.id.clone(), now);
        }
        (self.seen, self.looked_s) = (seen, now_s);
        out
    }
}

/// Where a row's events are kept: (chat, project, service), as its jobs write them.
fn place_of(row: &Row) -> (String, String, String) {
    let d: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let s = |key: &str| d[key].as_str().unwrap_or_default().to_string();
    let chat = row.owner_chat.clone();
    let project = s("project");
    if project.is_empty() {
        let name = Some(s("given")).filter(|n| !n.is_empty()).or_else(|| super::containers::service_name(&chat, &row.name).map(String::from)).unwrap_or_else(|| row.name.clone());
        return (chat.clone(), chat, name);
    }
    // The engine's project name carries its chat; the jobs use the name the person gave.
    let prefix = super::vm::stacks::project_name(&chat, "x");
    let given = prefix.strip_suffix('x').and_then(|prefix| project.strip_prefix(prefix)).filter(|p| !p.is_empty()).unwrap_or(&project).to_string();
    (chat, given, Some(s("service")).filter(|n| !n.is_empty()).unwrap_or_else(|| row.name.clone()))
}

/// `{{json .State}} | {{.HostConfig.Memory}}` of an ended container as its event.
fn end_event(service: &str, container: &str, said: &str) -> Draft {
    let (state, cap) = said.trim().rsplit_once(" | ").unwrap_or((said.trim(), ""));
    let state: Value = serde_json::from_str(state).unwrap_or_default();
    let error = state["Error"].as_str().unwrap_or_default();
    let code = state["ExitCode"].as_i64();
    Draft {
        service: service.into(),
        kind: Kind::Exit,
        action: "exited".into(),
        // The span `containers::note_end` gives the same end: whoever sees it first records it.
        span: Some(format!("exit:{container}:{}", state["FinishedAt"].as_str().unwrap_or_default())),
        reason: events::reason_in(error),
        exit_code: code,
        oom_confirmed: state["OOMKilled"].as_bool().unwrap_or(false),
        mb: cap.trim().parse::<u64>().ok().filter(|bytes| *bytes > 0).map(|bytes| bytes / (1024 * 1024)),
        detail: if error.is_empty() { Value::Null } else { json!({"message": format!("exited with code {}: {}", code.unwrap_or(-1), notify::clip(error, 400))}) },
        ..Draft::default()
    }
}

fn podman(machine: &Machine, args: &[&str]) -> Result<Vec<u8>, String> {
    super::vm::podman_quiet_output(machine, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
}

/// The containers chats own in one machine, without Ducky's own and one-shot runs. Never wakes it.
fn listing(machine: &Machine) -> Result<Vec<Row>, String> {
    let text = podman(machine, &super::rows::PS_ALL)?;
    let rows = super::rows::parse_ps(&String::from_utf8_lossy(&text))?;
    let rows = super::rows::with_stack_owners(rows, &super::vm::stacks::project_owners());
    Ok(rows.into_iter().filter(|r| !r.owner_chat.is_empty() && !super::rows::ducky_own(r) && !super::vm::run_image::is_run_name(&r.name)).collect())
}

/// The cause an ended container's last lines name, as its event's `detail`.
fn cause_of(machine: &Machine, row: &Row) -> Option<Value> {
    let engine = super::vm::production_of(machine)?;
    let owner = super::vm::OwnerKey::new("ducky", "monitor");
    let output = super::vm::logs::read(Some(engine.as_ref()), &owner, &row.name, "", 0.0).ok()?.text;
    if sudo_is_blocked(&output) {
        return Some(json!({"message": "sudo is blocked in a sandbox", "sudo": true}));
    }
    let has_crlf = |script: &str| script.starts_with('/') && podman(machine, &["cp", &format!("{}:{script}", row.name), "-"]).is_ok_and(|tar| first_line_is_crlf(&tar));
    let file = windows_line_endings(&output, &has_crlf)?;
    Some(json!({"message": format!("{file} has Windows line endings"), "crlf": file}))
}

/// `podman cp <file> -` answers a tar: one 512-byte header, then the file.
fn first_line_is_crlf(tar: &[u8]) -> bool {
    let Some(file) = tar.get(512..) else { return false };
    file.iter().position(|b| *b == b'\n').is_some_and(|end| end > 0 && file[end - 1] == b'\r')
}

fn record(machine: &Machine, row: &Row, change: &Change) {
    let (chat, project, service) = place_of(row);
    let store = events::store();
    match change {
        Change::Health(ok) => {
            store.append(&chat, &project, Draft { service, kind: Kind::Health, ok: Some(*ok), ..Draft::default() });
        }
        Change::Ended => {
            let Ok(said) = podman(machine, &["container", "inspect", "--format", "{{json .State}} | {{.HostConfig.Memory}}", &row.name]) else { return };
            let mut draft = end_event(&service, &row.name, &String::from_utf8_lossy(&said));
            if draft.exit_code != Some(0) && !draft.oom_confirmed {
                if let Some(cause) = cause_of(machine, row) {
                    draft.detail = cause;
                }
            }
            store.append(&chat, &project, draft);
        }
        Change::Restarted(was, now) => {
            let cause = cause_of(machine, row).unwrap_or_default();
            // One event per restart since the last look, so the count is right.
            for n in now.saturating_sub(10).max(*was) + 1..=*now {
                let draft = Draft { service: service.clone(), kind: Kind::Exit, action: RESTARTED.into(), span: Some(format!("restart:{}:{n}", row.id)), detail: cause.clone(), ..Draft::default() };
                store.append(&chat, &project, draft);
            }
        }
    }
}

static WATCHING: AtomicBool = AtomicBool::new(false);

/// Look after the running containers from now on. One thread, however often it is asked for;
/// it ends once nothing runs in any machine. None is ever woken or kept awake by it (`podman ps` is a
/// listing, `vm::is_listing`).
pub fn watch_containers() {
    if cfg!(test) || WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = std::thread::Builder::new().name("sandbox-notices".into()).spawn(look_until_idle);
    if started.is_err() {
        WATCHING.store(false, Ordering::SeqCst);
    }
}

#[allow(clippy::disallowed_methods)] // its own thread: the sleep holds nothing up
fn look_until_idle() {
    let (mut watches, mut idle) = (HashMap::<Machine, Watch>::new(), 0);
    while idle < IDLE_LOOKS {
        let mut busy = false;
        for (machine, _) in super::vm::every_vm() {
            // One that sleeps keeps what was seen in it.
            let Ok(rows) = listing(&machine) else { continue };
            for (row, change) in watches.entry(machine.clone()).or_default().step(&rows, now_ms() / 1000) {
                record(&machine, &row, &change);
            }
            busy |= rows.iter().any(|r| r.state == "running" || r.state == "restarting");
        }
        idle = if busy { 0 } else { idle + 1 };
        std::thread::sleep(LOOK_EVERY);
    }
    WATCHING.store(false, Ordering::SeqCst);
}

// ── the tab and the agents ─────────────────────────────────────────────────

/// `sandbox_notices(action, values)`:
/// - `list`: `{notices, switches}`, newest first;
/// - `set`: `values` = `{<switch>: bool}`;
/// - `front`: the tab is in front (it says so every few seconds, `values: false` = it left);
/// - `clear`: forget the listed ones.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_notices" {
        return unsupported(name);
    }
    let values = args.get("values").cloned().unwrap_or(Value::Null);
    match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "" | "list" => {
            // Settings that can't be read keep the switches as they are.
            let _ = read_switches(&api).await;
            listed()
        }
        "front" => {
            book().front = (values != false).then(Instant::now);
            json!({"ok": true})
        }
        "clear" => {
            book().kept.clear();
            listed()
        }
        "set" => {
            if let Err(why) = read_switches(&api).await {
                return refusal("unknown", format!("The settings can't be read: {why}"), Some("Try again; nothing was changed."));
            }
            let changed = switched(&book().off, &values);
            let off = match changed {
                Ok(off) => off,
                Err(why) => return refusal("invalid", why, None),
            };
            // Saved first: a switch that would be back after a restart isn't shown as set.
            let saved: Fields = SWITCHES.iter().filter(|(id, _)| off.contains(*id)).map(|(id, _)| (id.to_string(), json!(false))).collect();
            match crate::tools::panel::settings_schema::save(&api, &Fields::from_iter([(SETTING.to_string(), Value::Object(saved))])).await {
                Ok(_) => {
                    book().off = off;
                    listed()
                }
                Err(why) => refusal("unknown", format!("The switch could not be saved: {why}"), Some("Try again; nothing was changed.")),
            }
        }
        other => refusal("invalid", format!("unknown action '{other}'"), None),
    }
}

fn listed() -> Value {
    let book = book();
    json!({"ok": true, "notices": book.list(None), "switches": book.switches()})
}

/// `off` after `values` (`{<switch>: bool}`).
fn switched(off: &HashSet<String>, values: &Value) -> Result<HashSet<String>, String> {
    let values = values.as_object().filter(|v| !v.is_empty()).ok_or("values must name at least one switch")?;
    let mut off = off.clone();
    for (id, on) in values {
        if !SWITCHES.iter().any(|(known, _)| known == id) {
            return Err(format!("no switch '{id}'"));
        }
        match on.as_bool() {
            Some(true) => {
                off.remove(id);
            }
            Some(false) => {
                off.insert(id.clone());
            }
            None => return Err(format!("'{id}' must be true or false")),
        }
    }
    Ok(off)
}

/// An agent's call; `who` says which chat asks. Its own rows' notices only.
pub async fn agent(_args: Value, who: Value) -> Value {
    match who["conv_id"].as_str().map(str::trim).filter(|chat| !chat.is_empty()) {
        Some(chat) => json!({"ok": true, "notices": book().list(Some(chat))}),
        None => refusal("invalid", "Which chat asks? The call named none.".into(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_is_told_only_when_it_took_long() {
        assert_eq!(long_job_notice("c1", "backup", "Backup of db", 29.0, None), None);
        let done = long_job_notice("c1", "backup", "Backup of db", 31.0, None).unwrap();
        assert_eq!((done.text.as_str(), done.kind, done.error), ("Backup of db is done", "backup", false));
        let failed = long_job_notice("c1", "backup", "Backup of db", 31.0, Some("the disk is full\nmore")).unwrap();
        assert_eq!((failed.text.as_str(), failed.error), ("Backup of db failed: the disk is full", true));
    }

    /// One event of `worker`, `at` seconds after noon.
    fn at(seconds: u64, draft: Draft) -> Event {
        let (h, m, s) = (12 + seconds / 3600, seconds / 60 % 60, seconds % 60);
        Event { order: seconds, seq: seconds, at: format!("2026-12-24T{h:02}:{m:02}:{s:02}Z"), draft: Draft { service: "worker".into(), ..draft } }
    }
    fn exit(code: i64) -> Draft {
        Draft { kind: Kind::Exit, exit_code: Some(code), ..Draft::default() }
    }
    fn asked(action: &str) -> Draft {
        Draft { kind: Kind::Operation, action: action.into(), ..Draft::default() }
    }
    fn text(events: &[Event]) -> Option<String> {
        judge("c1", events).map(|j| j.notice.text)
    }

    #[test]
    fn a_loop_is_one_notice_with_a_count() {
        let mut book = Book::default();
        let mut events = Vec::new();
        let mut aloud = Vec::new();
        for n in 0..6 {
            events.push(at(n * 100, exit(1)));
            let judged = judge("c1", &events).expect("a crash");
            aloud.push(book.keep(&judged.notice, Some((judged.count, judged.looping)), "", n * 100_000));
        }
        assert_eq!(book.kept.len(), 1, "one notice for the cause and the row");
        assert_eq!((book.kept[0].text.as_str(), book.kept[0].count), ("worker keeps crashing: 6 times in 10 minutes, exit 1", 6));
        assert_eq!(aloud, [true, false, true, false, false, false], "said when it crashed and when it became a loop");
        // Crashes from before the window don't count.
        events.push(at(5000, exit(1)));
        assert_eq!(text(&events).unwrap(), "worker stopped with an error: exit 1");
    }

    #[test]
    fn a_wanted_stop_is_silent() {
        assert_eq!(text(&[at(0, asked("stop")), at(8, exit(1))]), None, "it answered the stop with exit 1");
        assert_eq!(text(&[at(0, asked("restart")), at(8, exit(2))]), None, "the old container of a restart");
        for code in [0, 130, 137, 143] {
            assert_eq!(text(&[at(0, exit(code))]), None, "exit {code} is what a stop leaves");
            assert_eq!(text(&[at(0, asked("up")), at(9, exit(code))]), None);
        }
        let restarted = Draft { ok: Some(true), ..asked("restart") };
        assert!(text(&[at(0, asked("restart")), at(5, restarted), at(9, exit(1))]).is_some(), "the new container crashed by itself");
        assert!(text(&[at(0, asked("stop")), at(900, exit(1))]).is_some(), "a stop long ago asks for nothing now");
        assert!(text(&[at(0, asked("up")), at(2, exit(1))]).is_some(), "a start that crashes at once");
    }

    #[test]
    fn exit_137_names_the_memory_cap() {
        let oom = |mb| Draft { oom_confirmed: true, mb, ..exit(137) };
        let limit = Draft { kind: Kind::Limit, mb: Some(512), ..Draft::default() };
        for events in [vec![at(0, limit), at(60, oom(None))], vec![at(60, oom(Some(512)))]] {
            let judged = judge("c1", &events).unwrap();
            assert!(judged.notice.text.contains("its 512 MB memory cap (exit 137)"), "{}", judged.notice.text);
            assert_eq!((judged.notice.kind, judged.notice.error), ("memory", true));
        }
        assert_eq!(text(&[at(0, exit(137))]), None, "137 alone is no proof of memory");
    }

    #[test]
    fn windows_line_endings_are_named() {
        let never = |_: &str| false;
        for (said, file) in [
            ("/usr/bin/env: 'bash\\r': No such file or directory", "its start script"),
            ("bash: /app/run.sh: /bin/bash^M: bad interpreter: No such file or directory", "/app/run.sh"),
            ("starting\n/entrypoint.sh: line 2: $'\\r': command not found\n", "/entrypoint.sh"),
            ("env: bash\r: No such file or directory", "its start script"),
        ] {
            assert_eq!(windows_line_endings(said, &never).as_deref(), Some(file), "{said}");
        }
        // "not found" for a script that is there: only when the file itself has them.
        let missing = "exec /entrypoint.sh: no such file or directory";
        assert_eq!(windows_line_endings(missing, &|f| f == "/entrypoint.sh").as_deref(), Some("/entrypoint.sh"));
        assert_eq!(windows_line_endings(missing, &never), None, "really missing");
        assert_eq!(windows_line_endings("Error: DATABASE_URL is not set\r\n", &|_| true), None, "a plain error in a CRLF log");

        let mut tar = vec![0u8; 512];
        tar.extend(b"#!/bin/sh\r\necho hi\r\n");
        assert!(first_line_is_crlf(&tar));
        assert!(!first_line_is_crlf(b"short"));

        let said = text(&[at(0, Draft { detail: json!({"crlf": "/entrypoint.sh"}), ..exit(127) })]).unwrap();
        assert!(said.contains("/entrypoint.sh has Windows line endings"), "{said}");
    }

    #[test]
    fn sudo_under_the_wall_is_named() {
        // sudo's two lines, as src/sudo.c writes them, after other output.
        let output = "starting web\nsudo: The \"no new privileges\" flag is set, which prevents sudo from running as root.\nsudo: If sudo is running in a container, you may need to adjust the container configuration to disable the flag.\n";
        assert!(sudo_is_blocked(output));
        let sudo = |draft: Draft| Draft { detail: json!({"sudo": true}), ..draft };
        let said = text(&[at(0, sudo(exit(1)))]).unwrap();
        assert_eq!(said, "worker stopped: it calls sudo, which is blocked in a sandbox. Run the command without sudo, or start the program as root in the image.");
        assert!(!said.contains("privileges") && !said.contains("disable"), "the wall is never offered to be switched off");
        // A restart policy that tries again and again: the cause, with its count.
        let again = || sudo(Draft { kind: Kind::Exit, action: RESTARTED.into(), ..Draft::default() });
        let judged = judge("c1", &[at(0, again()), at(20, again()), at(40, again())]).unwrap();
        assert_eq!((judged.notice.text, judged.count), (said, 3));
        assert_eq!(text(&[at(0, asked("stop")), at(5, sudo(exit(1)))]), None, "a wanted stop stays silent");
    }

    #[test]
    fn sudo_that_fails_for_another_reason_is_not() {
        for output in [
            "sudo: a password is required",
            "sudo: /usr/bin/sudo must be owned by uid 0 and have the setuid bit set",
            "sudo: effective uid is not 0, is sudo installed setuid root?",
            "/start.sh: line 3: sudo: command not found",
            "prctl: no new privileges set",
            "",
        ] {
            assert!(!sudo_is_blocked(output), "{output}");
        }
        // Said long before the end: not what ended it.
        let early = format!("sudo: The \"no new privileges\" flag is set, which prevents sudo from running as root.\n{}", "working\n".repeat(30));
        assert!(!sudo_is_blocked(&early));
        assert_eq!(text(&[at(0, exit(1))]).unwrap(), "worker stopped with an error: exit 1");
    }

    #[test]
    fn unhealthy_and_nearly_full_are_said_once_per_spell() {
        let health = |ok| Draft { kind: Kind::Health, ok: Some(ok), ..Draft::default() };
        let mut events = vec![at(0, health(true)), at(10, health(false))];
        assert!(text(&events).is_some());
        events.push(at(20, health(false)));
        assert_eq!(text(&events), None, "still unhealthy");
        events.extend([at(30, health(true)), at(40, health(false))]);
        assert!(text(&events).is_some(), "a new spell");

        let used = |mb| Draft { kind: Kind::Stats, mb: Some(mb), ..Draft::default() };
        let limit = at(0, Draft { kind: Kind::Limit, mb: Some(1000), ..Draft::default() });
        assert_eq!(text(&[limit.clone(), at(1, used(500))]), None);
        assert_eq!(text(&[limit.clone(), at(1, used(500)), at(2, used(950))]).unwrap(), "worker uses 950 of its 1000 MB memory");
        assert_eq!(text(&[limit, at(1, used(950)), at(2, used(960))]), None);
        let disk = Draft { ok: Some(false), reason: Some(Reason::Disk), ..asked("build") };
        assert!(text(&[at(0, disk)]).unwrap().contains("disk is full"));
    }

    #[test]
    fn an_agent_reads_its_own_chats_notices_only() {
        let mut book = Book::default();
        for chat in ["c1", "c2"] {
            book.keep(&Notice { chat: chat.into(), row: "web".into(), kind: "crash", text: format!("{chat} crashed"), error: true }, None, "", 1);
        }
        let mine = book.list(Some("c1"));
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0]["text"], "c1 crashed");
        assert_eq!(book.list(None).len(), 2, "the tab sees every chat's");
    }

    fn row(id: &str, state: &str, restarts: u64, started: u64) -> Row {
        let detail = json!({"restarts": restarts, "started": started, "given": "worker", "health": null}).to_string();
        Row { id: id.into(), kind: "service".into(), name: format!("ducky-c1-{id}"), owner_chat: "c1".into(), state: state.into(), detail }
    }

    #[test]
    fn a_look_sees_an_end_a_restart_and_a_start_that_crashed_in_between() {
        let mut watch = Watch::default();
        let changes = |found: Vec<(Row, Change)>| found.into_iter().map(|(r, c)| (r.id, c)).collect::<Vec<_>>();
        assert!(watch.step(&[row("a", "running", 0, 50), row("old", "exited", 0, 10)], 100).is_empty(), "the first look only learns");
        let found = watch.step(&[row("a", "exited", 0, 50), row("old", "exited", 0, 10), row("new", "exited", 0, 110)], 130);
        assert_eq!(changes(found), vec![("a".to_string(), Change::Ended), ("new".to_string(), Change::Ended)]);
        watch.step(&[row("b", "running", 1, 140)], 160);
        assert_eq!(changes(watch.step(&[row("b", "restarting", 4, 170)], 190)), vec![("b".to_string(), Change::Restarted(1, 4))]);
        assert!(watch.step(&[row("b", "running", 4, 170)], 220).is_empty(), "nothing new");
    }

    #[test]
    fn an_inspected_end_carries_its_code_cap_and_span() {
        let d = end_event("worker", "ducky-c1-worker-1", "{\"ExitCode\":137,\"OOMKilled\":true,\"Error\":\"\",\"FinishedAt\":\"2026-12-24T03:00:00Z\"} | 536870912\n");
        assert_eq!((d.exit_code, d.oom_confirmed, d.mb), (Some(137), true, Some(512)));
        assert_eq!(d.span.as_deref(), Some("exit:ducky-c1-worker-1:2026-12-24T03:00:00Z"));
        assert_eq!(end_event("worker", "x", "{\"ExitCode\":1} | 0").mb, None, "0 = no cap");
    }

    fn done(id: u64, seconds: f64, failed: Option<&str>) -> Option<Done> {
        Some(Done { id, verb: "build".into(), resource: format!("svc-{id}"), failed: failed.map(String::from), seconds })
    }

    /// One job from start to notice.
    fn alone(book: &mut Book, job: Option<Done>) -> Option<(Notice, String)> {
        book.started("c1", "shop");
        let turn = book.ended("c1", "shop", job).expect("none is left");
        book.close("c1", "shop", turn)
    }

    #[test]
    fn a_short_job_is_silent() {
        let mut book = Book::default();
        assert!(alone(&mut book, done(1, 5.0, None)).is_none());
        assert!(alone(&mut book, done(2, 5.0, Some("boom"))).is_none());
        assert!(alone(&mut book, None).is_none(), "a cancel says nothing");
        assert!(book.groups.is_empty(), "nothing is left waiting");
        let (notice, job) = alone(&mut book, done(3, 31.0, None)).unwrap();
        assert_eq!((notice.text.as_str(), notice.kind, notice.error, job.as_str()), ("Build svc-3 finished", "build", false, "3"));
    }

    #[test]
    fn ten_jobs_are_one_notice() {
        let mut book = Book::default();
        // Five side by side, then five one after another: the same notice.
        for _ in 1..=5 {
            book.started("c1", "shop");
        }
        for id in 1..5 {
            assert_eq!(book.ended("c1", "shop", done(id, 40.0, (id == 4).then_some("Dockerfile:12"))), None, "others still run");
        }
        let mut turn = book.ended("c1", "shop", done(5, 40.0, None)).unwrap();
        for id in 6..=10 {
            book.started("c1", "shop");
            assert!(book.close("c1", "shop", turn).is_none(), "the next one runs already");
            let next = book.ended("c1", "shop", done(id, 40.0, None)).unwrap();
            assert!(book.close("c1", "shop", turn).is_none(), "an older timer closes nothing");
            turn = next;
        }
        let (notice, job) = book.close("c1", "shop", turn).unwrap();
        assert_eq!(notice.text, "1 of 10 jobs failed in shop: build svc-4");
        assert_eq!((notice.error, job.as_str()), (true, "4"), "a click opens the one that failed");
    }

    #[test]
    fn a_failed_build_says_the_line() {
        for (why, said) in [
            ("exit code 1: Error: Dockerfile:12: unknown instruction", " at line 12"),
            ("syntax error on line 7", " at line 7"),
            ("\nmanifest unknown\nmore", ": manifest unknown"),
            ("", ""),
        ] {
            assert_eq!(where_it_failed(why), said);
        }
    }

    #[test]
    fn a_switch_silences_its_kind_and_never_an_error() {
        let mut book = Book { off: switched(&HashSet::new(), &json!({"build": false})).unwrap(), ..Book::default() };
        let notice = |kind, error, row: &str| Notice { chat: "c1".into(), row: row.into(), kind, text: "x".into(), error };
        assert!(!book.keep(&notice("build", false, "a"), None, "", 1));
        assert!(book.keep(&notice("build", true, "a"), None, "", 2), "errors stay on");
        assert!(book.keep(&notice("pull", false, "a"), None, "", 3));
        assert_eq!(book.kept.len(), 2, "a silent one is still listed");
        book.front = Some(Instant::now());
        assert!(!book.keep(&notice("pull", true, "b"), None, "", 4), "the tab is in front: the person sees it there");
        assert!(switched(&book.off, &json!({"build": true})).unwrap().is_empty());
        let saved = json!({"build": false, "pull": true, "nope": false});
        assert_eq!(off_in(saved.as_object().unwrap()), HashSet::from(["build".to_string()]), "only a known switch that is off");
        assert!(switched(&book.off, &json!({"nope": true})).is_err() && switched(&book.off, &json!({})).is_err());
    }
}
