//! The image every VM sandbox box starts from (S6.9): git, nc, curl and
//! certificates baked in once, so a box starts in seconds without the network.
//! The tag follows the recipe's hash, so a changed recipe builds a new image.
//! One recipe per Linux OS (OS1): Debian (the default, `box.Containerfile`),
//! Ubuntu, Fedora and Alpine, each pinned to its multi-arch index digest.
//! Every image holds an SSH server that nothing starts and no host key: `ssh_door` makes
//! the key and starts the server in the one box that asks for it.

use super::contracts::{Commands, JobSpec, OperationKey, OwnerKey};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Debian's recipe: what the image holds and what its tag hashes. [`ensure_box_image_for`]
/// makes the same image with `podman run` and `podman commit`.
pub const RECIPE: &str = include_str!("../box.Containerfile");

pub(super) const REPO: &str = "ducky-box";
/// What every image Ducky builds for its boxes carries (`podman images --filter label=…`).
pub const LABEL: &str = "ducky.box=1";
const WORKDIR: &str = "/sandbox/work";
/// The image's download and its packages: Fedora's took most of 15 minutes on a slow Mac.
const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const QUICK_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a caller looks at another process's build.
const LOOK: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(3) };
/// Looks at a builder that ended and left no image before it is taken for one a killed
/// process left behind (2 minutes; its owner's commit takes seconds).
const LEFT_LOOKS: u32 = 40;
/// Times a build's `wait` is asked again after its connection to the VM dropped.
const DROPS: u32 = 5;
/// Times the VM is asked again whether an image is there when it gave no answer.
const NO_ANSWERS: u32 = 2;

/// One Linux OS a sandbox box can run.
#[derive(Debug, PartialEq, Eq)]
pub struct BoxOs {
    pub id: &'static str,
    pub label: &'static str,
    /// The `FROM` image, pinned to its multi-arch index digest.
    pub from: &'static str,
    /// The `RUN` line that installs bash, CA certificates, curl, git, nc, ps and the SSH
    /// server, and removes the host keys its package may have made: a key in the image would
    /// be the same in every sandbox.
    pub install: &'static str,
    /// `"apt"`, `"dnf"` or `"apk"`.
    pub packages: &'static str,
}

/// A mirror hiccup is tried again: apt's own per-file retries, then the whole fetch up to
/// three times, 15 s apart. The third failure ends the build with apt's error.
const APT: &str = "for try in 1 2 3; do apt-get update -o Acquire::Retries=3 && apt-get install -o Acquire::Retries=3 -y --no-install-recommends bash ca-certificates curl git netcat-openbsd openssh-server procps && break; [ $try = 3 ] && exit 1; sleep 15; done && rm -rf /var/lib/apt/lists/* && rm -f /etc/ssh/ssh_host_*";

/// Digests read from Docker Hub on 2026-12-24 (OCI image index, x64 and ARM64).
pub const BOX_OSES: &[BoxOs] = &[
    BoxOs {
        id: "debian",
        label: "Debian (stable)",
        from: "docker.io/library/debian:stable-slim@sha256:09afc6087a444deec19abd798c3329eb75ced50e45e37455e4fe638ef4bc84db",
        install: APT,
        packages: "apt",
    },
    BoxOs {
        id: "ubuntu",
        label: "Ubuntu 24.04",
        from: "docker.io/library/ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09",
        install: APT,
        packages: "apt",
    },
    BoxOs {
        id: "fedora",
        label: "Fedora 45",
        from: "docker.io/library/fedora:45@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c",
        install: "dnf install -y bash ca-certificates curl git nmap-ncat openssh-server procps-ng && dnf clean all && rm -f /etc/ssh/ssh_host_*",
        packages: "dnf",
    },
    BoxOs {
        id: "alpine",
        label: "Alpine 3.25",
        from: "docker.io/library/alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e",
        install: "apk add --no-cache bash ca-certificates curl git netcat-openbsd openssh-server procps && rm -f /etc/ssh/ssh_host_*",
        packages: "apk",
    },
];

/// The OS with this id; `""` is Debian.
pub fn box_os(id: &str) -> Option<&'static BoxOs> {
    let id = if id.is_empty() { "debian" } else { id };
    BOX_OSES.iter().find(|os| os.id == id)
}

fn debian() -> &'static BoxOs {
    &BOX_OSES[0]
}

/// `os`'s Containerfile (LF endings). Debian's equals `box.Containerfile`.
pub fn recipe_for(os: &BoxOs) -> String {
    format!(
        "# The image every VM sandbox box starts from. Pinned to the multi-arch\n\
         # manifest list (OCI index) so x64 and ARM64 hosts both resolve it.\n\
         FROM {}\nRUN {}\nLABEL {LABEL}\nWORKDIR {WORKDIR}\n",
        os.from, os.install
    )
}

/// The build running in this process, and its answer once it ended.
struct Flight {
    /// The machine it is made in: another one doesn't have it.
    which: super::Machine,
    tag: String,
    answer: Mutex<Option<Result<BoxImage, String>>>,
    ended: Condvar,
}

/// One build at a time across every OS. A caller that wants the image being built waits and
/// takes that build's answer, good or bad; a caller that wants another OS's image waits its
/// turn. Nothing is kept once the build ended: the next call tries again.
// ponytail: one global build slot also spares the VM; per-OS slots if people build several at once.
static FLIGHT: Mutex<Option<Arc<Flight>>> = Mutex::new(None);
/// Fresh operation keys per call: a failed build must run again, never replay.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Ends the flight when the builder leaves, however it leaves.
struct Landing(Arc<Flight>);

