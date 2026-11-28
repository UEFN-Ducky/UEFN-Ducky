//! When the background updater checks, and when a ready version may switch
//! (`frontend/update_swap.py`: `_loop`'s schedule, `report_ui`, `work_reasons`,
//! `idle_reasons`).
//!
//! What a window reports is kept here; what only other services know (team and other
//! running chats, workflows running or due, a phone connected) is given by the caller,
//! `None` when it can't tell, which holds the switch as Python does.
//! ponytail: the staging and the switch itself are not here yet: staging needs the
//! manifest's Ed25519 signature and the EXEs' Authenticode check (crates not in the
//! backend yet), and the switch stops the Python app's chats and closes its process.

use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::store::pyjson::{pystr, truthy};

/// Soon after start, so a restart picks up the newest version.
pub const CHECK_AFTER_START_S: f64 = 15.0;
pub const CHECK_EVERY_S: f64 = 30.0 * 60.0;
/// A download the network cut off is tried again this soon.
pub const RETRY_FAILED_S: f64 = 5.0 * 60.0;
pub const IDLE_TICK_S: f64 = 30.0;
/// A tick this much late means the PC slept; its network comes up after it does.
pub const WOKE_LATE_S: f64 = 120.0;
pub const RESUME_SETTLE_S: f64 = 45.0;
/// Right after a start an update ready by then switches even while the window is in use.
const STARTUP_SWITCH_S: f64 = 3.0 * 60.0;
/// Nobody touched Ducky for this long (or every window is hidden): it may switch.
const AWAY_AFTER_S: f64 = 5.0 * 60.0;
/// A window that stopped reporting can't vouch that nothing is unsaved.
const UI_REPORT_STALE_S: f64 = 3.0 * 60.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub at: f64,
    pub visible: bool,
    pub idle_s: f64,
    pub dirty: i64,
    pub jobs: Vec<String>,
}

/// Per window, in the order they first reported (the main one is "main").
static UI: Mutex<Vec<(String, Window)>> = Mutex::new(Vec::new());

fn number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(on)) => f64::from(u8::from(*on)),
        _ => 0.0,
    }
}

fn clipped(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

/// `report_ui`: a window's word on what only it knows.
pub fn report(data: &Map<String, Value>, at: f64) {
    let name = data.get("window").filter(|name| truthy(name)).map(pystr).unwrap_or_else(|| "main".into());
    let jobs = data.get("jobs").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let window = Window {
        at,
        visible: data.get("visible").is_none_or(truthy),
        idle_s: number(data.get("idle_s")).max(0.0),
        dirty: (number(data.get("dirty")).trunc() as i64).max(0),
        jobs: jobs.iter().map(pystr).filter(|job| !job.trim().is_empty()).map(|job| clipped(&job, 80)).take(5).collect(),
    };
    let name = clipped(&name, 80);
    let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
    match ui.iter_mut().find(|(known, _)| *known == name) {
        Some((_, row)) => *row = window,
        None => ui.push((name, window)),
    }
}

/// The windows that reported in the last few minutes.
pub fn fresh(now: f64) -> Vec<(String, Window)> {
    UI.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, row)| now - row.at <= UI_REPORT_STALE_S).cloned().collect()
}

