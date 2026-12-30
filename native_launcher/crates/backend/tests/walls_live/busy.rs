//! `sandbox_stack_up` answers `"code": "busy"` while Ducky's VM wakes or docker-compose
//! downloads, `sandbox_stack_down` while a slow PC still stops the containers: the work goes
//! on by itself and the agent is told to call again. The cases do the same: every such call of `walls_live` and `desktop_cases` goes through
//! [`again_while_busy`], and a `busy` that never ends still fails its case at [`BOUND`].
//! Mounted in both test crates (`#[path = "walls_live/busy.rs"] mod busy;`).

#![allow(dead_code)]

use std::time::{Duration, Instant};

/// The longest a case waits on `busy`: the product's own stack-up limit (15 min), plus slack. The
/// images are downloaded first and take what they take: Grafana's alone over 15 min on GitHub's Mac.
pub const BOUND: Duration = Duration::from_secs(17 * 60 * crate::this_pc::SLOWER);
const PAUSE: Duration = Duration::from_secs(10);

/// The tools whose `busy` means: call again.
pub fn goes_on(tool: &str) -> bool {
    matches!(tool, "sandbox_stack_up" | "sandbox_stack_down")
}

/// Whether an answer (the tool's JSON, or a refusal that quotes it) is `busy`.
pub fn says_busy(text: &str) -> bool {
    let bare: String = text.chars().filter(|c| !c.is_whitespace() && *c != '\\').collect();
    bare.contains(r#""code":"busy""#)
}

/// `call()` again while `busy` says its answer is busy and [`BOUND`] has not passed.
pub fn again_while_busy<R>(call: impl FnMut() -> R, busy: impl Fn(&R) -> bool) -> R {
    again_within(call, busy, BOUND, PAUSE)
}

fn again_within<R>(mut call: impl FnMut() -> R, busy: impl Fn(&R) -> bool, bound: Duration, pause: Duration) -> R {
    let end = Instant::now() + bound;
    loop {
        let answer = call();
        if !busy(&answer) || Instant::now() + pause > end {
            return answer;
        }
        eprintln!("busy: the call's work still goes on; calling again in {} s", pause.as_secs());
        std::thread::sleep(pause);
    }
}

#[test]
fn busy_is_called_again_until_it_ends_or_the_bound_passes() {
    assert!(says_busy(r#"sandbox_stack_up refused: {"ok":false,"error":"still running","code":"busy"}"#));
    assert!(says_busy(r#"{"text": "{\"ok\": false, \"code\": \"busy\"}"}"#), "quoted inside a text field");
    assert!(!says_busy(r#"{"ok":false,"code":"not_allowed","error":"busy elsewhere"}"#));
    let mut answers = vec!["busy", "busy", "done"].into_iter();
    let mut calls = 0;
    let out = again_within(|| { calls += 1; answers.next().unwrap() }, |a| *a == "busy", Duration::from_secs(5), Duration::ZERO);
    assert_eq!((out, calls), ("done", 3), "called again until it was no longer busy");
    let mut calls = 0;
    let out = again_within(|| { calls += 1; "busy" }, |a| *a == "busy", Duration::from_millis(30), Duration::from_millis(10));
    assert_eq!(out, "busy", "a busy that never ends is the answer at the bound");
    assert!((2..=4).contains(&calls), "{calls}");
    let mut calls = 0;
    assert_eq!(again_within(|| { calls += 1; "refused" }, |a| *a == "busy", Duration::from_secs(5), Duration::ZERO), "refused");
    assert_eq!(calls, 1, "anything else is answered at once");
}
