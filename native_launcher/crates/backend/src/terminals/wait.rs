//! A wait without a shell: `sandbox_output` and `ducky_terminal_read_output` take `wait_for`,
//! and Ducky looks once a second itself. An agent that waited in a terminal
//! (`while (-not (Test-Path x)) { Start-Sleep 5 }`) held a PowerShell of 38 MB, five programs
//! inside the walls, for up to ten minutes.
//!
//! The wait ends with what it waited for, after `timeout_s`, when the person writes into the
//! chat, or when the person stopped it. A file is only looked at (its time and size), never
//! opened, so a wait never keeps a folder from being deleted.

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use regex::Regex;
use serde_json::{json, Value};

use super::manager::{wait_or_steer, Steer};

/// The longest wait of one call.
pub const LONGEST_S: f64 = 1800.0;
/// `timeout_s` when the call names none.
pub const DEFAULT_S: f64 = 600.0;
pub const EVERY: Duration = Duration::from_secs(1);

/// What `wait_for` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum For {
    /// The file (or folder) is there.
    File(String),
    /// It changed, appeared or went since the call began.
    Changed(String),
    Port(u16),
    /// This text is in the output.
    Line(String),
    /// What runs in the session ended.
    End,
    /// This process ended.
    Pid(u32),
}

const FORMS: &str = "wait_for is one of: end, file:<path>, changed:<path>, line:<text>, port:<number>, pid:<number>.";

pub fn parse(text: &str) -> Result<For, String> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("end") {
        return Ok(For::End);
    }
    let (kind, rest) = text.split_once(':').ok_or(FORMS)?;
    let rest = rest.trim();
    let what = match kind.trim().to_ascii_lowercase().as_str() {
        _ if rest.is_empty() => None,
        "file" => Some(For::File(rest.into())),
        "changed" => Some(For::Changed(rest.into())),
        "line" => Some(For::Line(rest.into())),
        "port" => rest.parse().ok().filter(|port| *port > 0).map(For::Port),
        "pid" => rest.parse().ok().filter(|pid| *pid > 0).map(For::Pid),
        _ => None,
    };
    what.ok_or_else(|| FORMS.into())
}

/// One look.
#[derive(Debug, PartialEq, Eq)]
pub enum Look {
    Met,
    NotYet,
    /// It can't come any more: why.
    Never(&'static str),
}

/// How a wait ended.
#[derive(Debug)]
pub struct Waited {
    pub met: bool,
    pub why: &'static str,
    pub seconds: f64,
}

impl Waited {
    pub fn add_to(&self, out: &mut Value) {
        out["met"] = json!(self.met);
        out["waited_s"] = json!((self.seconds * 10.0).round() / 10.0);
        if !self.why.is_empty() {
            out["why"] = json!(self.why);
        }
    }
}

const TIMED_OUT: &str = "The time is up and it has not come. Wait again, or look why.";
const STOPPED: &str = "The person stopped this chat.";
const MESSAGE: &str = "A message for you came in: it is in this result or comes right after it. Read it, then wait again if you still need to.";

/// Look every `every` until it is met, for `chat`.
pub async fn until<F, L>(chat: &str, timeout_s: f64, every: Duration, look: F) -> Waited
where
    F: FnMut() -> L,
    L: Future<Output = Look>,
{
    let stopped = || crate::agent::turn::state::RUNS.stopped_by_person(chat);
    until_with(Steer::for_chat(chat).as_ref(), stopped, timeout_s.clamp(1.0, LONGEST_S), every, look).await
}

async fn until_with<F, L>(steer: Option<&Steer>, stopped: impl Fn() -> bool, timeout_s: f64, every: Duration, mut look: F) -> Waited
where
    F: FnMut() -> L,
    L: Future<Output = Look>,
{
    let began = Instant::now();
    let looking = async {
        loop {
            match look().await {
                Look::Met => break (true, ""),
                Look::Never(why) => break (false, why),
                Look::NotYet if stopped() => break (false, STOPPED),
                Look::NotYet => tokio::time::sleep(every).await,
            }
        }
    };
    let (met, why) = match tokio::time::timeout(Duration::from_secs_f64(timeout_s), wait_or_steer(looking, steer)).await {
        Ok(Some(ended)) => ended,
        Ok(None) => (false, MESSAGE),
        Err(_) => (false, TIMED_OUT),
    };
    Waited { met, why, seconds: began.elapsed().as_secs_f64() }
}

/// A file's time and size; None when it isn't there. Never opens it.
type Stamp = Option<(Option<SystemTime>, u64)>;

async fn stamp(path: &Path) -> Stamp {
    tokio::fs::metadata(path).await.ok().map(|meta| (meta.modified().ok(), meta.len()))
}

/// Wait for `path` to be there, or with `changed` to be another than it is now.
pub async fn for_file(chat: &str, timeout_s: f64, path: &Path, changed: bool) -> Waited {
    let before = stamp(path).await;
    until(chat, timeout_s, EVERY, || async {
        let now = stamp(path).await;
        if if changed { now != before } else { now.is_some() } { Look::Met } else { Look::NotYet }
    })
    .await
}

/// Something on this PC answers on `port`.
pub async fn port_answers(port: u16) -> bool {
    for host in ["127.0.0.1", "::1"] {
        let tried = tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect((host, port))).await;
        if matches!(tried, Ok(Ok(_))) {
            return true;
        }
    }
    false
}

