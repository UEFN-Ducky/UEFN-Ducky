//! Live walls checks: escape attempts, VM and images, stacks and clusters, tools inside
//! the walls, caps and budgets, connection loops, speed. Every live case is `#[ignore]`:
//! a plain `cargo test` builds them and runs only the plain checks (this file's `kit` and
//! `index`, and each module's own).
//!
//! # Running a final-test step
//!
//! ```text
//! WALLS_LIVE_STEP=S9.2 cargo test -p backend --test walls_live -- --ignored --exact launch --nocapture
//! ```
//!
//! The launcher lists each of the step's filters ([`STEPS`]) first and fails when one
//! matches no case, then runs them and fails when nothing ran, when the host is not one
//! the step runs on, or when the step is manual. `WALLS_LIVE_TIMEOUT_MIN` changes its
//! 60-minute limit. The same filters by hand:
//! `cargo test -p backend --test walls_live -- --ignored native::escape::`.
//!
//! # Case modules
//!
//! Test names are `<module>::<case>`; [`MANIFEST`] ties every live case, by prefix, to
//! its OSes, engine, capability, least case count and cleanup, and `index` checks that
//! `--list --ignored` agrees with it. The CI workflows select by word ([`CI_WORDS`]).
//!
//! | module | file | cases |
//! |---|---|---|
//! | `native` | `walls_live/isolation.rs` | level report, refusal, escapes E1–E22 |
//! | `tools` | `walls_live/tools.rs` | agent tools C1–C14, review checks |
//! | `guests` | `walls_live/guests.rs` | Linux VM, VM fallback, images |
//! | `services` | `walls_live/services.rs` | stacks, networks, Kubernetes files; a real cluster |
//! | `caps` | `walls_live/resources.rs` | budgets and watchdog; `caps::net` connection loops |
//! | `speed` | `walls_live/speed.rs` | launch speed with the walls on |
//! | `next_containers` | `walls_live/next_containers.rs` | copy in, publish, debug shell, box OS |
//! | `next_vm` | `walls_live/next_vm.rs` | data location, disk size, migrate: on a throwaway VM, only when asked for by name |
//! | `next_network` | `walls_live/next_network.rs` | network rules, home network, devices, linked distro |
//! | `next_use` | `walls_live/next_use.rs` | project budget, file sync, a small model |
//! | `next_backup` | `walls_live/next_backup.rs` | volume backup and restore |
//! | `next_own_machine` | `walls_live/next_own_machine.rs` | a second VM of its own |
//! | `next_compose` | `walls_live/next_compose.rs` | stacks of an older Compose taken over, jobs, refused keys |

// A test crate on plain threads: blocking file and process calls are the point.
#![allow(clippy::disallowed_methods)]

#[path = "walls_live/can.rs"]
mod can;
#[path = "walls_live/support.rs"]
mod support;
#[path = "walls_live/isolation.rs"]
mod native;
#[path = "walls_live/tools.rs"]
mod tools;
#[path = "walls_live/guests.rs"]
mod guests;
#[path = "walls_live/services.rs"]
mod services;
#[path = "walls_live/resources.rs"]
mod caps;
#[path = "walls_live/speed.rs"]
mod speed;
#[path = "walls_live/next_containers.rs"]
mod next_containers;
#[path = "walls_live/next_vm.rs"]
mod next_vm;
#[path = "walls_live/next_network.rs"]
mod next_network;
#[path = "walls_live/next_use.rs"]
mod next_use;
#[path = "walls_live/next_backup.rs"]
mod next_backup;
#[path = "walls_live/next_own_machine.rs"]
mod next_own_machine;
#[path = "walls_live/next_compose.rs"]
mod next_compose;
#[path = "walls_live/vm_teardown.rs"]
mod vm_teardown;
#[path = "walls_live/known.rs"]
mod known;
#[path = "walls_live/busy.rs"]
mod busy;
#[path = "walls_live/this_pc.rs"]
mod this_pc;

use std::time::Duration;
use support::{Host, ANY_HOST};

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

