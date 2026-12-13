//! Why a container ended (S7.13): its own memory cap, the sandbox memory budget, or neither.
//!
//! Exit 137 is also a plain `kill -9`, so "cap" is said only when `podman inspect` reports
//! `OOMKilled` true, and "budget" only when the slice's `memory.events` `oom_kill` count rose
//! while the container ran. One inspect per ended container ([`inspect_args`]), never a loop
//! over running ones. The caller runs it through the VM's commands; everything here is pure.

use serde_json::Value;

/// `podman inspect --format` for [`Seen::inspect`]: `"<OOMKilled> <ExitCode>"`.
pub const INSPECT_FORMAT: &str = "{{.State.OOMKilled}} {{.State.ExitCode}}";

/// The one `podman inspect` argument list for an ended container.
pub fn inspect_args(container: &str) -> Vec<String> {
    ["container", "inspect", "--format", INSPECT_FORMAT, container].map(String::from).into()
}

/// What stopped a container on memory.
#[derive(Clone, Debug, PartialEq)]
pub enum Ended {
    /// Its own cap, in MB.
    Cap { mb: u64 },
    /// The sandbox budget (all containers together), in MB.
    Budget { mb: u64 },
}

impl Ended {
    /// The sentence the tool's answer carries.
    pub fn sentence(&self) -> String {
        match self {
            Ended::Cap { mb } => {
                format!("It was stopped by its memory cap ({mb} MB). Do not retry it as is: use less memory, or raise the cap with sandbox_limits.")
            }
            Ended::Budget { mb } => format!(
                "It was stopped by the sandbox memory budget ({} GB): stop something else, or ask the person to raise it in the Sandbox tab.",
                gb(*mb)
            ),
        }
    }

    /// `sandbox.cap_hit`'s `kind` (S8.29).
    pub fn kind(&self) -> &'static str {
        match self {
            Ended::Cap { .. } => "container",
            Ended::Budget { .. } => "budget",
        }
    }
}

/// `4096` → `4`, `1536` → `1.5`.
fn gb(mb: u64) -> String {
    let tenths = (mb as f64 / 1024.0 * 10.0).round() / 10.0;
    if tenths.fract() == 0.0 { format!("{tenths:.0}") } else { format!("{tenths:.1}") }
}

/// What the caller saw when the container ended.
#[derive(Default)]
pub struct Seen<'a> {
    /// `podman inspect --format INSPECT_FORMAT` output.
    pub inspect: &'a str,
    /// The container's cap (`--memory`), when it had one.
    pub cap_mb: Option<u64>,
    /// The slice's `memory.events` read when it started and when it ended ("" when unread).
    pub events_before: &'a str,
    pub events_after: &'a str,
    /// The sandbox memory budget.
    pub budget_mb: u64,
}

/// `(OOMKilled, exit code)` from [`INSPECT_FORMAT`] output.
fn parse_inspect(inspect: &str) -> Option<(bool, i64)> {
    let mut words = inspect.split_whitespace();
    let killed = words.next()?.parse().ok()?;
    Some((killed, words.next()?.parse().ok()?))
}

/// The `oom_kill` count in a cgroup v2 `memory.events` file.
fn oom_kills(events: &str) -> Option<u64> {
    events.lines().find_map(|line| line.strip_prefix("oom_kill ")).and_then(|n| n.trim().parse().ok())
}

/// Why it ended, when memory stopped it; `None` for anything else (a plain kill, a crash).
pub fn why_it_ended(seen: &Seen) -> Option<Ended> {
    let (killed, code) = parse_inspect(seen.inspect)?;
    if killed {
        return Some(Ended::Cap { mb: seen.cap_mb.unwrap_or(0) });
    }
    let rose = matches!((oom_kills(seen.events_before), oom_kills(seen.events_after)), (Some(before), Some(after)) if after > before);
    (code == 137 && rose && seen.budget_mb > 0).then_some(Ended::Budget { mb: seen.budget_mb })
}