/// `needle` in `output`. The line Ducky types for a command carries its text too (its echo): not
/// output, so left out.
pub fn has_line(output: &str, needle: &str) -> bool {
    output.lines().any(|line| line.contains(needle) && !line.contains("__DUCKY_"))
}

/// A loop that only sleeps until something is there, with at most a few assignments before it
/// and one line shown after it.
static WAITING_LOOPS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    let shown = r#"(?:;?\s*(?:(?:echo|write-output|write-host|get-content|cat|type|test-path)\b|["'])[^;{}|]*;?)?\s*$"#;
    let powershell = format!(
        r"(?is)^\s*(?:\$\w+\s*=[^;{{}}]*;\s*)*while\s*\((?P<test>[^{{}}]*)\)\s*\{{\s*(?:\$\w+\s*(?:\+\+|\+=\s*\d+)\s*;\s*)?(?:start-)?sleep\b[^;{{}}|]*;?\s*(?:\$\w+\s*(?:\+\+|\+=\s*\d+)\s*;?\s*)?\}}{shown}"
    );
    let sh = format!(r"(?is)^\s*(?:\w+=\S*;\s*)*(?:(?:while|until)\s+(?P<test>[^;]*);\s*do\s+|for\s+\w+\s+in\s+[^;]*;\s*do\s+(?P<each>[^;]*);\s*)sleep\s+[\w.]+\s*;?\s*done\b{shown}");
    [Regex::new(&powershell).expect("powershell wait"), Regex::new(&sh).expect("sh wait")]
});
/// What such a loop looks at.
static TEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)test-path|get-process|get-content|select-string|test-netconnection|\[|\btest\s|\bpgrep\b|kill\s+-0|\bls\s|\bgrep\b|\bcurl\b|\bnc\s").expect("wait test"));

/// `command` does nothing but wait.
pub fn only_waits(command: &str) -> bool {
    WAITING_LOOPS.iter().filter_map(|shape| shape.captures(command)).any(|found| {
        let test = found.name("test").or_else(|| found.name("each")).map_or("", |m| m.as_str());
        TEST.is_match(test)
    })
}

/// How to wait without a shell, once per chat, for an answer whose command only waited.
pub fn hint(chat: &str, tool: &str, command: &str) -> Option<String> {
    static TOLD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    if !only_waits(command) || !TOLD.lock().unwrap_or_else(|p| p.into_inner()).insert(chat.to_string()) {
        return None;
    }
    Some(format!("This command only waited, and a wait needs no shell: {tool}(wait_for=\"file:out/done.txt\", timeout_s=1800) looks for you and answers as soon as it is there. {FORMS}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const FAST: Duration = Duration::from_millis(5);

    #[test]
    fn what_to_wait_for_is_read() {
        assert_eq!(parse(" end "), Ok(For::End));
        assert_eq!(parse(r"file:C:\out\a b.txt"), Ok(For::File(r"C:\out\a b.txt".into())));
        assert_eq!(parse("changed: out/log.txt"), Ok(For::Changed("out/log.txt".into())));
        assert_eq!(parse("line:Listening on: 5173"), Ok(For::Line("Listening on: 5173".into())));
        assert_eq!((parse("port:5173"), parse("pid:77")), (Ok(For::Port(5173)), Ok(For::Pid(77))));
        for bad in ["", "soon", "port:x", "port:0", "port:70000", "file:", "pid:-1"] {
            assert_eq!(parse(bad), Err(FORMS.to_string()), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_wait_ends_when_met_when_it_never_can_and_at_its_time() {
        let looks = AtomicU32::new(0);
        let third = || async { if looks.fetch_add(1, Ordering::SeqCst) == 2 { Look::Met } else { Look::NotYet } };
        let met = until_with(None, || false, 5.0, FAST, third).await;
        assert!(met.met && met.why.is_empty() && looks.load(Ordering::SeqCst) == 3);
        let never = until_with(None, || false, 5.0, FAST, || async { Look::Never("it ended") }).await;
        assert_eq!((never.met, never.why), (false, "it ended"));
        let late = until_with(None, || false, 0.05, FAST, || async { Look::NotYet }).await;
        assert_eq!((late.met, late.why), (false, TIMED_OUT));
        let stopped = until_with(None, || true, 5.0, FAST, || async { Look::NotYet }).await;
        assert_eq!((stopped.met, stopped.why), (false, STOPPED));
        let mut out = json!({"ok": true});
        late.add_to(&mut out);
        assert_eq!((&out["ok"], &out["met"], &out["why"]), (&json!(true), &json!(false), &json!(TIMED_OUT)));
    }

    #[tokio::test]
    async fn a_file_that_appears_or_changes_ends_the_wait_and_its_folder_can_go_meanwhile() {
        let dir = std::env::temp_dir().join(format!("ducky-wait-{}", crate::api::uuid4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file = dir.join("done é.txt");
        let write = |text: &'static str| {
            let file = file.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                tokio::fs::write(file, text).await.unwrap();
            }
        };
        let (there, ()) = tokio::join!(for_file("", 20.0, &file, false), write("one"));
        assert!(there.met, "{}", there.why);
        assert!(for_file("", 20.0, &file, false).await.seconds < 1.0, "there already");
        let (changed, ()) = tokio::join!(for_file("", 20.0, &file, true), write("longer"));
        assert!(changed.met, "{}", changed.why);
        // The folder goes while it is watched: that is a change, and nothing held it.
        let gone = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tokio::fs::remove_dir_all(&dir).await
        };
        let (watched, removed) = tokio::join!(for_file("", 20.0, &file, true), gone);
        assert!(watched.met && removed.is_ok(), "{removed:?}");
    }

    #[tokio::test]
    async fn a_port_answers_once_something_listens() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_answers(port).await);
        drop(listener);
        assert!(!port_answers(port).await);
    }

    #[test]
    fn a_typed_lines_echo_is_no_output() {
        assert!(has_line("building\nServer ready on 5173\n", "ready on"));
        assert!(!has_line("(\"__DUCKY_{0}__\" -f \"BEGIN_ab\"); echo 'ready on'", "ready on"));
        assert!(!has_line("", "ready"));
    }

    #[test]
    fn a_command_that_only_waits_is_recognised() {
        for waits in [
            "while (-not (Test-Path x)) { Start-Sleep 5 }",
            "while (!(Test-Path 'out/done.txt')) { Start-Sleep -Seconds 2 }; Get-Content out/done.txt",
            "$n = 0; while (-not (Test-Path done) -and $n -lt 120) { Start-Sleep 5; $n++ }; \"done\"",
            "while (Get-Process blender -ErrorAction SilentlyContinue) { sleep 3 }",
            "until [ -f out/done ]; do sleep 2; done",
            "while ! test -e x; do sleep 1; done; cat x",
            "for i in $(seq 60); do [ -f x ] && break; sleep 5; done",
        ] {
            assert!(only_waits(waits), "{waits}");
        }
        for works in [
            "python job.py",
            "while ($true) { Start-Sleep 5 }",
            "Start-Sleep 5; python build.py",
            "while (-not (Test-Path x)) { python step.py; Start-Sleep 5 }",
            "while (-not (Test-Path x)) { Start-Sleep 5 }; python build.py",
            "for f in *.txt; do cat $f; done",
            "until [ -f x ]; do make; sleep 1; done",
        ] {
            assert!(!only_waits(works), "{works}");
        }
    }

    #[test]
    fn the_hint_is_said_once_per_chat() {
        let (chat, loops) = (format!("chat-{}", crate::api::uuid4()), "until [ -f x ]; do sleep 2; done");
        assert_eq!(hint(&chat, "sandbox_output", "make"), None);
        assert!(hint(&chat, "sandbox_output", loops).unwrap().contains("sandbox_output(wait_for="));
        assert_eq!(hint(&chat, "sandbox_output", loops), None);
    }
}