/// The exact filters of S9.2 to S9.20 and S9.29.
pub const STEPS: &[Step] = &[
    cases("S9.2", "Escape attempts on this PC", ANY_HOST, &["native::escape::", "native::local_servers::"]),
    // tools::os_ needs the VM like the guest cases; S9.9 stays a native-walls step.
    cases("S9.3", "VM and image checks on this PC", ANY_HOST, &["guests::", "tools::os_"]),
    cases("S9.4", "Walls checks on macOS in CI", &[Host::MacOs], &["native::report_level", "native::escape::"]),
    cases("S9.5", "Walls and package checks on Linux in CI", &[Host::Linux], &["native::report_level", "native::escape::"]),
    manual("S9.6", "One walled chat in a test build", "UI step in a test build of Ducky; no cargo cases"),
    cases("S9.7", "Stack, network and Kubernetes-file checks on this PC", ANY_HOST, &["services::files_"]),
    cases("S9.8", "Real-cluster checks on this PC", ANY_HOST, &["services::cluster_"]),
    cases("S9.9", "Agent tools inside the walls on this PC", ANY_HOST, &["tools::c"]),
    cases("S9.10", "What GitHub's Windows runners support", &[Host::Windows], &["native::report_level", "native::refused_or_vm"]),
    cases("S9.11", "Speed budgets with the walls on", ANY_HOST, &["speed::"]),
    manual("S9.12", "The Sandbox tab in the test build", "UI step in a test build of Ducky; no cargo cases"),
    cases("S9.13", "The second review's checks on this PC", ANY_HOST, &["native::review::", "tools::review_"]),
    manual("S9.14", "Walk the coverage list before the release", "reads the coverage list; no cargo cases"),
    cases("S9.15", "Container cap and budget checks on this PC", ANY_HOST, &["caps::container_", "caps::budget_"]),
    cases("S9.16", "Linux's own VM, containers and memory checks on Linux in CI", &[Host::Linux], &["guests::", "services::", "caps::container_", "caps::watchdog_"]),
    cases("S9.17", "The Mac's Linux VM and containers on Intel in CI", &[Host::MacOs], &["guests::", "services::"]),
    cases("S9.18", "VM fallback on Windows without native walls in CI", &[Host::Windows], &["guests::", "services::files_"]),
    cases("S9.19", "Apple silicon hardware coverage", &[Host::MacOs], &["native::escape::", "tools::", "guests::"]),
    cases("S9.20", "Watchdog, apps budget and cost checks on this PC", ANY_HOST, &["caps::watchdog_", "caps::apps_", "caps::cost_"]),
    // By prefix: the bare word also selects `speed::leak_relay_sockets_close`, which is S9.11's.
    cases("S9.29", "Connection-loop checks on this PC", ANY_HOST, &["caps::net::sockets_"]),
];

/// What a group of live cases needs and leaves behind. `samples`: the least number of
/// cases its prefix must select (fewer is a failure, zero above all).
pub struct Group {
    pub prefix: &'static str,
    pub hosts: &'static [Host],
    pub engine: &'static str,
    pub capability: &'static str,
    pub samples: usize,
    pub cleanup: &'static str,
}

const fn group(prefix: &'static str, hosts: &'static [Host], engine: &'static str, capability: &'static str, samples: usize, cleanup: &'static str) -> Group {
    Group { prefix, hosts, engine, capability, samples, cleanup }
}