/// What other services say; `None`: it can't tell.
#[derive(Clone, Debug, Default)]
pub struct Busy {
    pub team_chats: Option<usize>,
    /// Running chats a switch carries to the new version.
    pub chats: Option<usize>,
    pub workflow_running: Option<bool>,
    pub terminals: usize,
    /// The first scheduled workflow due within 5 minutes (`Some(None)`: none).
    pub due_soon: Option<Option<String>>,
    pub remote_connected: bool,
    /// The main window is in the tray.
    pub hidden: bool,
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

const CHATS_UNKNOWN: &str = "chats (can't tell if one is running)";

/// `work_reasons`: work a switch would cut off (Update now refuses while any is left).
pub fn work_reasons(busy: &Busy, windows: &[(String, Window)]) -> Vec<String> {
    let mut reasons = Vec::new();
    match busy.team_chats {
        Some(0) => {}
        Some(teams) => reasons.push(format!("{} running", plural(teams, "team chat"))),
        None => reasons.push(CHATS_UNKNOWN.into()),
    }
    match busy.workflow_running {
        Some(false) => {}
        Some(true) => reasons.push("a workflow running".into()),
        None => reasons.push("workflows (can't tell if one is running)".into()),
    }
    if busy.terminals > 0 {
        reasons.push(format!("{} open", plural(busy.terminals, "terminal")));
    }
    let dirty: i64 = windows.iter().map(|(_, row)| row.dirty).sum();
    if dirty > 0 {
        reasons.push(plural(dirty as usize, "unsaved file"));
    }
    for (_, row) in windows {
        for job in &row.jobs {
            if !reasons.contains(job) {
                reasons.push(job.clone());
            }
        }
    }
    reasons
}

/// `idle_reasons`: why Ducky isn't idle yet (empty: it may switch now). `up` is how long
/// this backend has run.
pub fn idle_reasons(busy: &Busy, windows: &[(String, Window)], up: f64) -> Vec<String> {
    let mut reasons = work_reasons(busy, windows);
    match busy.chats {
        Some(0) => {}
        Some(chats) => reasons.push(format!("{} running", plural(chats, "chat"))),
        None => reasons.push(CHATS_UNKNOWN.into()),
    }
    match &busy.due_soon {
        Some(None) => {}
        Some(Some(name)) => reasons.push(format!("{name} starting soon")),
        None => reasons.push("scheduled workflows (can't tell)".into()),
    }
    if busy.remote_connected {
        reasons.push("a phone or another PC connected".into());
    }
    if !windows.iter().any(|(name, _)| name == "main") && !busy.hidden {
        reasons.push("Ducky's window (not answering)".into());
    } else if up < STARTUP_SWITCH_S {
        // Just started: switching now is the restart the person already sat through.
    } else if windows.iter().any(|(name, row)| (name != "main" || !busy.hidden) && row.visible && row.idle_s < AWAY_AFTER_S) {
        reasons.push("you, using Ducky".into());
    }
    reasons
}

/// `_loop`'s schedule: after a check at `now`, when the next one is due.
pub fn next_check(now: f64, failed: bool) -> f64 {
    now + if failed { RETRY_FAILED_S } else { CHECK_EVERY_S }
}

/// `_loop`'s tick: a wait of `IDLE_TICK_S` that took `took` seconds means the PC slept,
/// and the next check waits this much more for its network.
pub fn settle_after(took: f64) -> f64 {
    if took > IDLE_TICK_S + WOKE_LATE_S { RESUME_SETTLE_S } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn window(visible: bool, idle_s: f64, dirty: i64, jobs: &[&str]) -> Window {
        Window { at: 0.0, visible, idle_s, dirty, jobs: jobs.iter().map(|job| job.to_string()).collect() }
    }

    fn quiet() -> Busy {
        Busy { team_chats: Some(0), chats: Some(0), workflow_running: Some(false), due_soon: Some(None), ..Busy::default() }
    }

    #[test]
    fn the_schedule_checks_every_half_hour_retries_a_failure_and_settles_after_sleep() {
        assert_eq!(next_check(100.0, false), 100.0 + 1800.0);
        assert_eq!(next_check(100.0, true), 100.0 + 300.0);
        assert_eq!((settle_after(30.0), settle_after(150.0), settle_after(150.1)), (0.0, 0.0, 45.0));
        assert_eq!(CHECK_AFTER_START_S, 15.0);
    }

    #[test]
    fn a_report_is_kept_clipped_and_goes_stale() {
        let data = json!({"window": "w".repeat(90), "visible": 0, "idle_s": "-4", "dirty": 2.7, "jobs": ["a", " ", 3, "b", "c", "d", "e", "f"]});
        report(data.as_object().unwrap(), 1000.0);
        report(json!({"idle_s": 12}).as_object().unwrap(), 1000.0);
        let rows = fresh(1000.0 + UI_REPORT_STALE_S);
        let named = &rows.iter().find(|(name, _)| name.len() == 80).unwrap().1;
        assert_eq!(named, &Window { at: 1000.0, visible: false, idle_s: 0.0, dirty: 2, jobs: vec!["a".into(), "3".into(), "b".into(), "c".into(), "d".into()] });
        assert_eq!(rows.iter().find(|(name, _)| name == "main").unwrap().1, Window { at: 1000.0, ..window(true, 12.0, 0, &[]) });
        assert!(fresh(1000.1 + UI_REPORT_STALE_S).is_empty());
    }

    #[test]
    fn work_and_idle_reasons_read_like_python() {
        let windows = vec![("main".to_string(), window(true, 10.0, 1, &["a job"])), ("editor".to_string(), window(false, 0.0, 2, &["a job", "export"]))];
        let busy = Busy { team_chats: Some(1), workflow_running: None, terminals: 2, ..quiet() };
        assert_eq!(work_reasons(&busy, &windows), ["1 team chat running", "workflows (can't tell if one is running)", "2 terminals open", "3 unsaved files", "a job", "export"]);

        let unknown = Busy { chats: None, due_soon: None, team_chats: None, remote_connected: true, ..quiet() };
        assert_eq!(idle_reasons(&unknown, &[], 0.0), [CHATS_UNKNOWN, CHATS_UNKNOWN, "scheduled workflows (can't tell)", "a phone or another PC connected", "Ducky's window (not answering)"]);
        let soon = Busy { chats: Some(2), due_soon: Some(Some("Nightly".into())), ..quiet() };
        assert_eq!(idle_reasons(&soon, &[], 0.0)[..2], ["2 chats running", "Nightly starting soon"]);

        let main = |idle_s| vec![("main".to_string(), window(true, idle_s, 0, &[]))];
        assert!(idle_reasons(&quiet(), &main(0.0), 60.0).is_empty(), "just started");
        assert_eq!(idle_reasons(&quiet(), &main(0.0), 600.0), ["you, using Ducky"]);
        assert!(idle_reasons(&quiet(), &main(AWAY_AFTER_S), 600.0).is_empty(), "away");
        let tray = Busy { hidden: true, ..quiet() };
        assert!(idle_reasons(&tray, &[], 600.0).is_empty() && idle_reasons(&tray, &main(0.0), 600.0).is_empty());
    }
}
