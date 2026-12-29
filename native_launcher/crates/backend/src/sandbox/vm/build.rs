//! Image builds in Ducky's Linux VM (S7.2): `podman build` runs through the engine, never
//! from walled code. Every image is named after its chat (`ducky-<short>/<tag>`), so one
//! chat never sees, runs or overwrites another chat's image.
//!
//! S7.21: a build goes to a staging tag first; the chat's tag moves to it only once the new
//! image's id is verified, and the image it replaces keeps a `-rollback` tag. The output is
//! split into stages with each step's cache status (unknown when the builder doesn't say),
//! redacted, with build-argument values never kept.
//!
//! S7.17: every build is recorded in the resources index before it runs and labelled
//! with the record's token (`storage::TOKEN_LABEL`), so the Storage page can offer the
//! image once nothing uses it. Pulled and loaded images are never recorded.
//!
//! Dockerfile `RUN` steps run in Podman's build containers: Podman walls them, not Ducky's
//! rules (a listed limit). The context is read outside the walls, which is why
//! `sandbox::builds` refuses a context holding a link that leaves the sandbox.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{CancelReason, Engine, EngineState, JobSpec, OperationKey, OwnerKey, VmError, VmResult};
use crate::sandbox::net_rules::BuildNetwork;
use crate::sandbox::resources::{self, Kind, Record, Seen, Store};
use crate::sandbox::storage::TOKEN_LABEL;

// Each group of build options turns itself into arguments: `args(&Options)`.
pub mod cache;
pub mod contexts;
pub mod output;
pub mod platforms;
pub mod secrets;
pub mod ssh;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1800);
/// The answer keeps the end of the build's output, where the error is.
pub const OUTPUT_CHARS: usize = 4000;
/// Each stage keeps the end of its own log.
pub const STAGE_LOG_CHARS: usize = 2000;
/// Chat id characters an image name keeps (matches `resources::Owner::short`).
const SHORT: usize = 8;
/// Inspect, tag and version calls.
const QUICK: Duration = Duration::from_secs(30);

static TAG: LazyLock<Regex> = LazyLock::new(|| crate::sandbox::policy::small_regex(r"^[a-z0-9][a-z0-9._-]{0,62}(:[A-Za-z0-9._-]{1,62})?$"));
/// `STEP 2/5: RUN …`, or `[1/2] STEP 2/5: RUN …` in a multi-stage build.
static STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\[(\d+)/\d+\]\s+)?STEP\s+\d+/\d+:\s*(.*)$").expect("step"));
static CACHED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-->\s+Using cache\b").expect("cached"));
static LAYER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-->\s+[0-9a-f]{6,}\s*$").expect("layer"));
static STEP_COUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\[\d+/\d+\]\s+)?STEP\s+(\d+)/(\d+):").expect("step count"));
/// Where a heredoc of `RUN`, `COPY` or `ADD` ends: `<<EOF`, `<<-"EOF"`.
static HEREDOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<<-?["']?([A-Za-z_][A-Za-z0-9_]*)["']?"#).expect("heredoc"));
/// Build-argument values: `ARG NAME=value` and `--build-arg NAME=value`.
static ARG_VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(\bARG\s+[A-Za-z_][A-Za-z0-9_]*|--build-arg[= ]\s*[A-Za-z_][A-Za-z0-9_]*)=\S*").expect("arg"));

pub fn tag_ok(tag: &str) -> bool {
    TAG.is_match(tag)
}

/// The chat's part of an image name: the first characters of its id, lowercase.
pub fn short(owner: &OwnerKey) -> String {
    owner.chat.chars().take(SHORT).collect::<String>().to_lowercase()
}

/// `ducky-<short>/<tag>`: the only name a chat's build gets.
pub fn image_name(owner: &OwnerKey, tag: &str) -> String {
    format!("ducky-{}/{tag}", short(owner))
}

/// Where build `build` lands before it is verified; the chat's tag doesn't move meanwhile.
pub fn staging_name(owner: &OwnerKey, build: u64) -> String {
    format!("ducky-{}/staging-{build}", short(owner))
}

/// The tag that keeps the image a rebuild replaced (`app:dev` → `app:dev-rollback`).
pub fn rollback_name(image: &str) -> String {
    let name = &image[image.rfind('/').map_or(0, |slash| slash + 1)..];
    if name.contains(':') {
        format!("{image}-rollback")
    } else {
        format!("{image}:latest-rollback")
    }
}

/// What `sandbox_run(image=<tag>)` starts: the chat's own image of that tag when `owned`
/// (S6.17: recorded for this chat and present in the engine) says it has one, else the
/// name as given (a public image). A chat's own tag always wins over a public one.
pub fn run_image(owner: &OwnerKey, tag: &str, owned: impl Fn(&str) -> bool) -> String {
    let own = image_name(owner, tag);
    if tag_ok(tag) && owned(&own) {
        own
    } else {
        tag.to_string()
    }
}

/// The base images a Dockerfile names (`FROM`), in order, without `scratch` and without
/// earlier build stages (`FROM <stage>` after `... AS <stage>`). S7.18 decides which are
/// permitted before the build starts.
pub fn base_images(dockerfile: &str) -> Vec<String> {
    let (mut stages, mut out) = (Vec::<String>::new(), Vec::<String>::new());
    for line in dockerfile.lines() {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) {
            continue;
        }
        let words: Vec<&str> = words.filter(|w| !w.starts_with("--")).collect();
        let Some(image) = words.first() else { continue };
        let lower = image.to_lowercase();
        if lower != "scratch" && !stages.contains(&lower) && !out.iter().any(|seen| seen == image) {
            out.push(image.to_string());
        }
        if let [_, as_word, alias, ..] = words.as_slice() {
            if as_word.eq_ignore_ascii_case("AS") {
                stages.push(alias.to_lowercase());
            }
        }
    }
    out
}

/// The Dockerfile's instructions, each on one line with the number of its first line: `\`
/// continuations joined, comments and heredoc bodies left out.
fn instructions(dockerfile: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = dockerfile.lines().collect();
    let (mut out, mut at) = (Vec::new(), 0);
    while at < lines.len() {
        let first = at;
        let mut whole = String::new();
        while let Some(line) = lines.get(at).map(|line| line.trim()) {
            at += 1;
            if line.starts_with('#') || (line.is_empty() && !whole.is_empty()) {
                if whole.is_empty() {
                    break;
                }
                continue;
            }
            whole.push_str(line.strip_suffix('\\').unwrap_or(line));
            whole.push(' ');
            if !line.ends_with('\\') {
                break;
            }
        }
        for found in HEREDOC.captures_iter(&whole) {
            // `<<<word` is no heredoc: nothing ends it, so nothing is skipped.
            if let Some(end) = lines[at..].iter().position(|line| line.trim() == &found[1]) {
                at += end + 1;
            }
        }
        if !whole.trim().is_empty() {
            out.push((first + 1, whole.trim().to_string()));
        }
    }
    out
}

/// Docker's own frontend, version 1: what Podman's reader follows. Anything else names a
/// program that reads the file its own way.
fn standard_frontend(image: &str) -> bool {
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    let image = image.split('@').next().unwrap_or(image);
    let Some(version) = image.strip_prefix("docker/dockerfile") else { return false };
    version.is_empty() || version.strip_prefix(":1").is_some_and(|rest| rest.is_empty() || (rest.starts_with('.') && rest.chars().all(|c| c == '.' || c.is_ascii_digit())))
}

/// [`preflight_for`] a build without options.
#[cfg(test)]
pub fn preflight(dockerfile: &str, platform: &str) -> Vec<String> {
    preflight_for(dockerfile, platform, &Options::default())
}

/// Before the build: only what Podman won't do as the Dockerfile asks, each with its line and
/// what happens instead. `platform` is the VM's own, e.g. `linux/amd64`. Podman's reader takes
/// `RUN --mount` (bind, cache, tmpfs, secret, ssh) and `RUN --network`; any other RUN flag
/// ends the build (checked for Podman 6.2.1, imagebuilder's `dispatchers.go`).
pub fn preflight_for(dockerfile: &str, platform: &str, options: &Options) -> Vec<String> {
    let mut notes = Vec::new();
    // A directive counts only above everything else.
    for (i, line) in dockerfile.lines().map(str::trim).enumerate().take_while(|(_, line)| line.starts_with('#')) {
        let Some((name, image)) = line.trim_start_matches('#').split_once('=') else { continue };
        if name.trim().eq_ignore_ascii_case("syntax") && !standard_frontend(image.trim()) {
            notes.push(format!("Line {}: the custom Dockerfile syntax '{}' is not loaded. Podman reads this file with its own rules, so words only that syntax knows stop the build.", i + 1, image.trim()));
        }
    }
    for (number, line) in instructions(dockerfile) {
        let mut words = line.split_whitespace();
        let word = words.next().unwrap_or_default().to_uppercase();
        let flags: Vec<&str> = words.take_while(|word| word.starts_with("--")).collect();
        match word.as_str() {
            "RUN" => {
                for flag in &flags {
                    match flag.split('=').next().unwrap_or(flag) {
                        "--security" => notes.push(format!("The build will stop at line {number}: Podman does not know RUN --security.")),
                        "--device" => notes.push(format!("The build will stop at line {number}: Podman does not know RUN --device. A container can have the GPU, a build can't.")),
                        _ => {}
                    }
                }
                if options.ssh.is_none() && flags.iter().any(|flag| flag.starts_with("--mount=") && flag["--mount=".len()..].split(',').any(|part| part == "type=ssh")) {
                    notes.push(format!("Line {number} asks for an SSH key and this build has none: pick a saved key for it."));
                }
            }
            "FROM" => {
                let wanted = flags.iter().find_map(|flag| flag.strip_prefix("--platform="));
                if let Some(wanted) = wanted.filter(|w| !w.starts_with('$') && !platform.is_empty() && *w != platform && !options.platforms.iter().any(|p| p == w)) {
                    notes.push(format!("Line {number}: Needs platform {wanted}; this VM builds {platform}."));
                }
            }
            _ => {}
        }
    }
    notes
}

/// `podman build --pull=never [--no-cache] -t <image> [-f <dockerfile>] <context>`; paths as the VM sees them.
pub fn build_args(image: &str, dockerfile: Option<&str>, context: &str, no_cache: bool) -> Vec<String> {
    let mut args = vec!["build".to_string(), "--pull=never".into()];
    if no_cache {
        args.push("--no-cache".into());
    }
    args.extend(["-t".to_string(), image.into()]);
    if let Some(file) = dockerfile {
        args.extend(["-f".to_string(), file.to_string()]);
    }
    args.push(context.to_string());
    args
}

/// The host name only this build's `RUN` steps see in their `/etc/hosts`: `ducky-build-<short>-<build>`.
/// Over the remote API a step's process carries neither the tag nor the label, so this is
/// how a cancel finds that one build's steps in the VM (S9.24). It is not in the layer cache key.
pub fn marker(owner: &OwnerKey, build: u64) -> String {
    let short: String = short(owner).chars().filter(char::is_ascii_alphanumeric).collect();
    format!("ducky-build-{short}-{build}")
}

/// `args` with [`marker`]'s `--add-host` right after `build`.
pub fn marked_args(mut args: Vec<String>, marker: &str) -> Vec<String> {
    args.insert(1.min(args.len()), format!("--add-host={marker}:127.0.0.9"));
    args
}

/// The podman job that stops, inside the VM, that one build: first the `podman build` that
/// runs it there (its command line holds `--add-host=<marker>:`), so it starts no further step,
/// then each process whose root's `/etc/hosts` names `marker` (its `RUN` steps). Never another
/// build or Podman's service. The killed step fails the build, so nothing is committed or
/// tagged. On macOS `limactl shell … podman build` runs the build client in the VM, and
/// stopping the job on the Mac left it running: it finished the build later and cached the
/// step (a 20 s timeout then came back Ok from cache). On Windows the client is in the VM too
/// ([`start`]), and killing the ssh on the PC leaves it running the same way. The script spells the marker apart
/// (`$m`), so its own command line never matches. Windows runs it over `podman machine ssh`;
/// elsewhere `podman unshare` runs it where the containers are (Linux's host, macOS's Lima VM).
pub fn stop_args(os: super::engine::Os, machine: &str, marker: &str) -> Vec<String> {
    let script = format!(
        r#"m={marker}; for p in /proc/[0-9]*; do n=${{p#/proc/}}; [ "$n" = "$$" ] && continue; grep -qaF -- "--add-host=$m:" "$p/cmdline" 2>/dev/null && kill -KILL "$n" 2>/dev/null; done; for f in /proc/[0-9]*/root/etc/hosts; do grep -qswF "$m" "$f" || continue; p=${{f#/proc/}}; kill -KILL "${{p%%/*}}" 2>/dev/null; done; true"#
    );
    match os {
        super::engine::Os::Windows => vec!["machine".into(), "ssh".into(), machine.into(), script],
        _ => vec!["unshare".into(), "sh".into(), "-c".into(), script],
    }
}