/// `sandbox_run(image=…)`'s error with the reason after it.
pub fn with_reason(error: &str, ended: Option<&Ended>) -> String {
    match ended {
        Some(ended) => format!("{error} {}", ended.sentence()),
        None => error.to_string(),
    }
}

/// `sandbox_stack_logs`: the reason first, then the logs.
pub fn logs_with_reason(logs: &str, ended: Option<&Ended>) -> String {
    match ended {
        Some(ended) => format!("{}\n{logs}", ended.sentence()),
        None => logs.to_string(),
    }
}

/// `sandbox_stack_up`'s and S8.7's rows: the row of `service` gains `ended: "memory"`.
pub fn mark_row(rows: &mut [Value], service: &str, ended: Option<&Ended>) {
    if ended.is_none() {
        return;
    }
    if let Some(row) = rows.iter_mut().find(|row| row["service"] == service) {
        row["ended"] = "memory".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EVENTS_0: &str = "low 0\nhigh 0\nmax 3\noom 1\noom_kill 0\noom_group_kill 0\n";
    const EVENTS_1: &str = "low 0\nhigh 0\nmax 9\noom 2\noom_kill 1\noom_group_kill 0\n";

    #[test]
    fn an_oom_kill_names_the_cap_and_the_tool() {
        let ended = why_it_ended(&Seen { inspect: "true 137\n", cap_mb: Some(4096), ..Seen::default() });
        assert_eq!(ended, Some(Ended::Cap { mb: 4096 }));
        let error = with_reason("exit 137", ended.as_ref());
        assert!(error.starts_with("exit 137 It was stopped by its memory cap (4096 MB)."), "{error}");
        assert!(error.contains("sandbox_limits") && error.contains("Do not retry"));
        assert_eq!(ended.unwrap().kind(), "container");
        assert_eq!(inspect_args("abc")[3], INSPECT_FORMAT);
    }

    #[test]
    fn a_full_budget_names_the_budget() {
        let seen = Seen { inspect: "false 137", cap_mb: Some(4096), events_before: EVENTS_0, events_after: EVENTS_1, budget_mb: 6144 };
        let ended = why_it_ended(&seen).unwrap();
        assert_eq!(ended, Ended::Budget { mb: 6144 });
        assert!(ended.sentence().contains("sandbox memory budget (6 GB)") && ended.sentence().contains("Sandbox tab"));
        assert_eq!((ended.kind(), gb(1536)), ("budget", "1.5".to_string()));
    }

    #[test]
    fn a_plain_137_is_not_called_a_cap() {
        let unchanged = Seen { inspect: "false 137", cap_mb: Some(4096), events_before: EVENTS_1, events_after: EVENTS_1, budget_mb: 6144 };
        assert_eq!(why_it_ended(&unchanged), None);
        assert_eq!(why_it_ended(&Seen { inspect: "false 137", ..Seen::default() }), None);
        // The count rose but the container ended on its own.
        assert_eq!(why_it_ended(&Seen { inspect: "false 1", events_before: EVENTS_0, events_after: EVENTS_1, budget_mb: 6144, ..Seen::default() }), None);
        assert_eq!(why_it_ended(&Seen { inspect: "", ..Seen::default() }), None);
        assert_eq!(with_reason("exit 137", None), "exit 137");
    }

    #[test]
    fn a_stack_row_says_which_service_ended_on_memory() {
        let mut rows = vec![json!({"service": "web", "state": "exited"}), json!({"service": "db", "state": "exited"})];
        let ended = Ended::Cap { mb: 512 };
        mark_row(&mut rows, "db", Some(&ended));
        mark_row(&mut rows, "web", None);
        assert_eq!((&rows[0].get("ended"), &rows[1]["ended"]), (&None, &json!("memory")));
        assert!(logs_with_reason("line 1", Some(&ended)).starts_with("It was stopped by its memory cap (512 MB)."));
    }
}
