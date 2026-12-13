//! Live walls checks: escape attempts, VM and images, stacks and clusters, tools inside
//! the walls, caps and budgets. Every live case is `#[ignore]`: a plain `cargo test`
//! builds them and runs only the kit's own checks below.
//!
//! # Running a final-test step
//!
//! ```text
//! WALLS_LIVE_STEP=S9.2 cargo test -p backend --test walls_live -- --ignored --exact launch --nocapture
//! ```
//!
//! The launcher runs this binary again with the step's filters (table [`STEPS`]) and
//! fails when they match no case, when the host is not one the step runs on, or when
//! the step is a manual one. `WALLS_LIVE_TIMEOUT_MIN` changes its 60-minute limit.
//! The same filters by hand: `cargo test -p backend --test walls_live -- --ignored native::`.
//!
//! # Case modules
//!
//! Each owner writes `tests/walls_live/<module>.rs`; its live cases are `#[ignore]` and
//! begin with `support::host_or_skip(..)`. Test names are `<module>::<case>`, so a
//! module prefix is a filter. Reserved modules ([`RESERVED`]), registered here with
//! `#[path]` once their file lands:
//!
//! | module | cases | name prefixes the filters use |
//! |---|---|---|
//! | `native` | native isolation, escape attempts | any |
//! | `tools` | tools agents use, inside the walls | any |
//! | `guests` | Linux VM, VM fallback, images | any |
//! | `services` | stacks, shared networks, Kubernetes files; a real cluster | `files_`, `cluster_` |
//! | `caps` | container caps and budgets; watchdog, apps budget, cost | `container_`, `budget_`, `watchdog_`, `apps_`, `cost_` |
//! | `loops` | connection loops (S9.29) | any |
//! | `speed` | launch performance with the walls on | any |

#[path = "walls_live/support.rs"]
mod support;
// #[path = "walls_live/native.rs"] mod native;
// #[path = "walls_live/tools.rs"] mod tools;
// #[path = "walls_live/guests.rs"] mod guests;
// #[path = "walls_live/services.rs"] mod services;
// #[path = "walls_live/caps.rs"] mod caps;
// #[path = "walls_live/loops.rs"] mod loops;
// #[path = "walls_live/speed.rs"] mod speed;

use std::time::Duration;
use support::{Host, ANY_HOST};

/// Case modules, in the order above. A filter must start with one of them.
pub const RESERVED: &[&str] = &["native", "tools", "guests", "services", "caps", "loops", "speed"];

/// One final-test step: where it runs and which cases it runs.
/// `filters` empty = a manual step (`manual` says what to do instead).
pub struct Step {
    pub id: &'static str,
    pub title: &'static str,
    pub hosts: &'static [Host],
    pub filters: &'static [&'static str],
    pub manual: &'static str,
}