/// A cancelled or timed-out build: its client is gone, but the VM's Podman service finishes
/// the build anyway (S9.24: the step's layer was later served from cache and the staging
/// tag set). Kill its steps in the VM, then drop a staging tag that still landed.
fn stop_in_vm(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec, staging: &str) {
    let (os, machine) = named(&engine.which());
    let job = JobSpec { program: "podman".into(), args: stop_args(os, &machine, &marker(owner, spec.build)), cwd: None, env: Vec::new(), timeout: QUICK };
    let _ = engine.run(&OperationKey(format!("{}-stop", spec.op.0)), owner, &job);
    let _ = quick(engine, owner, &["untag", staging, staging]);
}

/// The job that ends the marked build `step` runs in `which` machine ([`stop_args`]); None for a
/// step that is no such build. For a build that is one step of a longer job.
pub fn stop_job(which: &super::Machine, step: &JobSpec) -> Option<JobSpec> {
    let marker = step.args.iter().find_map(|arg| {
        let (_, rest) = arg.split_once("--add-host=ducky-build-")?;
        rest.split(':').next().map(|end| format!("ducky-build-{end}"))
    })?;
    let (os, machine) = named(which);
    Some(JobSpec { program: "podman".into(), args: stop_args(os, &machine, &marker), cwd: None, env: Vec::new(), timeout: QUICK })
}

/// This PC's system, and `which` machine's name where `podman machine ssh` needs one (Windows).
fn named(which: &super::Machine) -> (super::engine::Os, String) {
    let os = super::engine::Os::current();
    let machine = if os == super::engine::Os::Windows { super::engine::machine_for(os, &super::engine::Paths::of(which)) } else { String::new() };
    (os, machine)
}

/// Puts a build's `RUN` steps on Podman's bridge, where the VM's rules refuse the home network
/// and the PC. Without it they get a network of their own that passes none of those rules, and
/// Windows' remote client drops it without a word (tried live with Podman 6.2.1).
const ISOLATION: &str = "--isolation=oci";

/// The podman job of every build Ducky starts, `sandbox_image_build`'s and a stack service's:
/// `args` (`build …`) with its isolation, started inside `which` machine. One that can't run it
/// fails the build; there is no other way to fall back to.
pub fn start(which: &super::Machine, args: Vec<String>) -> Vec<String> {
    let (os, machine) = named(which);
    // A test compares the plain command; the words themselves are certs.rs's and proxy.rs's.
    let house = if cfg!(test) { Vec::new() } else { [crate::sandbox::proxy::podman_flags(), crate::sandbox::certs::build_flags()].concat() };
    start_on(os, &machine, with_house_words(args, house))
}

/// This PC's own words (company certificates, the proxy) right after `build`, so that what the
/// caller names later wins.
fn with_house_words(mut args: Vec<String>, house: Vec<String>) -> Vec<String> {
    let at = 1.min(args.len());
    args.splice(at..at, house);
    args
}

/// [`start`] on `os`. Lima's podman is in the VM already. Windows goes through `podman machine
/// ssh <machine> '<podman build …>'`, one command for the machine's shell with every argument
/// quoted: paths in it are [`seen_by_build`]'s. The machine is rootless and ssh logs in as the
/// user the remote connection uses, so the image lands in the same store; its runtime folder is
/// named in case the ssh session has none. The marker's `--add-host` stays in the command, so
/// [`stop_args`] finds this client as well.
fn start_on(os: super::engine::Os, machine: &str, mut args: Vec<String>) -> Vec<String> {
    args.insert(1.min(args.len()), ISOLATION.into());
    if os != super::engine::Os::Windows {
        return args;
    }
    let command = std::iter::once("podman").chain(args.iter().map(String::as_str)).map(super::names::sh_quote).collect::<Vec<_>>().join(" ");
    vec!["machine".into(), "ssh".into(), machine.into(), format!(r#"XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}" {command}"#)]
}

/// A build's folder or file as its client in the VM sees it; None for one that isn't there.
/// Only the sandboxes' folder is: on Windows the PC's drives are hidden from the machine.
pub fn seen_by_build(path: &Path) -> Option<String> {
    seen_on(super::engine::Os::current(), path)
}

fn seen_on(os: super::engine::Os, path: &Path) -> Option<String> {
    super::paths::machine_path(&path.to_string_lossy()).filter(|seen| os != super::engine::Os::Windows || seen.starts_with(super::paths::MACHINE_ROOT))
}

/// [`build_args`] for a recorded build: the record's token as the image's label and its
/// reserved name as a second tag, both ahead of the context.
pub fn recorded_args(mut args: Vec<String>, record: &Record) -> Vec<String> {
    let context = args.len().saturating_sub(1);
    args.splice(context..context, ["--label".to_string(), format!("{TOKEN_LABEL}={}", record.token), "-t".into(), record.name.clone()]);
    args
}

// ---------------------------------------------------------------- stages

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub text: String,
    /// Some(true) reused a cached layer, Some(false) built one, None: the builder didn't say.
    pub cached: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    pub name: String,
    pub steps: Vec<Step>,
    /// The end of what this stage printed (`STAGE_LOG_CHARS`), redacted.
    pub log: String,
}

impl Stage {
    /// (cached, built, unknown) steps.
    pub fn cache(&self) -> (usize, usize, usize) {
        let count = |want: Option<bool>| self.steps.iter().filter(|step| step.cached == want).count();
        (count(Some(true)), count(Some(false)), count(None))
    }
}

fn tail(text: &str, chars: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(chars)).collect()
}

/// One output line as Ducky keeps it: build-argument values dropped, personal data and secrets redacted.
pub fn clean(line: &str) -> String {
    crate::api::privacy::scrub(&ARG_VALUE.replace_all(line, "$1=…"))
}

fn clean_all(text: &str) -> String {
    text.lines().map(clean).collect::<Vec<_>>().join("\n")
}

fn stage_name(from: &str) -> String {
    let words: Vec<&str> = from.split_whitespace().filter(|w| !w.starts_with("--")).collect();
    match words.as_slice() {
        [_, _, as_word, alias, ..] if as_word.eq_ignore_ascii_case("AS") => alias.to_string(),
        [_, image, ..] => image.to_string(),
        _ => "stage".into(),
    }
}

/// Splits builder output into stages and steps. Lines before the first step are dropped;
/// a builder that prints no `STEP` lines gives no stages (the history says so).
pub fn parse_stages(output: &str) -> Vec<Stage> {
    let (mut stages, mut current, mut ours) = (Vec::<Stage>::new(), None::<String>, false);
    for raw in output.lines() {
        let line = clean(raw.trim_end());
        if let Some(found) = STEP.captures(&line) {
            let index = found.get(1).map_or("1", |m| m.as_str()).to_string();
            let text = found[2].to_string();
            // The `--label ducky.token=…` Ducky adds is a step of its own, new on every build:
            // not the Dockerfile's, so it never counts (the same inputs would never read cached).
            ours = text.starts_with("LABEL") && text.contains(TOKEN_LABEL);
            if ours {
                continue;
            }
            if current.as_deref() != Some(index.as_str()) {
                current = Some(index);
                stages.push(Stage { name: stage_name(&text), ..Default::default() });
            }
            stages.last_mut().expect("pushed").steps.push(Step { text, cached: None });
            continue;
        }
        let Some(stage) = stages.last_mut() else { continue };
        if let Some(step) = stage.steps.last_mut().filter(|_| !ours) {
            if CACHED.is_match(&line) {
                step.cached = Some(true);
            } else if LAYER.is_match(&line) && step.cached.is_none() {
                step.cached = Some(false);
            }
        }
        stage.log.push_str(&line);
        stage.log.push('\n');
        if stage.log.len() > STAGE_LOG_CHARS * 8 {
            stage.log = tail(&stage.log, STAGE_LOG_CHARS);
        }
    }
    for stage in &mut stages {
        stage.log = tail(&stage.log, STAGE_LOG_CHARS);
    }
    stages
}

// ---------------------------------------------------------------- lines as they come

/// One output line as it is kept has at most this many characters.
const LINE_CHARS: usize = 2000;
/// A line without an end (a program that never breaks one) is held up to this many bytes.
const LINE_BYTES: usize = 64 << 10;

/// Takes a running build's output in pieces and hands on whole lines, already [`clean`]: no
/// build-argument value and no secret is in a line when `on_line` gets it.
pub struct Feed {
    on_line: Box<dyn Fn(&str) + Send + Sync>,
    /// The unfinished line of stdout and of stderr.
    rest: [Mutex<Vec<u8>>; 2],
    fed: AtomicBool,
    mask: Mutex<Option<Mask>>,
}

/// Takes the values of this build's secrets out of a line.
type Mask = Box<dyn Fn(&str) -> String + Send + Sync>;

impl Feed {
    pub fn new(on_line: impl Fn(&str) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { on_line: Box::new(on_line), rest: Default::default(), fed: AtomicBool::new(false), mask: Mutex::new(None) })
    }

    fn mask(&self, mask: Option<Mask>) {
        *self.mask.lock().unwrap_or_else(|p| p.into_inner()) = mask;
    }

    /// The next bytes of stdout or stderr. Progress bars redraw with `\r`: that ends a line too.
    pub fn push(&self, stderr: bool, bytes: &[u8]) {
        self.fed.store(true, Ordering::Relaxed);
        let mut rest = self.rest[usize::from(stderr)].lock().unwrap_or_else(|p| p.into_inner());
        for byte in bytes {
            if matches!(byte, b'\n' | b'\r') {
                self.hand_on(&std::mem::take(&mut *rest));
            } else if rest.len() < LINE_BYTES {
                rest.push(*byte);
            }
        }
    }

    /// The output is over: `out` is all of it, for a runner that had nothing to say before the end.
    fn close(&self, out: Option<&super::JobResult>) {
        if let Some(out) = out.filter(|_| !self.fed.load(Ordering::Relaxed)) {
            self.push(false, &out.stdout);
            self.push(true, &out.stderr);
        }
        for rest in &self.rest {
            let last = std::mem::take(&mut *rest.lock().unwrap_or_else(|p| p.into_inner()));
            self.hand_on(&last);
        }
        self.fed.store(false, Ordering::Relaxed);
    }

    fn hand_on(&self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        if !text.trim().is_empty() {
            let masked = self.mask.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|mask| mask(&text));
            // Cleaned whole, then cut: a cut first could leave half a secret nothing recognises.
            (self.on_line)(&clean(masked.as_deref().unwrap_or(&text).trim_end()).chars().take(LINE_CHARS).collect::<String>());
        }
    }
}

thread_local! {
    static FEED: RefCell<Option<Arc<Feed>>> = const { RefCell::new(None) };
}

/// The feed of the build this thread is running. The engine's client asks on the thread its
/// `run` was called on (a job runs on its caller's) and gives it each piece it reads.
pub fn feed() -> Option<Arc<Feed>> {
    FEED.with(|slot| slot.borrow().clone())
}

/// `work` with `feed` as this thread's; the one before comes back after, a panic included.
fn feeding<T>(feed: Option<Arc<Feed>>, work: impl FnOnce() -> T) -> T {
    struct Back(Option<Arc<Feed>>);
    impl Drop for Back {
        fn drop(&mut self) {
            FEED.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _back = Back(FEED.with(|slot| slot.replace(feed)));
    work()
}

/// The step a line starts, as `(4, 9)` for `STEP 4/9: RUN …`.
// ponytail: Podman counts the label Ducky adds to a recorded build as a step, so its total is one more than the Dockerfile's.
pub fn step_of(line: &str) -> Option<(u32, u32)> {
    let found = STEP_COUNT.captures(line)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?))
}

// ---------------------------------------------------------------- the build