/// Every live case belongs to exactly one group (`index::every_live_case_is_in_the_manifest`).
pub const MANIFEST: &[Group] = &[
    group("native::report_level", ANY_HOST, "native walls", "prints the walls level and its reason", 1, "nothing to clear"),
    group("native::refused_or_vm", ANY_HOST, "native walls or Ducky's VM", "a host without native walls refuses or takes the VM, never unwalled", 1, "its DataRoot"),
    group("native::escape::", ANY_HOST, "native walls (AppContainer, Seatbelt, Landlock)", "escape attempts E1–E20 and E23, a refused start, positives", 39, "its DataRoot; canaries checked intact"),
    group("native::local_servers::", ANY_HOST, "native walls + the local-servers grant", "PC servers closed by default, allowed per sandbox, secret required, agents can't allow", 5, "its DataRoot; the grant is forgotten"),
    group("native::review::", ANY_HOST, "native walls", "E21, E22: shared build folder, inherited handle", 3, "its DataRoot"),
    group("tools::c", ANY_HOST, "native walls + sandbox tools in-process", "agent tools C1–C16 (C13 twice)", 17, "child clears its sandbox; parent removes the DataRoot"),
    group("tools::review_", ANY_HOST, "native walls + sandbox tools in-process", "the second review's tool checks", 8, "child clears its sandbox; parent removes the DataRoot"),
    group("tools::os_", ANY_HOST, "Ducky's Linux VM + sandbox tools in-process", "a sandbox that runs as Ubuntu instead of this PC's OS", 5, "the case clears its OS choice; the sandbox's clear removes the box"),
    group("guests::vm_", ANY_HOST, "Ducky's Linux VM (vm::production)", "VM walls, transfers, timeouts, idle stop; Windows reach-back and drives", 12, "Owned: only the case's OwnerKey resources"),
    group("guests::images_", ANY_HOST, "Ducky's Linux VM (vm::production)", "owner-aware image delete and cleanup", 3, "Owned: only the case's OwnerKey images"),
    group("guests::refused_or_vm_", ANY_HOST, "Ducky's Linux VM or none", "refusal names the fix; never unwalled", 2, "its DataRoot"),
    group("services::files_", ANY_HOST, "Podman machine via Ducky-Backend MCP", "stacks, shared networks, Kubernetes files", 6, "clears its chats' sandboxes, then its DataRoot"),
    group("services::cluster_", ANY_HOST, "Podman machine + cluster via Ducky-Backend MCP", "real cluster: start, image, hiding, helm, stop", 7, "clears its chats' sandboxes, then its DataRoot"),
    group("caps::budget_", ANY_HOST, "budgets API (product)", "automatic rows, one row alone, stale shares", 3, "Session shutdown, then its DataRoot"),
    group("caps::container_", ANY_HOST, "budgets API + container engine", "container cap stops alone, full budget refuses", 2, "Session shutdown, then its DataRoot"),
    group("caps::apps_", ANY_HOST, "budgets API (apps and terminals)", "an app over its cap stops alone", 1, "Session shutdown, then its DataRoot"),
    group("caps::watchdog_", ANY_HOST, "Ducky's watchdog", "attribution, low-priority fallback, owned shutdown, history", 4, "Session shutdown, then its DataRoot"),
    group("caps::cost_", ANY_HOST, "budgets API (product)", "measuring is almost free; nothing running means no tick", 2, "Session shutdown, then its DataRoot"),
    group("caps::net::sockets_", ANY_HOST, "walls relay + watchdog", "connection loops stopped at their cap (bounded: 4,000 or 20 s)", 7, "programs stopped, then its DataRoot"),
    group("speed::", ANY_HOST, "native walls vs unwalled control", "launch-speed medians of 20 ABBA trials after 2 warmups; leaks back to baseline", 8, "its DataRoot"),
    group("next_containers::", next_containers::PCS, "Ducky's Linux VM via Ducky-Backend MCP and panel", "copy in, publish, debug shell, the four systems, variables and saved keys", 7, "removes its saved keys, clears its chats' sandboxes, then its DataRoot"),
    group("next_vm::", next_containers::PCS, "a throwaway VM of the case's own", "a volume survives a move, a resize, a shrink, a kill and an engine update", 3, "the child's DataRoot with its VM"),
    group("next_network::", next_containers::PCS, "Ducky's Linux VM; a cluster and a distro of the case's own", "network rules, the home network, devices, a linked distro, builds and pods", 8, "opens the rule again, unregisters its distros, clears its chats' sandboxes, then its DataRoot"),
    group("next_use::", next_containers::PCS, "Ducky's Linux VM via Ducky-Backend MCP and panel", "a project's budget, 20,000 synced files, a small model", 3, "takes back the budget, ends the sync, removes the model, clears its chats' sandboxes, then its DataRoot"),
    group("next_backup::", next_containers::PCS, "Ducky's Linux VM via Ducky-Backend MCP and panel", "a volume's backup and its restore", 1, "clears its chats' sandboxes, then its DataRoot"),
    group("next_own_machine::", next_containers::PCS, "Ducky's Linux VM and a second one of the case's own", "a machine of its own beside the shared one", 1, "removes the second VM, clears its chats' sandboxes, then its DataRoot"),
    group("next_compose::", next_containers::PCS, "Ducky's Linux VM via Ducky-Backend MCP and panel", "a stack and a page project of an older Compose taken over, copies waited for, a job, refused keys", 4, "clears its chats' sandboxes, then its DataRoot"),
];

/// Ignored entries that are not live cases: children and helpers other cases start, and the
/// VM set-up and the slow VM's switch a fresh CI machine runs first (they do nothing unasked).
pub const HELPERS: &[&str] = &["launch", "support_sleeper", "::probe_child", "::hog_name", "::hog_child", "::loop_child", "::setup_vm_on_a_fresh_machine", "::turn_on_the_slow_vm"];

/// The words the CI workflows pass (each alone on macOS): each must select a live case.
pub const CI_WORDS: &[&str] = &["report_level", "escape", "tools", "review", "images", "vm", "stacks", "kube", "k8s", "watchdog", "refused_or_vm", "speed", "sockets"];
/// Words the workflows pass that select nothing, with what selects their cases. Each is
/// a recorded failure in CI (`tests_matched 0`) until the workflow switches to the fix.
pub const DEAD_CI_WORDS: &[(&str, &str)] = &[("resources", "caps::")];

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

/// The ignored live cases `filters` select in this binary (helpers left out).
pub fn listed(filters: &[&str]) -> Vec<String> {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("this test binary"));
    cmd.args(["--list", "--ignored"]).args(filters);
    let t = support::run_with_timeout(&mut cmd, Duration::from_secs(120)).expect("list the cases");
    assert!(t.ok(), "listing failed\n{}", t.text());
    t.stdout.lines().filter_map(|l| l.trim_end().strip_suffix(": test")).filter(|n| !HELPERS.iter().any(|h| if h.starts_with("::") { n.ends_with(h) } else { n == h })).map(String::from).collect()
}

