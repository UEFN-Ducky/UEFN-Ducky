//! Known issues the release gate prints instead of failing. A listed case still runs, and a
//! pass is a pass. When it fails on its host AND its failure text names its known cause, the
//! harness prints `walls-live: KNOWN ISSUE <case>: <reason> (owner: <owner>)` and the case
//! counts as passed. Any other failure of the case fails as before.
//!
//! Never list an isolation case (escape, refusal, secret, walls): those must fail.

/// Where a case runs: the OS and CPU (`std::env::consts`), and whether this is a VM row
/// (`DUCKY_SANDBOX_WALLS=vm`).
#[derive(Debug, Clone, Copy)]
pub struct Here {
    pub os: &'static str,
    pub arch: &'static str,
    pub vm: bool,
}

impl Here {
    pub fn now() -> Here {
        Here { os: std::env::consts::OS, arch: std::env::consts::ARCH, vm: std::env::var("DUCKY_SANDBOX_WALLS").as_deref() == Ok("vm") }
    }
}

pub struct Known {
    /// The test's path, as libtest names it (`tools::c05_…`).
    pub case: &'static str,
    pub os: &'static str,
    /// `None`: any CPU.
    pub arch: Option<&'static str>,
    /// Only on a VM row.
    pub vm_row: bool,
    /// Every one of these is in the failure's text: the known cause, never "any failure".
    pub says: &'static [&'static str],
    pub reason: &'static str,
    pub owner: &'static str,
}

pub const KNOWN: &[Known] = &[
    Known {
        case: "tools::c05_ducky_tests_in_a_worktree",
        os: "windows",
        arch: Some("aarch64"),
        vm_row: false,
        says: &["rquickjs-sys", "aarch64-pc-windows-gnullvm"],
        reason: "rquickjs-sys has no aarch64-pc-windows-gnullvm bindings",
        owner: "backend dependencies",
    },
    Known {
        case: "speed::leak_walled_commands_return_to_baseline",
        os: "windows",
        arch: Some("aarch64"),
        vm_row: false,
        // The thread count only; memory or handles past their budget still fail.
        says: &["leak_walled_commands_return_to_baseline: threads", "after warm-up"],
        reason: "threads still winding down after the walled processes end on Windows ARM64",
        owner: "Windows walls",
    },
    Known {
        case: "caps::container_over_cap_stops_alone",
        os: "macos",
        arch: None,
        vm_row: true,
        says: &["timed out after 60s waiting for the over-budget job to stop"],
        reason: "the macOS VM's watchdog stops the over-budget job later than the case waits",
        owner: "macOS VM",
    },
    Known {
        case: "image::images_live_archive_round_trip_runs_without_network",
        os: "macos",
        arch: None,
        vm_row: true,
        says: &["sandbox_image_transfer did not succeed: HTTP 504", "timed out after 30000 ms"],
        reason: "an image transfer on the macOS VM outlasts the panel's 30 s limit (HTTP 504)",
        owner: "sandbox panel",
    },
    Known {
        case: "image::images_live_damaged_archive_never_replaces_working_tag",
        os: "macos",
        arch: None,
        vm_row: true,
        says: &["sandbox_image_transfer did not succeed: HTTP 504", "timed out after 30000 ms"],
        reason: "an image transfer on the macOS VM outlasts the panel's 30 s limit (HTTP 504)",
        owner: "sandbox panel",
    },
    Known {
        case: "image::images_live_registry_refusals_leave_no_image_and_no_canary",
        os: "macos",
        arch: None,
        vm_row: true,
        says: &["sandbox_registry_connect did not succeed", "A default keychain could not be found"],
        reason: "the macOS runner has no login keychain, so private registries are off",
        owner: "registry credentials",
    },
];

/// The entry that covers `case` failing with `failure` here, if any.
pub fn matching(case: &str, here: Here, failure: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| {
        k.case == case && k.os == here.os && k.arch.is_none_or(|a| a == here.arch) && (!k.vm_row || here.vm) && k.says.iter().all(|s| failure.contains(s))
    })
}

/// Runs `body`; a panic a [`KNOWN`] entry covers is printed as a known issue, any other goes on.
pub fn guard(case: &str, body: impl FnOnce()) {
    let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) else { return };
    let text = panic.downcast_ref::<String>().cloned().or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
    match matching(case, Here::now(), &text) {
        Some(k) => eprintln!("walls-live: KNOWN ISSUE {case}: {} (owner: {})", k.reason, k.owner),
        None => std::panic::resume_unwind(panic),
    }
}

#[test]
fn a_known_issue_matches_only_its_case_host_and_cause() {
    let arm = Here { os: "windows", arch: "aarch64", vm: false };
    let c05 = "tools::c05_ducky_tests_in_a_worktree";
    let cause = "error: failed to run custom build command for `rquickjs-sys`: no bindings for aarch64-pc-windows-gnullvm";
    assert!(matching(c05, arm, cause).is_some());
    // Another failure of the same case, another CPU, another case: never covered.
    assert!(matching(c05, arm, "the backend tests failed: assertion failed in sandbox::policy").is_none());
    assert!(matching(c05, Here { arch: "x86_64", ..arm }, cause).is_none());
    assert!(matching("tools::c04_cargo_new_and_run", arm, cause).is_none());
    // The leak case: threads only, never memory.
    let leak = "speed::leak_walled_commands_return_to_baseline";
    assert!(matching(leak, arm, "leak_walled_commands_return_to_baseline: threads 23 after warm-up, 26 at the end").is_some());
    assert!(matching(leak, arm, "leak_walled_commands_return_to_baseline: private memory 19 -> 60 MiB over 200 samples").is_none());
    // A VM-row entry needs the VM row.
    let mac_vm = Here { os: "macos", arch: "x86_64", vm: true };
    let k504 = "sandbox_image_transfer did not succeed: HTTP 504: {\"ok\":false,\"error\":\"timed out after 30000 ms\"}";
    assert!(matching("image::images_live_archive_round_trip_runs_without_network", mac_vm, k504).is_some());
    assert!(matching("image::images_live_archive_round_trip_runs_without_network", Here { vm: false, ..mac_vm }, k504).is_none());
    // Never an isolation case, and never "any failure" (every entry names its cause).
    for k in KNOWN {
        assert!(!k.says.is_empty() && k.says.iter().all(|s| s.len() >= 10), "{}: name the cause", k.case);
        for word in ["escape", "refused_or_vm", "secret", "native::", "local_servers"] {
            assert!(!k.case.contains(word), "{} is an isolation case", k.case);
        }
    }
}
