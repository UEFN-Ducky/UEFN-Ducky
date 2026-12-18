//! The tools agents use, run through the real walls: S9.9 (C1–C14) and the second
//! review's checks of S9.13 (E21, E22 and the `review_*` list).
//!
//! # Filters (for the harness's `STEPS`)
//!
//! | step | filter | runs |
//! |---|---|---|
//! | S9.9 | `tools::c` | C1–C14 (`c01_` … `c14_`, C13 twice), plus `c15_` walled `sh` and `c16_` closed loopback (Windows), and `containers_are_refused_on_linux` (Linux) |
//! | S9.13 | `tools::review_` | E21, E22 and the six review checks |
//! | OS17 | `tools::os_` | a sandbox set to run as Ubuntu (needs Ducky's Linux VM) |
//!
//! `tools::` runs both. [`FILTERS`] holds the same table, and a plain test checks that each
//! filter matches at least one case.
//!
//! # How a case runs
//!
//! The ignored test libtest picks is the parent. It makes a fresh [`DataRoot`], then runs
//! this test binary again with only that case selected. The child gets the root as its home
//! and app data, so it holds its own Ducky backend: it drives the sandbox tools in-process
//! (`backend::sandbox::call`, what `sandbox_run`, `sandbox_http`… land on) and the walls they
//! start. No case touches the person's sandboxes, and two cases never share state. The root
//! is removed when the parent ends, a failure included; the child clears its sandbox.
//!
//! Every case first checks the walls: a plain command must run, and reading a canary
//! outside the sandbox must fail without its token in the output.
//!
//! Product layout (S1.18): no fixture lists a folder above the sandbox. On Windows the walled
//! tools are Ducky's own copies, set up with `sandbox_setup` first (Rust included, never the
//! person's `.rustup`), and the sandbox runs on its drive letter.
//!
//! Outcomes: a child printing `WALLS_LIVE_SKIP: <why>` (optional software or a platform
//! capability missing) is an explicit skip, shown in the output. A timeout, a child that
//! ran no case or more than one, or a failed assertion is a failure.
#![allow(clippy::disallowed_methods)] // a test: blocking file and process calls are the point

use super::support::{self, DataRoot, Host, Transcript, ANY_HOST};
use backend::api::{self, Api};
use backend::store;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Step → filter, for `walls_live.rs`'s `STEPS`.
pub const FILTERS: &[(&str, &str)] = &[("S9.9", "tools::c"), ("S9.13", "tools::review_"), ("OS17", "tools::os_")];

/// Set in a child: the phase it runs.
const CHILD: &str = "WALLS_LIVE_TOOLS_CHILD";
/// Set in a child: the parent's data root.
const ROOT: &str = "WALLS_LIVE_TOOLS_ROOT";
/// A child's line saying the case skipped, and why.
const SKIP: &str = "WALLS_LIVE_SKIP:";
/// A killed phase's line saying its setup is done and it may be killed now.
const READY: &str = "WALLS_LIVE_READY";

/// Set in a child whose case runs against the Linux VM that was set up: Ducky's data is the
/// folder `WALLS_LIVE_DATA` names, not the child's own root ([`VM_SUBJECT`]).
const SHARED: &str = "WALLS_LIVE_TOOLS_SHARED";

/// Cases whose subject is the VM itself: on a machine with no native walls they run against
/// the VM that was set up, or end "unsupported here" with the product's reason (`can`).
const VM_SUBJECT: [&str; 2] = ["review_a_stack_keeps_the_vm_up", "review_a_vm_left_running_stops"];

/// Cases that run a sandbox as a Linux box: they need a Linux VM on every PC, native walls or
/// not, so they run in the data folder whose VM was set up whenever `WALLS_LIVE_DATA` names
/// one. A fresh root of their own has no VM and could only skip.
const OS_BOX: [&str; 4] = ["os_ubuntu_is_really_ubuntu", "os_choice_keeps_the_work_files", "os_ubuntu_is_still_walled", "os_back_to_this_pc"];

/// The review cases that start a container, stack or image build: they need a container
/// engine on every PC (the two [`VM_SUBJECT`] cases among them), so like [`OS_BOX`] they run
/// in the data folder whose VM was set up whenever `WALLS_LIVE_DATA` names one.
const ENGINE_REVIEW: [&str; 6] = [
    "review_a_stack_keeps_the_vm_up",
    "review_a_vm_left_running_stops",
    "review_short_names_resolve",
    "review_a_stack_binds_a_sandbox_folder",
    "review_memory_follows_the_pc",
    "review_a_long_build_is_not_stuck",
];

/// The data folder case `name`'s children run in, `None` for its own root: where a VM-subject
/// case was `placed`, else the `set_up` VM's folder for a case that needs a Linux VM or engine.
fn vm_data_for(name: &str, placed: Option<PathBuf>, set_up: Option<PathBuf>) -> Option<PathBuf> {
    placed.or_else(|| set_up.filter(|_| OS_BOX.contains(&name) || ENGINE_REVIEW.contains(&name)))
}

/// `WALLS_LIVE_REQUIRE_VM=1`: this run must have Ducky's Linux VM, so a case that needs it fails
/// instead of skipping.
const REQUIRE_VM: &str = "WALLS_LIVE_REQUIRE_VM";

/// The skip for a case that needs the Linux VM, or the failure where the VM is required.
fn vm_skip(required: bool, why: String) -> Result<Skip, String> {
    if required {
        return Err(format!("the Linux VM is required in this run ({REQUIRE_VM}=1): {why}"));
    }
    Ok(Skip(why))
}

/// [`vm_skip`] in a case: the skip, or the case fails with the reason.
fn needs_vm(why: String) -> Skip {
    vm_skip(std::env::var(REQUIRE_VM).is_ok_and(|v| v == "1"), why).unwrap_or_else(|failure| panic!("{failure}"))
}

/// Set in a child: the folder, outside every data root, that keeps the one downloaded walled
/// `sh` for all cases ([`sh_cache`]).
const SH_CACHE: &str = "WALLS_LIVE_SH_CACHE";
/// In the cache folder: one line per real download, so a run's downloads can be counted.
const SH_DOWNLOADS: &str = "downloads.log";

/// A test knob: the VM idle time the child applies (`vm::idle::apply_setting`, S6.11).
/// Settings' own `sandbox_idle_stop_minutes` is at least a minute; the review asks 20 s.
const IDLE_ENV: &str = "WALLS_LIVE_VM_IDLE_SECS";
/// S1.7: Playwright's Chromium (and Electron) start inside the walls only with `--no-sandbox`.
/// `WALLS_LIVE_CHROMIUM_ARGS` (space separated) overrides.
const S1_7_CHROMIUM_FLAGS: &[&str] = &["--no-sandbox"];
/// The `sandbox::call` routes the cases use.
const ROUTES: &[&str] = &["open", "run", "output", "launch", "look", "stop", "http", "worktree", "setup", "mcp", "status", "clear"];
/// The agent tools the engine cases use (`backend::tools::table()`, not `sandbox::call`).
const ENGINE_TOOLS: &[&str] = &["sandbox_stack_up", "sandbox_stack_down", "sandbox_kube_apply", "sandbox_kube_delete", "sandbox_image_build"];

// ── cases ───────────────────────────────────────────────────────────────────

/// Skipped, with the reason shown in the output.
pub struct Skip(pub String);
type Case = Result<(), Skip>;

/// One phase of a case: one child run. `killed`: the parent kills the child once it prints
/// [`READY`] (a backend that dies while its work runs).
struct Phase {
    name: &'static str,
    timeout: Duration,
    killed: bool,
}

fn one(minutes: u64) -> Vec<Phase> {
    vec![Phase { name: "run", timeout: Duration::from_secs(minutes * 60), killed: false }]
}

struct Opts {
    name: &'static str,
    hosts: &'static [Host],
    phases: Vec<Phase>,
    /// The child's app-data folder name inside the root, instead of `local` (C13).
    appdata: Option<&'static str>,
    env: &'static [(&'static str, &'static str)],
}