impl Landing {
    fn land(&self, answer: Result<BoxImage, String>) {
        let mut kept = self.0.answer.lock().unwrap_or_else(|p| p.into_inner());
        if kept.is_none() {
            *kept = Some(answer);
            drop(kept);
            *FLIGHT.lock().unwrap_or_else(|p| p.into_inner()) = None;
            self.0.ended.notify_all();
        }
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        self.land(Err("The sandbox image could not be built: the build stopped unexpectedly".into()));
    }
}

// ponytail: FLIGHT is process-wide (a waiter takes another caller's answer, whatever engine
// that caller used); every test that reaches ensure_box_image holds this.
#[cfg(test)]
pub(crate) static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoxImage {
    /// The image is there; start boxes from this tag.
    Ready(String),
    /// Another Ducky process is still building it in this VM after a whole build's time
    /// (S6.1's "setting up" answer). Until then a second caller waits for that build.
    SettingUp,
}

/// Debian's tag: `ducky-box:<first 12 hex of the recipe's SHA-256>`.
pub fn box_image() -> String {
    box_image_for(debian())
}

/// Debian keeps `ducky-box:<hash>`; the others are `ducky-box:<id>-<hash>`.
pub fn box_image_for(os: &BoxOs) -> String {
    tag_in(os, &recipe_for(os))
}

/// The recipe with LF endings: a Windows checkout (CRLF) gives the same tag
/// as macOS/Linux and writes no `\r` into the VM.
fn recipe_lf(recipe: &str) -> String {
    recipe.replace("\r\n", "\n")
}

fn hash12(recipe: &str) -> String {
    Sha256::digest(recipe_lf(recipe).as_bytes()).iter().take(6).map(|b| format!("{b:02x}")).collect()
}

fn tag_in(os: &BoxOs, recipe: &str) -> String {
    match os.id {
        "debian" => format!("{REPO}:{}", hash12(recipe)),
        id => format!("{REPO}:{id}-{}", hash12(recipe)),
    }
}

#[cfg(test)]
fn tag_for(recipe: &str) -> String {
    tag_in(debian(), recipe)
}