/// What a build may ask for beyond its file, folder and tag. Empty: today's arguments.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Saved secrets, by name (`secrets`).
    pub secrets: Vec<String>,
    /// The saved SSH key, by name (`ssh`).
    pub ssh: Option<String>,
    /// A bare registry repository to read cached layers from (`cache`).
    pub cache_repo: Option<String>,
    pub cache_write: bool,
    /// `linux/amd64`, `linux/arm64`; empty = the VM's own (`platforms`).
    pub platforms: Vec<String>,
    // From here on: `contexts`.
    /// `ARG` values. They stay readable in the image: a key belongs in `secrets`.
    pub build_args: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    /// A context's name -> a folder inside the sandbox, an image or `service:<name>`.
    pub contexts: BTreeMap<String, String>,
    /// Tags beside the build's own.
    pub tags: Vec<String>,
    pub annotations: BTreeMap<String, String>,
    pub pull: bool,
    pub add_host: Vec<String>,
    pub shm_size: Option<String>,
    pub ulimits: Vec<String>,
    /// Only `none`.
    pub network: Option<String>,
    pub source_date_epoch: Option<u64>,
    /// `image` (the default), or `folder:<path>`, `tar:<path>`, `none` (`output`).
    pub output: Option<String>,
}

impl Options {
    /// The build needs files of its own in the VM's memory (`secrets::stage`). Every build's
    /// client runs there ([`start`]); these could not run anywhere else: Podman's remote client
    /// writes a secret into the build folder and drops an SSH key without a word.
    pub fn client_in_vm(&self) -> bool {
        !self.secrets.is_empty() || self.ssh.is_some()
    }
}

/// One build as the caller asks for it.
pub struct Spec<'a> {
    pub tag: &'a str,
    /// Paths as the VM sees them.
    pub dockerfile: Option<&'a str>,
    pub context: &'a str,
    pub timeout: Duration,
    pub no_cache: bool,
    /// The chat's build number (names the staging tag).
    pub build: u64,
    /// The job id; `cancel` stops it by this.
    pub op: OperationKey,
    pub options: Options,
}

/// What only the caller of a build knows.
pub struct Call<'a> {
    /// Writing a shared cache is the person's own build only.
    pub asker: cache::Asker,
    /// Gets each output line while the build runs.
    pub feed: Option<Arc<Feed>>,
    /// The Dockerfile's stage to stop at.
    pub target: Option<&'a str>,
    /// The VM's own platform; empty when unknown.
    pub host: &'a str,
    /// The Dockerfile's text and the processors the build may use: several stages run side by
    /// side when both are known.
    pub dockerfile: &'a str,
    pub cpus: f64,
    /// The project's network rule for `RUN` steps, and the name server of its helper.
    pub network: BuildNetwork,
    pub dns: Option<String>,
    /// Puts the files of a build whose output is no image in their place, from its staging name.
    pub deliver: Option<Deliver<'a>>,
}

pub type Deliver<'a> = &'a dyn Fn(&str) -> Result<Option<output::Made>, String>;

impl Default for Call<'_> {
    fn default() -> Self {
        Self { asker: cache::Asker::Agent, feed: None, target: None, host: "", dockerfile: "", cpus: 0.0, network: BuildNetwork::Open, dns: None, deliver: None }
    }
}

/// The project's registry login and its rules for base images, as files of one build
/// ([`stage_for`]).
const LOGIN_FILE: &str = "auth.json";
const POLICY_FILE: &str = "policy.json";

/// The arguments that keep a build's `RUN` steps to the project's network rule. A helper
/// without its name server is no network: never open instead.
pub fn network_args(network: &BuildNetwork, dns: Option<&str>) -> Vec<String> {
    match (network, dns) {
        (BuildNetwork::Open, _) => Vec::new(),
        (BuildNetwork::Helper(path), Some(dns)) => vec![format!("--network=ns:{path}"), format!("--dns={dns}")],
        _ => vec!["--network=none".into()],
    }
}

/// The host a source of `ADD` is fetched from; `Ok(None)` for a file of the build folder,
/// `Err` when it can't be worked out.
fn source_host(source: &str) -> Result<Option<String>, ()> {
    // The builder takes quotes and escapes out of a word, inside it too: `h"ttps"://…`.
    let source = source.replace(['"', '\'', '\\', '`'], "").to_ascii_lowercase();
    let (known, open) = source.split_once('$').map_or((source.as_str(), false), |(before, _)| (before, true));
    if let Some((_, rest)) = known.split_once("://") {
        let end = rest.find(['/', '?', '#']);
        if end.is_none() && open {
            return Err(());
        }
        let authority = &rest[..end.unwrap_or(rest.len())];
        return Ok(Some(authority.rsplit('@').next().unwrap_or(authority).to_string()));
    }
    // `git@host:path`, and the one host Docker's short form knows.
    if let Some((user, rest)) = known.split_once('@').filter(|(user, _)| !user.contains('/')) {
        if let Some((host, _)) = rest.split_once([':', '/']).filter(|_| !user.is_empty()) {
            return Ok(Some(host.to_string()));
        }
    }
    if known.starts_with("github.com/") {
        return Ok(Some("github.com".into()));
    }
    // `$URL`, `h$X` and `https:/$X/a` may become an address; `src/$X` never does.
    let folder = known.find('/').is_some_and(|slash| !known[..slash].contains([':', '@']));
    if open && !folder { Err(()) } else { Ok(None) }
}

/// The statement that starts at `lines[at]` when `escape` continues a line, joined as the
/// builder does it: nothing put between the parts, comments and empty lines left out.
fn statement(lines: &[&str], at: usize, escape: char) -> String {
    let mut out = String::new();
    for (index, line) in lines[at..].iter().enumerate() {
        if index > 0 && (line.trim().is_empty() || line.trim_start().starts_with('#')) {
            continue;
        }
        match line.trim_end().strip_suffix(escape) {
            Some(part) => out.push_str(part),
            None => {
                out.push_str(line);
                break;
            }
        }
    }
    out.trim().to_string()
}