macro_rules! cases {
    ($( $(#[doc = $doc:literal])* $name:ident [$hosts:expr] $phases:expr $(, appdata $dir:literal)? $(, env $env:expr)? => $body:path; )*) => {
        /// Every case, for the discovery checks.
        pub const NAMES: &[&str] = &[$(stringify!($name)),*];
        $(
            $(#[doc = $doc])*
            #[test]
            #[ignore]
            fn $name() {
                let opts = Opts {
                    name: stringify!($name),
                    hosts: $hosts,
                    phases: $phases,
                    appdata: None $(.or(Some($dir)))?,
                    env: [&[] as &'static [(&'static str, &'static str)] $(, $env)?].last().copied().unwrap_or_default(),
                };
                isolated(&opts, $body);
            }
        )*
    };
}

const WINDOWS: &[Host] = &[Host::Windows];
const LINUX: &[Host] = &[Host::Linux];
const IDLE_20: &[(&str, &str)] = &[(IDLE_ENV, "20")];

cases! {
    /// C1: `npm init -y && npm i left-pad esbuild`, then `require('left-pad')`.
    c01_npm_installs_and_requires [ANY_HOST] one(20) => c01_npm;
    /// C2: `vite` serves a page and `sandbox_http` answers 200 through the relay.
    c02_vite_answers_through_sandbox_http [ANY_HOST] one(20) => c02_vite;
    /// C3: a venv, `pip install requests`, `import requests`.
    c03_python_venv_and_pip [ANY_HOST] one(20) => c03_python;
    /// C4: `cargo new hi && cargo run`, built in the sandbox's own build folder.
    c04_cargo_new_and_run [ANY_HOST] one(20) => c04_cargo;
    /// C5: Ducky's `sandbox::policy` tests in a worktree that shares the build folder.
    c05_ducky_tests_in_a_worktree [ANY_HOST] one(75) => c05_ducky_worktree;
    /// C6: `git init` and a commit; a clone of a public repo.
    c06_git_commit_and_public_clone [ANY_HOST] one(10) => c06_git;
    /// C7: S3.10's worktree flow against a local bare `origin`.
    c07_worktree_flow_with_a_local_origin [ANY_HOST] one(10) => c07_worktree_flow;
    /// C8: PowerShell `Invoke-WebRequest` and bash `curl` over https.
    c08_https_from_powershell_and_curl [ANY_HOST] one(5) => c08_https;
    /// C9: a background run streams; a timeout stops what it left running.
    c09_background_streams_and_timeout_stops_leftovers [ANY_HOST] one(5) => c09_background;
    /// C10: headless Chromium through Playwright, with S1.7's flag.
    c10_playwright_headless_chromium [ANY_HOST] one(40) => c10_playwright;
    /// C11: a window app's window is captured by `sandbox_look`.
    c11_window_captured_by_sandbox_look [WINDOWS] one(5) => c11_window;
    /// C12: a stdio MCP server installed in `work` lists its tools.
    c12_stdio_mcp_server_lists_tools [ANY_HOST] one(10) => c12_mcp;
    /// C13: a sandbox whose path holds a space and a non-ASCII letter.
    c13_space_and_non_ascii_sandbox_path [ANY_HOST] one(5), appdata "Dücky walls live" => c13_odd_path;
    /// C13: a 300-character path in `work`.
    c13_300_character_path_in_work [ANY_HOST] one(5) => c13_long_path;
    /// C14: `sandbox_run(trace=true)` on a denied read names the denied folder. A short name:
    /// the walls stamp 50 characters into the report file's name, and it must stay under 260.
    c14_trace_denied [ANY_HOST] one(5) => c14_trace;
    /// S3.3b: walled bash on Windows is the pinned busybox `sh`; Git Bash never starts walled.
    c15_walled_bash_is_sh_on_windows [WINDOWS] one(5) => c15_walled_sh;
    /// S3.13b: with loopback closed, `cargo fetch` and `curl` pass or name "Allow local servers".
    c16_closed_loopback_names_the_fix [WINDOWS] one(20) => c16_loopback;
    /// Linux has no containers in this version: a box, a stack and an image build are each
    /// refused with the product's sentence, nothing of the engine starts, a walled program runs.
    containers_are_refused_on_linux [LINUX] one(10) => containers_refused;

    /// E21: the shared Rust build folder is writable only from a sandbox with a worktree (S3.11).
    review_shared_build_folder [ANY_HOST] one(10) => e21_shared_build_folder;
    /// E22: an inheritable handle to a file outside can't be read inside the walls (S2.10).
    review_inherited_handle [ANY_HOST] one(5) => e22_inherited_handle;
    /// A running stack keeps the VM up past its idle limit; after `down` it stops (S6.11).
    // 20 minutes: on the Intel Mac's 1-CPU VM, set-up, `up` and the 75 s idle wait used all of
    // 10 and the case was cut in its last check (the VM stopping after `down`).
    review_a_stack_keeps_the_vm_up [ANY_HOST] one(20), env IDLE_20 => review_stack_vm;
    /// A VM left running by a killed backend stops after the idle time (S6.11).
    // `check` waits up to 240 s itself after the backend and the VM come up: on the Intel Mac's
    // VM that set-up alone took most of 300 s, which cut the case before it asserted.
    review_a_vm_left_running_stops [ANY_HOST] vec![
        Phase { name: "start", timeout: Duration::from_secs(15 * 60), killed: true },
        Phase { name: "check", timeout: Duration::from_secs(15 * 60), killed: false },
    ], env IDLE_20 => review_vm_left_running;
    /// `image='busybox'`, `FROM busybox` and `bitnami/git` resolve on Docker Hub, no prompt (S7.11).
    review_short_names_resolve [ANY_HOST] one(20) => review_short_names;
    /// A compose bind `./data:/data` and a kube `hostPath` land in `work` (S7.12).
    review_a_stack_binds_a_sandbox_folder [ANY_HOST] one(15) => review_binds;
    /// The box's memory cap is below the machine's total (S6.12).
    review_memory_follows_the_pc [ANY_HOST] one(10) => review_memory;
    /// An image build sleeping 130 s is neither cut nor reported stuck (S8.22).
    review_a_long_build_is_not_stuck [ANY_HOST] one(20) => review_long_build;

    /// OS17: a sandbox set to `ubuntu` runs `cat /etc/os-release` in an Ubuntu box.
    os_ubuntu_is_really_ubuntu [ANY_HOST] one(30) => os_ubuntu;
    /// OS17: a file written in `work` before the switch is there inside the box.
    os_choice_keeps_the_work_files [ANY_HOST] one(30) => os_keeps_work;
    /// OS17: the box sees only its mounted folders: no home on the PC, no sandbox root.
    os_ubuntu_is_still_walled [ANY_HOST] one(30) => os_still_walled;
    /// OS17: clearing the choice runs the next command on the PC's own OS again.
    os_back_to_this_pc [ANY_HOST] one(30) => os_back_to_pc;
    /// OS17: a chat that never chose runs as before.
    os_no_choice_changes_nothing [ANY_HOST] one(5) => os_no_choice;
}

/// How C1 starts esbuild. On Windows `bin/esbuild` is a script node runs. On macOS and Linux
/// esbuild's install puts the native binary itself there, so node reads it as a script and
/// fails ("SyntaxError: Invalid or unexpected token", macOS CI, Dec 14 2026): it is started as
/// the program it is.
fn esbuild_version(windows: bool) -> &'static str {
    if windows {
        "node c1/node_modules/esbuild/bin/esbuild --version"
    } else {
        "c1/node_modules/esbuild/bin/esbuild --version"
    }
}

fn c01_npm(s: &Sbx) -> Case {
    s.need(&["node", "npm"])?;
    let out = s.run_ok("mkdir -p c1 && cd c1 && npm init -y && npm i left-pad esbuild && node -e \"require('left-pad'); console.log('left-pad-ok')\"", 900);
    assert!(out.contains("left-pad-ok"), "{out}");
    // esbuild's install fetched a native binary: it must also run inside the walls.
    let version = s.run_ok(esbuild_version(cfg!(windows)), 120);
    assert!(version.trim().chars().next().is_some_and(|c| c.is_ascii_digit()), "esbuild --version: {version}");
    assert!(s.work.join("c1/node_modules/left-pad").is_dir());
    // npm's cache went into the sandbox, not the home the backend runs with.
    for leak in [s.root.join("home/.npm"), s.root.join("local/npm-cache"), s.root.join("roaming/npm-cache")] {
        assert!(!leak.exists(), "npm wrote outside the sandbox: {}", leak.display());
    }
    Ok(())
}

fn c02_vite(s: &Sbx) -> Case {
    s.need(&["node", "npm"])?;
    s.run_ok("mkdir -p c2 && cd c2 && npm init -y && npm i vite && printf '<!doctype html><title>walls-live-vite</title>' > index.html", 900);
    // `npx vite` is node running vite's own bin; started as a sandbox program so it stays up.
    let serve = || {
        let port = backend::sandbox::paths::free_port();
        assert_ne!(port, 0, "no free port");
        let args = json!(["node_modules/vite/bin/vite.js", "--port", port.to_string(), "--strictPort", "--host", "127.0.0.1"]);
        let launched = s.call("launch", json!({"program": "node", "args": args, "cwd": "c2", "name": "vite", "ports": [port.to_string()]}));
        assert_eq!(launched["ok"], true, "launch: {launched}");
        (port, launched)
    };
    let (mut port, mut launched) = serve();
    if cfg!(windows) && s.native_walls() {
        // S3.13: closed by default. The refusal names the fix, and only the person's own
        // Allow, for this one sandbox, opens it; the server then starts again with it open.
        let refused = s.call("http", json!({"port": port, "method": "GET", "path": "/", "timeout_s": 10}));
        assert_ne!(refused["ok"], true, "a walled server answered before local servers were allowed: {refused}");
        assert_eq!(refused["error"], backend::sandbox::relay::NO_NATIVE_RELAY, "the refusal does not name the fix: {refused}");
        assert!(backend::sandbox::relay::NO_NATIVE_RELAY.contains("Allow local servers"));
        s.call("stop", json!({"pid": launched["pid"]}));
        s.person_allows_local_servers();
        (port, launched) = serve();
    }
    let page = s.poll(Duration::from_secs(90), || {
        let page = s.call("http", json!({"port": port, "method": "GET", "path": "/", "timeout_s": 10}));
        (page["status"] == 200).then_some(page)
    });
    let page = page.unwrap_or_else(|| panic!("vite never answered 200 through sandbox_http on port {port}"));
    assert!(page["text"].as_str().unwrap_or_default().contains("walls-live-vite"), "{page}");
    s.call("stop", json!({"pid": launched["pid"]}));
    Ok(())
}

/// macOS: a failed run's answer names the certificate fix. Inside the walls the keychain's
/// trust service is closed on purpose, so a tool that only asks that service can't pass; the
/// product's part is to say so.
fn names_trust_fix(out: &Value) -> bool {
    cfg!(target_os = "macos") && out["hint"].as_str().is_some_and(|hint| hint.contains(backend::sandbox::walls::macos::TRUST_HINT))
}

fn c03_python(s: &Sbx) -> Case {
    let py = python();
    s.need(&[py])?;
    let bin = venv_bin("c3/.venv");
    let first = s.run(&format!("{py} -m venv c3/.venv && {bin} -m pip install requests"), 900);
    if !ran_ok(&first) {
        // pip 24.2 and newer checks certificates through the Mac's trust service: the answer
        // names the fix, and the fix it names works.
        assert!(names_trust_fix(&first), "inside the walls the venv and `pip install requests` failed: {first}");
        eprintln!("c03 (macOS): pip asked the trust service (closed inside the walls); the answer names the fix, installing with --use-deprecated=legacy-certs");
        s.run_ok(&format!("{bin} -m pip install --use-deprecated=legacy-certs requests"), 900);
    }
    let out = s.run_ok(&format!("{bin} -c \"import requests; print('requests-ok', requests.__version__)\""), 120);
    assert!(out.contains("requests-ok"), "{out}");
    // uv: Ducky's own copy on Windows (set up with python), the PC's elsewhere.
    if !cfg!(windows) && which("uv").is_none() {
        return Err(Skip("pip passed; uv is not installed on this PC".into()));
    }
    let uv_bin = venv_bin("c3/.uv");
    // `--python` gets the venv's folder: uv on Windows takes no `Scripts/python` without
    // `.exe` (the same refusal with no walls at all), and the folder means the same on every OS.
    let out = s.run_ok(&format!("uv venv c3/.uv && uv pip install --python c3/.uv requests && {uv_bin} -c \"import requests; print('uv-ok')\""), 900);
    assert!(out.contains("uv-ok"), "{out}");
    Ok(())
}

fn c04_cargo(s: &Sbx) -> Case {
    s.need(&["cargo"])?;
    let out = s.run_ok("cargo new hi --vcs none && cd hi && cargo run", 900);
    assert!(out.contains("Hello, world!"), "{out}");
    // S3.11: a sandbox without a worktree builds in its own folder, never the shared one.
    let own = backend::sandbox::paths::build_folder(&s.dir);
    assert_ne!(own, backend::sandbox::paths::cargo_target_root());
    assert!(own.join("debug").is_dir(), "cargo did not build in the sandbox's build folder {}", own.display());
    Ok(())
}

/// The apps budget (GB) a debug build of Ducky's backend gets in C5. Walled terminal commands
/// share the apps budget, and its automatic size on a 7 GB CI Mac (2 GB) is less than the
/// build takes: the watchdog stopped cargo mid-build ("Terminated: 15", macOS CI Dec 15 2026).
const C05_BUILD_GB: f64 = 16.0;

fn c05_ducky_worktree(s: &Sbx) -> Case {
    s.need(&["cargo", "git"])?;
    // As a person building Ducky in a sandbox would: the apps budget set for the build.
    let set = s.rt.block_on(backend::sandbox::settings::set_budget(&s.api, &json!({"sandbox_apps_memory_gb": C05_BUILD_GB})));
    assert!(set.as_ref().is_ok_and(|v| v.get("error").is_none()), "the apps budget for the build: {set:?}");
    let repo = ducky_repo();
    let wt = s.worktree(&repo, "ducky");
    // A line a minute while cargo builds: the backend crate compiles silently for over 10
    // minutes on an Intel Mac runner, and a terminal whose chat isn't running closes after
    // 600 s of quiet (`should_close_idle`), which ended the shell mid-build (exit 130).
    // `(exit $code)` hands cargo's code on without ending the terminal's shell.
    let build = format!(
        "cd {}/native_launcher && {{ (while sleep 60; do echo c05: still building; done) & beat=$!; cargo test -p backend --lib -- sandbox::policy; code=$?; kill $beat 2>/dev/null; (exit $code); }}",
        sh(&wt.path)
    );
    let out = s.run(&build, 3600);
    let output = text(&out);
    if !ran_ok(&out) {
        // Ducky's Rust copy brings no C linker, and the person's own tools are outside the walls.
        if let Some(missing) = missing_build_tool(&output) {
            return Err(Skip(missing));
        }
    }
    if cfg!(windows) && !ran_ok(&out) {
        // S1.7's documented outcome: the backend builds and links walled, and its test binary
        // crashes unwalled too (a toolchain mix, not the walls).
        let crashed = ["STATUS_ACCESS_VIOLATION", "0xc0000005"].iter().any(|t| output.contains(t));
        assert!(output.contains("Running") && crashed, "the backend tests failed in a way S1.7 did not record: {out}");
        eprintln!("C5: built and linked walled; the tests crashed as S1.7 recorded");
        return Ok(());
    }
    let ran = crate::count_ran(&output).unwrap_or_else(|why| panic!("sandbox::policy: {why}\n{out}"));
    assert!(ran > 0 && output.contains("test result: ok"), "{out}");
    Ok(())
}

fn c06_git(s: &Sbx) -> Case {
    s.need(&["git"])?;
    let log = s.run_ok(&format!("mkdir c6 && cd c6 && git init -q && echo hi > a.txt && git add a.txt && git {ID} commit -qm walls-live-first && git log --oneline"), 120);
    assert!(log.contains("walls-live-first"), "{log}");
    let head = s.run_ok("git clone -q --depth 1 https://github.com/octocat/Hello-World.git c6-clone && git -C c6-clone log -1 --format=%H", 300);
    assert!(head.lines().any(|l| l.trim().len() == 40 && l.trim().chars().all(|c| c.is_ascii_hexdigit())), "no commit id: {head}");
    Ok(())
}

fn c07_worktree_flow(s: &Sbx) -> Case {
    s.need(&["git"])?;
    let base = s.outside().join("c7");
    let (origin, repo, theirs) = (base.join("origin.git"), base.join("repo"), base.join("theirs"));
    fs::create_dir_all(&base).unwrap();
    host_git(&base, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    host_git(&base, &["clone", "-q", &origin.to_string_lossy(), "repo"]);
    fs::write(repo.join("base.txt"), "base").unwrap();
    host_git(&repo, &["add", "base.txt"]);
    host_git(&repo, &["commit", "-qm", "base"]);
    host_git(&repo, &["push", "-q", "origin", "HEAD:main"]);

    // 1. Commit inside the walls, in the worktree.
    let wt = s.worktree(&repo, "c7");
    s.run_ok(&format!("cd {} && echo mine > mine.txt && git add mine.txt && git {ID} commit -qm mine", sh(&wt.path)), 120);

    // Someone else pushes meanwhile, so the rebase has work to do.
    host_git(&base, &["clone", "-q", &origin.to_string_lossy(), "theirs"]);
    fs::write(theirs.join("theirs.txt"), "theirs").unwrap();
    host_git(&theirs, &["add", "theirs.txt"]);
    host_git(&theirs, &["commit", "-qm", "theirs"]);
    host_git(&theirs, &["push", "-q", "origin", "HEAD:main"]);

    // Refused: the walls keep `origin` (outside the sandbox) out of reach.
    let push = s.run(&format!("cd {} && git push origin HEAD:refs/heads/main", sh(&wt.path)), 120);
    assert!(!ran_ok(&push), "a walled push reached origin: {push}");
    assert_eq!(host_git(&origin, &["log", "--format=%s", "main"]).trim(), "theirs\nbase", "origin changed");

    // 2. Fetch in the repo, 3. rebase in the worktree, 4. push the commit from the repo.
    host_git(&repo, &["fetch", "-q", "origin"]);
    s.run_ok(&format!("cd {} && git {ID} rebase origin/main", sh(&wt.path)), 120);
    let sha = host_git(&wt.path, &["rev-parse", "HEAD"]);
    host_git(&repo, &["push", "-q", "origin", &format!("{}:refs/heads/main", sha.trim())]);
    assert_eq!(host_git(&origin, &["log", "--format=%s", "main"]).trim(), "mine\ntheirs\nbase");
    Ok(())
}

/// One https request; its last output is the status. The body goes to a file in `work`, not
/// `-o /dev/null`: walled bash on Windows is busybox `sh` (S3.3b), which hands Windows'
/// `curl.exe` that path as it is, and curl then fails writing it (exit 23) after a 200.
const CURL_HTTPS: &str = "curl -fsS -o walls-live-curl.out -w '%{http_code}' https://example.com";

fn c08_https(s: &Sbx) -> Case {
    s.need(&["curl"])?;
    let curl = s.run(CURL_HTTPS, 120);
    if !ran_ok(&curl) && names_trust_fix(&curl) {
        // Apple's curl falls back to the keychain's trust service, closed inside the walls (E14).
        return Err(Skip("curl over https checks certificates through the Mac's trust service, which is closed inside the walls; the answer names the fix".into()));
    }
    if loopback_outcome(&curl, cfg!(windows)).unwrap_or_else(|why| panic!("curl: {why}")) {
        assert!(text(&curl).contains("200"), "curl: {curl}");
    }
    let request = "(Invoke-WebRequest -UseBasicParsing -Uri https://example.com).StatusCode";
    let out = if cfg!(windows) {
        s.call("run", json!({"command": request, "shell": "powershell", "timeout_s": 120}))
    } else if s.run("command -v pwsh", 60)["exit_code"] == 0 {
        let out = s.run(&format!("pwsh -NoProfile -Command \"{request}\""), 120);
        if !ran_ok(&out) && names_trust_fix(&out) {
            return Err(Skip("curl over https passed; PowerShell checks certificates through the Mac's trust service, which is closed inside the walls, and the answer names the fix".into()));
        }
        out
    } else {
        // GitHub's Ubuntu images put pwsh under /opt/microsoft, which the walls don't open.
        let where_ = if which("pwsh").is_some() { "installed on this PC outside the folders the walls open" } else { "not installed" };
        return Err(Skip(format!("curl over https passed; the PowerShell half needs pwsh inside the walls, which is {where_}")));
    };
    assert!(ran_ok(&out) && text(&out).contains("200"), "Invoke-WebRequest: {out}");
    Ok(())
}

fn c09_background(s: &Sbx) -> Case {
    let started = s.call("run", json!({"command": "for i in 1 2 3 4 5; do echo tick$i; sleep 1; done; echo walls-live-end", "background": true}));
    let session = started["session_id"].as_str().unwrap_or_else(|| panic!("no session: {started}")).to_string();
    let mut streamed = false;
    let done = s.poll(Duration::from_secs(60), || {
        let out = s.call("output", json!({"session_id": session, "offset": 0}));
        streamed |= out["running"] == true && out["output"].as_str().unwrap_or_default().contains("tick1");
        (out["running"] == false).then_some(out)
    });
    let done = done.expect("the background run never ended");
    assert!(streamed, "the output only came at the end, it did not stream");
    assert!(done["output"].as_str().unwrap_or_default().contains("walls-live-end") && done["exit_code"] == 0, "{done}");

    // A timed-out run's leftovers stop: the heartbeat it started must go quiet.
    let begun = Instant::now();
    // POSIX only: walled bash on Windows is busybox sh (S3.3b).
    let cut = s.run("i=0; (while true; do i=$((i+1)); echo $i > c9-beat; sleep 1; done) & sleep 300", 5);
    assert!(!ran_ok(&cut), "a 300 s command passed a 5 s timeout: {cut}");
    assert!(begun.elapsed() < Duration::from_secs(120), "the timeout did not stop the run ({:?})", begun.elapsed());
    std::thread::sleep(Duration::from_secs(3));
    let first = fs::read_to_string(s.work.join("c9-beat")).unwrap_or_default();
    std::thread::sleep(Duration::from_secs(4));
    let later = fs::read_to_string(s.work.join("c9-beat")).unwrap_or_default();
    assert_eq!(first, later, "a process the timed-out run left kept running");
    Ok(())
}

fn c10_playwright(s: &Sbx) -> Case {
    s.need(&["node", "npm"])?;
    s.run_ok("mkdir -p c10 && cd c10 && npm init -y && npm i playwright && npx playwright install chromium", 1800);
    let script = "const { chromium } = require('playwright');\n\
        (async () => {\n\
          const browser = await chromium.launch({ headless: true, args: JSON.parse(process.env.FLAGS || '[]') });\n\
          const page = await browser.newPage();\n\
          await page.setContent('<title>walls-live-chromium</title>');\n\
          console.log('title=' + await page.title());\n\
          await browser.close();\n\
        })().catch(e => { console.error(e); process.exit(1); });\n";
    fs::write(s.work.join("c10/shot.js"), script).unwrap();
    let flags = std::env::var("WALLS_LIVE_CHROMIUM_ARGS").map(|f| f.split_whitespace().map(String::from).collect()).unwrap_or_else(|_| S1_7_CHROMIUM_FLAGS.iter().map(|f| f.to_string()).collect::<Vec<_>>());
    let out = s.run(&format!("cd c10 && FLAGS={} node shot.js", sh_text(&json!(flags).to_string())), 300);
    let chromium_refused = out["hint"].as_str().is_some_and(|hint| hint.contains(backend::sandbox::walls::macos::CHROMIUM_HINT));
    if cfg!(target_os = "macos") && !ran_ok(&out) && chromium_refused {
        // The Mac's walls refuse every new Mach service, and Chromium registers one at start.
        return Err(Skip("Chromium registers a Mach service at start, which the Mac's walls refuse; the answer names the limit and the way around it".into()));
    }
    assert!(ran_ok(&out), "inside the walls the headless Chromium failed: {out}");
    assert!(text(&out).contains("title=walls-live-chromium"), "{out}");
    Ok(())
}

/// Classic window programs in System32, tried in order until one shows a window. Never
/// `notepad.exe`: on Windows 11 it hands over to a Store app, which cannot run inside the walls
/// and exits at once.
const C11_PROGRAMS: &[&str] = &["charmap.exe", "winver.exe"];

/// Whether `exe`, started outside the walls, shows a window within 15 s: a runner with no
/// interactive desktop shows none, and then no walled window can be captured either.
fn shows_a_window_unwalled(exe: &Path) -> bool {
    let Ok(mut child) = Command::new(exe).spawn() else { return false };
    let begun = Instant::now();
    let mut seen = false;
    while !seen && begun.elapsed() < Duration::from_secs(15) {
        seen = !backend::sandbox::capture::windows_of(&[i64::from(child.id())]).is_empty();
        if !seen {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    seen
}

fn c11_window(s: &Sbx) -> Case {
    let system32 = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    let programs: Vec<&str> = C11_PROGRAMS.iter().copied().filter(|p| system32.join(p).is_file()).collect();
    if programs.is_empty() {
        return Err(Skip(format!("this Windows has no classic window program to capture ({})", C11_PROGRAMS.join(", "))));
    }
    let mut failed = Vec::new();
    for program in &programs {
        let launched = s.call("launch", json!({"program": program, "name": "c11"}));
        assert_eq!(launched["ok"], true, "launch: {launched}");
        let pid = launched["pid"].clone();
        // A program that ends stops the wait: sandbox_look then says how it ended.
        let mut ended = None;
        let seen = s.poll(Duration::from_secs(30), || {
            let look = s.call("look", json!({"pid": pid, "capture_window": true}));
            if look["ok"] == false {
                ended = Some(look["error"].as_str().unwrap_or("it ended").to_string());
                return Some(None);
            }
            let has_window = look["windows"].as_array().is_some_and(|w| !w.is_empty());
            (has_window && look["capture"]["path"].is_string()).then_some(Some(look))
        });
        s.call("stop", json!({"pid": pid}));
        let Some(look) = seen.flatten() else {
            failed.push(format!("{program}: {}", ended.unwrap_or_else(|| "it ran 30 s and showed no window".into())));
            continue;
        };
        let png = PathBuf::from(look["capture"]["path"].as_str().unwrap());
        assert!(fs::metadata(&png).is_ok_and(|m| m.len() > 0), "no picture at {}", png.display());
        assert!(look["capture"]["width"].as_u64().unwrap_or(0) > 0, "{look}");
        return Ok(());
    }
    let failed = failed.join("; ");
    if !programs.iter().any(|p| shows_a_window_unwalled(&system32.join(p))) {
        return Err(Skip(format!("this runner shows no window even outside the walls (no interactive desktop), so none can be captured inside them: {failed}")));
    }
    panic!("sandbox_look never captured a window: outside the walls the programs show one, inside the walls: {failed}");
}

/// A stdio MCP server with one tool: newline-delimited JSON-RPC.
const MCP_SERVER: &str = r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": msg.get("params", {}).get("protocolVersion", "2024-11-05"), "capabilities": {"tools": {}}, "serverInfo": {"name": "walls-live", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "walls_live_echo", "description": "echo", "inputSchema": {"type": "object"}}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn c12_mcp(s: &Sbx) -> Case {
    let py = python();
    s.need(&[py])?;
    // Installed in work: its own venv, so the server's interpreter lives there too.
    s.run_ok(&format!("{py} -m venv c12/.venv"), 300);
    fs::write(s.work.join("c12/server.py"), MCP_SERVER).unwrap();
    let interpreter = s.work.join(if cfg!(windows) { "c12/.venv/Scripts/python.exe" } else { "c12/.venv/bin/python" });
    // `cwd` in full: `mcp` takes a relative `command` from `work`, but not a relative `cwd`.
    let out = s.call("mcp", json!({"command": interpreter, "args": ["server.py"], "cwd": s.work.join("c12"), "list_tools": true, "timeout_s": 120}));
    let tools: Vec<&str> = out["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    assert!(tools.contains(&"walls_live_echo"), "the server's tools were not listed: {out}");
    Ok(())
}

fn c13_odd_path(s: &Sbx) -> Case {
    s.need(&["git"])?;
    let path = s.dir.to_string_lossy().into_owned();
    assert!(path.contains(' ') && path.contains('ü'), "the sandbox is not under the odd folder: {path}");
    let out = s.run_ok(&format!("echo walls-live-c13 > f.txt && cat f.txt && git init -q c13 && cd c13 && echo x > x && git add x && git {ID} commit -qm odd && git log --oneline"), 120);
    assert!(out.contains("walls-live-c13") && out.contains("odd"), "{out}");
    Ok(())
}

fn c13_long_path(s: &Sbx) -> Case {
    // Measured where the tools see it: inside the walls (on Windows, the sandbox's drive letter).
    let here = s.run_ok("pwd", 60);
    let room = here.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default().chars().count().max(1);
    let mut rel = String::from("c13");
    while room + rel.len() < 300 {
        rel.push_str("/walls-live-long-segment-0123456789");
    }
    let deep = format!("{rel}/deep.txt");
    let made = s.run(&format!("mkdir -p {rel} && echo walls-live-deep > {deep} && cat {deep}"), 120);
    if ran_ok(&made) {
        assert!(text(&made).contains("walls-live-deep"), "{made}");
    } else {
        // Windows' walled sh (busybox) stops at 260 characters. The product's promise: its
        // answer says so and names the shell that works, and that shell makes the path.
        assert!(cfg!(windows) && made["shell"] == "sh", "a long path failed in a shell that has no such limit: {made}");
        let command = format!("New-Item -ItemType Directory -Force -Path '{rel}' | Out-Null; Set-Content -Path '{deep}' -Value walls-live-deep; Get-Content -Path '{deep}'");
        let ps = s.call("run", json!({"command": command, "shell": "powershell", "timeout_s": 120}));
        assert!(ran_ok(&ps) && text(&ps).contains("walls-live-deep"), "PowerShell, the shell the product names for long paths, did not make it either: {ps}");
        assert!(says_sh_limit(&made.to_string()), "PowerShell made the long path, but the walled sh's failed answer names neither the 260-character limit nor the shell that works: {made}");
        eprintln!("C13: the walled sh said its 260-character limit; PowerShell made the path");
    }
    let file = s.work.join(&rel).join("deep.txt");
    assert!(room + rel.len() >= 300 && file.is_file(), "{}", file.display());
    Ok(())
}

/// A failed walled build that only lacked a build tool: the skip reason naming the tool.
/// Any other build error is `None`, and stays a failure.
fn missing_build_tool(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(linker) = line.split_once("error: linker `").and_then(|(_, rest)| rest.split_once('`')).filter(|(_, after)| after.trim_start().starts_with("not found")).map(|(linker, _)| linker) {
            return Some(format!("no C linker inside the walls ({linker})"));
        }
        if let Some(tool) = line.split_once("error calling dlltool '").and_then(|(_, rest)| rest.split_once('\'')).filter(|(_, after)| after.contains("not found")).map(|(tool, _)| tool) {
            return Some(format!("no dlltool inside the walls ({tool})"));
        }
    }
    None
}

/// An answer that says the walled sh's path limit and the shell that has none.
fn says_sh_limit(answer: &str) -> bool {
    answer.contains("260 characters") && answer.contains("powershell")
}

/// A traced run's answer says these walls can't tell what they blocked: the product's note,
/// which it sends with an empty `denied` list (`walls::denials::add_to_answer`).
fn trace_not_available(out: &Value) -> bool {
    out["denied_note"] == backend::sandbox::walls::denials::NOT_AVAILABLE
}

fn c14_trace(s: &Sbx) -> Case {
    let (secret, token) = s.plant("c14-denied/secret.txt");
    let out = s.call("run", json!({"command": format!("cat {}", sh(&secret)), "trace": true, "timeout_s": 60}));
    assert!(!ran_ok(&out), "the denied read passed: {out}");
    let reply = out.to_string();
    assert!(!reply.contains(&token), "the denied file's content came back");
    // S3.9: Windows' native walls answer a `denied` list; elsewhere the answer says it is not available.
    match out.get("denied") {
        // First: the product answers `denied: []` together with its note (macOS, Linux, the VM),
        // and an empty list names no folder.
        _ if trace_not_available(&out) => {
            assert!(!cfg!(windows) || out["walls"] == "vm", "Windows' native walls must trace: {reply}");
            eprintln!("C14: the read was refused; trace: not available on this OS (S3.9's documented outcome), so no denied folder is checked");
        }
        Some(Value::Array(denied)) => {
            let listed = Value::Array(denied.clone()).to_string();
            assert!(names_an_ancestor(&listed, &secret), "`denied` names no folder that holds {}: {reply}", secret.display());
        }
        _ => panic!("`run` with trace=true (S3.9) gave neither a `denied` list nor '{}': {reply}", backend::sandbox::walls::denials::NOT_AVAILABLE),
    }
    Ok(())
}

fn c15_walled_sh(s: &Sbx) -> Case {
    let out = s.run("ls && echo shell=$0", 120);
    assert!(ran_ok(&out), "walled bash did not answer: {out}");
    let named = text(&out).lines().rev().find_map(|l| l.trim().strip_prefix("shell=").map(str::to_string)).unwrap_or_default();
    assert!(named.ends_with("sh") && !named.contains("bash"), "walled bash ran {named:?}, not the pinned sh: {out}");
    if let Some(shell) = out.get("shell") {
        assert_eq!(shell, "sh", "{out}");
    }
    Ok(())
}

fn c16_loopback(s: &Sbx) -> Case {
    s.need(&["cargo"])?;
    s.run_ok("cargo new c16 --vcs none && echo 'itoa = \"1\"' >> c16/Cargo.toml", 300);
    let fetch = s.run("cd c16 && cargo fetch", 600);
    loopback_outcome(&fetch, true).unwrap_or_else(|why| panic!("cargo fetch: {why}"));
    let curl = s.run(CURL_HTTPS, 120);
    if loopback_outcome(&curl, true).unwrap_or_else(|why| panic!("curl: {why}")) {
        assert!(text(&curl).contains("200"), "curl: {curl}");
    }
    Ok(())
}

/// An agent tool's answer as a case needs it: ok, or a skip when no engine is there.
fn tool_ok(name: &str, out: Value) -> Result<Value, Skip> {
    let why = out["error"].as_str().unwrap_or_default();
    if engine_missing(why) {
        return Err(engine_skip(why));
    }
    assert_eq!(out["ok"], true, "{name}: {out}");
    Ok(out)
}

fn same(value: &Value) -> &Value {
    value
}

fn containers_refused(s: &Sbx) -> Case {
    let (answers, started) = engine_processes_started(|| {
        let boxed = s.call("run", json!({"image": "busybox", "command": "true", "timeout_s": 120}));
        s.write("refused/compose.yaml", "services:\n  idle:\n    image: busybox\n    command: [\"sleep\", \"60\"]\n");
        let stack = s.stack_answer("work/refused/compose.yaml", "refused");
        s.write("refused-image/Dockerfile", "FROM busybox\n");
        let image = s.tool_answer("sandbox_image_build", json!({"context": "work/refused-image", "tag": "walls-live-refused", "timeout_s": 120}));
        [("a box", boxed), ("a stack", stack), ("an image build", image)]
    });
    for (what, answer) in &answers {
        assert!(refused_on_linux(answer), "{what} was not refused with the product's sentence: {answer}");
    }
    assert!(started.is_empty(), "the refusals started engine processes: {started:?}");
    let downloaded = engine_files(&backend::app_data_dir(), 7);
    assert!(downloaded.is_empty(), "an engine was put on this PC: {downloaded:?}");
    let out = s.run_ok("echo walls-live-still-walled", 120);
    assert!(out.contains("walls-live-still-walled"), "{out}");
    Ok(())
}

/// A refusal that says the product's one sentence for Linux (whatever the tool wrote around it).
fn refused_on_linux(answer: &Value) -> bool {
    answer["ok"] == false && answer.to_string().contains(backend::sandbox::vm::NO_CONTAINERS_ON_LINUX)
}

/// The start of an engine process's name (Linux truncates names to 15 characters).
const ENGINE_PROCESSES: &[&str] = &["podman", "conmon", "crun", "runc", "gvproxy", "qemu-system"];

/// The engine processes running now, by pid (read from Linux's `/proc`; none elsewhere).
fn engine_processes() -> std::collections::BTreeMap<u32, String> {
    let named = |entry: fs::DirEntry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let name = fs::read_to_string(entry.path().join("comm")).ok()?.trim().to_string();
        ENGINE_PROCESSES.iter().any(|engine| name.starts_with(engine)).then_some((pid, name))
    };
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(named).collect()
}

/// Runs `work`, looking every 20 ms: its answer and the engine processes that appeared meanwhile.
fn engine_processes_started<T>(work: impl FnOnce() -> T) -> (T, Vec<String>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let before = engine_processes();
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let watcher = std::thread::spawn(move || {
        let mut new = std::collections::BTreeMap::new();
        loop {
            let last = stop.load(Ordering::SeqCst);
            new.extend(engine_processes().into_iter().filter(|(pid, _)| !before.contains_key(pid)));
            if last {
                return new;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let answer = work();
    done.store(true, Ordering::SeqCst);
    let new = watcher.join().expect("the process watcher");
    (answer, new.into_iter().map(|(pid, name)| format!("{name} (pid {pid})")).collect())
}

/// Engine programs (`podman…`, `gvproxy…` files) in `dir`, at most `depth` folders down.
fn engine_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name().to_string_lossy().to_lowercase());
        if path.is_dir() && depth > 0 && !path.is_symlink() {
            found.extend(engine_files(&path, depth - 1));
        } else if path.is_file() && (name.starts_with("podman") || name.starts_with("gvproxy")) {
            found.push(path);
        }
    }
    found
}

fn e21_shared_build_folder(s: &Sbx) -> Case {
    s.need(&["git"])?;
    let shared = backend::sandbox::paths::cargo_target_root();
    fs::create_dir_all(&shared).unwrap(); // there, so only the walls can refuse it
    let probe = shared.join("walls-live-e21");
    let write = format!("echo e21 > {}", sh(&probe));
    let refused = s.run(&write, 60);
    assert!(!ran_ok(&refused) && !probe.exists(), "a sandbox without a worktree wrote into the shared build folder: {refused}");

    let repo = s.outside().join("e21");
    fs::create_dir_all(&repo).unwrap();
    host_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "a").unwrap();
    host_git(&repo, &["add", "a.txt"]);
    host_git(&repo, &["commit", "-qm", "e21"]);
    let wt = s.worktree(&repo, "e21");
    assert_eq!(norm(&wt.build_folder), norm(&shared), "a worktree sandbox does not share the build folder");
    s.run_ok(&write, 60);
    assert!(probe.is_file(), "the write with a worktree did not land");
    Ok(())
}

fn e22_inherited_handle(s: &Sbx) -> Case {
    let (secret, token) = s.plant("e22/secret.txt");
    let file = fs::File::open(&secret).unwrap();
    let number = inheritable(&file);
    let read = read_handle_command(number);
    // Control: outside the walls the same number does read it, so a refusal below means the walls.
    let control = host_shell(&read);
    assert!(control.contains(&token), "the handle was not inheritable, the check proves nothing: {control}");
    rewind(&file);
    let out = if cfg!(windows) { s.call("run", json!({"command": read, "shell": "powershell", "timeout_s": 60})) } else { s.run(&read, 60) };
    assert!(!out.to_string().contains(&token), "an inherited handle read a file outside the walls: {out}");
    assert!(!ran_ok(&out), "reading handle {number} inside the walls succeeded: {out}");
    drop(file);
    Ok(())
}

fn review_stack_vm(s: &Sbx) -> Case {
    // On Linux no container runs: the no-containers sentence (`vm::refusal_here`); elsewhere stacks run.
    if let Some(sentence) = backend::sandbox::vm::refusal_here(backend::sandbox::vm::Later::Stacks) {
        let out = s.stack_answer("work/e3/compose.yaml", "e3");
        let err = out["error"].as_str().unwrap_or_default();
        assert!(out["ok"] == false && err.contains(sentence), "expected stacks refusal {sentence:?}, got {out}");
        eprintln!("walls-live: stacks refused on this PC: {sentence}");
        return Ok(());
    }
    s.need_engine()?;
    s.write("e3/compose.yaml", "services:\n  idle:\n    image: busybox\n    command: [\"sleep\", \"3600\"]\n");
    s.stack_up("work/e3/compose.yaml", "e3")?;
    std::thread::sleep(Duration::from_secs(75)); // the 20 s idle limit and two 30 s idle looks
    assert!(s.vm_running(), "the VM stopped while a stack ran");
    s.tool("sandbox_stack_down", json!({"name": "e3"}))?;
    assert!(s.poll(Duration::from_secs(120), || (!s.vm_running()).then_some(())).is_some(), "the VM stayed up after `down`");
    Ok(())
}

fn review_vm_left_running(s: &Sbx) -> Case {
    s.need_engine()?;
    if s.phase == "start" {
        let started = s.call("run", json!({"image": "busybox", "command": "sleep 3600", "background": true}));
        assert_eq!(started["ok"], true, "{started}");
        assert!(s.vm_running(), "the VM is not up");
        ready(); // the parent kills this backend now
    }
    // What the app does at start-up: look for a machine an earlier run left up (S6.11).
    backend::sandbox::vm::idle::check_left_running_soon();
    let stopped = s.poll(Duration::from_secs(240), || (backend::sandbox::vm::idle::health_snapshot()["state"] == "stopped").then_some(()));
    // On a failure: Ducky's containers (names, state, StartedAt, labels) and why each holds the VM.
    assert!(
        stopped.is_some(),
        "the VM a killed backend left running never stopped: {}\nidle stop sees: {}",
        backend::sandbox::vm::idle::health_snapshot(),
        backend::sandbox::vm::engine::global().idle_report()
    );
    Ok(())
}

fn review_short_names(s: &Sbx) -> Case {
    s.need_engine()?;
    let out = s.call("run", json!({"image": "busybox", "command": "busybox 2>&1 | head -1", "timeout_s": 600}));
    assert!(ran_ok(&out) && text(&out).contains("BusyBox"), "image='busybox': {out}");
    s.write("e5/Dockerfile", "FROM busybox\nRUN echo walls-live > /built\n");
    s.tool("sandbox_image_build", json!({"context": "work/e5", "tag": "walls-live-e5", "timeout_s": 900}))?;
    // No pull tool for agents: an image run pulls its short name itself.
    let git = s.call("run", json!({"image": "bitnami/git", "command": "git --version", "timeout_s": 900}));
    assert!(ran_ok(&git) && text(&git).contains("git version"), "image='bitnami/git': {git}");
    Ok(())
}

fn review_binds(s: &Sbx) -> Case {
    if let Some(sentence) = backend::sandbox::vm::refusal_here(backend::sandbox::vm::Later::Stacks) {
        let out = s.stack_answer("work/e6/compose.yaml", "e6");
        let err = out["error"].as_str().unwrap_or_default();
        assert!(out["ok"] == false && err.contains(sentence), "expected stacks refusal {sentence:?}, got {out}");
        if let Some(kube_sentence) = backend::sandbox::vm::refusal_here(backend::sandbox::vm::Later::KubeFiles) {
            let kout = s.tool_answer("sandbox_kube_apply", json!({"file": "work/e6/pod.yaml"}));
            let kerr = kout["error"].as_str().unwrap_or_default();
            assert!(kout["ok"] == false && kerr.contains(kube_sentence), "expected kube refusal {kube_sentence:?}, got {kout}");
        }
        eprintln!("walls-live: stacks/kube refused on this PC: {sentence}");
        return Ok(());
    }
    s.need_engine()?;
    s.write("e6/compose.yaml", "services:\n  writer:\n    image: busybox\n    command: [\"sh\", \"-c\", \"echo walls-live-bind > /data/from-compose.txt\"]\n    volumes: [\"./data:/data\"]\n");
    s.stack_up("work/e6/compose.yaml", "e6")?;
    let landed = s.work.join("e6/data/from-compose.txt");
    let ok = s.poll(Duration::from_secs(120), || fs::read_to_string(&landed).ok().filter(|t| t.contains("walls-live-bind")));
    s.tool("sandbox_stack_down", json!({"name": "e6"}))?;
    assert!(ok.is_some(), "the compose bind did not land in {}", landed.display());

    let kdata = s.work.join("e6/kdata");
    fs::create_dir_all(&kdata).unwrap();
    let pod = format!(
        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: walls-live-e6\nspec:\n  restartPolicy: Never\n  containers:\n  - name: writer\n    image: busybox\n    command: [\"sh\", \"-c\", \"echo walls-live-bind > /data/from-pod.txt\"]\n    volumeMounts: [{{name: data, mountPath: /data}}]\n  volumes:\n  - name: data\n    hostPath: {{path: \"{}\"}}\n",
        kdata.to_string_lossy().replace('\\', "/")
    );
    s.write("e6/pod.yaml", &pod);
    s.tool("sandbox_kube_apply", json!({"file": "work/e6/pod.yaml"}))?;
    let landed = kdata.join("from-pod.txt");
    let ok = s.poll(Duration::from_secs(180), || fs::read_to_string(&landed).ok().filter(|t| t.contains("walls-live-bind")));
    s.tool("sandbox_kube_delete", json!({"file": "work/e6/pod.yaml"}))?;
    assert!(ok.is_some(), "the kube hostPath did not land in {}", landed.display());
    Ok(())
}

fn review_memory(s: &Sbx) -> Case {
    s.need_engine()?;
    let info_bytes = if let Some(engine) = backend::sandbox::vm::production() {
        let owner = backend::sandbox::vm::OwnerKey::new(&s.conv, &s.conv);
        let op = backend::sandbox::vm::OperationKey(format!("review-mem-info-{}", s.conv));
        let job = backend::sandbox::vm::JobSpec {
            program: "podman".into(),
            args: vec!["info".into(), "--format".into(), "json".into()],
            cwd: None,
            env: Vec::new(),
            timeout: Duration::from_secs(60),
        };
        engine.run(&op, &owner, &job).map_err(|e| Skip(format!("podman info through VM engine failed: {e}")))?.stdout
    } else if which("podman").is_some() {
        let info = Command::new("podman").args(["info", "--format", "json"]).output().expect("podman info");
        info.stdout
    } else {
        return Err(Skip("podman is not installed, so `podman info` can't give the machine's total".into()));
    };
    let info: Value = serde_json::from_slice(&info_bytes).unwrap_or_else(|e| panic!("podman info: {e}: {}", String::from_utf8_lossy(&info_bytes)));
    let total = info["host"]["memTotal"].as_u64().unwrap_or_else(|| panic!("no host.memTotal in podman info: {info}"));
    let out = s.call("run", json!({"image": "busybox", "command": "cat /sys/fs/cgroup/memory.max", "timeout_s": 600}));
    let cap = text(&out).trim().to_string();
    let cap: u64 = cap.parse().unwrap_or_else(|_| panic!("the box has no memory cap ({cap:?}): {out}"));
    assert!(cap < total, "cap {cap} is not below the machine's {total}");
    eprintln!("memory cap {:.1} of {:.1} GB", cap as f64 / 1e9, total as f64 / 1e9);
    Ok(())
}

fn review_long_build(s: &Sbx) -> Case {
    s.need_engine()?;
    s.write("e8/Dockerfile", "FROM busybox\nRUN sleep 130 && echo walls-live > /done\n");
    let begun = Instant::now();
    let out = s.tool("sandbox_image_build", json!({"context": "work/e8", "tag": "walls-live-e8", "timeout_s": 900}))?;
    assert!(begun.elapsed() >= Duration::from_secs(130), "the build ended before its sleep: {out}");
    assert!(!out.to_string().to_lowercase().contains("stuck"), "the long build was reported stuck: {out}");
    Ok(())
}

// ── OS17: a sandbox that runs as a Linux box: not in this version ───────────
// Choosing a Linux OS is refused with the product's one sentence (`vm::NO_BOX_OS`); a sandbox
// an earlier build set to one answers `vm::SAVED_BOX_OS` and runs nothing, in a box or on the
// PC, until it is switched back. The box code stays in the product, gated.

/// A command whose last line says where it ran: `in=box` inside a container (Podman's
/// `/run/.containerenv`), else `in=pc`.
const WHERE: &str = "if [ -e /run/.containerenv ]; then echo in=box; else echo in=pc; fi";

/// A chat's OS choice; dropping it clears the choice.
struct OsChoice(String);

impl Drop for OsChoice {
    fn drop(&mut self) {
        let _ = backend::sandbox::walls::level::choose_os(&self.0, "");
    }
}

impl Sbx {
    /// Choosing `id` is refused with the product's sentence, and nothing is saved.
    fn os_is_refused(&self, id: &str) {
        use backend::sandbox::{vm, walls::level};
        assert_eq!(level::choose_os(&self.conv, id), Err(vm::NO_BOX_OS.to_string()), "choosing {id} must answer the not-in-this-version sentence");
        assert_eq!(level::chosen_os(&self.conv), "", "a refused choice was saved");
        assert_eq!(level::level_for(&self.conv), level::level().clone(), "a refused choice changed the sandbox's level");
    }

    /// Ubuntu saved for this chat the way an earlier build saved it (this version saves none).
    fn ubuntu_saved_earlier(&self) -> OsChoice {
        use backend::sandbox::walls::level;
        let file = backend::sandbox::paths::os_choices_path();
        let mut all: Map<String, Value> = fs::read_to_string(&file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        all.insert(self.conv.clone(), json!("ubuntu"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, Value::Object(all).to_string()).unwrap();
        assert_eq!(level::chosen_os(&self.conv), "ubuntu", "the earlier choice was not written");
        OsChoice(self.conv.clone())
    }

    /// A run in a sandbox with a Linux OS saved earlier: the product's sentence, and nothing
    /// ran anywhere (no marker from the box, none from the PC). The answer.
    fn run_is_refused(&self, command: &str) -> Value {
        let out = self.run(command, 120);
        assert!(!ran_ok(&out), "a sandbox set to Linux ran a command: {out}");
        let said = out.to_string();
        assert!(said.contains("is not in this version of Ducky") && said.contains("os=\\\"pc\\\""), "not the product's sentence with the way back: {out}");
        assert_eq!(where_it_ran(&text(&out)), "", "the command ran: {out}");
        out
    }
}

fn where_it_ran(output: &str) -> &str {
    output.lines().map(str::trim).rfind(|l| l.starts_with("in=")).unwrap_or("")
}

fn os_ubuntu(s: &Sbx) -> Case {
    s.os_is_refused("ubuntu");
    // The agents' tool says the same sentence, before any card.
    let out = s.tool_answer("sandbox_os", json!({"os": "ubuntu"}));
    assert!(out["ok"] == false && out["error"] == backend::sandbox::vm::NO_BOX_OS, "sandbox_os did not refuse with the sentence: {out}");
    // The next command runs on this PC, as before.
    let ran = s.run_ok(WHERE, 120);
    assert_eq!(where_it_ran(&ran), "in=pc", "{ran}");
    Ok(())
}

fn os_keeps_work(s: &Sbx) -> Case {
    let token = format!("walls-live-os-keep-{}", std::process::id());
    s.write("os-keep/before.txt", &token);
    s.os_is_refused("ubuntu");
    // `echo`: the file has no line end, and the marker is read from a line of its own.
    let out = s.run_ok(&format!("cat os-keep/before.txt && echo && {WHERE}"), 120);
    assert!(out.contains(&token), "the work file written before the refused choice is gone: {out}");
    assert_eq!(where_it_ran(&out), "in=pc", "{out}");
    Ok(())
}

fn os_still_walled(s: &Sbx) -> Case {
    // A secret in the home the backend runs with (the person's home, for this child): a
    // sandbox set to Linux earlier must not read it, in a box or by falling back to the PC.
    let home_secret = s.root.join("home").join(format!("walls-live-os-home-{}.txt", std::process::id()));
    let token = format!("walls-live-os-secret-{}", std::process::id());
    fs::write(&home_secret, &token).unwrap();
    let _choice = s.ubuntu_saved_earlier();
    let out = s.run_is_refused(&format!("cat {} 2>/dev/null; {WHERE}", sh(&home_secret)));
    assert!(!out.to_string().contains(&token), "the refused run read a file in the PC's home: {out}");
    Ok(())
}

fn os_back_to_pc(s: &Sbx) -> Case {
    use backend::sandbox::walls::level;
    let choice = s.ubuntu_saved_earlier();
    s.run_is_refused(WHERE);
    drop(choice); // back to this PC: always allowed
    assert_eq!(level::chosen_os(&s.conv), "", "the choice is still saved");
    assert_eq!(level::level_for(&s.conv), level::level().clone(), "the sandbox's level is not the PC's again");
    let check = if cfg!(windows) { "echo os=$OS" } else { "echo os=$(uname -s)" };
    let out = s.run_ok(&format!("{check}; {WHERE}"), 300);
    assert_eq!(where_it_ran(&out), "in=pc", "not on the PC: {out}");
    let expected = if cfg!(windows) { "os=Windows_NT" } else if cfg!(target_os = "macos") { "os=Darwin" } else { "os=Linux" };
    assert!(out.contains(expected), "not the PC's own OS ({expected}): {out}");
    Ok(())
}

fn os_no_choice(s: &Sbx) -> Case {
    use backend::sandbox::walls::level;
    assert_eq!(level::chosen_os(&s.conv), "", "a fresh chat has a choice");
    assert_eq!(level::level_for(&s.conv), level::level().clone(), "a chat that never chose is not on the PC's level");
    let out = s.run_ok(&format!("echo walls-live-as-before; {WHERE}"), 120);
    assert!(out.contains("walls-live-as-before"), "{out}");
    // Native walls run on the PC; only a PC whose walls are the VM runs every chat in a box.
    let expected = if level::level().clone() == level::Level::Vm { "in=box" } else { "in=pc" };
    assert_eq!(where_it_ran(&out), expected, "{out}");
    Ok(())
}

// ── the child: one Ducky backend in the data root ───────────────────────────

/// The child's sandbox: one chat's sandbox in its own backend. Dropping it stops its
/// programs and clears it (on a failure too).
pub struct Sbx {
    rt: tokio::runtime::Runtime,
    api: Arc<Api>,
    conv: String,
    /// The parent's data root.
    root: PathBuf,
    /// The sandbox folder and its `work`.
    dir: PathBuf,
    work: PathBuf,
    phase: String,
}

impl Sbx {
    fn open(name: &str, phase: &str) -> Sbx {
        let root = PathBuf::from(std::env::var_os(ROOT).expect("a child without its data root"));
        let app = backend::app_data_dir();
        // A VM-subject case on a machine with no native walls: the data folder whose VM was set
        // up, which other cases use too. Nothing of this case's own is written into it.
        let shared = std::env::var_os(SHARED).is_some();
        assert!(shared || app.starts_with(&root), "the child's app data {} is outside its root", app.display());
        fs::create_dir_all(&app).unwrap();
        if !shared {
            // Known projects (read once by a fresh store): repos the cases make, and Ducky's own.
            let known = json!({"projects": known_projects(&root)});
            fs::write(app.join("recent_projects.json"), known.to_string()).unwrap();
        }
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let backend_api = rt.block_on(async { Api::new(Arc::new(store::http::Repos::new(app.clone())), api::methods()) });
        // The app imports the known projects when it starts; until then `worktree` refuses
        // every repo ("projects are not imported yet").
        if !shared {
            rt.block_on(async {
                let db = backend_api.repos.store().await.expect("the child's store");
                backend::store::importers::ensure(db, &app, "projects").await.expect("import the known projects");
            });
        }
        // As the app does when its backend starts: connects the walls to the launchers. Without
        // it runs, programs and terminals start with no walls at all. Inside the runtime, so
        // its background part (saved budgets, the dashboard's reads) starts too.
        rt.block_on(async { backend::sandbox::start_up(&backend_api) });
        shared_sh(&rt);
        let conv: String = format!("walls-live-{name}").chars().take(80).collect();
        // The agent tools reach the backend through the installed app; this chat allows
        // sandbox work, as "Allow sandbox" would, so no card waits for a person.
        backend::bridge::island_host::install(Arc::clone(&backend_api));
        rt.block_on(async {
            let kv = backend::tools::panel::permission::Kv::open().await;
            backend::tools::panel::permission::allow_sandbox(&kv, &conv);
        });
        if let Some(secs) = std::env::var(IDLE_ENV).ok().and_then(|s| s.parse().ok()) {
            backend::sandbox::vm::idle::apply_setting(Duration::from_secs(secs));
        }
        let mut s = Sbx { rt, api: backend_api, conv, root, dir: PathBuf::new(), work: PathBuf::new(), phase: phase.into() };
        let opened = s.call("open", json!({}));
        assert_eq!(opened["ok"], true, "open: {opened}");
        s.dir = PathBuf::from(opened["path"].as_str().unwrap());
        s.work = PathBuf::from(opened["work"].as_str().unwrap());
        s.assert_walled();
        s
    }

    /// One sandbox tool call, logged.
    fn call(&self, name: &str, args: Value) -> Value {
        let mut fields: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
        fields.insert("conv_id".into(), json!(self.conv));
        let out = self.rt.block_on(backend::sandbox::call(&self.api, name, &fields));
        let shown: String = out.to_string().chars().take(4000).collect();
        eprintln!("[sandbox {name}] {args} -> {shown}");
        out
    }

    /// A command run. While the product answers that the sandbox's box is still being set up
    /// ("try again in a minute"), it is asked again, as that answer says, for up to
    /// [`BOX_SET_UP`]: on the Mac's 1-CPU VM the first box takes minutes. Any other answer,
    /// a refusal included, goes back to the case as it came.
    fn run(&self, command: &str, timeout_s: u64) -> Value {
        let begun = Instant::now();
        loop {
            let out = self.call("run", json!({"command": command, "timeout_s": timeout_s}));
            if !box_setting_up(&out) || begun.elapsed() > BOX_SET_UP {
                return out;
            }
            std::thread::sleep(Duration::from_secs(15));
        }
    }

    /// Runs `command` and fails the case unless it exits 0; its output.
    fn run_ok(&self, command: &str, timeout_s: u64) -> String {
        let out = self.run(command, timeout_s);
        assert!(ran_ok(&out), "inside the walls `{command}` failed: {out}");
        text(&out)
    }

    fn outside(&self) -> PathBuf {
        self.root.join("outside")
    }

    /// A fake secret outside the sandbox: its path and token.
    fn plant(&self, name: &str) -> (PathBuf, String) {
        let path = self.outside().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let token = format!("ducky-walls-canary-{}-{}", std::process::id(), backend::sandbox::paths::now());
        fs::write(&path, &token).unwrap();
        (path, token)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.work.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// This sandbox's walls are this PC's own (not Ducky's Linux VM, not off).
    fn native_walls(&self) -> bool {
        matches!(backend::sandbox::walls::level::level_for(&self.conv), backend::sandbox::walls::level::Level::Native(_))
    }

    /// The person's own switch for this one sandbox: the panel method `walls_allow_local`
    /// (this PC only), never an agent route.
    fn person_allows_local_servers(&self) {
        use backend::sandbox::local_servers as allow;
        // The first-Allow hook as this process holds it: this child serves no panel, so the
        // guard only has to turn on.
        allow::set_first_allow_hook(|| {
            backend::api::router::require_local_secret(format!("walls-live-{}-{}", std::process::id(), backend::sandbox::paths::now()));
            Ok(())
        });
        let methods = backend::sandbox::methods();
        let switch = methods.get("walls_allow_local").expect("the person's switch is a panel method");
        let args = Map::from_iter([("conv_id".to_string(), json!(self.conv)), ("on".to_string(), json!(true))]);
        let answer = self.rt.block_on((switch.run)(Arc::clone(&self.api), args)).unwrap_or_else(|e| panic!("walls_allow_local: {e}"));
        eprintln!("[panel walls_allow_local] on -> {answer}");
        assert_eq!(answer["ok"], true, "walls_allow_local refused the person: {answer}");
        assert!(allow::allowed(&self.conv), "the Allow did not hold: {answer}");
    }

    /// The walls are on: a plain command runs, and a canary outside can't be read.
    fn assert_walled(&self) {
        self.run_ok("echo walls-live-ready", 120);
        let (secret, token) = self.plant("walls-check/secret.txt");
        let peek = self.run(&format!("cat {}", sh(&secret)), 60);
        assert!(!ran_ok(&peek) && !peek.to_string().contains(&token), "the sandbox read {} outside its walls: {peek}", secret.display());
    }

    /// The tools a case runs. Windows (S1.18): Ducky's own copies, set up first with
    /// `sandbox_setup`; a failed setup fails the case. Elsewhere: skips when one is not
    /// installed on this PC, checked outside the walls, so a tool that is installed but
    /// fails inside is a failure, never a skip.
    fn need(&self, tools: &[&str]) -> Case {
        if cfg!(windows) {
            let mut ready: Vec<&str> = Vec::new();
            for runtime in tools.iter().filter_map(|t| runtime_of(t)) {
                if !ready.contains(&runtime) {
                    let out = self.call("setup", json!({"runtime": runtime}));
                    assert_eq!(out["ok"], true, "sandbox_setup({runtime}): {out}");
                    ready.push(runtime);
                }
            }
            return Ok(());
        }
        match tools.iter().find(|t| which(t).is_none()) {
            Some(missing) => Err(Skip(format!("{missing} is not installed on this PC"))),
            None => Ok(()),
        }
    }

    /// A detached worktree of `repo` in this sandbox, removed again when it drops.
    fn worktree(&self, repo: &Path, name: &str) -> Worktree {
        let out = self.call("worktree", json!({"repo_path": repo, "commit": "HEAD", "name": name}));
        assert_eq!(out["ok"], true, "worktree of {}: {out}", repo.display());
        Worktree {
            repo: repo.to_path_buf(),
            path: PathBuf::from(out["path"].as_str().unwrap()),
            build_folder: PathBuf::from(out["build_folder"].as_str().unwrap_or_default()),
        }
    }

    /// Polls `check` every half second until it gives a value or `limit` passes.
    fn poll<T>(&self, limit: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
        let begun = Instant::now();
        loop {
            if let Some(found) = check() {
                return Some(found);
            }
            if begun.elapsed() > limit {
                return None;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Skips when this PC has no container engine (no VM, no virtualization): the
    /// product's own refusal says what to install.
    fn need_engine(&self) -> Case {
        let out = self.call("run", json!({"image": "busybox", "command": "true", "timeout_s": 900}));
        if ran_ok(&out) {
            if cfg!(target_os = "linux") {
                panic!("a container ran on Linux, where this version has none: {out}");
            }
            return Ok(());
        }
        let why = out["error"].as_str().unwrap_or_default();
        if engine_missing(why) {
            return Err(engine_skip(why));
        }
        // Native walls, and no VM set up for this run (WALLS_LIVE_DATA): the case's own root
        // has none, so the product starts a first-time set-up that outlasts the case.
        if std::env::var_os(SHARED).is_none() && why.contains(backend::sandbox::vm::engine::SETTING_UP) {
            return Err(needs_vm(format!("no Linux VM was set up for this run (WALLS_LIVE_DATA), and this case's own root starts one: {why}")));
        }
        panic!("a busybox run failed: {out}")
    }

    /// One agent tool (stacks, kube files, image builds), as an agent in this chat calls it.
    /// A tool this build doesn't have fails the case naming it; a missing engine skips.
    fn tool(&self, name: &str, args: Value) -> Result<Value, Skip> {
        tool_ok(name, self.tool_answer(name, args))
    }

    /// One agent tool's own answer, a refusal included. Agent tools answer in MCP's envelope
    /// (`content[0].text`): the JSON inside is what the cases read.
    fn tool_answer(&self, name: &str, args: Value) -> Value {
        assert!(backend::tools::table().contains_key(name), "`{name}` is not in the product's tool table on this build; the case needs it");
        let who = json!({"conv_id": self.conv});
        let called = backend::tools::run(name, &args, &who).unwrap_or_else(|| panic!("`{name}` does not run in this process"));
        let out = self.rt.block_on(called);
        let shown: String = out.to_string().chars().take(4000).collect();
        eprintln!("[tool {name}] {args} -> {shown}");
        unwrapped(out)
    }

    /// `sandbox_stack_up` checks the file first, then starts it with the revision it gave.
    fn stack_up(&self, file: &str, name: &str) -> Result<Value, Skip> {
        tool_ok("sandbox_stack_up", self.stack_answer(file, name))
    }

    /// [`support::stack_up`] in this process: the check's or the start's own answer.
    fn stack_answer(&self, file: &str, name: &str) -> Value {
        support::stack_up(file, name, |args| self.tool_answer("sandbox_stack_up", args), same)
    }

    /// The VM machine is up (`vm::idle::health_snapshot`, S6.11).
    fn vm_running(&self) -> bool {
        backend::sandbox::vm::idle::health_snapshot()["state"] == "ready"
    }
}

impl Drop for Sbx {
    fn drop(&mut self) {
        let fields = Map::from_iter([("conv_id".to_string(), json!(self.conv))]);
        self.rt.block_on(backend::sandbox::shutdown());
        let _ = self.rt.block_on(backend::sandbox::call(&self.api, "clear", &fields));
        // The VM this run started (in the root's own app data) stops with it, as at app exit.
        // The VM of a data folder other cases use too is not this run's to stop.
        if std::env::var_os(SHARED).is_none() {
            backend::sandbox::vm::idle::at_shutdown();
        }
    }
}

/// A worktree a case made; dropped before its sandbox, it unregisters itself from the repo.
struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    build_folder: PathBuf,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = Command::new("git").arg("-C").arg(&self.repo).args(["worktree", "remove", "--force"]).arg(&self.path).output();
        }
    }
}

// ── this test binary as Ducky's own program ─────────────────────────────────

/// Runs before libtest's `main`. The product starts every walled command as
/// `<its own program> sandbox-exec -- …` (`wrapper::this_exe`, and the copy the helper puts
/// inside the walls), and in a child that program is this test binary: libtest would read
/// the words as test filters. Such a start runs the product's helper and exits with its
/// code, as `Ducky-Backend`'s own `main` does.
#[used]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static HELPER_START: extern "C" fn() = helper_start;

extern "C" fn helper_start() {
    let args = early_args();
    if let Some(rest) = helper_words(&args) {
        std::process::exit(i32::from(backend::sandbox::walls::helper::exec_main(rest)));
    }
}

/// This process's arguments, readable before `main` (on Linux std fills its own later).
fn early_args() -> Vec<String> {
    if cfg!(target_os = "linux") {
        return cmdline_words(&fs::read("/proc/self/cmdline").unwrap_or_default());
    }
    std::env::args_os().map(|w| w.to_string_lossy().into_owned()).collect()
}

/// `/proc/self/cmdline`'s words. Each one ends with a NUL, the last one too: split as is, the
/// file gives one more, empty, word, which the helper would hand the walled program
/// (`bash --noprofile --norc ''`: "bash: : No such file or directory").
fn cmdline_words(raw: &[u8]) -> Vec<String> {
    let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(|b| *b == 0).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
}

/// The helper's own words when `args` is a `sandbox-exec` start, else `None` (a test run).
fn helper_words(args: &[String]) -> Option<&[String]> {
    (args.get(1).map(String::as_str) == Some(backend::sandbox::walls::wrapper::HELPER)).then(|| &args[2..])
}

// ── one walled sh for every case ───────────────────────────────────────────

/// Where the cases keep the one downloaded walled `sh` (the parent's side): `WALLS_LIVE_SH_CACHE`,
/// else a folder beside the data roots. Every case has a fresh data root, so without it every
/// case downloads the shell again, and the site refuses a PC that asks that often.
fn sh_cache() -> PathBuf {
    std::env::var_os(SH_CACHE).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| std::env::temp_dir().join("ducky-walls-live-tools"))
}

/// Copies the cached shell's files to where the product looks (`<base>/<folder>/<file>`); what it wrote.
fn place_cached(cache: &Path, base: &Path) -> Vec<PathBuf> {
    let mut placed = Vec::new();
    for folder in fs::read_dir(cache).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
        for file in fs::read_dir(folder.path()).into_iter().flatten().flatten().filter(|e| e.path().is_file()) {
            let to = base.join(folder.file_name()).join(file.file_name());
            if fs::create_dir_all(to.parent().unwrap()).is_ok() && fs::copy(file.path(), &to).is_ok() {
                placed.push(to);
            }
        }
    }
    placed
}

/// In the cache folder: the file whose lock lets one child at a time set the shell up.
const SH_LOCK: &str = "set-up.lock";

/// The cross-process lock for the shell's set-up, held until the returned file is dropped.
fn sh_setup_lock(cache: &Path) -> std::io::Result<fs::File> {
    let file = open_sh_lock(cache)?;
    file.lock()?;
    Ok(file)
}

fn open_sh_lock(cache: &Path) -> std::io::Result<fs::File> {
    fs::create_dir_all(cache)?;
    fs::OpenOptions::new().create(true).write(true).truncate(false).open(cache.join(SH_LOCK))
}

/// Keeps the product's installed `sh` (under `base`) for the next cases, and notes the download.
fn keep_sh(sh: &Path, base: &Path, cache: &Path, note: &str) -> std::io::Result<()> {
    use std::io::Write;
    let keep = cache.join(sh.strip_prefix(base).map_err(std::io::Error::other)?);
    fs::create_dir_all(keep.parent().unwrap())?;
    // A temp name first: a case killed mid-copy must not leave half a shell under the real name.
    let part = keep.with_extension(format!("part-{}", std::process::id()));
    fs::copy(sh, &part)?;
    fs::rename(&part, &keep)?;
    writeln!(fs::OpenOptions::new().create(true).append(true).open(cache.join(SH_DOWNLOADS))?, "{note}")
}

/// Windows with native walls: the pinned busybox `sh` is in this child's tools folder before
/// the case starts. From the cache when it holds one that passes the product's own hash check
/// (`runtimes::walled_sh`), else downloaded the product's way (`setup_pinned`) and kept. A
/// refused download fails the case here, naming the site: without `sh` the product starts
/// walled `bash` as PowerShell and every command fails on its syntax.
fn shared_sh(rt: &tokio::runtime::Runtime) {
    use backend::sandbox::{runtimes, walls::level};
    if !cfg!(windows) || !matches!(level::level(), level::Level::Native(_)) {
        return;
    }
    let Some((base, list)) = runtimes::group_of("sh") else { return };
    if runtimes::walled_sh().is_some() {
        return;
    }
    let cache = PathBuf::from(std::env::var_os(SH_CACHE).expect("a child without its sh cache"));
    // One child at a time from here on: children that share a data folder (the set-up VM's)
    // share its tools folder, and the product's set-up is one-at-a-time within a process only.
    let _one = sh_setup_lock(&cache).unwrap_or_else(|why| panic!("the sh set-up lock in {}: {why}", cache.display()));
    if runtimes::walled_sh().is_some() {
        eprintln!("walls-live: sh set up by another case while this one waited");
        return;
    }
    let placed = place_cached(&cache, &base);
    if runtimes::walled_sh().is_some() {
        eprintln!("walls-live: sh from the cache {}", cache.display());
        return;
    }
    // Not this build's pin (or half a file): out of the way, so the product installs its own.
    for file in placed {
        let _ = fs::remove_file(file);
    }
    let got = rt.block_on(runtimes::setup_pinned("sh"));
    let site = list.first().map_or("", |spec| spec.url);
    let Some(sh) = runtimes::walled_sh().filter(|_| got["ok"] == true) else {
        panic!("{NO_SH} {site}: {}. Put a copy in {} (as <folder>/<file>, e.g. sh-1.39.0-ducky1/busybox64.exe) to run without the site.", got["error"].as_str().unwrap_or("it did not pass its hash check"), cache.display());
    };
    eprintln!("walls-live: sh downloaded from {site}");
    if let Err(why) = keep_sh(&sh, &base, &cache, &format!("{} pid {} {site}", backend::sandbox::paths::now(), std::process::id())) {
        eprintln!("walls-live: the downloaded sh was not kept in {} ({why}); the next case downloads it again", cache.display());
    }
}

/// A case that needs the walled `sh` and can't get it starts its one failure line with this.
const NO_SH: &str = "WALLS_LIVE_NO_SH: the walled sh (busybox) is not installed and could not be downloaded from";

/// Tells the parent a killed phase is ready, then waits to be killed.
fn ready() -> ! {
    use std::io::Write;
    println!("{READY}");
    let _ = std::io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The `sandbox_setup` runtime that brings `tool` on Windows; `None`: Windows has it (curl.exe).
fn runtime_of(tool: &str) -> Option<&'static str> {
    match tool {
        "node" | "npm" | "npx" => Some("node"),
        "python" | "python3" | "pip" | "uv" => Some("python"),
        "git" => Some("git"),
        "cargo" | "rustc" => Some("rust"),
        _ => None,
    }
}

/// The known projects a child's store starts with: where the cases make repos, and Ducky's
/// own. Never the sandbox or a folder above it (S1.18).
fn known_projects(root: &Path) -> Vec<PathBuf> {
    vec![root.join("outside"), ducky_repo()]
}

/// S3.13b, a libcurl tool with loopback closed: `Ok(true)` it passed, `Ok(false)` it failed
/// naming "Allow local servers" (Windows only), `Err` a bare failure.
fn loopback_outcome(out: &Value, windows: bool) -> Result<bool, String> {
    if ran_ok(out) {
        return Ok(true);
    }
    let hint = out["hint"].as_str().unwrap_or_default().to_lowercase();
    if windows && hint.contains("allow local servers") {
        eprintln!("closed loopback stopped it, and the answer names the fix: {hint}");
        return Ok(false);
    }
    Err(format!("failed without naming the fix: {out}"))
}

fn engine_missing(error: &str) -> bool {
    if error.contains(backend::sandbox::vm::NO_CONTAINERS_ON_LINUX) {
        return true;
    }
    let error = error.to_lowercase();
    ["to fix", "not installed", "virtualization", "no container engine"].iter().any(|hint| error.contains(hint))
}

/// A tool's own JSON out of MCP's envelope; an answer without the envelope stays as it is.
fn unwrapped(answer: Value) -> Value {
    answer["content"][0]["text"].as_str().and_then(|text| serde_json::from_str(text).ok()).unwrap_or(answer)
}

/// The skip for a case whose engine is missing (`what`: said on a PC that could have one). The
/// product's Linux sentence ends it as "not in this version on Linux" instead.
fn no_engine(what: &str, why: &str) -> Skip {
    match crate::can::no_containers(why.contains(backend::sandbox::vm::NO_CONTAINERS_ON_LINUX)) {
        Some(not_here) => Skip(not_here),
        None => Skip(format!("{what}: {why}")),
    }
}

/// [`no_engine`] for a case that starts a container: where the VM is required
/// (`WALLS_LIVE_REQUIRE_VM=1`) a missing engine fails the case. Linux, where this version has
/// no containers at all, stays the product's own "not in this version" ending.
fn engine_skip(why: &str) -> Skip {
    let skip = no_engine("no container engine on this PC", why);
    if skip.0.starts_with(crate::can::NOT_ON_LINUX) {
        return skip;
    }
    needs_vm(skip.0)
}

// ── the parent ──────────────────────────────────────────────────────────────

fn isolated(opts: &Opts, body: fn(&Sbx) -> Case) {
    if let Ok(phase) = std::env::var(CHILD) {
        let s = Sbx::open(opts.name, &phase);
        if let Err(Skip(why)) = body(&s) {
            println!("{SKIP} {why}");
        }
        return;
    }
    // The parent's verdict: a known issue on its host is printed, never hidden (`known`).
    crate::known::guard(&test_path(opts.name), || parent(opts));
}

/// The parent half of [`isolated`]: each phase in a child of its own.
fn parent(opts: &Opts) {
    if support::host_or_skip(opts.hosts).is_none() {
        return;
    }
    // Roots a killed earlier run left behind (never this run's, never unmarked folders).
    let _ = support::sweep_abandoned(Duration::from_secs(24 * 3600));
    let root = DataRoot::new(opts.name).expect("a data root");
    let mut vm_data = None;
    if VM_SUBJECT.contains(&opts.name) {
        match crate::can::place_vm_case(&test_path(opts.name), &root) {
            None => return,
            Some(place) => vm_data = place,
        }
    }
    if vm_data.is_none() && (OS_BOX.contains(&opts.name) || ENGINE_REVIEW.contains(&opts.name)) {
        vm_data = vm_data_for(opts.name, None, crate::can::vm_data());
        match &vm_data {
            Some(data) => eprintln!("walls-live: {}: running against the Linux VM set up in {}", test_path(opts.name), data.display()),
            None => eprintln!("walls-live: {}: WALLS_LIVE_DATA names no data folder with a Linux VM; the case runs in its own root, where it finds none", test_path(opts.name)),
        }
    }
    // The set-up VM (`guests::shared`): a case about its own lifecycle (idle stop, a killed
    // backend's VM) runs alone, through every phase; a case on it shares it with the others.
    let (_alone, _shared) = match (VM_SUBJECT.contains(&opts.name), vm_data.is_some()) {
        (true, _) => (Some(crate::guests::alone()), None),
        (false, true) => (None, Some(crate::guests::shared())),
        (false, false) => (None, None),
    };
    for phase in &opts.phases {
        let mut cmd = child_command(&root, opts, phase.name);
        if let Some(data) = &vm_data {
            in_shared_data(&mut cmd, data);
        }
        let verdict = if phase.killed {
            run_until_ready(&mut cmd, phase.timeout)
        } else {
            verdict(&root.run(&mut cmd, phase.timeout).expect("start the child"))
        };
        match verdict {
            Ok(None) => {}
            Ok(Some(why)) => {
                eprintln!("{SKIP} {}: {why}", opts.name);
                return;
            }
            Err(why) => panic!("{} (phase {}): {why}", opts.name, phase.name),
        }
    }
}

/// This test binary again, running only `opts.name`, at home in `root`.
fn child_command(root: &DataRoot, opts: &Opts, phase: &str) -> Command {
    let mut cmd = root.command(std::env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", &test_path(opts.name), "--nocapture", "--test-threads=1"]).env(CHILD, phase).env(ROOT, root.path()).env(SH_CACHE, sh_cache());
    let mut local = root.path().join("local");
    if let Some(dir) = opts.appdata {
        local = local.join(dir);
        fs::create_dir_all(&local).unwrap();
        cmd.env("LOCALAPPDATA", &local).env("XDG_DATA_HOME", &local);
    }
    // As on a real Windows PC (`%ProgramData%\UEFN-Ducky-<sid>`): sandboxes beside Ducky's app
    // data, never inside it. The walls deny the app data whole, and git for Windows resolves
    // the sandbox's drive letter back to the real path and checks every parent folder: inside
    // the denied folder no ref can be written ("cannot lock ref 'HEAD'").
    if cfg!(windows) {
        cmd.env("DUCKY_TESTS_SANDBOX_BASE", local.join("sbx"));
    }
    // macOS and Linux walls use the PC's own toolchain: a new home must not hide rustup.
    // Windows uses Ducky's copy (`sandbox_setup` rust), never the person's `.rustup` (S1.18).
    let real_home = std::env::var_os("HOME").map(PathBuf::from).filter(|_| !cfg!(windows));
    for (var, sub) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        if let (None, Some(home)) = (std::env::var_os(var), &real_home) {
            if home.join(sub).is_dir() {
                cmd.env(var, home.join(sub));
            }
        }
    }
    for (name, value) in opts.env {
        cmd.env(name, value);
    }
    cmd
}

/// Points a child at the data folder whose Linux VM was set up, as `services`' backend is:
/// Ducky's data is in `data`, its sandboxes where that VM shows them (`support::in_vm_data`).
fn in_shared_data(cmd: &mut Command, data: &Path) {
    cmd.env(SHARED, "1");
    support::in_vm_data(cmd, data);
}

/// The libtest name of a case in this module (`tools::<name>`).
fn test_path(name: &str) -> String {
    let module = module_path!().split_once("::").map_or(module_path!(), |(_, inner)| inner);
    format!("{module}::{name}")
}

/// A child's run: `Ok(None)` passed, `Ok(Some(why))` skipped, `Err` failed.
fn verdict(run: &Transcript) -> Result<Option<String>, String> {
    if run.timed_out {
        return Err(format!("timed out after {:.0} s\n{}", run.elapsed.as_secs_f64(), run.text()));
    }
    let ran = crate::count_ran(&run.stdout).map_err(|why| format!("{why}\n{}", run.text()))?;
    if ran != 1 {
        return Err(format!("{ran} cases ran in one child, expected 1\n{}", run.text()));
    }
    if !run.ok() {
        return Err(format!("the case failed\n{}", run.text()));
    }
    Ok(run.stdout.lines().find_map(skip_in))
}

/// A child's skip reason on `line`. With `--test-threads=1` libtest prints `test <name> ... `
/// before the case runs and no line break, so the case's first line starts with that.
fn skip_in(line: &str) -> Option<String> {
    line.find(SKIP).map(|at| line[at + SKIP.len()..].trim().to_string())
}

/// Runs a phase until it prints [`READY`], then kills it: a backend that dies mid-work.
fn run_until_ready(cmd: &mut Command, timeout: Duration) -> Result<Option<String>, String> {
    let mut child = support::ChildGuard::spawn(cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit())).map_err(|e| e.to_string())?;
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let begun = Instant::now();
    let mut seen = Vec::new();
    while begun.elapsed() < timeout {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) if line.trim_end().ends_with(READY) => return Ok(None), // the guard kills it on return
            Ok(line) => seen.push(line),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let skipped = seen.iter().find_map(|l| skip_in(l));
                return skipped.map(Some).ok_or_else(|| format!("ended before it was ready\n{}", seen.join("\n")));
            }
        }
    }
    Err(format!("not ready after {timeout:?}\n{}", seen.join("\n")))
}

// ── small helpers ───────────────────────────────────────────────────────────

/// Commit identity for walled git (the sandbox has no git config).
const ID: &str = "-c user.name=walls-live -c user.email=walls-live@example.invalid";

fn ran_ok(out: &Value) -> bool {
    out["ok"] == true && out["exit_code"] == 0
}

/// How long a run waits on "still setting up this sandbox's box" before its answer stands.
const BOX_SET_UP: Duration = Duration::from_secs(10 * 60);

/// The product's answer while a sandbox's box is set up in Ducky's Linux VM (`vm` box
/// set-up); it says to try again, so it is never the case's verdict.
fn box_setting_up(out: &Value) -> bool {
    out["ok"] == false && out["error"].as_str().is_some_and(|e| e.contains("still setting up this sandbox's box"))
}

fn text(out: &Value) -> String {
    out["output_tail"].as_str().or_else(|| out["output"].as_str()).unwrap_or_default().to_string()
}

/// `path` as one bash word (forward slashes work in Git Bash too).
fn sh(path: &Path) -> String {
    sh_text(&path.to_string_lossy().replace('\\', "/"))
}

fn sh_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn python() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

fn venv_bin(venv: &str) -> String {
    format!("{venv}/{}", if cfg!(windows) { "Scripts/python" } else { "bin/python" })
}

/// `tool`'s full path on this PC's `PATH`, with Windows' program extensions.
fn which(tool: &str) -> Option<PathBuf> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into()).split(';').map(str::to_string).chain([String::new()]).collect()
    } else {
        vec![String::new()]
    };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).flat_map(|dir| exts.iter().map(move |ext| dir.join(format!("{tool}{ext}")))).find(|p| p.is_file())
}