/// `tag` (without `localhost/`) is a box image of `os`: the exact repo and [`tag_in`]'s shape.
fn is_os_tag(tag: &str, os: &BoxOs) -> bool {
    let Some(rest) = tag.strip_prefix(REPO).and_then(|rest| rest.strip_prefix(':')) else { return false };
    let hash = match os.id {
        "debian" => Some(rest),
        id => rest.strip_prefix(id).and_then(|r| r.strip_prefix('-')),
    };
    hash.is_some_and(|h| h.len() == 12 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Debian's box image ([`ensure_box_image_for`]).
pub fn ensure_box_image(engine: &dyn Commands) -> Result<BoxImage, String> {
    ensure_box_image_for(engine, debian())
}

/// Make sure `os`'s box image exists in the VM, building it the first time.
/// Errors are the person-facing sentence; nothing is remembered, so the next
/// call tries the build again.
///
/// The engine runs `podman` jobs only, and a Containerfile would have to sit where Podman
/// runs (this PC on Windows and Linux, the guest on macOS). So the recipe runs as one
/// container that is committed: the same steps, no file and no other program anywhere.
pub fn ensure_box_image_for(engine: &dyn Commands, os: &BoxOs) -> Result<BoxImage, String> {
    let tag = box_image_for(os);
    loop {
        // Asked again after a wait: the build waited for may have made it.
        if is_there(engine, &tag)? {
            return Ok(BoxImage::Ready(tag));
        }
        let mut slot = FLIGHT.lock().unwrap_or_else(|p| p.into_inner());
        let Some(flight) = slot.clone() else {
            let flight = Arc::new(Flight { which: engine.which(), tag: tag.clone(), answer: Mutex::new(None), ended: Condvar::new() });
            *slot = Some(Arc::clone(&flight));
            drop(slot);
            let landing = Landing(flight);
            let began = Instant::now();
            let answer = build(engine, os, &tag);
            // Another process still at the same image: that one's build, not this call's.
            if answer != Ok(BoxImage::SettingUp) {
                crate::api::usage_events::sandbox_vm("image", answer.is_ok(), began.elapsed());
            }
            landing.land(answer.clone());
            return answer;
        };
        drop(slot);
        let mut answer = flight.answer.lock().unwrap_or_else(|p| p.into_inner());
        while answer.is_none() {
            answer = flight.ended.wait(answer).unwrap_or_else(|p| p.into_inner());
        }
        if flight.tag == tag && flight.which == engine.which() {
            return answer.clone().unwrap_or(Ok(BoxImage::SettingUp));
        }
        // Another OS's build ended, or one in another machine: this one's turn.
    }
}

/// Whether the VM has image `tag`. Podman says 0 for yes and 1 for no; anything else is no
/// answer (its connection dropped, a busy PC) and is asked again: taken for "no", it started a
/// build of an image that was there.
#[allow(clippy::disallowed_methods)] // sync: blocking callers only, as the build's own jobs
fn is_there(engine: &dyn Commands, tag: &str) -> Result<bool, String> {
    let mut again = 0;
    loop {
        let why = match run(engine, "exists", "podman", &["image", "exists", tag], QUICK_TIMEOUT) {
            Ok((0, _)) => return Ok(true),
            Ok((1, _)) => return Ok(false),
            Ok((_, last)) => last,
            Err(why) => why,
        };
        if again == NO_ANSWERS {
            return Err(format!("Ducky's Linux VM did not say whether the sandbox image is there: {why}"));
        }
        again += 1;
        std::thread::sleep(LOOK);
    }
}

/// One build of `tag`. The build container's name is the lock, for every Ducky process on
/// this VM: Podman gives one name to one container, whoever asks, so only one install of an
/// image runs at a time and the others wait for it ([`other_build`]). What this call then
/// waits for, commits and removes is its own container by id (found by its own label): two
/// processes never commit or remove each other's.
fn build(engine: &dyn Commands, os: &BoxOs, tag: &str) -> Result<BoxImage, String> {
    let failed = |why: String| format!("The sandbox image could not be built: {why}");
    let name = builder_name(tag);
    let mine = format!("ducky.build={}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    // `WORKDIR` in a Containerfile makes its folder; `commit --change` only records it.
    let install = format!("{} && mkdir -p {WORKDIR}", os.install);
    let deadline = Instant::now() + BUILD_TIMEOUT;
    let (code, last) = loop {
        let (code, last) = run(engine, "install", "podman", &["run", "--name", &name, "--label", &mine, os.from, "sh", "-c", &install], BUILD_TIMEOUT).map_err(failed)?;
        if code == 0 || !last.contains("is already in use") {
            break (code, last);
        }
        match other_build(engine, &name, tag, deadline).map_err(failed)? {
            Other::Built => return Ok(BoxImage::Ready(tag.to_string())),
            Other::StillBuilding => return Ok(BoxImage::SettingUp),
            Other::Gone => {}
        }
    };
    let id = job(engine, "mine", "podman", &["ps", "-a", "-q", "--filter", &format!("label={mine}")], QUICK_TIMEOUT)
        .map(|out| String::from_utf8_lossy(&out.stdout).split_whitespace().next().unwrap_or_default().to_string())
        .unwrap_or_default();
    let label = format!("LABEL {LABEL}");
    let workdir = format!("WORKDIR {WORKDIR}");
    // `CMD`: without it the image's command would be the install line. `--pause=false`: the
    // install has ended (asked with `wait`: an attached run can return early under load), and
    // pausing a container needs cgroup rights a rootless machine may not have.
    let commit = ["commit", "--pause=false", "--change", label.as_str(), "--change", workdir.as_str(), "--change", r#"CMD ["bash"]"#, id.as_str(), tag];
    let ok = |(code, last): (i32, String)| if code == 0 { Ok(last) } else { Err(last) };
    // An attached `run` waits for its container over the VM connection: when that drops
    // (`wait for container: …/wait": EOF`) the install still runs in the VM, so it is waited
    // for like any other, never taken for a failed install.
    let built = if code != 0 && !dropped(&last) {
        Err(last)
    } else if id.is_empty() {
        Err(if code != 0 { last } else { "its build container is gone".to_string() })
    } else {
        ended(engine, &id)
            .and_then(ok)
            .and_then(|ended| if ended == "0" { Ok(()) } else { Err(format!("the install ended with {ended}")) })
            .and_then(|()| run(engine, "commit", "podman", &commit, BUILD_TIMEOUT))
            .and_then(ok)
    };
    if !id.is_empty() {
        let _ = run(engine, "cleanup", "podman", &["rm", "-f", "--ignore", &id], QUICK_TIMEOUT);
    }
    built.map_err(failed)?;

    remove_older(engine, os, tag);
    Ok(BoxImage::Ready(tag.to_string()))
}

/// `podman wait`: how container `id` ended. Asked again when its connection to the VM dropped
/// (`…/wait": EOF`): the install goes on without it, and asking twice changes nothing.
#[allow(clippy::disallowed_methods)] // sync: blocking callers only, as the build's own jobs
fn ended(engine: &dyn Commands, id: &str) -> Result<(i32, String), String> {
    let mut drops = 0;
    loop {
        let (code, last) = run(engine, "wait", "podman", &["wait", id], BUILD_TIMEOUT)?;
        if code == 0 || !dropped(&last) || drops == DROPS {
            return Ok((code, last));
        }
        drops += 1;
        std::thread::sleep(LOOK);
    }
}

/// A Podman answer that lost its connection to the VM, not one about the container.
fn dropped(last: &str) -> bool {
    last.ends_with(": EOF") || ["connection reset", "connection refused", "broken pipe"].iter().any(|w| last.contains(w))
}

/// How another process's build of the same image ended, for a caller that found the name taken.
enum Other {
    /// The image is there.
    Built,
    /// No builder and no image (it failed, or a killed process's was cleared): build it here.
    Gone,
    /// Still at it after a whole build's time.
    StillBuilding,
}

/// Wait for the build that holds `name`. A builder that is running is never touched; one
/// that ended and still left no image after [`LEFT_LOOKS`] looks was left by a killed
/// process and is removed (without `-f`).
#[allow(clippy::disallowed_methods)] // sync: blocking callers only, as the build's own jobs
fn other_build(engine: &dyn Commands, name: &str, tag: &str, deadline: Instant) -> Result<Other, String> {
    let exists = || run(engine, "exists", "podman", &["image", "exists", tag], QUICK_TIMEOUT).map(|(code, _)| code == 0);
    let only = format!("name=^{name}$");
    let mut ended = 0;
    loop {
        std::thread::sleep(LOOK);
        if exists()? {
            return Ok(Other::Built);
        }
        let state = job(engine, "other", "podman", &["ps", "-a", "--filter", &only, "--format", "{{.State}}"], QUICK_TIMEOUT)?;
        let state = String::from_utf8_lossy(&state.stdout).trim().to_ascii_lowercase();
        if state.is_empty() {
            // Its commit may have landed between the two looks.
            return Ok(if exists()? { Other::Built } else { Other::Gone });
        }
        ended = if state.starts_with("exited") || state.starts_with("stopped") { ended + 1 } else { 0 };
        if ended >= LEFT_LOOKS {
            let _ = run(engine, "clear", "podman", &["rm", "--ignore", name], QUICK_TIMEOUT);
            return Ok(Other::Gone);
        }
        if Instant::now() >= deadline {
            return Ok(Other::StillBuilding);
        }
    }
}

/// The name of the one container that builds `tag`: `box-build-<the tag's own part>`. No
/// `ducky-` start, so it never reads as a chat's box.
fn builder_name(tag: &str) -> String {
    format!("box-build-{}", tag.rsplit(':').next().unwrap_or_default())
}

/// Best effort: an old image of the same OS left behind only costs disk until next time.
/// Ducky's images are found by their label, those of a Ducky before the label by their exact
/// repo. The name is checked either way: an image a person built FROM Ducky's has its label too.
fn remove_older(engine: &dyn Commands, os: &BoxOs, keep: &str) {
    let mut old = std::collections::BTreeSet::new();
    for filter in [format!("label={LABEL}"), format!("reference={REPO}")] {
        let list = ["images", "--format", "{{.Repository}}:{{.Tag}}", "--filter", filter.as_str()];
        let Ok(out) = job(engine, "list", "podman", &list, QUICK_TIMEOUT) else { continue };
        for name in String::from_utf8_lossy(&out.stdout).lines().map(str::trim) {
            let bare = name.strip_prefix("localhost/").unwrap_or(name);
            if is_os_tag(bare, os) && bare != keep {
                old.insert(name.to_string());
            }
        }
    }
    for name in &old {
        let _ = run(engine, "rmi", "podman", &["rmi", name], QUICK_TIMEOUT);
    }
}

fn job(
    engine: &dyn Commands,
    step: &str,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<super::contracts::JobResult, String> {
    let op = OperationKey(format!("box-image:{step}:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let spec = JobSpec {
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        timeout,
    };
    engine.run(&op, &OwnerKey::new("ducky", "box-image"), &spec).map_err(|e| e.to_string())
}

/// Exit code plus the last line it printed (stderr first), for the error.
fn run(engine: &dyn Commands, step: &str, program: &str, args: &[&str], timeout: Duration) -> Result<(i32, String), String> {
    let out = job(engine, step, program, args, timeout)?;
    Ok((out.exit_code, said(&out.stderr, &out.stdout, out.exit_code)))
}

/// The last line a job printed (stderr first). apt ends on `E: Unable to fetch some
/// archives…`; the mirror and its error are on an earlier `Failed to fetch` line, added here.
fn said(stderr: &[u8], stdout: &[u8], code: i32) -> String {
    let (stderr, stdout) = (String::from_utf8_lossy(stderr), String::from_utf8_lossy(stdout));
    let last = |text: &str| text.lines().map(str::trim).rfind(|l| !l.is_empty()).map(String::from);
    let line = last(&stderr).or_else(|| last(&stdout)).unwrap_or_else(|| format!("exit code {code}"));
    match stderr.lines().chain(stdout.lines()).map(str::trim).rfind(|l| l.contains("Failed to fetch")) {
        Some(fetch) if fetch != line => format!("{line} ({fetch})"),
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::super::contracts::{JobResult, VmResult};
    use super::*;
    use std::sync::Mutex;

    /// Scripted Podman: records every job and answers from simple state.
    struct Podman {
        images: Mutex<Vec<String>>,
        fail_builds: Mutex<u32>,
        jobs: Mutex<Vec<Vec<String>>>,
        /// How long an install takes.
        slow: Mutex<Duration>,
        /// Another process's builder holds the name: its state (`running`, `exited`).
        held: Mutex<Option<&'static str>>,
        /// The label of the builder this fake made (its id is `c0ffee`).
        own: Mutex<Option<String>>,
        /// `wait` calls that lose their connection.
        drops: Mutex<u32>,
        /// The install's attached `run` loses its connection (after making its container).
        run_drops: Mutex<bool>,
        /// `image exists` calls that get no answer.
        silent: Mutex<u32>,
    }

    impl Podman {
        fn new(images: &[&str], fail_builds: u32) -> Self {
            Self {
                images: Mutex::new(images.iter().map(|s| s.to_string()).collect()),
                fail_builds: Mutex::new(fail_builds),
                jobs: Mutex::new(Vec::new()),
                slow: Mutex::new(Duration::ZERO),
                held: Mutex::new(None),
                own: Mutex::new(None),
                drops: Mutex::new(0),
                run_drops: Mutex::new(false),
                silent: Mutex::new(0),
            }
        }
        fn count(&self, first: &str) -> usize {
            self.jobs.lock().unwrap().iter().filter(|j| j.get(1).map(String::as_str) == Some(first)).count()
        }
    }

    fn ok(code: i32, stdout: &str, stderr: &str) -> VmResult<JobResult> {
        Ok(JobResult { exit_code: code, stdout: stdout.into(), stderr: stderr.into() })
    }

    impl Commands for Podman {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            // As the real engine (`Vm::job`): podman jobs only.
            if job.program != "podman" {
                return Err(super::super::contracts::VmError::BadRequest { reason: format!("the VM runs podman and service jobs, not {:?}", job.program) });
            }
            let mut line = vec![job.program.clone()];
            line.extend(job.args.iter().cloned());
            self.jobs.lock().unwrap().push(line);
            let a: Vec<&str> = job.args.iter().map(String::as_str).collect();
            if a.first() == Some(&"run") {
                let slow = *self.slow.lock().unwrap();
                std::thread::sleep(slow);
            }
            let mut images = self.images.lock().unwrap();
            match (job.program.as_str(), a.as_slice()) {
                ("podman", ["ps", "-a", "-q", "--filter", f]) => {
                    let mine = self.own.lock().unwrap().as_deref().is_some_and(|label| *f == format!("label={label}"));
                    ok(0, if mine { "c0ffee\n" } else { "" }, "")
                }
                ("podman", ["ps", "-a", "--filter", _, "--format", _]) => ok(0, self.held.lock().unwrap().unwrap_or(""), ""),
                ("podman", ["wait", id]) => {
                    let mut drops = self.drops.lock().unwrap();
                    if *drops > 0 {
                        *drops -= 1;
                        return ok(125, "", &format!("Error: wait for container: Post \"http://d/v6.2.1/libpod/containers/{id}/wait\": EOF\n"));
                    }
                    ok(0, "0\n", "")
                }
                ("podman", ["rm", "--ignore", _]) => {
                    *self.held.lock().unwrap() = None;
                    ok(0, "", "")
                }
                ("podman", ["rm", "-f", "--ignore", _]) => {
                    *self.own.lock().unwrap() = None;
                    ok(0, "", "")
                }
                ("podman", ["image", "exists", _]) if *self.silent.lock().unwrap() > 0 => {
                    *self.silent.lock().unwrap() -= 1;
                    ok(125, "", "Error: unable to connect to Podman socket: connection refused\n")
                }
                ("podman", ["image", "exists", t]) => ok(if images.iter().any(|i| i == t) { 0 } else { 1 }, "", ""),
                ("podman", ["run", "--name", name, "--label", label, _, "sh", "-c", _]) => {
                    if self.held.lock().unwrap().is_some() {
                        // Podman 5's own answer for a name another container has.
                        let taken = format!("Error: creating container storage: the container name \"{name}\" is already in use by aaa111. You have to remove that container to be able to reuse that name: that name is already in use, or use --replace to instruct Podman to do so.\n");
                        return ok(125, "", &taken);
                    }
                    *self.own.lock().unwrap() = Some(label.to_string());
                    if std::mem::take(&mut *self.run_drops.lock().unwrap()) {
                        return ok(125, "Get:1 http://deb.debian.org\n", "Error: wait for container: Post \"http://d/v6.2.1/libpod/containers/c0ffee/wait\": EOF\n");
                    }
                    let mut fails = self.fail_builds.lock().unwrap();
                    if *fails > 0 {
                        *fails -= 1;
                        return ok(100, "Get:1 http://deb.debian.org\n", "Error: temporary failure resolving 'deb.debian.org'\n");
                    }
                    ok(0, "", "")
                }
                ("podman", ["commit", .., _, t]) => {
                    images.push(t.to_string());
                    ok(0, "", "")
                }
                ("podman", ["images", ..]) => {
                    ok(0, &images.iter().map(|i| format!("localhost/{i}\n")).collect::<String>(), "")
                }
                ("podman", ["rmi", n]) => {
                    images.retain(|i| format!("localhost/{i}") != *n);
                    ok(0, "", "")
                }
                _ => ok(0, "", ""),
            }
        }
    }

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn the_box_image_is_pinned_by_digest() {
        let from = RECIPE.lines().find(|l| l.starts_with("FROM ")).unwrap();
        let (_, digest) = from.split_once("@sha256:").expect("FROM pins a digest");
        assert!(from.contains("debian:stable-slim"));
        assert_eq!(digest.trim().len(), 64);
        assert!(digest.trim().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn the_box_image_tag_follows_its_recipe() {
        let tag = box_image();
        let hex = tag.strip_prefix("ducky-box:").unwrap();
        assert_eq!(hex.len(), 12);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(tag, tag_for(RECIPE));
        assert_ne!(tag, tag_for(&format!("{RECIPE}RUN true\n")));
        assert_eq!(tag_for("FROM x\nRUN y\n"), tag_for("FROM x\r\nRUN y\r\n"));
    }

    #[test]
    fn apt_tries_a_failed_fetch_again_and_names_the_mirror() {
        // Three whole tries 15 s apart, apt's own per-file retries inside, and the third failure fails the build.
        assert!(APT.starts_with("for try in 1 2 3; do apt-get update -o Acquire::Retries=3 && apt-get install -o Acquire::Retries=3 "));
        assert!(APT.contains("&& break; [ $try = 3 ] && exit 1; sleep 15; done && rm -rf /var/lib/apt/lists/*"));
        assert!(RECIPE.contains(&format!("RUN {APT}\n")), "box.Containerfile runs the same line");
        let stderr = b"Err:1 http://deb.debian.org/debian stable/main amd64 git amd64 1:2.47 503  Service Unavailable\nE: Failed to fetch http://deb.debian.org/debian/pool/main/g/git/git_2.47_amd64.deb  503  Service Unavailable\nE: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?\n";
        assert_eq!(
            said(stderr, b"", 100),
            "E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing? (E: Failed to fetch http://deb.debian.org/debian/pool/main/g/git/git_2.47_amd64.deb  503  Service Unavailable)"
        );
        assert_eq!(said(b"Error: temporary failure resolving 'deb.debian.org'\n", b"", 1), "Error: temporary failure resolving 'deb.debian.org'");
        assert_eq!(said(b"", b"", 7), "exit code 7");
    }

    #[test]
    fn the_recipe_installs_git_nc_curl_and_certificates() {
        let install = RECIPE.lines().find(|l| l.contains("apt-get install")).unwrap();
        for pkg in ["git", "netcat-openbsd", "curl", "ca-certificates", "bash", "procps"] {
            assert!(install.split_whitespace().any(|w| w == pkg), "missing {pkg}");
        }
        assert!(install.contains("rm -rf /var/lib/apt/lists/*"));
        assert!(RECIPE.lines().any(|l| l.trim() == "WORKDIR /sandbox/work"));
    }

    #[test]
    fn an_existing_image_is_not_built_again() {
        let _s = serial();
        let podman = Podman::new(&[&box_image()], 0);
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!(podman.count("run"), 0);
        assert_eq!(podman.jobs.lock().unwrap().len(), 1);
    }

    /// A VM that failed to answer one look had its box image installed again, and the call that
    /// asked was told its box isn't running.
    #[test]
    fn a_vm_that_does_not_answer_is_asked_again_and_builds_nothing() {
        let _s = serial();
        let podman = Podman::new(&[&box_image()], 0);
        *podman.silent.lock().unwrap() = NO_ANSWERS;
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!((podman.count("image"), podman.count("run")), (1 + NO_ANSWERS as usize, 0));
        // No answer at all: its own reason, and still no build.
        let gone = Podman::new(&[&box_image()], 0);
        *gone.silent.lock().unwrap() = u32::MAX;
        let why = ensure_box_image(&gone).unwrap_err();
        assert!(why.contains("did not say whether") && why.ends_with("connection refused"), "{why}");
        assert_eq!(gone.count("run"), 0);
    }

    #[test]
    fn a_failed_build_is_reported_and_tried_again() {
        let _s = serial();
        let podman = Podman::new(&[], 1);
        assert_eq!(
            ensure_box_image(&podman),
            Err("The sandbox image could not be built: Error: temporary failure resolving 'deb.debian.org'".into())
        );
        // The build's own container is removed even after a failure, and nothing was committed.
        let jobs = podman.jobs.lock().unwrap().clone();
        assert_eq!(jobs.iter().find(|j| j[1] == "run").unwrap()[3], builder_name(&box_image()));
        assert_eq!(jobs.last().unwrap()[1..], ["rm", "-f", "--ignore", "c0ffee"]);
        assert_eq!(podman.count("commit"), 0);
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!(podman.count("run"), 2);
        assert_eq!(podman.count("commit"), 1);
    }

    /// Dec 23 2026, a first set-up on a GitHub runner: one dropped connection while the install ran
    /// refused the whole VM and blamed the internet.
    #[test]
    fn a_dropped_connection_while_the_install_runs_is_asked_again() {
        let _s = serial();
        let podman = Podman::new(&[], 0);
        *podman.drops.lock().unwrap() = 2;
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!((podman.count("run"), podman.count("wait"), podman.count("commit")), (1, 3, 1), "one install, waited for again");
        // A VM that stays away is still named, and nothing is committed.
        let gone = Podman::new(&[], 0);
        *gone.drops.lock().unwrap() = u32::MAX;
        assert!(ensure_box_image(&gone).unwrap_err().ends_with("/wait\": EOF"));
        assert_eq!((gone.count("wait"), gone.count("commit")), (1 + DROPS as usize, 0));
        // Windows walls fixtures-x64, Dec 23 2026: the install's own attached `run` lost the
        // connection, which was taken for a failed install. Its container is waited for.
        let attached = Podman::new(&[], 0);
        *attached.run_drops.lock().unwrap() = true;
        *attached.drops.lock().unwrap() = 1;
        assert_eq!(ensure_box_image(&attached), Ok(BoxImage::Ready(box_image())));
        assert_eq!((attached.count("run"), attached.count("wait"), attached.count("commit")), (1, 2, 1), "one install, waited for, committed");
        // A real install failure still fails, never waited for.
        let failed = Podman::new(&[], 1);
        assert!(ensure_box_image(&failed).unwrap_err().contains("temporary failure resolving"));
        assert_eq!(failed.count("wait"), 0);
        assert!(dropped("Error: wait for container: Post \"http://d/x/wait\": EOF") && !dropped("E: Unable to fetch some archives"));
    }

    #[test]
    fn older_box_images_are_removed() {
        let _s = serial();
        let podman = Podman::new(&["ducky-box:000000000000", "ducky-box:111111111111"], 0);
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!(*podman.images.lock().unwrap(), vec![box_image()]);
    }

    #[test]
    fn two_callers_at_once_share_one_build() {
        let _s = serial();
        let podman = Podman::new(&[], 0);
        *podman.slow.lock().unwrap() = Duration::from_millis(300);
        let answers: Vec<_> = std::thread::scope(|s| {
            let asked: Vec<_> = (0..3).map(|_| s.spawn(|| ensure_box_image(&podman))).collect();
            asked.into_iter().map(|a| a.join().unwrap()).collect()
        });
        assert_eq!(answers, vec![Ok(BoxImage::Ready(box_image())); 3]);
        assert_eq!((podman.count("run"), podman.count("commit")), (1, 1), "one build for every caller");
    }

    #[test]
    fn a_failed_build_answers_every_waiter_and_the_next_call_builds_again() {
        let _s = serial();
        let podman = Podman::new(&[], 1);
        *podman.slow.lock().unwrap() = Duration::from_millis(300);
        let answers: Vec<_> = std::thread::scope(|s| {
            let first = s.spawn(|| ensure_box_image(&podman));
            // The second asks while the first installs.
            let began = std::time::Instant::now();
            while podman.count("run") == 0 {
                assert!(began.elapsed() < Duration::from_secs(30), "no install began in 30 s");
                std::thread::sleep(Duration::from_millis(5));
            }
            let second = s.spawn(|| ensure_box_image(&podman));
            vec![first.join().unwrap(), second.join().unwrap()]
        });
        let failed: Result<BoxImage, String> = Err("The sandbox image could not be built: Error: temporary failure resolving 'deb.debian.org'".into());
        assert_eq!(answers, vec![failed.clone(), failed], "the waiter hears the build's own reason");
        assert_eq!(podman.count("run"), 1, "the waiter started no build of its own");
        // Nothing is remembered: a third call builds again.
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!((podman.count("run"), podman.count("commit")), (2, 1));
    }

    #[test]
    fn another_os_waits_its_turn_and_then_builds_its_own_image() {
        let _s = serial();
        let podman = Podman::new(&[], 0);
        *podman.slow.lock().unwrap() = Duration::from_millis(200);
        let ubuntu = box_os("ubuntu").unwrap();
        let (debian_said, ubuntu_said) = std::thread::scope(|s| {
            let first = s.spawn(|| ensure_box_image(&podman));
            let began = std::time::Instant::now();
            while podman.count("run") == 0 {
                assert!(began.elapsed() < Duration::from_secs(30), "no install began in 30 s");
                std::thread::sleep(Duration::from_millis(5));
            }
            let second = s.spawn(|| ensure_box_image_for(&podman, ubuntu));
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(debian_said, Ok(BoxImage::Ready(box_image())));
        assert_eq!(ubuntu_said, Ok(BoxImage::Ready(box_image_for(ubuntu))), "never Debian's answer");
        assert_eq!(podman.count("commit"), 2);
    }

    #[test]
    fn another_process_s_build_is_waited_for_and_its_image_used() {
        let _s = serial();
        let podman = Podman::new(&[], 0);
        // Another Ducky process on this VM is installing the same image: it has the name.
        *podman.held.lock().unwrap() = Some("running");
        let said = std::thread::scope(|s| {
            let asked = s.spawn(|| ensure_box_image(&podman));
            // Looked at a few times, it is still running; then its commit lands and it clears its builder.
            let began = std::time::Instant::now();
            while podman.count("ps") < 3 {
                assert!(began.elapsed() < Duration::from_secs(30), "it did not look three times in 30 s");
                std::thread::sleep(Duration::from_millis(5));
            }
            podman.images.lock().unwrap().push(box_image());
            *podman.held.lock().unwrap() = None;
            asked.join().unwrap()
        });
        assert_eq!(said, Ok(BoxImage::Ready(box_image())), "the second caller waits and uses the result");
        assert_eq!((podman.count("run"), podman.count("rm"), podman.count("commit"), podman.count("wait")), (1, 0, 0, 0), "one refused start; nothing removed or committed");
        let jobs = podman.jobs.lock().unwrap().clone();
        let look = jobs.iter().find(|j| j[1] == "ps").unwrap();
        assert_eq!(look[1..], ["ps", "-a", "--filter", &format!("name=^{}$", builder_name(&box_image())), "--format", "{{.State}}"]);
    }

    #[test]
    fn a_builder_a_killed_process_left_is_cleared_without_force_and_the_image_built() {
        let _s = serial();
        let podman = Podman::new(&[], 0);
        // Ended, and no image ever comes.
        *podman.held.lock().unwrap() = Some("exited");
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        let jobs = podman.jobs.lock().unwrap().clone();
        let name = builder_name(&box_image());
        assert_eq!(jobs.iter().filter(|j| j[1] == "ps" && j[3] == "--filter").count() as u32, LEFT_LOOKS, "looked at for the whole wait first");
        assert!(jobs.iter().any(|j| j[1..] == ["rm", "--ignore", name.as_str()]), "{jobs:?}");
        assert!(!jobs.iter().any(|j| j[1] == "rm" && j[2] == "-f" && j.contains(&name)), "a builder that is not this call's own is never forced away");
        assert_eq!((podman.count("run"), podman.count("commit")), (2, 1), "the refused start, then this call's own build");
    }

    #[test]
    fn a_build_runs_the_recipe_with_podman_jobs_only() {
        let _s = serial();
        for os in BOX_OSES {
            // The fake refuses any other program, as the real engine does.
            let podman = Podman::new(&[], 0);
            let tag = box_image_for(os);
            assert_eq!(ensure_box_image_for(&podman, os), Ok(BoxImage::Ready(tag.clone())), "{}", os.id);
            let jobs = podman.jobs.lock().unwrap().clone();
            assert!(jobs.iter().all(|j| j[0] == "podman"), "{jobs:?}");
            let name = builder_name(&tag);
            assert!(!name.starts_with("ducky-") && !name.contains(':'), "{name}");
            let install = format!("{} && mkdir -p /sandbox/work", os.install);
            let steps: Vec<Vec<&str>> = jobs.iter().map(|j| j[1..].iter().map(String::as_str).collect()).collect();
            // The lock: one fixed name per image for every process, and this call's own label.
            let label = steps[1][4];
            assert!(label.starts_with(&format!("ducky.build={}-", std::process::id())), "{label}");
            let mine = format!("label={label}");
            assert_eq!(steps[0], ["image", "exists", tag.as_str()]);
            assert_eq!(steps[1], ["run", "--name", name.as_str(), "--label", label, os.from, "sh", "-c", install.as_str()]);
            // From here by its own id, never by the shared name.
            assert_eq!(steps[2], ["ps", "-a", "-q", "--filter", mine.as_str()]);
            assert_eq!(steps[3], ["wait", "c0ffee"]);
            assert_eq!(steps[4], ["commit", "--pause=false", "--change", "LABEL ducky.box=1", "--change", "WORKDIR /sandbox/work", "--change", r#"CMD ["bash"]"#, "c0ffee", tag.as_str()]);
            assert_eq!(steps[5], ["rm", "-f", "--ignore", "c0ffee"]);
            // The recipe's own lines are what ran: nothing in it is left out of the build.
            let recipe = recipe_for(os);
            assert!(recipe.contains(&format!("FROM {}\n", os.from)) && recipe.contains(&format!("RUN {}\n", os.install)) && recipe.ends_with("WORKDIR /sandbox/work\n"));
            assert_eq!(recipe.lines().filter(|l| !l.starts_with('#')).count(), 4, "a new recipe line needs its build step");
        }
    }

    #[test]
    fn debian_keeps_its_recipe_and_tag() {
        let debian = box_os("debian").unwrap();
        // Byte for byte with box.Containerfile (as checked out with LF endings).
        assert_eq!(recipe_for(debian), recipe_lf(RECIPE));
        assert_eq!(box_image_for(debian), tag_for(RECIPE));
        assert_eq!(box_image(), box_image_for(debian));
        assert_eq!(box_os(""), Some(debian));
    }

    #[test]
    fn each_os_has_its_own_tag() {
        let tags: Vec<String> = BOX_OSES.iter().map(box_image_for).collect();
        for (os, tag) in BOX_OSES.iter().zip(&tags) {
            let (_, digest) = os.from.split_once("@sha256:").expect("every FROM pins a digest");
            assert_eq!(digest.len(), 64, "{}", os.id);
            assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{}", os.id);
            assert!(["apt", "dnf", "apk"].contains(&os.packages), "{}", os.id);
            for word in ["bash", "ca-certificates", "curl", "git"] {
                assert!(os.install.split_whitespace().any(|w| w == word), "{} lacks {word}", os.id);
            }
            assert!(os.install.contains("ncat") || os.install.contains("netcat"), "{} lacks nc", os.id);
            assert!(os.install.contains("procps"), "{} lacks ps", os.id);
            assert!(is_os_tag(tag, os), "{tag}");
            if os.id != "debian" {
                let hex = tag.strip_prefix(&format!("ducky-box:{}-", os.id)).unwrap();
                assert_eq!(hex.len(), 12);
            }
        }
        let mut unique = tags.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), BOX_OSES.len());
        assert!(box_image_for(box_os("ubuntu").unwrap()).starts_with("ducky-box:ubuntu-"));
    }

    /// What Docker Hub answered as `application/vnd.oci.image.index.v1+json` with amd64 and
    /// arm64 in it, on 2026-12-24. A new pin is read the same way and changed here too: one
    /// platform's own digest looks the same and would break the other platform.
    #[test]
    fn each_pin_is_an_index_digest() {
        let indexes = [
            ("debian", "docker.io/library/debian:stable-slim", "09afc6087a444deec19abd798c3329eb75ced50e45e37455e4fe638ef4bc84db"),
            ("ubuntu", "docker.io/library/ubuntu:24.04", "541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09"),
            ("fedora", "docker.io/library/fedora:45", "a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c"),
            ("alpine", "docker.io/library/alpine:3.25", "deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e"),
        ];
        assert_eq!(indexes.len(), BOX_OSES.len());
        for (id, image, digest) in indexes {
            assert_eq!(box_os(id).unwrap().from, format!("{image}@sha256:{digest}"), "{id}");
        }
    }

    #[test]
    fn building_ubuntu_keeps_the_debian_image() {
        let _s = serial();
        let ubuntu = box_os("ubuntu").unwrap();
        let old_ubuntu = "ducky-box:ubuntu-000000000000";
        let podman = Podman::new(&[&box_image(), old_ubuntu, "ducky-box:fedora-111111111111"], 0);
        assert_eq!(ensure_box_image_for(&podman, ubuntu), Ok(BoxImage::Ready(box_image_for(ubuntu))));
        let left = podman.images.lock().unwrap().clone();
        assert!(left.contains(&box_image()), "the Debian image was removed");
        assert!(left.contains(&"ducky-box:fedora-111111111111".to_string()), "another OS was removed");
        assert!(!left.contains(&old_ubuntu.to_string()), "the old Ubuntu image stayed");
        assert!(left.contains(&box_image_for(ubuntu)));
    }

    #[test]
    fn the_recipe_carries_the_label() {
        for os in BOX_OSES {
            assert!(recipe_for(os).lines().any(|l| l == "LABEL ducky.box=1"), "{}", os.id);
        }
        assert!(recipe_lf(RECIPE).lines().any(|l| l == "LABEL ducky.box=1"));
    }

    #[test]
    fn no_host_key_is_in_the_image() {
        for os in BOX_OSES {
            let (install, after) = os.install.split_once("openssh-server").unwrap_or_else(|| panic!("{} lacks the SSH server", os.id));
            // Removed in the same step that installs it, last, and only when the install worked.
            assert!(after.ends_with(" && rm -f /etc/ssh/ssh_host_*"), "{}", os.id);
            // Nothing makes a key or starts the server.
            for never in ["ssh-keygen", "/sshd", "service ", "systemctl", "rc-"] {
                assert!(!install.contains(never) && !after.contains(never), "{}: {never}", os.id);
            }
        }
    }

    #[test]
    fn older_images_are_found_by_label_and_by_the_old_name() {
        let _s = serial();
        let own = ["ducky-boxer:1", "ducky-box-tools:000000000000", "ducky-box:mine", "shop/ducky-box:000000000000"];
        let podman = Podman::new(&[own[0], own[1], own[2], own[3], "ducky-box:000000000000"], 0);
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        let mut left: Vec<String> = own.iter().map(|s| s.to_string()).collect();
        left.push(box_image());
        assert_eq!(*podman.images.lock().unwrap(), left, "only Ducky's own old image goes");
        let jobs = podman.jobs.lock().unwrap().clone();
        let filters: Vec<&str> = jobs.iter().filter(|j| j[1] == "images").map(|j| j[5].as_str()).collect();
        assert_eq!(filters, ["label=ducky.box=1", "reference=ducky-box"]);
        assert_eq!(podman.count("rmi"), 1, "an image both lists name is removed once");
    }

    #[test]
    fn an_unknown_os_is_none() {
        assert_eq!(box_os("windows"), None);
        assert_eq!(box_os("Ubuntu"), None);
        assert!(box_os("alpine").is_some());
    }
}