const fn cases(id: &'static str, title: &'static str, hosts: &'static [Host], filters: &'static [&'static str]) -> Step {
    Step { id, title, hosts, filters, manual: "" }
}
const fn manual(id: &'static str, title: &'static str, manual: &'static str) -> Step {
    Step { id, title, hosts: ANY_HOST, filters: &[], manual }
}

/// The exact filters of S9.2 to S9.20.
pub const STEPS: &[Step] = &[
    cases("S9.2", "Escape attempts on this PC", ANY_HOST, &["native::"]),
    cases("S9.3", "VM and image checks on this PC", ANY_HOST, &["guests::"]),
    cases("S9.4", "Walls checks on macOS in CI", &[Host::MacOs], &["native::", "tools::"]),
    cases("S9.5", "Walls and package checks on Linux in CI", &[Host::Linux], &["native::", "tools::"]),
    manual("S9.6", "One walled chat in a test build", "UI step in a test build of Ducky; no cargo cases"),
    cases("S9.7", "Stack, network and Kubernetes-file checks on this PC", ANY_HOST, &["services::files_"]),
    cases("S9.8", "Real-cluster checks on this PC", ANY_HOST, &["services::cluster_"]),
    cases("S9.9", "Agent tools inside the walls on this PC", ANY_HOST, &["tools::"]),
    manual("S9.10", "What GitHub's Windows runners support", "recorded from the runner, not a cargo case"),
    cases("S9.11", "Speed budgets with the walls on", ANY_HOST, &["speed::"]),
    manual("S9.12", "The Sandbox tab in the test build", "UI step in a test build of Ducky; no cargo cases"),
    manual("S9.13", "The second review's checks on this PC", "runs the second review's list; each item names its own filter"),
    manual("S9.14", "Walk the coverage list before the release", "reads the coverage list; no cargo cases"),
    cases("S9.15", "Container cap and budget checks on this PC", ANY_HOST, &["caps::container_", "caps::budget_"]),
    cases("S9.16", "Container and memory checks on Linux in CI", &[Host::Linux], &["guests::", "caps::container_"]),
    cases("S9.17", "The Mac's Linux VM and containers on Intel in CI", &[Host::MacOs], &["guests::"]),
    cases("S9.18", "VM fallback on Windows without native walls in CI", &[Host::Windows], &["guests::"]),
    cases("S9.19", "Apple silicon hardware coverage", &[Host::MacOs], &["native::", "tools::", "guests::"]),
    cases("S9.20", "Watchdog, apps budget and cost checks on this PC", ANY_HOST, &["caps::watchdog_", "caps::apps_", "caps::cost_"]),
];

/// The libtest arguments that run `step_id`'s live cases, or why it can't run here.
pub fn launch_args(step_id: &str) -> Result<Vec<String>, String> {
    let step = STEPS.iter().find(|s| s.id.eq_ignore_ascii_case(step_id.trim())).ok_or_else(|| format!("no step {step_id:?}; steps: {}", STEPS.iter().map(|s| s.id).collect::<Vec<_>>().join(", ")))?;
    if step.filters.is_empty() {
        return Err(format!("{} ({}) is manual: {}", step.id, step.title, step.manual));
    }
    support::require_host(step.hosts)?;
    Ok(std::iter::once("--ignored").chain(step.filters.iter().copied()).map(String::from).collect())
}

/// How many cases a libtest run ran; an empty match is an error, never a pass.
pub fn count_ran(stdout: &str) -> Result<usize, String> {
    let counts: Vec<usize> = stdout.lines().filter_map(|l| l.trim().strip_prefix("running ")?.split_whitespace().next()?.parse().ok()).collect();
    match counts.iter().sum::<usize>() {
        _ if counts.is_empty() => Err("no `running N tests` line: the run did not start".into()),
        0 => Err("the filters matched no case".into()),
        n => Ok(n),
    }
}

/// The final-test launcher (see the top of this file). Ignored so a plain run skips it.
#[test]
#[ignore]
fn launch() {
    let step = std::env::var("WALLS_LIVE_STEP").expect("set WALLS_LIVE_STEP, e.g. S9.2");
    let args = launch_args(&step).unwrap_or_else(|why| panic!("{why}"));
    let minutes = std::env::var("WALLS_LIVE_TIMEOUT_MIN").ok().and_then(|m| m.parse().ok()).unwrap_or(60u64);
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(&args);
    let run = support::run_with_timeout(&mut cmd, Duration::from_secs(minutes * 60)).unwrap();
    println!("{}", run.text());
    let ran = count_ran(&run.stdout).unwrap_or_else(|why| panic!("{step}: {why}"));
    assert!(run.ok(), "{step}: {ran} cases ran and the run failed");
}

/// A child for the timeout check: sleeps only when the check asks it to.
#[test]
#[ignore]
fn support_sleeper() {
    if std::env::var_os("WALLS_LIVE_SLEEPER").is_some() {
        std::thread::sleep(Duration::from_secs(120));
    }
}

mod kit {
    use super::*;
    use std::fs;
    use std::time::SystemTime;
    use support::{Canary, DataRoot};

    #[test]
    fn zero_matches_are_rejected() {
        assert!(count_ran("\nrunning 0 tests\n\ntest result: ok. 0 passed").is_err());
        assert!(count_ran("error: no such test binary").is_err());
        assert_eq!(count_ran("running 3 tests\ntest native::a ... ok"), Ok(3));
    }

    #[test]
    fn every_step_from_s9_2_to_s9_20_has_filters_or_a_reason() {
        for n in 2..=20 {
            let id = format!("S9.{n}");
            let step = STEPS.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("{id} missing"));
            assert!(step.filters.is_empty() != step.manual.is_empty(), "{id}: filters xor a manual reason");
            for f in step.filters {
                assert!(RESERVED.iter().any(|m| f.strip_prefix(m).is_some_and(|rest| rest.starts_with("::"))), "{id}: {f} names no reserved module");
            }
        }
        assert!(launch_args("S9.6").unwrap_err().contains("manual"));
        assert!(launch_args("S9.99").is_err());
    }

    #[test]
    fn unsupported_hosts_skip_with_the_reason() {
        let why = support::require_host(&[]).unwrap_err();
        assert!(why.contains("skipped"), "{why}");
        assert!(support::host_or_skip(&[]).is_none());
        let here = support::current_host().expect("the kit runs on Windows, macOS and Linux");
        assert_eq!(support::require_host(ANY_HOST), Ok(here));
        let elsewhere = if here == Host::Linux { "S9.17" } else { "S9.16" };
        assert!(launch_args(elsewhere).unwrap_err().contains("skipped"));
    }

    #[test]
    fn abandoned_runs_are_swept_and_fresh_ones_kept() {
        let fresh = DataRoot::new("fresh").unwrap();
        let old = DataRoot::new("abandoned").unwrap();
        let old_path = old.path().to_path_buf();
        std::mem::forget(old); // a run that was killed before its drop
        let marker = fs::File::options().write(true).open(old_path.join(support::MARKER)).unwrap();
        marker.set_modified(SystemTime::now() - Duration::from_secs(48 * 3600)).unwrap();
        drop(marker);
        let stranger = support::base_dir().join(format!("not-ours-{}", std::process::id()));
        fs::create_dir_all(&stranger).unwrap();

        let removed = support::sweep_abandoned(Duration::from_secs(24 * 3600)).unwrap();
        assert!(removed.contains(&old_path) && !old_path.exists());
        assert!(fresh.path().exists() && stranger.exists());
        assert!(support::remove_owned(&stranger).is_err(), "a folder without the marker is never removed");
        fs::remove_dir(&stranger).unwrap();
    }

    #[test]
    fn two_fixtures_at_once_stay_apart() {
        let spawn = |label: &'static str| std::thread::spawn(move || {
            let root = DataRoot::new(label).unwrap();
            let canary = Canary::plant(&root, "secrets/fake.key").unwrap();
            (root, canary)
        });
        let (a, b) = (spawn("one"), spawn("two"));
        let ((root_a, canary_a), (root_b, canary_b)) = (a.join().unwrap(), b.join().unwrap());
        assert_ne!(root_a.path(), root_b.path());
        assert_ne!(canary_a.token(), canary_b.token());
        assert!(root_a.app_data().starts_with(root_a.path()));
        let path_a = root_a.path().to_path_buf();
        root_a.remove().unwrap();
        assert!(!path_a.exists());
        assert!(canary_b.intact() && root_b.snapshot().files >= 2, "removing one root left the other alone");
    }

    #[test]
    fn children_get_the_root_as_home_and_no_secrets() {
        let root = DataRoot::new("env").unwrap();
        let cmd = root.command("anything");
        let env: Vec<_> = cmd.get_envs().collect();
        let home = root.home();
        assert!(env.iter().any(|(k, v)| *k == "HOME" && *v == Some(home.as_os_str())));
        for (name, _) in std::env::vars_os().filter(|(name, _)| support::is_secret_name(name)) {
            assert!(env.iter().any(|(k, v)| *k == name.as_os_str() && v.is_none()), "{name:?} reaches the child");
        }
        use std::ffi::OsStr;
        for secret in ["GITHUB_TOKEN", "ANTHROPIC_API_KEY", "aws_secret_access_key", "DOCKER_CONFIG"] {
            assert!(support::is_secret_name(OsStr::new(secret)), "{secret}");
        }
        assert!(!support::is_secret_name(OsStr::new("PATH")) && !support::is_secret_name(OsStr::new("SystemRoot")));
    }

    #[test]
    fn a_child_past_its_timeout_is_killed_with_a_transcript() {
        let root = DataRoot::new("timeout").unwrap();
        let mut cmd = root.command(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "support_sleeper"]).env("WALLS_LIVE_SLEEPER", "1");
        let run = root.run(&mut cmd, Duration::from_secs(2)).unwrap();
        assert!(run.timed_out && !run.ok() && run.code.is_none());
        assert!(run.elapsed < Duration::from_secs(30), "{}", run.text());
        assert!(run.text().contains("timed out"));
    }
}