/// The final-test launcher (see the top of this file). Ignored so a plain run skips it.
#[test]
#[ignore]
fn launch() {
    let step = std::env::var("WALLS_LIVE_STEP").expect("set WALLS_LIVE_STEP, e.g. S9.2");
    let args = launch_args(&step).unwrap_or_else(|why| panic!("{why}"));
    for filter in &args[1..] {
        assert!(!listed(&[filter.as_str()]).is_empty(), "{step}: the filter {filter} matches no case");
    }
    let minutes = std::env::var("WALLS_LIVE_TIMEOUT_MIN").ok().and_then(|m| m.parse().ok()).unwrap_or(60u64);
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(&args);
    if step.trim().eq_ignore_ascii_case("S9.15") || step.trim().eq_ignore_ascii_case("S9.13") {
        cmd.arg("--test-threads=1");
    }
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

/// Discovery: what `--list --ignored` finds agrees with STEPS, MANIFEST and CI_WORDS.
mod index {
    use super::*;

    #[test]
    fn every_live_case_is_in_the_manifest_once_and_each_group_is_full() {
        let all = listed(&[]);
        assert!(!all.is_empty(), "no live case listed");
        for name in &all {
            let groups: Vec<&str> = MANIFEST.iter().filter(|g| name.starts_with(g.prefix)).map(|g| g.prefix).collect();
            assert_eq!(groups.len(), 1, "{name} is in groups {groups:?}; each live case needs exactly one");
        }
        for g in MANIFEST {
            let found = all.iter().filter(|n| n.starts_with(g.prefix)).count();
            assert!(found >= g.samples, "{}: {found} cases, expected at least {}", g.prefix, g.samples);
            assert!(!g.hosts.is_empty() && !g.engine.is_empty() && !g.capability.is_empty() && !g.cleanup.is_empty(), "{}", g.prefix);
        }
    }

    #[test]
    fn every_step_selects_live_cases() {
        for step in STEPS.iter().filter(|s| !s.filters.is_empty()) {
            let found = listed(step.filters);
            assert!(!found.is_empty(), "{}: its filters {:?} select no case", step.id, step.filters);
            for f in step.filters {
                assert!(!listed(&[*f]).is_empty(), "{}: {f} selects no case", step.id);
            }
        }
    }

    #[test]
    fn s9_29_selects_the_socket_cases() {
        let step = STEPS.iter().find(|s| s.id == "S9.29").expect("S9.29 in STEPS");
        let found = listed(step.filters);
        assert!(found.iter().any(|n| n.contains("::sockets_")), "{found:?}");
        assert!(found.iter().all(|n| n.starts_with("caps::net::sockets_")), "sockets selects only the loop cases: {found:?}");
    }

    #[test]
    fn the_ubuntu_cases_are_in_a_group_and_run_with_the_vm_step() {
        let step = STEPS.iter().find(|s| s.id == "S9.3").expect("S9.3 in STEPS");
        assert_eq!(step.filters, ["guests::", "tools::os_"]);
        assert!(!STEPS.iter().find(|s| s.id == "S9.9").unwrap().filters.contains(&"tools::os_"), "S9.9 stays native walls only");
        let group = MANIFEST.iter().find(|g| g.prefix == "tools::os_").expect("a tools::os_ group");
        assert_eq!(group.samples, 5);
        let found = listed(&["tools::os_"]);
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(listed(step.filters).iter().filter(|n| n.starts_with("tools::os_")).count() == 5);
    }

    #[test]
    fn each_ci_word_selects_live_cases() {
        for word in CI_WORDS {
            assert!(!listed(&[*word]).is_empty(), "the CI word {word} selects no case");
        }
        for &(word, fix) in DEAD_CI_WORDS {
            assert!(listed(&[word]).is_empty(), "{word} selects cases again: drop it from DEAD_CI_WORDS");
            assert!(!listed(&[fix]).is_empty(), "{fix} (for {word}) selects no case");
        }
    }

    #[test]
    fn an_unknown_filter_is_a_failure_not_an_empty_pass() {
        assert!(listed(&["no_such_case_anywhere"]).is_empty());
        assert!(count_ran("running 0 tests\n").is_err());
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
    fn every_step_has_filters_or_a_reason() {
        for id in (2..=20).chain([29]).map(|n| format!("S9.{n}")) {
            let step = STEPS.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("{id} missing"));
            assert!(step.filters.is_empty() != step.manual.is_empty(), "{id}: filters xor a manual reason");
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