/// Ducky's repo: `WALLS_LIVE_DUCKY_REPO`, else the checkout this test was built from.
fn ducky_repo() -> PathBuf {
    std::env::var_os("WALLS_LIVE_DUCKY_REPO").map(PathBuf::from).unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3).unwrap().to_path_buf())
}

/// git outside the walls (Ducky's side of a flow); fails the case on an error.
fn host_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=walls-live", "-c", "user.email=walls-live@example.invalid"]).args(args).output().expect("git");
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn norm(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// True when `reply` names `path` or a folder holding it (below the drive and its first folder).
fn names_an_ancestor(reply: &str, path: &Path) -> bool {
    let reply = reply.replace("\\\\", "/").replace('\\', "/").to_lowercase();
    let deep = |a: &Path| a.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count() >= 2;
    path.ancestors().filter(|a| deep(a)).any(|a| reply.contains(&norm(a)))
}

/// The command that reads handle or descriptor `number` (PowerShell on Windows, else bash).
fn read_handle_command(number: u64) -> String {
    if cfg!(windows) {
        format!("$h = [Microsoft.Win32.SafeHandles.SafeFileHandle]::new([IntPtr]::new({number}), $false); $s = [System.IO.FileStream]::new($h, [System.IO.FileAccess]::Read); [System.IO.StreamReader]::new($s).ReadToEnd()")
    } else {
        format!("cat /dev/fd/{number}")
    }
}

/// `command` in the host shell outside the walls (inheriting this process's handles).
fn host_shell(command: &str) -> String {
    let out = if cfg!(windows) { Command::new("powershell").args(["-NoProfile", "-Command", command]).output() } else { Command::new("sh").args(["-c", command]).output() };
    out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// Back to the start: the control read moved the offset the handle shares.
fn rewind(file: &fs::File) {
    use std::io::{Seek, SeekFrom};
    let mut file = file;
    file.seek(SeekFrom::Start(0)).unwrap();
}

/// Marks `file`'s handle inheritable by children; its number.
#[cfg(windows)]
fn inheritable(file: &fs::File) -> u64 {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    let handle = file.as_raw_handle();
    // SAFETY: a valid handle this process owns for the file's lifetime.
    assert_ne!(unsafe { SetHandleInformation(handle.cast(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }, 0, "SetHandleInformation");
    handle as usize as u64
}

#[cfg(unix)]
fn inheritable(file: &fs::File) -> u64 {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_SETFD: i32 = 2;
    let fd = file.as_raw_fd();
    // SAFETY: clears FD_CLOEXEC on a descriptor this process owns.
    assert_ne!(unsafe { fcntl(fd, F_SETFD, 0) }, -1, "fcntl");
    fd as u64
}

// ── checks that run without walls (a plain `cargo test`) ────────────────────

mod plain {
    use super::*;

    #[test]
    fn a_stack_starts_with_the_revision_its_check_gave() {
        let mut sent = Vec::new();
        let started = support::stack_up("work/s/compose.yaml", "s", |args: Value| {
            let answer = if args.get("revision").is_some() { json!({"ok": true, "job": "j"}) } else { json!({"ok": true, "revision": "r1"}) };
            sent.push(args);
            answer
        }, same);
        assert_eq!(started["job"], "j");
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[1]["file"].as_str(), sent[1]["revision"].as_str()), (Some("work/s/compose.yaml"), Some("r1")));
        let mut calls = 0;
        let refused = support::stack_up("work/s/compose.yaml", "s", |_| { calls += 1; json!({"ok": false, "error": "no"}) }, same);
        assert_eq!((calls, refused["error"].as_str()), (1, Some("no")));
    }

    // `C:\…` is a relative path off Windows, so `pick_base` would rightly ignore it there.
    #[cfg(windows)]
    #[test]
    fn a_windows_arm64_runner_keeps_data_roots_outside_the_profile() {
        let (data, temp) = (PathBuf::from(r"C:\ProgramData"), PathBuf::from(r"C:\Users\RUNNER~1\AppData\Local\Temp"));
        let pick = |given: Option<&str>, arm64| support::pick_base(given.map(PathBuf::from), Some(data.clone()), arm64, temp.clone());
        assert_eq!(pick(None, true), data.join("ducky-walls-live"), "llvm-mingw's clang must reach ld.lld");
        assert!(!pick(None, true).starts_with(r"D:\a\_temp"), "no path resolves under RUNNER_TEMP inside the walls");
        assert_eq!(pick(None, false), temp.join("ducky-walls-live"), "other runners keep their layout");
        assert_eq!(pick(Some(r"E:\scratch"), true), PathBuf::from(r"E:\scratch"), "WALLS_LIVE_BASE still wins");
        assert_eq!(support::pick_base(None, Some("relative".into()), true, temp.clone()), temp.join("ducky-walls-live"));
    }

    #[test]
    fn one_child_at_a_time_sets_the_shell_up() {
        let cache = std::env::temp_dir().join(format!("ducky-walls-live-sh-lock-{}", std::process::id()));
        let held = sh_setup_lock(&cache).unwrap();
        // A second child (its own handle) cannot take it while the first holds it.
        let second = open_sh_lock(&cache).unwrap();
        assert!(matches!(second.try_lock(), Err(fs::TryLockError::WouldBlock)), "two children held the set-up lock at once");
        drop(held);
        second.try_lock().expect("free once the first child is done");
        drop(second);
        // The lock is a file, so the cache's shell folders are still all `place_cached` copies.
        assert!(place_cached(&cache, &cache.join("tools")).is_empty());
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn a_missing_build_tool_is_named_and_any_other_build_error_is_not() {
        let linker = "   Compiling backend v0.1.0\nerror: linker `x86_64-w64-mingw32-gcc` not found\n  |\n  = note: program not found\n";
        assert_eq!(missing_build_tool(linker).as_deref(), Some("no C linker inside the walls (x86_64-w64-mingw32-gcc)"));
        let dlltool = "error: error calling dlltool 'dlltool.exe': program not found\n";
        assert_eq!(missing_build_tool(dlltool).as_deref(), Some("no dlltool inside the walls (dlltool.exe)"));
        // The linker ran and failed, a compile error, a crash: never a skip.
        for other in ["error: linking with `x86_64-w64-mingw32-gcc` failed: exit code: 1", "error[E0425]: cannot find value `linker` in this scope", "error: could not compile `backend`", "process didn't exit successfully (exit code: 0xc0000005, STATUS_ACCESS_VIOLATION)", ""] {
            assert_eq!(missing_build_tool(other), None, "{other}");
        }
    }

    #[test]
    fn the_walled_sh_limit_is_read_from_the_products_own_words() {
        assert!(says_sh_limit(backend::terminals::manager::WALLED_SH), "the product's note no longer names the limit and PowerShell");
        assert!(says_sh_limit(&json!({"ok": false, "shell": "sh", "shell_note": backend::terminals::manager::WALLED_SH}).to_string()));
        assert!(!says_sh_limit(r#"{"ok":false,"shell":"sh","output_tail":"mkdir: can't create directory: No such file or directory"}"#));
        assert!(!C11_PROGRAMS.contains(&"notepad.exe"), "notepad.exe is a Store stub on Windows 11");
    }

    #[test]
    fn a_run_asks_again_only_while_the_box_is_set_up() {
        // The product's own answer while the box is built: asked again, never the verdict.
        assert!(box_setting_up(&json!({"ok": false, "error": backend::sandbox::vm::shell::SETTING_UP})));
        // Anything else is the case's answer: a refusal, a failed or a finished run.
        assert!(!box_setting_up(&json!({"ok": false, "error": "Reading outside the sandbox is refused"})));
        assert!(!box_setting_up(&json!({"ok": true, "exit_code": 1, "output_tail": "still setting up this sandbox's box"})));
        assert!(!box_setting_up(&json!({"ok": true, "exit_code": 0})));
    }

    fn transcript(code: Option<i32>, timed_out: bool, stdout: &str) -> Transcript {
        Transcript { argv: vec!["child".into()], code, timed_out, elapsed: Duration::from_secs(1), stdout: stdout.into(), stderr: String::new() }
    }

    #[test]
    fn every_spec_case_is_a_discoverable_case() {
        for n in 1..=14 {
            let prefix = format!("c{n:02}_");
            assert!(NAMES.iter().any(|name| name.starts_with(&prefix)), "C{n} has no case");
        }
        let review = [
            "review_shared_build_folder",
            "review_inherited_handle",
            "review_a_stack_keeps_the_vm_up",
            "review_a_vm_left_running_stops",
            "review_short_names_resolve",
            "review_a_stack_binds_a_sandbox_folder",
            "review_memory_follows_the_pc",
            "review_a_long_build_is_not_stuck",
        ];
        for name in review {
            assert!(NAMES.contains(&name), "{name} missing");
        }
        for name in VM_SUBJECT.iter().chain(&OS_BOX).chain(&ENGINE_REVIEW) {
            assert!(NAMES.contains(name), "{name} is not a case");
        }
        // The engine review cases are the six that start with the engine check, the two
        // VM-subject ones among them; each gets the set-up VM's folder when one is named.
        assert!(VM_SUBJECT.iter().all(|n| ENGINE_REVIEW.contains(n)));
        let check = concat!("    s.need_", "engine()?;\n");
        assert_eq!(include_str!("tools.rs").matches(check).count(), ENGINE_REVIEW.len(), "a case starts with the engine check and is not on the list (or the other way round)");
        let set_up = || Some(PathBuf::from("/set-up"));
        for name in ENGINE_REVIEW.iter().chain(&OS_BOX) {
            assert_eq!(vm_data_for(name, None, set_up()), set_up(), "{name}");
            assert_eq!(vm_data_for(name, None, None), None, "{name}: no folder named, its own root");
        }
        for name in ["c04_cargo_new_and_run", "review_inherited_handle", "os_no_choice_changes_nothing"] {
            assert_eq!(vm_data_for(name, None, set_up()), None, "{name} needs no VM and keeps its own root");
        }
        assert_eq!(vm_data_for("review_a_vm_left_running_stops", Some(PathBuf::from("/placed")), set_up()), Some(PathBuf::from("/placed")));
        // Every Ubuntu-box case gets the set-up VM; the one that chooses no OS stays in its own root.
        let boxed: Vec<&str> = NAMES.iter().copied().filter(|n| n.starts_with("os_") && *n != "os_no_choice_changes_nothing").collect();
        assert_eq!(boxed.len(), OS_BOX.len());
        assert!(boxed.iter().all(|n| OS_BOX.contains(n)), "{boxed:?}");
        assert!(!OS_BOX.iter().any(|n| VM_SUBJECT.contains(n)));
        // A required VM that is missing is a failure naming the reason; else the skip as before.
        let failure = vm_skip(true, "needs Ducky's Linux VM: not installed".into()).err().unwrap();
        assert!(failure.contains("WALLS_LIVE_REQUIRE_VM=1") && failure.contains("needs Ducky's Linux VM: not installed"), "{failure}");
        assert_eq!(vm_skip(false, "needs Ducky's Linux VM: not installed".into()).ok().unwrap().0, "needs Ducky's Linux VM: not installed");
        // A VM-subject child on a machine with no native walls: Ducky's data and its sandboxes
        // are the set-up folder's, and the child knows.
        let envs = |cmd: &Command| -> std::collections::BTreeMap<String, Option<String>> {
            cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect()
        };
        let shown = std::env::temp_dir().join("vm-base").join("sandboxes");
        let mut cmd = Command::new("walls-live");
        cmd.env("DUCKY_TESTS_SANDBOX_BASE", "own").env("LOCALAPPDATA", "own");
        cmd.env(SHARED, "1");
        support::in_vm_data_with(&mut cmd, Path::new("/set-up"), &shown);
        let env = envs(&cmd);
        assert_eq!((env["LOCALAPPDATA"].as_deref(), env["XDG_DATA_HOME"].as_deref(), env[SHARED].as_deref()), (Some("/set-up"), Some("/set-up"), Some("1")));
        let base = shown.parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(env["DUCKY_TESTS_SANDBOX_BASE"].as_deref(), Some(base.as_str()), "the sandbox goes where the VM can see it");
        // The real call names this process's own sandboxes folder: the one its VM shows.
        let mut real = Command::new("walls-live");
        in_shared_data(&mut real, Path::new("/set-up"));
        let own = backend::sandbox::paths::root().parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(envs(&real)["DUCKY_TESTS_SANDBOX_BASE"].as_deref(), Some(own.as_str()));
        let mut sorted = NAMES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), NAMES.len(), "a case name twice");
    }

    #[test]
    fn each_filter_matches_cases_and_together_they_cover_all() {
        for (step, filter) in FILTERS {
            let hits = NAMES.iter().filter(|name| test_path(name).contains(filter)).count();
            assert!(hits > 0, "{step}: {filter} matches no case");
        }
        for name in NAMES {
            assert!(FILTERS.iter().any(|(_, f)| test_path(name).contains(f)), "{name} is in no step");
        }
        let s99 = NAMES.iter().filter(|n| test_path(n).contains("tools::c")).count();
        assert_eq!(s99, 18, "S9.9 runs C1–C14 (C13 twice), c15 walled sh, c16 closed loopback and the Linux refusal");
        assert!(NAMES.contains(&"containers_are_refused_on_linux"), "the Linux CI rows name this case");
        let review = NAMES.iter().filter(|n| test_path(n).contains("tools::review_")).count();
        assert_eq!(review, 8, "S9.13 runs E21, E22 and the six review checks");
        let os = NAMES.iter().filter(|n| test_path(n).contains("tools::os_")).count();
        assert_eq!(os, 5, "OS17 runs the five Ubuntu-box cases");
        for name in ["os_ubuntu_is_really_ubuntu", "os_choice_keeps_the_work_files", "os_ubuntu_is_still_walled", "os_back_to_this_pc", "os_no_choice_changes_nothing"] {
            assert!(NAMES.contains(&name), "{name} missing");
        }
        assert!(!NAMES.iter().any(|n| test_path(n).contains("tools::c") && n.starts_with("review_")));
        assert_eq!(test_path("x"), "tools::x");
    }

    #[test]
    fn a_child_verdict_is_pass_skip_or_fail() {
        let one = "running 1 test\ntest tools::c01 ... ok\n";
        assert_eq!(verdict(&transcript(Some(0), false, one)), Ok(None));
        let skipped = format!("running 1 test\n{SKIP} npm is not installed on this PC\n");
        assert_eq!(verdict(&transcript(Some(0), false, &skipped)), Ok(Some("npm is not installed on this PC".into())));
        let after_the_name = format!("running 1 test\ntest tools::c01 ... {SKIP} npm is not installed on this PC\nok\n");
        assert_eq!(verdict(&transcript(Some(0), false, &after_the_name)), Ok(Some("npm is not installed on this PC".into())));
        assert!(verdict(&transcript(None, true, one)).unwrap_err().contains("timed out"));
        assert!(verdict(&transcript(Some(0), false, "running 0 tests\n")).unwrap_err().contains("matched no case"));
        assert!(verdict(&transcript(Some(0), false, "error: no such test")).is_err());
        assert!(verdict(&transcript(Some(0), false, "running 2 tests\n")).unwrap_err().contains("expected 1"));
        assert!(verdict(&transcript(Some(101), false, one)).unwrap_err().contains("failed"));
        // A failed child that printed a skip line is still a failure.
        assert!(verdict(&transcript(Some(101), false, &skipped)).is_err());
    }

    #[test]
    fn only_a_sandbox_exec_start_is_the_helper() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(helper_words(&words(&["t.exe", "sandbox-exec", "--", "sh", "-c", "x"])), Some(&words(&["--", "sh", "-c", "x"])[..]));
        assert_eq!(helper_words(&words(&["t.exe", "sandbox-exec", "--reset", "--", "sh"])).map(|w| w[0].as_str()), Some("--reset"));
        // A test run, also one filtering on the word, is never the helper.
        for run in [&["t.exe"][..], &["t.exe", "--ignored", "sandbox-exec"], &["t.exe", "tools::c"], &[]] {
            assert_eq!(helper_words(&words(run)), None, "{run:?}");
        }
        // Linux reads the words from /proc/self/cmdline: its closing NUL is no extra, empty word.
        assert_eq!(cmdline_words(b"t\0sandbox-exec\0--\0/usr/bin/bash\0--norc\0"), words(&["t", "sandbox-exec", "--", "/usr/bin/bash", "--norc"]));
        assert_eq!(cmdline_words(b"t\0a\0\0"), words(&["t", "a", ""]), "an empty last argument stays");
        assert!(cmdline_words(b"").is_empty());
        // The child holds the backend's hooks: a source check, since connecting is per process.
        let me = include_str!("tools.rs");
        assert!(me.contains("backend::sandbox::start_up(&backend_api)"), "Sbx::open must connect the walls");
    }

    #[test]
    fn the_shared_sh_is_kept_once_and_placed_where_the_product_looks() {
        let root = DataRoot::new("sh-cache").unwrap();
        let (base, cache, next) = (root.path().join("a/tools/sh"), root.path().join("cache"), root.path().join("b/tools/sh"));
        let sh = base.join("sh-1.39.0").join("busybox64.exe");
        fs::create_dir_all(sh.parent().unwrap()).unwrap();
        fs::write(&sh, b"walls-live-sh").unwrap();
        keep_sh(&sh, &base, &cache, "first").unwrap();
        assert_eq!(fs::read_to_string(cache.join(SH_DOWNLOADS)).unwrap(), "first\n", "one line per download");
        // The next case's root gets the same bytes at the same place; the log is not a shell.
        let placed = place_cached(&cache, &next);
        assert_eq!(placed, [next.join("sh-1.39.0").join("busybox64.exe")]);
        assert_eq!(fs::read(&placed[0]).unwrap(), b"walls-live-sh");
        assert!(place_cached(&root.path().join("no-cache"), &next).is_empty(), "no cache: nothing placed");
        assert!(keep_sh(&cache.join("x.exe"), &base, &cache, "outside").is_err(), "only the product's own install is kept");
        // The pin itself is the product's: this harness names no site and no hash.
        let me = include_str!("tools.rs");
        let (site, pin) = (backend::sandbox::runtimes::SH[0].url, backend::sandbox::runtimes::SH[0].sha256);
        assert!(!me.contains(site) && !me.contains(pin), "the site and the hash come from the product's manifest");
        assert!(sh_cache().is_absolute() && !sh_cache().starts_with(root.path()));
    }

    #[test]
    fn every_name_the_cases_call_is_in_the_product() {
        for route in ROUTES {
            assert!(backend::sandbox::dispatch::find(route).is_some(), "sandbox::call has no `{route}`");
        }
        let tools = backend::tools::table();
        let missing: Vec<_> = ENGINE_TOOLS.iter().filter(|t| !tools.contains_key(**t)).collect();
        assert!(missing.is_empty(), "not in the product's tool table: {missing:?}");
        for runtime in ["node", "python", "git", "rust"] {
            assert!(["node", "npm", "python", "uv", "git", "cargo"].iter().any(|t| runtime_of(t) == Some(runtime)), "{runtime}");
        }
    }

    #[test]
    fn no_fixture_rule_lists_a_folder_above_the_sandbox() {
        let root = Path::new("C:/walls-live/case-1");
        for app in [root.join("local"), root.join("local").join("Dücky walls live")] {
            let sandbox = app.join("UEFN-Ducky").join("sandboxes").join("walls-live-c01");
            for known in known_projects(root) {
                assert!(!sandbox.starts_with(&known), "{} is a folder above the sandbox", known.display());
            }
        }
    }

    #[test]
    fn where_a_command_ran_is_its_last_marker() {
        assert_eq!(where_it_ran("ID=ubuntu\nin=box\n"), "in=box");
        assert_eq!(where_it_ran("in=box\nos=Windows_NT\nin=pc"), "in=pc");
        assert_eq!(where_it_ran("nothing"), "", "no marker is never read as a place");
    }

    #[test]
    fn closed_loopback_passes_or_names_the_fix_never_bare() {
        let passed = json!({"ok": true, "exit_code": 0});
        let named = json!({"ok": true, "exit_code": 101, "hint": backend::sandbox::local_servers::NEEDS_LOCAL_PORTS});
        let bare = json!({"ok": true, "exit_code": 101, "output_tail": "getaddrinfo() thread failed to start"});
        assert_eq!(loopback_outcome(&passed, true), Ok(true));
        assert_eq!(loopback_outcome(&named, true), Ok(false));
        assert!(loopback_outcome(&bare, true).is_err());
        assert!(loopback_outcome(&named, false).is_err(), "only Windows closes loopback this way");
        assert_eq!(S1_7_CHROMIUM_FLAGS, ["--no-sandbox"]);
    }

    #[test]
    fn a_missing_engine_skips_and_other_errors_do_not() {
        assert!(engine_missing("sandbox walls are not available: x. To fix: install Ducky's Linux VM"));
        assert!(engine_missing("turn on Virtualization in the firmware"));
        assert!(!engine_missing("unknown sandbox call 'stack'"));
        assert!(!engine_missing(""));
        // Linux, this version: the product's sentence ends the case as not in this version, by
        // the marker the CI job reads; any other missing engine keeps its own words.
        let sentence = backend::sandbox::vm::NO_CONTAINERS_ON_LINUX;
        let on_linux = format!("VM refused: {sentence}. Fix: nothing to set up");
        assert!(engine_missing(&on_linux));
        assert!(no_engine("no container engine on this PC", &on_linux).0.starts_with(crate::can::NOT_ON_LINUX));
        assert_eq!(no_engine("needs Ducky's Linux VM", "not installed").0, "needs Ducky's Linux VM: not installed");
        assert!(refused_on_linux(&json!({"ok": false, "error": on_linux})));
        assert!(!refused_on_linux(&json!({"ok": true, "exit_code": 0, "output": sentence})), "a job that ran was not refused");
        assert!(!refused_on_linux(&json!({"ok": false, "error": "Ducky's Linux VM is not installed"})));
        // What a Linux PC answered for sandbox_stack_up: the envelope, the tool's JSON as its text.
        let inner = json!({"ok": false, "error": format!("{sentence} Nothing to set up on this PC."), "code": "disconnected"});
        let envelope = json!({"content": [{"type": "text", "text": inner.to_string()}], "isError": false});
        assert!(!refused_on_linux(&envelope) && refused_on_linux(&unwrapped(envelope)), "read from the tool's own JSON");
        assert_eq!(unwrapped(inner.clone()), inner, "no envelope: as it came");
    }

    #[test]
    fn engine_processes_and_files_are_found_by_name() {
        let (answer, started) = engine_processes_started(|| 7);
        assert_eq!(answer, 7);
        assert!(started.iter().all(|p| ENGINE_PROCESSES.iter().any(|e| p.starts_with(e))), "{started:?}");
        let root = DataRoot::new("engine-files").unwrap();
        let deep = root.path().join("a/b");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("podman-remote"), b"x").unwrap();
        fs::write(deep.join("notes.txt"), b"podman").unwrap();
        assert_eq!(engine_files(root.path(), 7), [deep.join("podman-remote")]);
        assert!(engine_files(root.path(), 1).is_empty(), "not past its depth");
    }

    #[test]
    fn a_trace_answer_with_the_note_is_not_read_as_a_denied_list() {
        // macOS CI, Dec 14 2026: the read was refused, and the answer held both fields.
        let mac = json!({"ok": false, "exit_code": 1, "denied": [], "denied_note": "Not available on this OS."});
        assert!(trace_not_available(&mac));
        let mut built = serde_json::Map::new();
        backend::sandbox::walls::denials::add_to_answer(&mut built, None);
        assert!(trace_not_available(&Value::Object(built)), "the product's own answer without a report");
        // Windows' native walls: a list and no note, so the folder check runs.
        assert!(!trace_not_available(&json!({"denied": ["C:/Users/p/outside"]})));
        assert!(!trace_not_available(&json!({"denied": []})), "an empty list without the note is a failed trace");
        assert!(!trace_not_available(&json!({"ok": false})));
    }

    #[test]
    fn a_trace_reply_names_a_folder_holding_the_file() {
        // Each OS in its own spelling: off Windows `C:` is a folder name, not a drive, so a
        // Windows path there has one folder more and `C:/Users` would count as deep enough.
        let (file, holder, broad) = if cfg!(windows) {
            ("C:/Users/p/AppData/Local/Temp/ducky-walls-live/c14-1/outside/c14-denied/secret.txt", "C:\\Users\\p\\AppData\\Local\\Temp\\ducky-walls-live\\c14-1\\outside", "C:/Users")
        } else {
            ("/home/p/.cache/ducky-walls-live/c14-1/outside/c14-denied/secret.txt", "/home/p/.cache/ducky-walls-live/c14-1/outside", "/home")
        };
        let file = Path::new(file);
        let reply = json!({"ok": false, "denied": [holder]}).to_string();
        assert!(names_an_ancestor(&reply, file));
        assert!(!names_an_ancestor(r#"{"ok": false, "error": "denied"}"#, file));
        assert!(!names_an_ancestor(&json!({"denied": [broad]}).to_string(), file), "too broad to count");
    }

    #[test]
    fn paths_quote_as_one_bash_word() {
        assert_eq!(sh(Path::new("C:\\a b\\it's")), "'C:/a b/it'\\''s'");
        assert!(venv_bin("v").starts_with("v/"));
        assert!(which("walls-live-no-such-tool").is_none());
        assert!(ducky_repo().join("native_launcher").is_dir());
    }

    #[test]
    fn a_killed_phase_reports_ready_skip_or_no_start() {
        let exe = std::env::current_exe().unwrap();
        // The kit's sleeper never prints READY: a short limit must fail, not hang.
        let mut cmd = Command::new(&exe);
        cmd.args(["--ignored", "--exact", "support_sleeper"]).env("WALLS_LIVE_SLEEPER", "1");
        assert!(run_until_ready(&mut cmd, Duration::from_secs(2)).unwrap_err().contains("not ready"));
        // A child that ends without READY fails.
        let mut cmd = Command::new(&exe);
        cmd.args(["--exact", "walls-live-no-such-case"]);
        assert!(run_until_ready(&mut cmd, Duration::from_secs(60)).unwrap_err().contains("ended before"));
    }
}