/// The hosts the Dockerfile's `ADD` lines fetch from, with their lines. The builder fetches
/// them itself, outside the network of the `RUN` steps, so they are checked by name first.
///
/// The file's author may want to get around the rule, so this reads more than the builder
/// does, never less: a statement may start at every line (a heredoc hides none) and go on
/// with either escape character. A host that hangs on a variable is refused, also one with an
/// `ARG` default: an `ENV` of the base image wins over that.
pub fn add_hosts(dockerfile: &str) -> Result<Vec<(usize, String)>, String> {
    let lines: Vec<&str> = dockerfile.lines().collect();
    let mut out: Vec<(usize, String)> = Vec::new();
    for at in 0..lines.len() {
        for escape in ['\\', '`'] {
            let text = statement(&lines, at, escape);
            let mut rest = text.as_str();
            let mut next = || {
                let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                rest = after.trim_start();
                word.to_uppercase()
            };
            // `ONBUILD ADD` runs in a later build that doesn't show it.
            let mut word = next();
            while word == "ONBUILD" {
                word = next();
            }
            if word != "ADD" {
                continue;
            }
            while let Some((_, after)) = rest.split_once(char::is_whitespace).filter(|_| rest.starts_with("--")) {
                rest = after.trim_start();
            }
            let mut words: Vec<String> = serde_json::from_str(rest).unwrap_or_else(|_| rest.split_whitespace().map(String::from).collect());
            words.pop();
            for source in words.iter().filter(|word| !word.starts_with("<<")) {
                match source_host(source) {
                    Ok(Some(host)) if !out.contains(&(at + 1, host.clone())) => out.push((at + 1, host)),
                    Ok(_) => {}
                    Err(()) => {
                        return Err(format!("Line {}: the address in ADD {source} can't be worked out before the build, and this project has a network rule. Write its name out.", at + 1));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Everything `options` and `call` add to `podman build`. The secrets' and the key's paths
/// still hold `secrets::FOLDER`. More tags and an output that is no image are no arguments:
/// [`build`] does them after the build.
pub fn option_args(options: &Options, chat: &str, call: &Call) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(target) = call.target {
        out.extend(["--target".to_string(), target.to_string()]);
    }
    out.extend(ssh::args(options)?);
    out.extend(secrets::args(options)?);
    // The client runs inside the VM, so its login file is put there too ([`stage_for`]).
    out.extend(cache::for_build(options, chat, call.asker, Path::new(&format!("{}/{LOGIN_FILE}", secrets::FOLDER)))?);
    out.extend(platforms::args(options)?);
    // `pull` is no argument: the registry port fetches the newer base first (`builds::fetch_more`).
    let more = contexts::args(options)?;
    // `network: none` is closed already, whatever the project's rule.
    if !more.iter().any(|arg| arg.starts_with("--network")) {
        out.extend(network_args(&call.network, call.dns.as_deref()));
    }
    out.extend(more);
    out.extend(output::args(options)?);
    Ok(out)
}

/// What a build did. `error` is None only when the chat's tag points at the verified new image.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    /// The last `OUTPUT_CHARS` characters of stdout then stderr, redacted.
    pub output: String,
    pub stages: Vec<Stage>,
    pub seconds: f64,
    pub image_id: Option<String>,
    /// The tag now holding the image this build replaced.
    pub rollback: Option<String>,
    pub error: Option<String>,
    pub cancelled: bool,
    /// What the options did, for the build's record (the cache's hits, a changed secret).
    pub notes: Vec<String>,
    /// The folder or file a build without an image left; `image_id` is None then.
    pub made: Option<output::Made>,
}

impl Run {
    /// The stage a failed build stopped in.
    pub fn failed_stage(&self) -> Option<&str> {
        if self.error.is_some() && !self.cancelled {
            self.stages.last().map(|stage| stage.name.as_str())
        } else {
            None
        }
    }
}

fn quick(engine: &dyn Engine, owner: &OwnerKey, args: &[&str]) -> Result<String, String> {
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: QUICK };
    let op = OperationKey(format!("image-{}-{}", args[0], crate::api::uuid4()));
    let out = engine.run(&op, owner, &job).map_err(|error| error.to_string())?;
    if out.exit_code != 0 {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn image_id(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> Option<String> {
    quick(engine, owner, &["image", "inspect", "--format", "{{.Id}}", name]).ok().filter(|id| !id.is_empty())
}

/// The builder's version and the platform it builds (`podman version`); empty when unknown.
pub fn builder(engine: &dyn Engine, owner: &OwnerKey) -> (String, String) {
    let text = quick(engine, owner, &["version", "--format", "{{.Client.Version}} {{.Client.OsArch}}"]).unwrap_or_default();
    let mut words = text.split_whitespace();
    (words.next().unwrap_or("").to_string(), words.next().map(vm_platform).unwrap_or_default())
}

/// The VM's platform from the client's: Windows' client says `windows/amd64`, and the VM it
/// talks to is Linux on the same processor.
fn vm_platform(client: &str) -> String {
    client.split_once('/').map_or_else(String::new, |(_, processor)| format!("linux/{processor}"))
}

/// Moves the chat's tag to the verified staging image; the image it replaces keeps `-rollback`.
fn promote(engine: &dyn Engine, owner: &OwnerKey, staging: &str, image: &str) -> Result<(String, Option<String>), String> {
    const KEPT: &str = "the previous image keeps its tag";
    let new = image_id(engine, owner, staging).ok_or_else(|| format!("The new image could not be verified; {KEPT}."))?;
    let mut rollback = None;
    if let Some(previous) = image_id(engine, owner, image).filter(|previous| *previous != new) {
        let name = rollback_name(image);
        quick(engine, owner, &["tag", &previous, &name]).map_err(|error| format!("Couldn't keep the previous image ({error}); {KEPT}."))?;
        rollback = Some(name);
    }
    quick(engine, owner, &["tag", staging, image]).map_err(|error| format!("Couldn't tag the new image ({error}); {KEPT}."))?;
    if image_id(engine, owner, image).as_deref() != Some(new.as_str()) {
        return Err(format!("{image} doesn't point at the new image after tagging."));
    }
    // Name the tag: `podman untag <image>` alone drops every name of the image, the new tag too.
    let _ = quick(engine, owner, &["untag", staging, staging]);
    Ok((new, rollback))
}

// ---------------------------------------------------------------- the record

/// Where builds are recorded: the resources index and the engine its records name.
pub struct Recording {
    pub index: PathBuf,
    /// As `storage::production_disk` and `project_services::inspect_engine`: the machine.
    pub engine_id: String,
}

impl Recording {
    /// This Ducky's index, for what is built in `machine`. Runs nothing.
    pub fn of(machine: &super::Machine) -> Self {
        Self { index: resources::index_path(), engine_id: super::engine::PodmanDriver::for_machine(machine).machine }
    }
}

/// Before the build: an intent in the index for this chat and project. The owner is
/// resolved here from the backend's own `OwnerKey`, as the panel does (generation 0).
fn reserve(recording: &Recording, owner: &OwnerKey, tag: &str) -> Result<Record, String> {
    let project = if owner.sandbox.is_empty() { &owner.chat } else { &owner.sandbox };
    let record = resources::update(&recording.index, |ix| {
        let caller = ix.owner(&recording.engine_id, &owner.chat, project, 0)?;
        ix.reserve(&caller, Kind::Image, tag, &[], &Default::default())
    })?;
    // The reserved name becomes a tag; Podman takes lowercase names only.
    // ponytail: the intent stays in the index (nothing public drops one); chat ids are lowercase UUIDs.
    if !TAG.is_match(&record.name) {
        return Err(format!("{} can't be an image tag", record.name));
    }
    Ok(record)
}

/// A build's arguments made a recorded build's: the intent is reserved now, so call this
/// right before the build runs. `display` is what the UI shows (the tag, the service).
/// Shared by [`build`] and a stack's service builds (`project_services`).
pub fn record_build(recording: &Recording, owner: &OwnerKey, display: &str, args: Vec<String>) -> Result<(Vec<String>, Record), String> {
    let record = reserve(recording, owner, display)?;
    Ok((recorded_args(args, &record), record))
}

/// Confirms the builds Podman now reports: `images` are `(reserved name, token label, id)`
/// as the engine lists them. An intent of this engine whose name and token an image
/// carries turns Ready with that image's id; anything else is left alone. For builds with
/// no step after them to confirm in (a service build is plain podman steps), and for a
/// build Ducky stopped before confirming. Returns how many were confirmed.
pub fn confirm_reported(recording: &Recording, images: &[(String, String, String)]) -> Result<usize, String> {
    let index = resources::Index::load(&recording.index)?;
    let waiting = |name: &str, token: &str| {
        index.get(name).is_some_and(|r| r.kind == Kind::Image && r.state == resources::State::Intent && r.token == token && r.owner.engine == recording.engine_id)
    };
    let mut confirmed = 0;
    for (name, token, id) in images.iter().filter(|(name, token, _)| waiting(name, token)) {
        let seen = Seen { id: id.clone(), name: name.clone(), kind: Kind::Image, token: Some(token.clone()), labels: Default::default() };
        let reported = Reported { engine_id: recording.engine_id.clone(), seen: vec![seen] };
        // One that can't be confirmed (its id is another record's) stays an intent.
        if resources::update(&recording.index, |ix| ix.confirm(name, id, &reported)).is_ok() {
            confirmed += 1;
        }
    }
    Ok(confirmed)
}

/// What Podman says about the image under the reserved name, read before the index is
/// locked (an engine call never runs under the index's lock).
struct Reported {
    engine_id: String,
    seen: Vec<Seen>,
}

impl Store for Reported {
    fn engine_id(&self) -> String {
        self.engine_id.clone()
    }
    fn state(&self) -> EngineState {
        // It just answered.
        EngineState::Ready
    }
    fn list(&self, _: usize) -> VmResult<Vec<Seen>> {
        Ok(self.seen.clone())
    }
    fn remove(&self, _: &str) -> VmResult<()> {
        Err(VmError::Unavailable { op: "remove" })
    }
}

/// After a promoted build: the record turns Ready only when Podman reports the reserved
/// name under the new image's id with the record's token as its label.
fn confirm(engine: &dyn Engine, owner: &OwnerKey, recording: &Recording, record: &Record, id: &str) -> Result<(), String> {
    let format = format!("{{{{.Id}}}} {{{{index .Labels \"{TOKEN_LABEL}\"}}}}");
    let out = quick(engine, owner, &["image", "inspect", "--format", &format, &record.name])?;
    let mut words = out.split_whitespace();
    let seen = Seen {
        id: words.next().unwrap_or_default().to_string(),
        name: record.name.clone(),
        kind: Kind::Image,
        token: words.next().map(String::from),
        labels: Default::default(),
    };
    let reported = Reported { engine_id: recording.engine_id.clone(), seen: vec![seen] };
    resources::update(&recording.index, |ix| ix.confirm(&record.name, id, &reported))
}

/// The base images a build of `dockerfile` starts from, the ones its named contexts bring too. A
/// context takes the place of a `FROM` of its name; one built from an argument is the builder's.
pub fn bases_of(dockerfile: &str, options: &Options) -> Vec<String> {
    let mut bases = base_images(dockerfile);
    bases.retain(|base| !options.contexts.contains_key(base));
    bases.extend(contexts::images(options));
    bases
}

/// Puts what a build needs into the VM's memory: its secrets and key, the project's login for a
/// shared cache (an empty one without a login, so Podman never looks for the person's own), and
/// the project's rules for `bases` (full names) as Podman's source policy. Kept until the build
/// ended; [`staged_args`] and `Staged::fill` name the files.
pub fn stage_for(engine: &dyn Engine, owner: &OwnerKey, options: &Options, bases: &[String]) -> Result<Option<secrets::Staged>, String> {
    let mut own = Vec::new();
    if let Some(repo) = &options.cache_repo {
        own.push((LOGIN_FILE.to_string(), crate::sandbox::registry::shared().login_file(owner, repo)));
    }
    if let Some(policy) = crate::sandbox::signatures::build_policy(&owner.chat, bases) {
        own.push((POLICY_FILE.to_string(), crate::sandbox::registry::Secret::new(policy.0.to_string())));
    }
    secrets::stage(engine, options, own)
}

/// The arguments for what [`stage_for`] put there beyond the options' own.
pub fn staged_args(staged: Option<&secrets::Staged>) -> Vec<String> {
    if staged.is_some_and(|staged| staged.holds(POLICY_FILE)) {
        vec!["--source-policy-file".into(), format!("{}/{POLICY_FILE}", secrets::FOLDER)]
    } else {
        Vec::new()
    }
}

/// Runs the build in the VM, then verifies and promotes it. Never panics on engine errors.
/// Recorded in this Ducky's resources index ([`Recording::of`]). What the build needs in
/// the VM is made first: the emulator, and its files ([`stage_for`]), which go again however the
/// build ends.
pub fn build(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec, call: &Call) -> Run {
    // A unit test's build never writes this install's index; `build_with` takes a test's own.
    let recording = (!cfg!(test)).then(|| Recording::of(&engine.which()));
    let refused = |error: String| Run { error: Some(error), ..Run::default() };
    if !call.host.is_empty() && spec.options.platforms.iter().any(|platform| platform != call.host) {
        let ready = engine.wake().map_err(|error| error.to_string()).and_then(|()| crate::sandbox::emulation::ensure(&engine.which(), &spec.options.platforms, call.host));
        if let Err(why) = ready {
            return refused(why);
        }
    }
    let hist = crate::sandbox::builds::history(&owner.chat);
    let bases = bases_of(call.dockerfile, &spec.options);
    // As the pull before this named them; a refused one was refused there.
    let bases: Vec<String> = bases.iter().filter(|base| !base.contains('$')).filter_map(|base| crate::sandbox::containers::run_name(owner, base, &hist).ok()).collect();
    match stage_for(engine, owner, &spec.options, &bases) {
        Ok(staged) => run_build(engine, owner, spec, recording.as_ref(), call, staged.map(Arc::new)),
        Err(why) => refused(why),
    }
}

/// [`build`] with the index passed in and nothing staged in the VM. `None`, or an index that
/// can't take the record, builds the image unrecorded: it works as before and cleanup never
/// offers it (the output's last line says why).
#[cfg(test)]
pub fn build_with(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec, recording: Option<&Recording>) -> Run {
    run_build(engine, owner, spec, recording, &Call::default(), None)
}

/// The operation of a build's second run, without the cache it couldn't write.
fn again(op: &OperationKey) -> OperationKey {
    OperationKey(format!("{}-again", op.0))
}

fn run_build(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec, recording: Option<&Recording>, call: &Call, staged: Option<Arc<secrets::Staged>>) -> Run {
    if let (Some(feed), Some(staged)) = (&call.feed, &staged) {
        let staged = Arc::clone(staged);
        feed.mask(Some(Box::new(move |text| staged.scrub(text))));
    }
    let run = run_masked(engine, owner, spec, recording, call, staged.as_deref());
    if let Some(feed) = &call.feed {
        // It holds the staged files too: they go with the last hand on them.
        feed.mask(None);
    }
    run
}

fn run_masked(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec, recording: Option<&Recording>, call: &Call, staged: Option<&secrets::Staged>) -> Run {
    let started = Instant::now();
    let mut run = Run::default();
    if !tag_ok(spec.tag) {
        run.error = Some(format!("'{}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'.", spec.tag));
        return run;
    }
    let (image, staging) = (image_name(owner, spec.tag), staging_name(owner, spec.build));
    let more = match option_args(&spec.options, &owner.chat, call) {
        Ok(more) => [more, staged_args(staged)].concat(),
        Err(why) => {
            run.error = Some(why);
            return run;
        }
    };
    let mut args = marked_args(build_args(&staging, spec.dockerfile, spec.context, spec.no_cache), &marker(owner, spec.build));
    let side_by_side = contexts::jobs(call.dockerfile, call.cpus);
    let context = args.len() - 1;
    args.splice(context..context, more.into_iter().chain(side_by_side.iter().cloned()));
    let keeps_image = output::parse(&spec.options).is_ok_and(|output| output == output::Output::Image);
    if !keeps_image && call.deliver.is_none() {
        run.error = Some("This build has no place for its files; nothing was built.".into());
        return run;
    }
    let (mut record, mut unrecorded) = (None, None);
    // The record's name is a second tag, and that would keep an image nobody asked for.
    if let Some(recording) = recording.filter(|_| keeps_image) {
        match record_build(recording, owner, spec.tag, args.clone()) {
            Ok((recorded, reserved)) => {
                args = recorded;
                record = Some((recording, reserved));
            }
            Err(why) => unrecorded = Some(why),
        }
    }
    let listed = platforms::is_list(&spec.options);
    let (args, names) = platforms::list_args(args, &spec.options);
    if listed {
        // Podman adds to a list that is there.
        platforms::forget(engine, owner, &staging);
    }
    let args = staged.map_or_else(|| args.clone(), |staged| staged.fill(args.clone()));
    let client = |op: &OperationKey, args: Vec<String>, timeout: Duration| {
        if !may_run(&spec.op, op) {
            return Err(VmError::Cancelled(CancelReason::ByCaller));
        }
        let job = JobSpec { program: "podman".into(), args: start(&engine.which(), args), cwd: None, env: Vec::new(), timeout };
        let done = feeding(call.feed.clone(), || engine.run(op, owner, &job));
        if let Some(feed) = &call.feed {
            feed.close(done.as_ref().ok());
        }
        done
    };
    // Everything the builder said, without a secret's value whatever a step printed.
    let said = |out: &super::JobResult| {
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        staged.map_or_else(|| text.clone(), |staged| staged.scrub(&text))
    };
    let mut done = client(&spec.op, args.clone(), spec.timeout);
    // A registry that doesn't take the cache fails the whole build in Podman: build on without it.
    let mut before = String::new();
    if let Some(text) = done.as_ref().ok().filter(|out| out.exit_code != 0 && spec.options.cache_write).map(said).filter(|text| cache::push_failed(text)) {
        before = text + "\n";
        let left = spec.timeout.saturating_sub(started.elapsed()).max(Duration::from_secs(1));
        done = client(&again(&spec.op), cache::without_write(&args), left);
    }
    // A cancel that came as the run ended was answered with ok: the tag doesn't move.
    if cancelled_at_the_end(&spec.op) && done.is_ok() {
        done = Err(VmError::Cancelled(CancelReason::ByCaller));
    }
    match done {
        Err(VmError::Cancelled(_)) => {
            stop_in_vm(engine, owner, spec, &staging);
            run.cancelled = true;
            run.error = Some("The build was cancelled.".into());
        }
        Err(error) => {
            if matches!(error, VmError::TimedOut { .. }) {
                stop_in_vm(engine, owner, spec, &staging);
            }
            run.error = Some(error.to_string());
        }
        Ok(out) => {
            let text = said(&out);
            run.stages = if side_by_side.is_empty() { parse_stages(&text) } else { parse_stages(&contexts::sort_stage_lines(&text)) };
            run.output = tail(&clean_all(&text), OUTPUT_CHARS);
            run.notes = secrets::notes(&spec.options);
            run.notes.extend(cache::notes(&spec.options, &format!("{before}{text}")));
            if out.exit_code != 0 {
                run.error = Some(format!("The image build failed (exit {}).", out.exit_code));
            } else if let Some(deliver) = call.deliver.filter(|_| !keeps_image) {
                match deliver(&staging) {
                    Ok(made) => run.made = made,
                    Err(why) => run.error = Some(format!("The build ran, but its files could not be put in place: {why}")),
                }
            } else {
                let promoted = if listed { platforms::promote(engine, owner, &staging, &image, &names, &spec.options) } else { promote(engine, owner, &staging, &image) };
                match promoted {
                    Ok((id, rollback)) => {
                        if let Some((recording, reserved)) = &record {
                            unrecorded = confirm(engine, owner, recording, reserved, &id).err();
                        }
                        (run.image_id, run.rollback) = (Some(id), rollback);
                        // The image is good without them: a tag that failed is a note.
                        if let Err(why) = contexts::tag_all(engine, owner, &spec.options, spec.tag) {
                            run.notes.push(why);
                        }
                    }
                    Err(error) => run.error = Some(error),
                }
            }
        }
    }
    if listed && run.error.is_some() {
        platforms::forget(engine, owner, &staging);
    }
    if let Some(why) = unrecorded.filter(|_| run.error.is_none()) {
        run.output = tail(&format!("{}\nNot recorded for storage cleanup: {}", run.output, clean(&why)), OUTPUT_CHARS);
    }
    run.seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    run
}

// ---------------------------------------------------------------- the cancel

/// A build from its record until it has ended, as a cancel sees it.
#[derive(Default)]
struct Begun {
    /// Its end was asked for: it starts no further run.
    cancelled: bool,
    /// The run it started last. The engine knows it a moment later.
    run: Option<OperationKey>,
}

static BEGUN: Mutex<BTreeMap<OperationKey, Begun>> = Mutex::new(BTreeMap::new());

/// How long a cancel waits for the engine to know a run that has just been started.
const KNOWN_WITHIN: Duration = Duration::from_secs(5);
/// A cancel once the last run has ended.
const ALREADY_RAN: &str = "This build has already run; there is nothing left to cancel.";

fn all_begun() -> std::sync::MutexGuard<'static, BTreeMap<OperationKey, Begun>> {
    BEGUN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Lets [`cancel`] reach a build until this is dropped, before the engine knows it too.
pub struct Cancellable(OperationKey);

impl Drop for Cancellable {
    fn drop(&mut self) {
        all_begun().remove(&self.0);
    }
}

/// The build `op` can be cancelled from now on.
pub fn cancellable(op: OperationKey) -> Cancellable {
    all_begun().insert(op.clone(), Begun::default());
    Cancellable(op)
}

/// Right before `build` starts `run`: false when it was cancelled.
fn may_run(build: &OperationKey, run: &OperationKey) -> bool {
    let mut all = all_begun();
    let Some(begun) = all.get_mut(build) else { return true };
    if !begun.cancelled {
        begun.run = Some(run.clone());
    }
    !begun.cancelled
}

/// After `build`'s last run: whether it was cancelled. If not, it can't be any more.
fn cancelled_at_the_end(build: &OperationKey) -> bool {
    let mut all = all_begun();
    let cancelled = all.get(build).is_some_and(|begun| begun.cancelled);
    if !cancelled {
        all.remove(build);
    }
    cancelled
}

/// Stops a build by its job id, in its second run too. One that has started no run yet is told
/// to start none. Blocks for [`KNOWN_WITHIN`] at most.
#[allow(clippy::disallowed_methods)] // sync: callers are on a blocking thread, no lock is held
pub fn cancel(engine: &dyn Engine, op: &OperationKey) -> Result<(), String> {
    let until = Instant::now() + KNOWN_WITHIN;
    let mut asked = false;
    loop {
        let run = match all_begun().get_mut(op) {
            Some(begun) => {
                begun.cancelled = true;
                begun.run.clone()
            }
            // It ended while the engine was asked, and saw the cancel.
            None if asked => return Ok(()),
            None => return Err(ALREADY_RAN.into()),
        };
        asked = true;
        let Some(run) = run else { return Ok(()) };
        match engine.cancel(&run, CancelReason::ByCaller) {
            Err(VmError::NotFound { .. }) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            answer => return answer.map_err(|error| error.to_string()),
        }
    }
}

/// A scripted Podman for tests: tags map to ids; `build` tags every `-t` with a new id and
/// keeps its `--label ducky.token=`.
#[cfg(test)]
pub mod fake {
    use super::super::{Capacity, Commands, EngineState, Health, Installer, JobResult, Recovery, Services, Storage, VmResult};
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    pub struct State {
        pub tags: HashMap<String, String>,
        pub builds: u64,
        pub output: String,
        pub exit: i32,
        pub cancelled: bool,
        /// Every build gives the same id (a fully cached rebuild).
        pub same_id: bool,
        pub calls: Vec<Vec<String>>,
        /// Image id -> its `ducky.token` label.
        pub tokens: HashMap<String, String>,
        /// The build's output comes in pieces, as from the real client; this runs after each.
        pub during: Option<Box<dyn Fn() + Send>>,
    }

    #[derive(Default)]
    pub struct Podman(pub Mutex<State>);

    impl Podman {
        pub fn with(output: &str, exit: i32) -> Self {
            Self(Mutex::new(State { output: output.into(), exit, ..Default::default() }))
        }
        pub fn id(&self, name: &str) -> Option<String> {
            self.0.lock().unwrap().tags.get(name).cloned()
        }
        pub fn builds(&self) -> usize {
            self.0.lock().unwrap().calls.iter().filter(|call| call[0] == "build").count()
        }
    }

    fn answer(exit_code: i32, stdout: &str) -> VmResult<JobResult> {
        Ok(JobResult { exit_code, stdout: stdout.as_bytes().to_vec(), stderr: Vec::new() })
    }

    /// The podman arguments inside `machine ssh <machine> '… 'podman' 'build' …'` (Windows).
    fn inside(args: &[String]) -> Option<Vec<String>> {
        let [_, _, _, command] = args else { return None };
        let words = command.split_once("'podman' '").filter(|(_, words)| words.starts_with("build'"))?.1;
        Some(words.trim_end_matches('\'').split("' '").map(String::from).collect())
    }

    impl Commands for Podman {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            let called = inside(&job.args).unwrap_or_else(|| job.args.clone());
            let mut s = self.0.lock().unwrap();
            s.calls.push(called.clone());
            let args: Vec<&str> = called.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["build", rest @ ..] => {
                    if s.cancelled {
                        return Err(VmError::Cancelled(CancelReason::ByCaller));
                    }
                    if let (Some(during), Some(feed)) = (&s.during, feed()) {
                        for piece in s.output.as_bytes().chunks(7) {
                            feed.push(false, piece);
                            during();
                        }
                    }
                    if s.exit == 0 {
                        s.builds += 1;
                        let id = if s.same_id { "sha-same".to_string() } else { format!("sha-{}", s.builds) };
                        for pair in rest.windows(2) {
                            if pair[0] == "-t" {
                                s.tags.insert(pair[1].to_string(), id.clone());
                            }
                            if let Some(token) = pair[1].strip_prefix("ducky.token=").filter(|_| pair[0] == "--label") {
                                s.tokens.insert(id.clone(), token.to_string());
                            }
                        }
                    }
                    answer(s.exit, &s.output.clone())
                }
                ["image", "inspect", _, format, name] => match s.tags.get(*name) {
                    Some(id) if format.contains("Labels") => answer(0, &format!("{id} {}", s.tokens.get(id).cloned().unwrap_or_default())),
                    Some(id) => answer(0, &id.clone()),
                    None => answer(1, ""),
                },
                ["tag", from, to] => {
                    let id = s.tags.get(*from).cloned().unwrap_or_else(|| from.to_string());
                    s.tags.insert(to.to_string(), id);
                    answer(0, "")
                }
                // As Podman: names given drop only those; none drops every name of the image.
                ["untag", image, names @ ..] => {
                    if names.is_empty() {
                        let id = s.tags.get(*image).cloned();
                        s.tags.retain(|_, v| Some(v.as_str()) != id.as_deref());
                    } else {
                        for name in names {
                            s.tags.remove(*name);
                        }
                    }
                    answer(0, "")
                }
                ["version", ..] => answer(0, "5.4.2 linux/amd64"),
                _ => answer(125, ""),
            }
        }
    }
    impl Health for Podman {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Podman {}
    impl Capacity for Podman {}
    impl Services for Podman {}
    impl Recovery for Podman {}
    impl Installer for Podman {}
}

#[cfg(test)]
mod tests {
    use super::fake::Podman;
    use super::*;

    fn owner() -> OwnerKey {
        OwnerKey::new("b2e65e88-ecd9-49b7-9e34-e0d9a5c51312", "b2e65e88-ecd9-49b7-9e34-e0d9a5c51312")
    }

    /// The build alone, as before recording: these tests are about tags and output.
    fn build(engine: &dyn Engine, owner: &OwnerKey, spec: &Spec) -> Run {
        build_with(engine, owner, spec, None)
    }

    #[allow(clippy::disallowed_methods)] // a test's own temp folder
    fn recording(name: &str) -> Recording {
        let dir = std::env::temp_dir().join(format!("ducky-build-record-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Recording { index: dir.join("index.json"), engine_id: "vm-1".into() }
    }

    fn images(recording: &Recording) -> Vec<Record> {
        resources::Index::load(&recording.index).unwrap().records.into_iter().filter(|r| r.kind == Kind::Image).collect()
    }

    #[test]
    fn a_recorded_build_carries_the_label_and_both_tags() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let at = recording("argv");
        let run = build_with(&podman, &owner(), &spec("web", 1), Some(&at));
        assert_eq!(run.error, None);
        assert!(!run.output.contains("Not recorded"), "{}", run.output);
        let records = images(&at);
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!((record.state, record.id.clone(), record.display.as_str()), (resources::State::Ready, run.image_id.clone(), "web"));
        assert_eq!((record.owner.engine.as_str(), record.owner.chat.as_str()), ("vm-1", owner().chat.as_str()));
        assert!(record.name.starts_with("ducky-image-b2e65e88-") && record.name.ends_with(&record.token), "{}", record.name);

        let argv = podman.0.lock().unwrap().calls.iter().find(|c| c[0] == "build").cloned().unwrap();
        let label = format!("{TOKEN_LABEL}={}", record.token);
        assert_eq!(argv, ["build", "--isolation=oci", "--add-host=ducky-build-b2e65e88-1:127.0.0.9", "--pull=never", "-t", "ducky-b2e65e88/staging-1", "--label", label.as_str(), "-t", record.name.as_str(), "/sbx/work/app"]);
        // The caller's tag works as before, next to the reserved name.
        assert_eq!(podman.id("ducky-b2e65e88/web"), run.image_id);
        assert_eq!(podman.id(&record.name), run.image_id);
        assert_eq!(podman.0.lock().unwrap().tokens.get(run.image_id.as_deref().unwrap()), Some(&record.token));
    }

    #[test]
    fn a_failed_or_cancelled_build_leaves_no_ready_record() {
        let at = recording("failed");
        let failing = Podman::with("STEP 1/1: FROM alpine\nError: no such file\n", 1);
        assert!(build_with(&failing, &owner(), &spec("web", 1), Some(&at)).error.is_some());
        let cancelled = Podman::default();
        cancelled.0.lock().unwrap().cancelled = true;
        assert!(build_with(&cancelled, &owner(), &spec("web", 2), Some(&at)).cancelled);
        assert!(build_with(&Podman::default(), &owner(), &spec("Bad Tag", 3), Some(&at)).error.is_some());
        let records = images(&at);
        assert_eq!(records.len(), 2, "a bad tag reserves nothing");
        assert!(records.iter().all(|r| r.state == resources::State::Intent && r.id.is_none()));
    }

    #[test]
    fn the_promoted_tag_survives_the_staging_cleanup() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let run = build(&podman, &owner(), &spec("app:current", 1));
        assert_eq!(run.error, None);
        let image = image_name(&owner(), "app:current");
        assert_eq!(podman.id(&image), run.image_id, "the chat's tag still names the new image");
        assert_eq!(podman.id(&staging_name(&owner(), 1)), None, "only the staging name is gone");
        let untag = podman.0.lock().unwrap().calls.iter().find(|c| c[0] == "untag").cloned().unwrap();
        assert_eq!(untag.len(), 3, "untag names the tag it drops: {untag:?}");
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // damages the test's own index file
    fn each_rebuild_is_its_own_record_and_an_unwritable_index_still_builds() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let at = recording("rebuild");
        let first = build_with(&podman, &owner(), &spec("web", 1), Some(&at));
        let second = build_with(&podman, &owner(), &spec("web", 2), Some(&at));
        let ids: Vec<Option<String>> = images(&at).into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![first.image_id.clone(), second.image_id.clone()]);
        assert_eq!(podman.id("ducky-b2e65e88/web:latest-rollback"), first.image_id, "the replaced image keeps its rollback tag");

        // A damaged index: the build goes on unrecorded and says so.
        std::fs::write(&at.index, "{nope").unwrap();
        let third = build_with(&podman, &owner(), &spec("web", 3), Some(&at));
        assert_eq!(third.error, None);
        assert!(third.output.contains("Not recorded for storage cleanup"), "{}", third.output);
        let argv = podman.0.lock().unwrap().calls.iter().rev().find(|c| c[0] == "build").cloned().unwrap();
        assert_eq!(argv, start_on(super::super::engine::Os::Linux, "", marked_args(build_args("ducky-b2e65e88/staging-3", None, "/sbx/work/app", false), "ducky-build-b2e65e88-3")));
    }

    #[test]
    fn a_reported_build_is_confirmed_once_and_only_with_its_own_token() {
        let at = recording("reported");
        let (args, record) = record_build(&at, &owner(), "api", build_args("ducky-b2e65e88/api", None, ".", false)).unwrap();
        assert_eq!(args[args.len() - 5..args.len() - 1], ["--label".to_string(), format!("{TOKEN_LABEL}={}", record.token), "-t".into(), record.name.clone()]);
        let image = |name: &str, token: &str, id: &str| vec![(name.to_string(), token.to_string(), id.to_string())];
        assert_eq!(confirm_reported(&at, &image(&record.name, "forged", "sha-9")), Ok(0), "another token");
        assert_eq!(confirm_reported(&at, &image("postgres", &record.token, "sha-9")), Ok(0), "another name");
        let other_engine = Recording { index: at.index.clone(), engine_id: "vm-2".into() };
        assert_eq!(confirm_reported(&other_engine, &image(&record.name, &record.token, "sha-9")), Ok(0), "another engine");
        assert_eq!(images(&at)[0].state, resources::State::Intent, "a build that never produced its image stays an intent");

        assert_eq!(confirm_reported(&at, &image(&record.name, &record.token, "sha-1")), Ok(1));
        let ready = &images(&at)[0];
        assert_eq!((ready.state, ready.id.as_deref(), ready.display.as_str()), (resources::State::Ready, Some("sha-1"), "api"));
        assert_eq!(confirm_reported(&at, &image(&record.name, &record.token, "sha-2")), Ok(0), "confirmed once; its id never moves");
        assert_eq!(images(&at)[0].id.as_deref(), Some("sha-1"));
    }

    #[test]
    fn a_record_is_not_confirmed_for_an_image_without_its_token() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let at = recording("forged");
        let record = reserve(&at, &owner(), "web").unwrap();
        // Something else holds the reserved name, without the label.
        podman.0.lock().unwrap().tags.insert(record.name.clone(), "sha-other".into());
        assert!(confirm(&podman, &owner(), &at, &record, "sha-other").is_err());
        assert_eq!(images(&at)[0].state, resources::State::Intent);
    }

    fn spec(tag: &str, build: u64) -> Spec<'_> {
        Spec { tag, dockerfile: None, context: "/sbx/work/app", timeout: DEFAULT_TIMEOUT, no_cache: false, build, op: OperationKey(format!("b-{build}")), options: Options::default() }
    }

    const TWO_STAGES: &str = "[1/2] STEP 1/3: FROM rust:1.85 AS build\n--> Using cache 1a2b3c4d\n--> 1a2b3c4d\n[1/2] STEP 2/3: ARG TOKEN=hunter2\n--> Using cache 2b3c4d5e\n[1/2] STEP 3/3: RUN cargo build\nCompiling app\n--> 3c4d5e6f\n[2/2] STEP 1/2: FROM alpine:3.20\n[2/2] STEP 2/2: COPY --from=build /app /app\n--> 4d5e6f70\n[2/2] COMMIT ducky-b2e65e88/staging-1\n";

    #[test]
    fn a_built_image_is_named_after_its_chat() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let run = build(&podman, &owner(), &spec("app:dev", 1));
        assert_eq!(run.error, None);
        assert_eq!(podman.id("ducky-b2e65e88/app:dev"), run.image_id);
        assert_eq!(podman.id("ducky-b2e65e88/staging-1"), None, "the staging tag is dropped once promoted");
        let first = &podman.0.lock().unwrap().calls.iter().find(|c| c[0] == "build").cloned().unwrap();
        assert_eq!(first, &start_on(super::super::engine::Os::Linux, "", marked_args(build_args("ducky-b2e65e88/staging-1", None, "/sbx/work/app", false), "ducky-build-b2e65e88-1")));
        let with_file = build_args("i", Some("/sbx/work/app/Dockerfile.dev"), "/sbx/work/app", true);
        assert_eq!(with_file, ["build", "--pull=never", "--no-cache", "-t", "i", "-f", "/sbx/work/app/Dockerfile.dev", "/sbx/work/app"]);
    }

    #[test]
    fn a_bad_tag_is_refused() {
        for bad in ["", "App", "-app", "a/b", "app:", "app:dev:x", "a b", "--pull=always", &"a".repeat(64), &format!("a:{}", "v".repeat(63))] {
            assert!(!tag_ok(bad), "{bad:?}");
        }
        for good in ["app", "app:dev", "my-app.v2_x:1.0-RC", &"a".repeat(63)] {
            assert!(tag_ok(good), "{good:?}");
        }
        let podman = Podman::default();
        assert!(build(&podman, &owner(), &spec("App", 1)).error.is_some());
        assert_eq!(podman.builds(), 0);
    }

    #[test]
    fn a_chats_own_tag_wins_over_a_public_image_of_that_name() {
        let owned = |name: &str| name == "ducky-b2e65e88/alpine";
        assert_eq!(run_image(&owner(), "alpine", owned), "ducky-b2e65e88/alpine");
        assert_eq!(run_image(&owner(), "nginx", owned), "nginx", "no own image: the public one");
        let other = OwnerKey::new("ffffffff-0000", "ffffffff-0000");
        assert_eq!(run_image(&other, "alpine", owned), "alpine", "another chat's image is never its own");
    }

    #[test]
    fn base_images_skip_scratch_and_earlier_stages() {
        let file = "FROM --platform=linux/amd64 rust:1.85 AS build\nRUN cargo build\nfrom build AS test\nFROM scratch\nFROM alpine:3.20\nFROM rust:1.85\n";
        assert_eq!(base_images(file), ["rust:1.85", "alpine:3.20"]);
        assert_eq!(base_images("FROM build AS build\n"), ["build"], "a stage can't name itself");
    }

    #[test]
    fn stages_carry_their_cache_status_and_never_a_build_arg_value() {
        let stages = parse_stages(TWO_STAGES);
        assert_eq!(stages.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["build", "alpine:3.20"]);
        assert_eq!(stages[0].cache(), (2, 1, 0));
        assert_eq!(stages[1].cache(), (0, 1, 1), "FROM with no layer line is unknown");
        assert!(stages[0].steps[1].text.starts_with("ARG TOKEN="));
        assert!(!format!("{stages:?}").contains("hunter2"));
        assert!(stages[0].log.contains("Compiling app"));
        let arg = clean("--build-arg NPM_TOKEN=abc123 x");
        assert!(arg.starts_with("--build-arg NPM_TOKEN=") && !arg.contains("abc123"), "{arg}");
    }

    #[test]
    fn the_token_label_ducky_adds_is_never_a_built_step() {
        let out = "STEP 1/3: FROM alpine\nSTEP 2/3: COPY input.txt /app/input.txt\n--> Using cache 5f78a7bf\n--> 5f78a7bf\nSTEP 3/3: LABEL \"ducky.token\"=\"[redacted]\"\nCOMMIT ducky-b2e65e88/staging-2\n--> 46c2b9d4\n";
        let stages = parse_stages(out);
        assert_eq!(stages[0].steps.len(), 2, "{:?}", stages[0].steps);
        assert_eq!(stages[0].cache(), (1, 0, 1), "the same inputs read as cached: nothing built");
    }

    #[test]
    fn output_without_stage_lines_has_no_stages() {
        assert!(parse_stages("Building...\nDone\n").is_empty());
    }

    #[test]
    fn a_huge_stage_log_is_bounded() {
        let text = format!("STEP 1/1: RUN yes\n{}", "y\n".repeat(50_000));
        let stages = parse_stages(&text);
        assert_eq!(stages[0].log.chars().count(), STAGE_LOG_CHARS);
        let podman = Podman::with(&text, 0);
        assert_eq!(build(&podman, &owner(), &spec("app", 1)).output.chars().count(), OUTPUT_CHARS);
    }

    #[test]
    fn a_failed_later_stage_keeps_the_previous_image() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let first = build(&podman, &owner(), &spec("app", 1));
        let failing = TWO_STAGES.replace("[2/2] COMMIT ducky-b2e65e88/staging-1\n", "Error: building at STEP \"COPY --from=build /app /app\": no such file\n");
        podman.0.lock().unwrap().output = failing;
        podman.0.lock().unwrap().exit = 1;
        let second = build(&podman, &owner(), &spec("app", 2));
        assert_eq!(second.error.as_deref(), Some("The image build failed (exit 1)."));
        assert_eq!(second.failed_stage(), Some("alpine:3.20"));
        assert_eq!(podman.id("ducky-b2e65e88/app"), first.image_id, "the chat's tag still points at the last good image");
        assert!(second.output.ends_with("no such file"));
    }

    #[test]
    fn a_rebuild_keeps_the_image_it_replaced_as_rollback() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let first = build(&podman, &owner(), &spec("app:dev", 1));
        let second = build(&podman, &owner(), &spec("app:dev", 2));
        assert_eq!(second.rollback.as_deref(), Some("ducky-b2e65e88/app:dev-rollback"));
        assert_eq!(podman.id("ducky-b2e65e88/app:dev-rollback"), first.image_id);
        assert_eq!(podman.id("ducky-b2e65e88/app:dev"), second.image_id);
        assert_eq!(rollback_name("ducky-x/app"), "ducky-x/app:latest-rollback");
        // An identical rebuild replaces nothing.
        podman.0.lock().unwrap().same_id = true;
        build(&podman, &owner(), &spec("same", 3));
        assert_eq!(build(&podman, &owner(), &spec("same", 4)).rollback, None);
    }

    #[test]
    fn a_cancelled_build_is_marked_and_moves_nothing() {
        let podman = Podman::default();
        podman.0.lock().unwrap().cancelled = true;
        let run = build(&podman, &owner(), &spec("app", 1));
        assert!(run.cancelled);
        assert_eq!(run.failed_stage(), None);
        assert_eq!(podman.id("ducky-b2e65e88/app"), None);

        // The VM's own build is stopped too (S9.24): its marked steps killed, a staging tag dropped.
        let calls = podman.0.lock().unwrap().calls.clone();
        let stop = calls.iter().find(|c| c[0] != "build" && c[0] != "untag").expect("a stop job");
        let expected = stop_args(super::super::engine::Os::current(), "m", "ducky-build-b2e65e88-1");
        assert_eq!((stop.first(), stop.last()), (expected.first(), expected.last()), "this build's marker, this OS's route");
        assert!(calls.contains(&vec!["untag".to_string(), "ducky-b2e65e88/staging-1".into(), "ducky-b2e65e88/staging-1".into()]));
    }

    #[test]
    fn a_build_cancelled_before_its_run_never_starts() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let good = build(&podman, &owner(), &spec("app", 1));
        let op = OperationKey("cancel-before-the-run".into());
        let begun = cancellable(op.clone());
        assert_eq!(cancel(&podman, &op), Ok(()), "the engine doesn't know it yet");
        assert_eq!(cancel(&podman, &op), Ok(()), "asked twice");
        let run = build(&podman, &owner(), &Spec { op: op.clone(), ..spec("app", 2) });
        assert!(run.cancelled, "{:?}", run.error);
        assert_eq!(podman.builds(), 1, "only the first build ran");
        assert_eq!(podman.id("ducky-b2e65e88/app"), good.image_id, "the last good image keeps its tag");
        // The next build of that name inherits nothing.
        drop(begun);
        assert_eq!(cancel(&podman, &op), Err(ALREADY_RAN.into()));
        let _begun = cancellable(op.clone());
        assert!(!build(&podman, &owner(), &Spec { op, ..spec("app", 3) }).cancelled);
    }

    /// An engine that knows a build only once it was asked to cancel it: the cancel comes
    /// between the build's last look and its run.
    struct Late {
        podman: Podman,
        entered: std::sync::mpsc::Sender<()>,
        /// Asked to cancel, known, cancelled.
        state: Mutex<(bool, bool, bool)>,
        changed: std::sync::Condvar,
    }

    impl Late {
        fn wait(&self, until: impl Fn(&(bool, bool, bool)) -> bool) -> std::sync::MutexGuard<'_, (bool, bool, bool)> {
            self.changed.wait_timeout_while(self.state.lock().unwrap(), Duration::from_secs(3), |state| !until(state)).unwrap().0
        }
    }

    impl super::super::Commands for Late {
        fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<super::super::JobResult> {
            if op.0 != "cancel-as-it-starts" {
                return self.podman.run(op, owner, job);
            }
            self.entered.send(()).unwrap();
            self.wait(|state| state.0).1 = true;
            if self.wait(|state| state.2).2 {
                return Err(VmError::Cancelled(CancelReason::ByCaller));
            }
            self.podman.run(op, owner, job)
        }
        fn cancel(&self, op: &OperationKey, _: CancelReason) -> VmResult<()> {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            state.2 = state.1;
            self.changed.notify_all();
            if state.1 { Ok(()) } else { Err(VmError::NotFound { name: op.0.clone() }) }
        }
    }
    impl super::super::Health for Late {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl super::super::Storage for Late {}
    impl super::super::Capacity for Late {}
    impl super::super::Services for Late {}
    impl super::super::Recovery for Late {}
    impl super::super::Installer for Late {}

    #[test]
    fn a_cancel_as_the_run_starts_stops_it() {
        let (entered, started) = std::sync::mpsc::channel();
        let late = Late { podman: Podman::with("STEP 1/1: FROM alpine\n", 0), entered, state: Mutex::default(), changed: Default::default() };
        let op = OperationKey("cancel-as-it-starts".into());
        let _begun = cancellable(op.clone());
        let run = std::thread::scope(|s| {
            let building = s.spawn(|| build(&late, &owner(), &Spec { op: op.clone(), ..spec("app", 1) }));
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(cancel(&late, &op), Ok(()));
            building.join().unwrap()
        });
        assert!(run.cancelled, "{:?}", run.error);
        assert_eq!(late.podman.builds(), 0);
        assert_eq!(late.podman.id("ducky-b2e65e88/app"), None);
    }

    #[test]
    fn a_cancelled_first_run_starts_no_second() {
        let (entered, _started) = std::sync::mpsc::channel();
        // The engine still knows the first run and answers ok, as for any run that has ended.
        let ended = Late { podman: Podman::default(), entered, state: Mutex::new((false, true, false)), changed: Default::default() };
        let op = OperationKey("cancel-between-two-runs".into());
        let _begun = cancellable(op.clone());
        assert!(may_run(&op, &op));
        assert_eq!(cancel(&ended, &op), Ok(()));
        assert!(!may_run(&op, &again(&op)));
        assert!(cancelled_at_the_end(&op));
    }

    #[test]
    fn a_cancel_after_the_last_run_is_refused() {
        let op = OperationKey("cancel-after-the-run".into());
        let _begun = cancellable(op.clone());
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        assert!(!build(&podman, &owner(), &Spec { op: op.clone(), ..spec("app", 1) }).cancelled);
        assert_eq!(cancel(&podman, &op), Err(ALREADY_RAN.into()));
    }

    #[test]
    fn this_pcs_own_words_stand_right_after_build() {
        let words = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(with_house_words(words("build --env=A=1 ctx"), words("--http-proxy=false")), words("build --http-proxy=false --env=A=1 ctx"));
        assert_eq!(with_house_words(words("build ctx"), Vec::new()), words("build ctx"));
    }

    #[test]
    fn the_stop_job_kills_only_the_one_builds_marked_steps() {
        use super::super::engine::Os;
        let mark = marker(&owner(), 7);
        assert_eq!(mark, "ducky-build-b2e65e88-7");
        let script = r#"m=ducky-build-b2e65e88-7; for p in /proc/[0-9]*; do n=${p#/proc/}; [ "$n" = "$$" ] && continue; grep -qaF -- "--add-host=$m:" "$p/cmdline" 2>/dev/null && kill -KILL "$n" 2>/dev/null; done; for f in /proc/[0-9]*/root/etc/hosts; do grep -qswF "$m" "$f" || continue; p=${f#/proc/}; kill -KILL "${p%%/*}" 2>/dev/null; done; true"#;
        assert_eq!(stop_args(Os::Windows, "uefn-ducky-1a2b", &mark), ["machine", "ssh", "uefn-ducky-1a2b", script]);
        for os in [Os::Linux, Os::MacOs] {
            assert_eq!(stop_args(os, "", &mark), ["unshare", "sh", "-c", script]);
        }
        // `-w`: build 7's marker never matches build 71's host line; no service or other kill.
        assert!(script.contains("-qswF") && !script.contains("pkill") && !script.contains("system service"));
        // The build's own client goes first (no further step starts), then its steps; the
        // script's own command line never holds the build's `--add-host` value whole.
        let (client, steps) = (script.find("/cmdline").expect("the client is stopped"), script.find("/etc/hosts").unwrap());
        assert!(client < steps, "{script}");
        assert!(!script.contains(&format!("--add-host={mark}:")), "the stop job would kill itself");
        assert_eq!(marked_args(vec!["build".into(), "ctx".into()], &mark), ["build", "--add-host=ducky-build-b2e65e88-7:127.0.0.9", "ctx"]);
    }

    /// What a feed hands on for `pieces` of stdout.
    fn fed(pieces: &[&[u8]]) -> Vec<String> {
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&got);
        let feed = Feed::new(move |line| kept.lock().unwrap().push(line.to_string()));
        pieces.iter().for_each(|piece| feed.push(false, piece));
        feed.close(None);
        let lines = got.lock().unwrap().clone();
        lines
    }

    #[test]
    fn a_feed_hands_on_whole_clean_lines() {
        assert_eq!(fed(&[b"STEP 1/2: FR", b"OM alpine\r\nST", b"EP 2/2: RUN x\n10%\r20%\r\nlast"]), ["STEP 1/2: FROM alpine", "STEP 2/2: RUN x", "10%", "20%", "last"]);
        // A value cut in two by the pipe is masked all the same.
        let masked = fed(&[b"ARG TOKEN=hun", b"ter2\n"]);
        assert!(masked[0].starts_with("ARG TOKEN=") && !masked[0].contains("hun"), "{masked:?}");
        let endless = b"y ".repeat(LINE_BYTES);
        assert_eq!(fed(&[&endless])[0].chars().count(), LINE_CHARS);
        assert_eq!((step_of("[1/2] STEP 4/9: RUN npm ci"), step_of("npm STEP 4/9:")), (Some((4, 9)), None));
    }

    #[test]
    fn the_feed_is_the_running_builds_only() {
        assert!(feed().is_none());
        let mine = Feed::new(|_| ());
        assert!(feeding(Some(mine), || feed().is_some()));
        assert!(feed().is_none(), "the next job on this thread has none");
    }

    #[test]
    fn the_options_reach_the_argv() {
        let options = Options {
            secrets: vec!["npm".into()],
            ssh: Some("id_ed25519".into()),
            cache_repo: Some("ghcr.io/me/shop-cache".into()),
            platforms: vec!["linux/arm64".into(), "linux/amd64".into()],
            ..Default::default()
        };
        let call = Call { target: Some("dev"), ..Call::default() };
        if let Some(later) = crate::sandbox::platform_notice::on_this_pc::sentence("build_cache") {
            assert_eq!(option_args(&options, "chat", &call), Err(later));
            return;
        }
        let args = option_args(&options, "chat", &call).unwrap();
        let expected = [
            "--target", "dev", "--ssh", "default=@DUCKY_BUILD_FILES@/ssh-key", "--secret", "id=npm,src=@DUCKY_BUILD_FILES@/secret-npm",
            "--layers", "--cache-from", "ghcr.io/me/shop-cache", "--authfile", "@DUCKY_BUILD_FILES@/auth.json", "--platform", "linux/amd64,linux/arm64",
        ];
        assert_eq!(args, expected, "no file of this PC: the client runs in the VM");
        assert_eq!(option_args(&Options::default(), "chat", &Call::default()), Ok(Vec::new()));

        // They stand ahead of the build folder; two platforms make a list, not a tag.
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 1);
        build(&podman, &owner(), &Spec { options, ..spec("web", 1) });
        let argv = podman.0.lock().unwrap().calls.iter().find(|c| c[0] == "build").cloned().unwrap();
        assert_eq!(argv.last().unwrap(), "/sbx/work/app");
        let at = |word: &str| argv.iter().position(|arg| arg == word).unwrap_or_else(|| panic!("{word} in {argv:?}"));
        assert_eq!(argv[at("--manifest") + 1], "ducky-b2e65e88/staging-1");
        assert!(!argv.contains(&"-t".to_string()) && at("--secret") < argv.len() - 1);
    }

    #[test]
    fn a_pull_is_no_argument_of_the_builder() {
        let args = option_args(&Options { pull: true, ..Default::default() }, "chat", &Call::default()).unwrap();
        assert!(args.is_empty(), "the newer base is fetched before the build: {args:?}");
    }

    #[test]
    fn the_projects_rules_for_bases_go_along_as_a_file() {
        use secrets::tests::FakeGuest;
        let staged = secrets::stage_files(Arc::new(FakeGuest::default()), vec![(POLICY_FILE.into(), crate::sandbox::registry::Secret::new("{\"rules\":[]}"))]).unwrap();
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        assert!(run_build(&podman, &owner(), &spec("web", 1), None, &Call::default(), Some(Arc::new(staged))).error.is_none());
        let argv = podman.0.lock().unwrap().calls.iter().find(|c| c[0] == "build").cloned().unwrap();
        let at = argv.iter().position(|a| a == "--source-policy-file").expect("the policy is named");
        assert!(argv[at + 1].starts_with("/run/user/1000/") && argv[at + 1].ends_with("/policy.json"), "{argv:?}");
        assert!(staged_args(None).is_empty());
    }

    #[test]
    fn the_bases_of_a_build_are_what_it_really_starts_from() {
        let options = Options { contexts: BTreeMap::from([("node".into(), "container-image://ghcr.io/me/node:1".into()), ("assets".into(), "folder:///sbx/assets".into())]), ..Default::default() };
        assert_eq!(bases_of("FROM node\nFROM alpine:3 AS b\nFROM b\n", &options), ["alpine:3", "ghcr.io/me/node:1"]);
    }

    #[test]
    fn a_builds_step_has_a_stop_of_its_own() {
        let step = |args: Vec<String>| JobSpec { program: "podman".into(), args: start(&super::super::Machine::Shared, args), cwd: None, env: Vec::new(), timeout: QUICK };
        let marked = step(marked_args(build_args("i", None, "/ducky/data/c/work", false), "ducky-build-b2e65e88-7"));
        let stop_job = |step: &JobSpec| super::stop_job(&super::super::Machine::Shared, step);
        assert!(stop_job(&marked).unwrap().args.last().unwrap().starts_with("m=ducky-build-b2e65e88-7;"));
        assert!(stop_job(&step(build_args("i", None, "/ducky/data/c/work", false))).is_none());
    }

    #[test]
    fn an_open_project_changes_no_argument() {
        assert!(network_args(&BuildNetwork::Open, None).is_empty() && network_args(&BuildNetwork::Open, Some("10.89.1.1")).is_empty());
        assert_eq!(option_args(&Options::default(), "chat", &Call { network: BuildNetwork::Open, ..Call::default() }), Ok(Vec::new()));
    }

    #[test]
    fn a_closed_project_builds_without_a_network() {
        let closed = Call { network: BuildNetwork::None, ..Call::default() };
        assert_eq!(option_args(&Options::default(), "chat", &closed).unwrap(), ["--network=none"]);
        // The build's own `none` isn't said twice.
        let own = Options { network: Some("none".into()), ..Default::default() };
        assert_eq!(option_args(&own, "chat", &closed).unwrap(), ["--network=none"]);
        let listed = Call { network: BuildNetwork::Helper("/run/user/1000/netns/netns-1".into()), dns: Some("10.89.1.1".into()), ..Call::default() };
        assert_eq!(option_args(&Options::default(), "chat", &listed).unwrap(), ["--network=ns:/run/user/1000/netns/netns-1", "--dns=10.89.1.1"]);
        assert_eq!(option_args(&own, "chat", &listed).unwrap(), ["--network=none"]);
    }

    #[test]
    fn no_helper_means_no_network() {
        assert_eq!(network_args(&BuildNetwork::None, Some("10.89.1.1")), ["--network=none"]);
        assert_eq!(network_args(&BuildNetwork::Helper("/x".into()), None), ["--network=none"], "no name server: closed, never open");
    }

    #[test]
    fn an_add_from_a_blocked_name_is_refused() {
        let file = "FROM alpine\nADD --chown=1:1 https://me:pw@Example.com:8443/x.sh /x\nRUN true\nADD [\"https://cdn.example.org/a b\", \"src/\", \"/y/\"]\nADD git@github.com:me/app.git /app\nCOPY https://not.fetched/x /z\nADD https://dl.example.net/app-$VERSION.tgz src/$NAME /t\n";
        let hosts = add_hosts(file).unwrap();
        assert_eq!(hosts, [(2, "example.com:8443".to_string()), (4, "cdn.example.org".into()), (5, "github.com".into()), (7, "dl.example.net".into())]);
        assert_eq!(add_hosts("FROM alpine\nADD app.tar.gz a@b /srv/\n"), Ok(Vec::new()), "files of the build folder");
    }

    #[test]
    fn no_way_of_writing_hides_an_add() {
        for hidden in [
            "ADD https://evil.example/x [\"a\", \"/b\"]",
            "AD\\\nD https://evil.example/x /x",
            "ADD https://ev\\\n# a note\n\nil.example/x /x",
            "RUN echo \"<<EOF\"\nADD https://evil.example/x /x\nRUN true \\\nEOF",
            "RUN echo \\\nADD https://evil.example/x /x",
            "ADD https://ev`\nil.example/x /x",
            "add h\"ttps\"://evil.example/x /x",
            "ADD https\\://evil.example/x /x",
            "ONBUILD ADD --chmod=755 https://evil.example/x /x",
        ] {
            let hosts = add_hosts(&format!("FROM alpine\n{hidden}\n")).unwrap();
            assert!(hosts.iter().any(|(_, host)| host == "evil.example"), "{hidden}: {hosts:?}");
        }
    }

    #[test]
    fn an_unknown_name_is_refused() {
        for add in ["$URL", "https://$SITE/x", "https://example.com$X", "https://${SITE:-example.com}/x", "${SCHEME}://example.com/x", "git@$SITE:me/x", "https:/$X/example.com/x"] {
            let why = add_hosts(&format!("FROM alpine\nADD {add} /x\n")).unwrap_err();
            assert!(why.starts_with("Line 2:"), "{add}: {why}");
        }
        // An ARG's default is not certain: an ENV of the base image wins over it.
        assert!(add_hosts("FROM alpine\nARG SITE=example.com\nADD https://$SITE/x /x\n").is_err());
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // looks for the test's own index file
    fn an_output_keeps_no_image_and_more_tags_share_one() {
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let files = Options { output: Some("folder:work/dist".into()), ..Default::default() };
        let from = Mutex::new(Vec::new());
        let deliver = |staging: &str| {
            from.lock().unwrap().push(staging.to_string());
            Ok::<_, String>(Some(output::Made { files: 1, ..Default::default() }))
        };
        let at = recording("output");
        let call = Call { deliver: Some(&deliver), ..Call::default() };
        let run = run_build(&podman, &owner(), &Spec { options: files.clone(), ..spec("web", 1) }, Some(&at), &call, None);
        assert_eq!((run.error, run.image_id, run.made.map(|made| made.files)), (None, None, Some(1)));
        assert_eq!(*from.lock().unwrap(), ["ducky-b2e65e88/staging-1"]);
        assert!(podman.id("ducky-b2e65e88/web").is_none() && !at.index.exists(), "no tag and no record");
        // Without a place for the files nothing runs.
        assert!(build(&podman, &owner(), &Spec { options: files, ..spec("web", 2) }).error.is_some());
        assert_eq!(podman.builds(), 1);

        let tagged = Options { tags: vec!["web:1".into()], ..Default::default() };
        let run = build(&podman, &owner(), &Spec { options: tagged, ..spec("web", 3) });
        assert_eq!((podman.id("ducky-b2e65e88/web:1"), run.notes), (run.image_id, Vec::<String>::new()));
    }

    #[test]
    fn an_agents_build_never_writes_the_cache() {
        let options = Options { cache_repo: Some("ghcr.io/me/shop-cache".into()), cache_write: true, ..Default::default() };
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        let run = build(&podman, &owner(), &Spec { options, ..spec("web", 1) });
        let later = crate::sandbox::platform_notice::on_this_pc::sentence("build_cache");
        assert_eq!((run.error.as_deref(), podman.builds()), (Some(later.as_deref().unwrap_or(cache::AGENT_READS)), 0));
    }

    #[test]
    fn the_feed_masks_a_secrets_value_until_the_build_is_over() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&got);
        let feed = Feed::new(move |line| kept.lock().unwrap().push(line.to_string()));
        feed.mask(Some(Box::new(|text| text.replace("CANARY-1", "***"))));
        feed.push(false, b"npm said CANA");
        feed.push(false, b"RY-1\nCANARY-1");
        feed.close(None);
        assert_eq!(*got.lock().unwrap(), ["npm said ***", "***"]);
    }

    #[test]
    fn no_options_change_no_argument() {
        assert_eq!(option_args(&Options::default(), "chat", &Call::default()), Ok(Vec::new()));
    }

    #[test]
    fn every_build_names_its_isolation() {
        use super::super::engine::Os;
        let args = build_args("i", None, "/ducky/data/c/work", false);
        for os in [Os::Linux, Os::MacOs] {
            assert_eq!(start_on(os, "", args.clone()), ["build", "--isolation=oci", "--pull=never", "-t", "i", "/ducky/data/c/work"]);
        }
        assert!(start_on(Os::Windows, "m", args)[3].contains("'podman' 'build' '--isolation=oci' "));
        // Through the whole build too, on the system this runs on.
        let podman = Podman::with("STEP 1/1: FROM alpine\n", 0);
        build(&podman, &owner(), &spec("web", 1));
        assert!(podman.0.lock().unwrap().calls.iter().filter(|c| c[0] == "build").all(|c| c[1] == "--isolation=oci"));
    }

    #[test]
    fn every_windows_build_runs_in_the_vm() {
        use super::super::engine::Os;
        let job = start_on(Os::Windows, "uefn-ducky-1a2b", marked_args(build_args("i", None, "/ducky/data/c/work", false), "ducky-build-b2e65e88-1"));
        assert_eq!(job[..3], ["machine", "ssh", "uefn-ducky-1a2b"]);
        assert_eq!(job.len(), 4, "one command for the machine's shell: {job:?}");
        // The marker is in it: a cancel finds this client.
        assert!(job[3].ends_with("'podman' 'build' '--isolation=oci' '--add-host=ducky-build-b2e65e88-1:127.0.0.9' '--pull=never' '-t' 'i' '/ducky/data/c/work'"), "{}", job[3]);

        // Its folder is the machine's own place for it; one the machine doesn't have is none.
        assert_eq!(seen_on(Os::Windows, Path::new(r"C:\Users\me\elsewhere")), None);
        assert_eq!(seen_on(Os::Linux, Path::new("/home/me/sandboxes/c/work")).as_deref(), Some("/home/me/sandboxes/c/work"));
        let mine = crate::sandbox::paths::root().join("c").join("work");
        let seen = seen_by_build(&mine).unwrap();
        assert_eq!(seen, if cfg!(windows) { "/ducky/data/c/work".to_string() } else { mine.to_string_lossy().into_owned() });
    }

    #[test]
    fn a_build_never_falls_back_to_the_remote_client() {
        // The VM can't run it: one try, and the build failed.
        let podman = Podman::with("Error: unrecognized isolation type\n", 125);
        let run = build(&podman, &owner(), &spec("web", 1));
        assert!(run.error.is_some() && run.image_id.is_none());
        assert_eq!(podman.builds(), 1);
        // `machine ssh` is the only way a Windows build starts.
        assert_ne!(start_on(super::super::engine::Os::Windows, "m", vec!["build".into()])[0], "build");
    }

    #[test]
    fn the_platform_is_the_vms_not_the_windows_clients() {
        assert_eq!((vm_platform("windows/amd64"), vm_platform("linux/arm64"), vm_platform("")), ("linux/amd64".into(), "linux/arm64".into(), String::new()));
    }

    #[test]
    fn a_secret_or_a_key_moves_the_client_into_the_vm() {
        use super::super::engine::Os;
        let args = marked_args(build_args("i", None, "/ducky/data/c/work", false), "ducky-build-b2e65e88-1");
        for options in [Options { secrets: vec!["npm".into()], ..Default::default() }, Options { ssh: Some("default".into()), ..Default::default() }] {
            assert!(options.client_in_vm());
            // Their paths are the VM's: no way of starting a build leaves it.
            let mut args = args.clone();
            args.splice(1..1, option_args(&options, "chat", &Call::default()).unwrap());
            assert_eq!(start_on(Os::Windows, "m", args)[..2], ["machine", "ssh"]);
        }
    }

    #[test]
    fn a_folder_with_a_space_survives_the_vm_shell() {
        use super::super::engine::Os;
        let job = start_on(Os::Windows, "m", build_args("i", Some("/ducky/data/c/it's $HOME/Dockerfile"), "/ducky/data/c/my app", false));
        assert!(job[3].ends_with(r"'-f' '/ducky/data/c/it'\''s $HOME/Dockerfile' '/ducky/data/c/my app'"), "{}", job[3]);
    }

    #[test]
    fn preflight_names_buildkit_only_features_and_other_platforms() {
        let file = "# syntax=example.com/my/frontend:2\nFROM --platform=linux/arm64 alpine\nFROM --platform=$BUILDPLATFORM alpine\nRUN --mount=type=cache,target=/c \\\n    --mount=type=ssh git clone x\n";
        let notes = preflight(file, "linux/amd64");
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].starts_with("Line 1:") && notes[0].contains("'example.com/my/frontend:2' is not loaded"), "{}", notes[0]);
        assert_eq!(notes[1], "Line 2: Needs platform linux/arm64; this VM builds linux/amd64.");
        assert!(notes[2].starts_with("Line 4 asks for an SSH key"), "{}", notes[2]);
        // With the key and the platform chosen, both work.
        let chosen = Options { ssh: Some("default".into()), platforms: vec!["linux/arm64".into()], ..Default::default() };
        assert_eq!(preflight_for(file, "linux/amd64", &chosen).len(), 1);
    }

    #[test]
    fn what_podman_builds_fine_has_no_note() {
        for syntax in ["docker/dockerfile:1", "docker/dockerfile", "docker.io/docker/dockerfile:1.7", "docker/dockerfile:1@sha256:ab"] {
            let file = format!("# syntax={syntax}\nFROM alpine\nRUN --mount=type=secret,id=npm --network=none npm ci\n");
            assert_eq!(preflight(&file, "linux/amd64"), Vec::<String>::new(), "{syntax}");
        }
        assert_eq!(preflight("# syntax=docker/dockerfile:1-labs\nFROM alpine\n", "").len(), 1, "the labs words are not Podman's");
        assert!(preflight("FROM alpine\n# syntax=example.com/x\n", "").is_empty(), "below an instruction it is a comment");
        // A script inside a heredoc is no instruction.
        assert!(preflight("FROM alpine\nRUN <<EOF\nRUN --device=x\nEOF\n", "").is_empty());
    }

    #[test]
    fn run_device_says_the_build_stops() {
        let file = "FROM alpine\n\n# the model\nRUN --device=nvidia.com/gpu=all train\nRUN cat <<<word\nRUN --security=insecure mount\nRUN echo --device\n";
        let notes = preflight(file, "linux/amd64");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].starts_with("The build will stop at line 4:") && notes[0].contains("A container can have the GPU, a build can't"));
        assert!(notes[1].starts_with("The build will stop at line 6:"));
    }
}
