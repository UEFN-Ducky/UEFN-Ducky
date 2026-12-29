//! One container per sandbox in Ducky's Linux VM (S6.4), for hosts without native walls.
//!
//! The box `ducky-<chat id>` starts from the box image (S6.9) and sees only the sandbox's own
//! folders, one mount each (never the sandbox root: `manifest.json` and `worktrees.json` stay
//! out of reach), plus the git mounts of S6.8. Its caps (memory, cpus, pids) come from S6.14's
//! level: none at `Watched`, where crun refuses any limit and Ducky's watchdog holds them.
//! Never privileged, never on the host network: Ducky reaches its servers through the relay (S3.6).
//!
//! The caller runs S6.1's `ensure_ready()` first and hands the engine in. Blocks: call from
//! `spawn_blocking`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::caps::{self, CapsLevel};
use super::contracts::{Commands, JobResult, JobSpec, OperationKey, OwnerKey};
use super::image::{self, BoxImage};

/// Where the sandbox folders sit inside the box.
pub const BOX_ROOT: &str = "/sandbox";
/// The sandbox folders a box mounts, and whether each is read-only.
pub const FOLDERS: [(&str, bool); 6] =
    [("work", false), ("downloads", false), ("home", false), ("appdata", false), ("temp", false), ("logs", true)];
pub const PIDS_LIMIT: u32 = 2048;
/// Box label: the chat that owns it.
pub const CHAT_LABEL: &str = "ducky.chat";
/// Box label: the image it was made from; a new image makes the box again.
pub const IMAGE_LABEL: &str = "ducky.image";
/// Box label: the fingerprint of its mounts (S6.8's `mounts::LABEL_KEY`).
pub const MOUNTS_LABEL: &str = "ducky.mounts";
/// Box label: the fingerprint of its cap arguments; another caps level makes the box again.
pub const CAPS_LABEL: &str = "ducky.caps";
/// What `podman run` answers when this PC's VM can't hold a cap per container.
pub const NO_CAPS: &str = "The sandbox box could not be made: this PC's Linux VM can't hold a cap per container.";

const TIMEOUT: Duration = Duration::from_secs(120);
/// `podman run` of a new box. `--userns=keep-id` copies the whole image the first time a box
/// starts from it: over 2 minutes for Fedora on a slow Mac, longer for a big template.
const MAKE_TIMEOUT: Duration = Duration::from_secs(900);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// `ducky-<chat id>`: one box per sandbox.
pub fn box_name(conv_id: &str) -> String {
    format!("ducky-{conv_id}")
}

/// What a box is made from.
#[derive(Clone, Debug)]
pub struct BoxSpec<'a> {
    pub conv_id: &'a str,
    /// The sandbox folder on the PC (its subfolders are mounted, never itself).
    pub sandbox: &'a Path,
    pub memory_mb: u64,
    pub cpus: f64,
    /// Who holds the caps on this PC (S6.14's `CapsCache`); the caller passes it.
    pub caps: CapsLevel,
    /// The Linux OS the box runs (OS1's `image::BOX_OSES`); the caller passes it. Switching
    /// makes the box again; the mounted folders stay, what was installed inside is lost.
    pub os: &'static image::BoxOs,
    /// S6.8's git mounts as `-v` values (`mounts::git_mounts(sandbox)` mapped by `Mount::volume`).
    pub git: Vec<String>,
}

impl BoxSpec<'_> {
    /// Every `-v` value: the sandbox folders one by one, then the git mounts. Each folder is
    /// named as the machine sees it (`paths::machine_path`: on Windows under `/ducky/data`,
    /// never Podman's own `C:\…` -> `/mnt/c/…` translation).
    pub fn volumes(&self) -> Vec<String> {
        let folders = FOLDERS.iter().map(|(name, read_only)| {
            let on_pc = self.sandbox.join(name).to_string_lossy().into_owned();
            format!("{}:{BOX_ROOT}/{name}{}", super::paths::machine_path(&on_pc).unwrap_or(on_pc), if *read_only { ":ro" } else { "" })
        });
        folders.chain(self.git.iter().cloned()).collect()
    }

    /// The cap arguments: empty at `Watched`.
    pub fn limits(&self) -> Vec<String> {
        caps::limit_flags(self.caps, self.memory_mb, self.cpus, PIDS_LIMIT)
    }
}

/// The [`MOUNTS_LABEL`] value: the same fingerprint as S6.8's `mounts::label`.
pub fn mounts_label(volumes: &[String]) -> String {
    Sha256::digest(volumes.join("\n").as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The network a box is on: the VM's default, a bridge, which the rules that close the PC's and
/// the home network cover. A box from before that is on Podman's old default (pasta), which they
/// don't. Its label was made without this word, so it differs and the box is made again.
const NETWORK: &str = "network=bridge";

/// The [`CAPS_LABEL`] value: the caps, the project's own flags and the network, so a flag allowed
/// or taken back, or an old network, makes the box again.
fn caps_label(limits: &[String], extra: &[String]) -> String {
    let mut parts = [limits, extra].concat();
    parts.push(NETWORK.into());
    mounts_label(&parts)
}

/// Said once after a chat's box was made again over an older one.
pub const REMADE: &str = "The Linux sandbox was set up again. Your work folder, home folder and volumes are as they were; programs installed into the old one have to be installed again.";
/// Chats whose box was made again and that were not told yet.
static UNTOLD: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// [`REMADE`] when `conv_id`'s box was made again since the last ask; read once.
pub fn take_remade(conv_id: &str) -> Option<&'static str> {
    UNTOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(conv_id).then_some(REMADE)
}

/// The `podman run` arguments that make the box from `image`. `extra`: the flags the person
/// allowed for the chat (`extras::flags`), none by default.
pub fn run_args(spec: &BoxSpec, extra: &[String], image: &str) -> Vec<String> {
    let volumes = spec.volumes();
    let limits = spec.limits();
    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        box_name(spec.conv_id),
        "--label".into(),
        format!("{CHAT_LABEL}={}", spec.conv_id),
        "--label".into(),
        format!("{MOUNTS_LABEL}={}", mounts_label(&volumes)),
        "--label".into(),
        format!("{IMAGE_LABEL}={image}"),
        "--label".into(),
        format!("{CAPS_LABEL}={}", caps_label(&limits, extra)),
        // What every reader takes for an idle box (`rows::parse_ps`, the idle stop): it waits
        // for work and never keeps the VM up.
        "--label".into(),
        "ducky.box=1".into(),
        // Without a language programs take every letter outside ASCII for a byte: `ls` said
        // 'B'$'\303\274''cher' for a folder called Bücher.
        "--env".into(),
        "LANG=C.UTF-8".into(),
        "--userns=keep-id".into(),
    ];
    args.extend(limits);
    args.extend(["--security-opt".to_string(), "no-new-privileges".into()]);
    for volume in volumes {
        args.extend(["-v".to_string(), volume]);
    }
    args.extend(["-w".to_string(), format!("{BOX_ROOT}/work")]);
    args.extend(extra.iter().cloned());
    args.extend([image.to_string(), "sleep".into(), "infinity".into()]);
    args
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoxReady {
    /// The box is running under this name.
    Ready(String),
    /// The box image is still being built (S6.1's "setting up" answer).
    SettingUp,
}

/// Make sure `spec`'s box runs: made when missing (or when its mounts or image changed),
/// started when stopped. Errors are the person-facing sentence.
pub fn ensure_box(engine: &dyn Commands, spec: &BoxSpec) -> Result<BoxReady, String> {
    // A box is the chat's own sandbox: its project is the chat.
    let mut extra = crate::sandbox::extras::flags(spec.conv_id, spec.conv_id)?;
    // Part of the box's label: switching a certificate on or off makes the box again.
    extra.extend(crate::sandbox::certs::run_flags());
    ensure_box_with(engine, spec, &extra, crate::sandbox::templates::image_for(spec.conv_id))
}

/// [`ensure_box`] with the project's flags and its template's image given (None: the image of
/// its Linux).
fn ensure_box_with(engine: &dyn Commands, spec: &BoxSpec, extra: &[String], template: Option<String>) -> Result<BoxReady, String> {
    let image = match template {
        Some(image) => image,
        None => match image::ensure_box_image_for(engine, spec.os)? {
            BoxImage::SettingUp => return Ok(BoxReady::SettingUp),
            BoxImage::Ready(tag) => tag,
        },
    };
    make_folders(spec.sandbox);
    let name = box_name(spec.conv_id);
    let (want, want_caps) = (mounts_label(&spec.volumes()), caps_label(&spec.limits(), extra));
    let format = format!(
        "{{{{.State.Running}}}} {{{{index .Config.Labels \"{MOUNTS_LABEL}\"}}}} {{{{index .Config.Labels \"{IMAGE_LABEL}\"}}}} {{{{index .Config.Labels \"{CAPS_LABEL}\"}}}}"
    );
    let seen = podman(engine, &["container", "inspect", "--format", &format, &name])?;
    let mut replaced = false;
    if seen.exit_code == 0 {
        let said = String::from_utf8_lossy(&seen.stdout);
        let words: Vec<&str> = said.split_whitespace().collect();
        let same = words.get(1) == Some(&want.as_str())
            && words.get(2) == Some(&image.as_str())
            && words.get(3) == Some(&want_caps.as_str());
        if same && words.first() == Some(&"true") {
            return Ok(BoxReady::Ready(name));
        }
        if same {
            // Removed between the look and the start (another run cleared it, the machine was
            // made again): made again below, never "could not be started" (S9.9 CI r13).
            match start(engine, &name) {
                Err(why) if why.contains("no such container") => {}
                started => {
                    started?;
                    return Ok(BoxReady::Ready(name));
                }
            }
        } else {
            // Never `-v`: only the box goes, what it mounts stays.
            ok(podman(engine, &["rm", "-f", &name])?, "replaced")?;
            replaced = true;
        }
    }
    let args = run_args(spec, extra, &image);
    let made = podman_within(engine, &args.iter().map(String::as_str).collect::<Vec<_>>(), MAKE_TIMEOUT)?;
    // S1.10: rootless crun under cgroupfs refuses any limit. Said once, never retried in a loop.
    if made.exit_code == 126 && String::from_utf8_lossy(&made.stderr).contains("cannot set limits without cgroups") {
        return Err(NO_CAPS.into());
    }
    ok(made, "made")?;
    if replaced {
        UNTOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(spec.conv_id.to_string());
    }
    Ok(BoxReady::Ready(name))
}

/// Start a box that was not running, idempotently. `.State.Running` is false for a paused or
/// stopping box too, and another call may start it between the look and the start: Podman then
/// refuses ("must be in Created or Stopped state to be started: container state improper",
/// S9.9 review cases). On that answer the box's state decides: running is ready, paused is
/// unpaused, anything else (stopping) is stopped and started once.
fn start(engine: &dyn Commands, name: &str) -> Result<(), String> {
    let started = podman(engine, &["start", name])?;
    if started.exit_code == 0 || !String::from_utf8_lossy(&started.stderr).contains("container state improper") {
        return ok(started, "started");
    }
    let status = podman(engine, &["container", "inspect", "--format", "{{.State.Status}}", name])?;
    match String::from_utf8_lossy(&status.stdout).trim() {
        "running" => Ok(()),
        "paused" => ok(podman(engine, &["unpause", name])?, "started"),
        _ => {
            ok(podman(engine, &["stop", name])?, "started")?;
            ok(podman(engine, &["start", name])?, "started")
        }
    }
}

/// Every folder a box mounts, made inside an existing sandbox: Podman refuses a missing one
/// (`statfs …: no such file or directory`, exit 125). Never the sandbox folder itself.
#[allow(clippy::disallowed_methods)] // ensure_box blocks already (spawn_blocking)
fn make_folders(sandbox: &Path) {
    if sandbox.is_dir() {
        for (name, _) in FOLDERS {
            let _ = std::fs::create_dir_all(sandbox.join(name));
        }
    }
}

/// Remove the chat's box. A box already gone counts as removed. The caller resolves the exact
/// owned disposable box first (S6.17).
pub fn remove_box(engine: &dyn Commands, conv_id: &str) -> Result<(), String> {
    ok(podman(engine, &["rm", "-f", "--ignore", &box_name(conv_id)])?, "removed")
}

fn podman(engine: &dyn Commands, args: &[&str]) -> Result<JobResult, String> {
    podman_within(engine, args, TIMEOUT)
}

fn podman_within(engine: &dyn Commands, args: &[&str], timeout: Duration) -> Result<JobResult, String> {
    let op = OperationKey(format!("box:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec {
        program: "podman".into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        timeout,
    };
    engine.run(&op, &OwnerKey::new("ducky", "box"), &job).map_err(|e| e.to_string())
}

fn ok(out: JobResult, what: &str) -> Result<(), String> {
    if out.exit_code == 0 {
        return Ok(());
    }
    let text = |b: &[u8]| String::from_utf8_lossy(b).lines().map(str::trim).rfind(|l| !l.is_empty()).map(String::from);
    let line = text(&out.stderr).or_else(|| text(&out.stdout)).unwrap_or_else(|| format!("exit code {}", out.exit_code));
    Err(format!("The sandbox box could not be {what}: {line}"))
}

#[cfg(test)]
mod tests {
    use super::super::contracts::VmResult;
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Scripted Podman with one box: absent, or (running, mounts label, image label, caps label).
    struct Podman {
        state: Mutex<Option<(bool, String, String, String)>>,
        jobs: Mutex<Vec<Vec<String>>>,
        /// `podman run` fails like crun without cgroups (S1.10).
        refuse_caps: bool,
        /// While set, `start` is refused as "container state improper" and `.State.Status` says
        /// this; `unpause` and `stop` clear it.
        busy: Mutex<Option<&'static str>>,
        /// The time each job in `jobs` was given.
        limits: Mutex<Vec<Duration>>,
    }

    impl Podman {
        fn new(state: Option<(bool, String, String, String)>) -> Self {
            Self { state: Mutex::new(state), jobs: Mutex::new(Vec::new()), refuse_caps: false, busy: Mutex::new(None), limits: Mutex::new(Vec::new()) }
        }
        fn verbs(&self) -> Vec<String> {
            self.jobs.lock().unwrap().iter().map(|j| j[0].clone()).collect()
        }
    }

    impl Commands for Podman {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            let a: Vec<&str> = job.args.iter().map(String::as_str).collect();
            let mut state = self.state.lock().unwrap();
            let done = |code: i32, out: String| -> VmResult<JobResult> { Ok(JobResult { exit_code: code, stdout: out.into_bytes(), stderr: Vec::new() }) };
            if a[..2] == ["image", "exists"] {
                return done(0, String::new()); // the image is built; image.rs covers building it
            }
            self.jobs.lock().unwrap().push(job.args.clone());
            self.limits.lock().unwrap().push(job.timeout);
            let mut busy = self.busy.lock().unwrap();
            match a[0] {
                "container" if a.contains(&"{{.State.Status}}") => done(0, format!("{}\n", busy.unwrap_or("exited"))),
                // `busy = "gone"`: the box was removed after the look.
                "start" if *busy == Some("gone") => Ok(JobResult {
                    exit_code: 125,
                    stdout: Vec::new(),
                    stderr: b"Error: no container with name or ID \"ducky-chat-1\" found: no such container\n".to_vec(),
                }),
                "start" if busy.is_some() => Ok(JobResult {
                    exit_code: 125,
                    stdout: Vec::new(),
                    stderr: b"Error: unable to start container \"abc\": container abc must be in Created or Stopped state to be started: container state improper\n".to_vec(),
                }),
                "unpause" | "stop" => {
                    state.as_mut().unwrap().0 = a[0] == "unpause";
                    *busy = None;
                    done(0, String::new())
                }
                "container" => match &*state {
                    Some((running, mounts, image, caps)) => done(0, format!("{running} {mounts} {image} {caps}\n")),
                    None => done(125, String::new()),
                },
                "start" => {
                    state.as_mut().unwrap().0 = true;
                    done(0, String::new())
                }
                "rm" => {
                    *state = None;
                    done(0, String::new())
                }
                "run" if self.refuse_caps => Ok(JobResult {
                    exit_code: 126,
                    stdout: Vec::new(),
                    stderr: b"Error: crun: cannot set limits without cgroups: Permission denied: OCI permission denied\n".to_vec(),
                }),
                "run" => done(0, "abc123\n".into()),
                _ => done(0, String::new()),
            }
        }
    }

    // Tests default to `Watched` (this PC, S1.10); BoxSpec itself has no default.
    fn spec(sandbox: &Path) -> BoxSpec<'_> {
        BoxSpec {
            conv_id: "chat-1",
            sandbox,
            memory_mb: 4096,
            cpus: 2.0,
            caps: CapsLevel::Watched,
            os: image::box_os("").unwrap(),
            git: Vec::new(),
        }
    }

    fn current(spec: &BoxSpec) -> (String, String, String) {
        (mounts_label(&spec.volumes()), image::box_image_for(spec.os), caps_label(&spec.limits(), &[]))
    }

    fn ubuntu(root: &Path) -> BoxSpec<'_> {
        BoxSpec { os: image::box_os("ubuntu").unwrap(), ..spec(root) }
    }

    #[test]
    fn a_box_removed_between_the_look_and_the_start_is_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image, caps) = current(&spec(&root));
        let podman = Podman::new(Some((false, mounts, image, caps)));
        *podman.busy.lock().unwrap() = Some("gone");
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "start", "run"], "made again, not 'could not be started'");
    }

    #[test]
    fn a_box_is_made_from_its_os_image() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let podman = Podman::new(None);
        assert_eq!(ensure_box(&podman, &ubuntu(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        let tag = image::box_image_for(image::box_os("ubuntu").unwrap());
        let jobs = podman.jobs.lock().unwrap();
        let run = jobs.iter().find(|j| j[0] == "run").expect("the box was made");
        assert_eq!(&run[run.len() - 3..], [tag.as_str(), "sleep", "infinity"]);
        assert!(run.contains(&format!("{IMAGE_LABEL}={tag}")));
    }

    #[test]
    fn a_change_of_os_makes_the_box_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        // The running box was made from Debian; the sandbox now says Ubuntu.
        let (mounts, debian, caps) = current(&spec(&root));
        let podman = Podman::new(Some((true, mounts, debian, caps)));
        assert_eq!(ensure_box(&podman, &ubuntu(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "rm", "run"]);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_mounted_folders_are_there_before_the_box_is_made() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ducky-box-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // No sandbox folder: nothing is made (never the sandbox itself).
        assert_eq!(ensure_box(&Podman::new(None), &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert!(!root.exists());
        std::fs::create_dir_all(root.join("work")).unwrap();
        assert_eq!(ensure_box(&Podman::new(None), &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        for (name, _) in FOLDERS {
            assert!(root.join(name).is_dir(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_mounts_are_the_same_for_every_os() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let debian = spec(&root).volumes();
        for os in image::BOX_OSES {
            assert_eq!(BoxSpec { os, ..spec(&root) }.volumes(), debian, "{}", os.id);
        }
    }

    #[test]
    fn a_box_mounts_the_work_folders_never_the_root() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let args = run_args(&spec(&root), &[], "ducky-box:000000000000");
        let volumes: Vec<&String> = args.iter().zip(args.iter().skip(1)).filter(|(f, _)| *f == "-v").map(|(_, v)| v).collect();
        let root_text = root.to_string_lossy().into_owned();
        for (name, read_only) in FOLDERS {
            let want = format!("{}:{BOX_ROOT}/{name}{}", root.join(name).to_string_lossy(), if read_only { ":ro" } else { "" });
            assert!(volumes.iter().any(|v| **v == want), "missing {want}");
        }
        assert_eq!(volumes.len(), FOLDERS.len());
        assert!(volumes.iter().all(|v| !v.starts_with(&format!("{root_text}:"))), "the sandbox root is mounted");
        assert!(volumes.iter().any(|v| v.ends_with("/sandbox/logs:ro")));
        let w = args.iter().position(|a| a == "-w").unwrap();
        assert_eq!(args[w + 1], "/sandbox/work");
        assert_eq!(&args[args.len() - 3..], ["ducky-box:000000000000", "sleep", "infinity"]);
    }

    fn never_privileged(args: &[String]) {
        let joined = args.join(" ");
        assert!(joined.contains("--security-opt no-new-privileges"));
        assert!(joined.contains("--userns=keep-id"));
        assert!(joined.contains("--name ducky-chat-1"));
        assert!(joined.contains("--env LANG=C.UTF-8"), "names outside ASCII read as they are");
        assert!(joined.contains("--label ducky.chat=chat-1"));
        assert!(!joined.contains("--privileged"));
        assert!(!args.iter().any(|a| a.starts_with("--network") || a.starts_with("--net=")), "the default network only");
    }

    #[test]
    fn a_box_on_a_watched_machine_has_no_cap_flags() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let args = run_args(&spec(&root), &[], "ducky-box:000000000000");
        assert!(!args.iter().any(|a| a.starts_with("--memory") || a.starts_with("--cpus") || a.starts_with("--pids-limit")));
        never_privileged(&args);
    }

    #[test]
    fn a_box_elsewhere_keeps_its_caps() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        for level in [CapsLevel::Total, CapsLevel::Each] {
            let args = run_args(&BoxSpec { caps: level, ..spec(&root) }, &[], "ducky-box:000000000000");
            for flag in ["--memory=4096m", "--cpus=2", "--pids-limit=2048"] {
                assert!(args.iter().any(|a| a == flag), "{level:?} lacks {flag}");
            }
            never_privileged(&args);
        }
    }

    #[test]
    fn a_change_of_caps_level_makes_the_box_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image, _) = current(&spec(&root));
        let capped = caps_label(&BoxSpec { caps: CapsLevel::Total, ..spec(&root) }.limits(), &[]);
        let podman = Podman::new(Some((true, mounts, image, capped)));
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "rm", "run"]);
    }

    #[test]
    fn a_box_refused_for_its_caps_says_why_once() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let podman = Podman { refuse_caps: true, ..Podman::new(None) };
        assert_eq!(ensure_box(&podman, &BoxSpec { caps: CapsLevel::Total, ..spec(&root) }), Err(NO_CAPS.into()));
        assert_eq!(podman.verbs(), ["container", "run"]);
    }

    #[test]
    fn no_allowance_changes_no_argument() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let spec = spec(&root);
        let plain = run_args(&spec, &[], "img");
        assert_eq!(plain[plain.len() - 5..], ["-w", "/sandbox/work", "img", "sleep", "infinity"]);
        assert!(plain.contains(&format!("{CAPS_LABEL}={}", caps_label(&spec.limits(), &[]))));
        let fuse = ["--device".to_string(), "/dev/fuse".into()];
        let with = run_args(&spec, &fuse, "img");
        assert_eq!(with[with.len() - 5..], ["--device", "/dev/fuse", "img", "sleep", "infinity"]);
    }

    #[test]
    fn a_box_with_the_old_network_is_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-old-net");
        let old = BoxSpec { conv_id: "chat-old-net", ..spec(&root) };
        let (mounts, image, now) = current(&old);
        // As version 1.2.470 labelled it: the caps alone. Running or stopped, it is not kept.
        let before = mounts_label(&old.limits());
        assert_ne!(before, now);
        for running in [true, false] {
            let podman = Podman::new(Some((running, mounts.clone(), image.clone(), before.clone())));
            assert_eq!(ensure_box(&podman, &old), Ok(BoxReady::Ready("ducky-chat-old-net".into())));
            assert_eq!(podman.verbs(), ["container", "rm", "run"], "never started on the open network");
            let jobs = podman.jobs.lock().unwrap();
            assert!(jobs[2].contains(&format!("{CAPS_LABEL}={now}")));
            // On the VM's default network, the closed one: no flag names another.
            assert!(!jobs[2].iter().any(|a| a.starts_with("--net")), "{:?}", jobs[2]);
        }
        assert_eq!(take_remade("chat-old-net"), Some(REMADE));
        assert_eq!(take_remade("chat-old-net"), None, "said once");
        // The new box stays.
        let podman = Podman::new(Some((true, mounts, image, now)));
        assert!(ensure_box(&podman, &old).is_ok());
        assert_eq!((podman.verbs(), take_remade("chat-old-net")), (vec!["container".to_string()], None));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_work_folder_stays() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ducky-box-stays-{}", std::process::id()));
        for folder in ["work", "home"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("mine.txt"), folder).unwrap();
        }
        let (mounts, image, _) = current(&spec(&root));
        let podman = Podman::new(Some((true, mounts, image, mounts_label(&spec(&root).limits()))));
        assert!(ensure_box(&podman, &spec(&root)).is_ok());
        let jobs = podman.jobs.lock().unwrap();
        assert_eq!(jobs[1], ["rm", "-f", "ducky-chat-1"], "no volume goes with it");
        for folder in ["work", "home"] {
            assert_eq!(std::fs::read_to_string(root.join(folder).join("mine.txt")).unwrap(), folder);
            assert!(jobs[2].iter().any(|a| a.ends_with(&format!(":{BOX_ROOT}/{folder}"))), "mounted into the new one");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_flag_allowed_or_taken_back_makes_the_box_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let fuse = ["--device".to_string(), "/dev/fuse".into()];
        let (mounts, image, caps) = current(&spec(&root));
        let podman = Podman::new(Some((true, mounts.clone(), image.clone(), caps)));
        assert!(ensure_box_with(&podman, &spec(&root), &fuse, None).is_ok());
        assert_eq!(podman.verbs(), ["container", "rm", "run"]);
        let had = caps_label(&spec(&root).limits(), &fuse);
        let podman = Podman::new(Some((true, mounts, image, had)));
        assert!(ensure_box_with(&podman, &spec(&root), &fuse, None).is_ok());
        assert_eq!(podman.verbs(), ["container"], "the same flags: the same box");
        assert!(ensure_box_with(&podman, &spec(&root), &[], None).is_ok());
        assert_eq!(podman.verbs(), ["container", "container", "rm", "run"]);
    }

    #[test]
    fn a_box_starts_from_its_chats_template() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let template = "localhost/ducky-template:0123456789ab".to_string();
        // The box of its plain Linux makes way for the template's.
        let (mounts, image, caps) = current(&spec(&root));
        let podman = Podman::new(Some((true, mounts.clone(), image, caps.clone())));
        assert!(ensure_box_with(&podman, &spec(&root), &[], Some(template.clone())).is_ok());
        assert_eq!(podman.verbs(), ["container", "rm", "run"]);
        let run = podman.jobs.lock().unwrap()[2].clone();
        assert_eq!(run[run.len() - 3..], [template.clone(), "sleep".to_string(), "infinity".to_string()]);
        // Already its template's: the same box stays.
        let podman = Podman::new(Some((true, mounts, template.clone(), caps)));
        assert!(ensure_box_with(&podman, &spec(&root), &[], Some(template)).is_ok());
        assert_eq!(podman.verbs(), ["container"]);
    }

    #[test]
    fn a_missing_box_is_made() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let podman = Podman::new(None);
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "run"]);
    }

    #[test]
    fn a_new_box_gets_the_time_to_copy_a_big_image() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let podman = Podman::new(None);
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "run"]);
        assert_eq!(*podman.limits.lock().unwrap(), [TIMEOUT, MAKE_TIMEOUT], "only making it is slow");
        assert!(MAKE_TIMEOUT >= Duration::from_secs(10 * 60));
    }

    #[test]
    fn a_stopped_box_is_started_not_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image, caps) = current(&spec(&root));
        let podman = Podman::new(Some((false, mounts, image, caps)));
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "start"]);
        // Running now: nothing more to do.
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "start", "container"]);
    }

    #[test]
    fn a_box_that_is_up_or_on_its_way_is_never_an_error() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image, caps) = current(&spec(&root));
        // Started by another call between the look and the start: ready, nothing else sent.
        // Paused: unpaused. Stopping: stopped, then started once.
        for (status, then) in [("running", &[][..]), ("paused", &["unpause"][..]), ("stopping", &["stop", "start"][..])] {
            let podman = Podman::new(Some((false, mounts.clone(), image.clone(), caps.clone())));
            *podman.busy.lock().unwrap() = Some(status);
            assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())), "{status}");
            let verbs = podman.verbs();
            assert_eq!(&verbs[..3], ["container", "start", "container"], "{status}");
            assert_eq!(&verbs[3..], then, "{status}");
            assert!(!verbs.contains(&"rm".to_string()) && !verbs.contains(&"run".to_string()), "never made again: {verbs:?}");
        }
        // Any other refusal is still the person-facing error.
        let podman = Podman::new(Some((false, mounts, image, caps)));
        assert!(start(&podman, "ducky-chat-1").is_ok(), "a plain start");
    }

    #[test]
    fn a_box_with_other_mounts_or_an_old_image_is_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image, caps) = current(&spec(&root));
        for stale in [
            (true, "0000".to_string(), image.clone(), caps.clone()),
            (true, mounts.clone(), "ducky-box:old".to_string(), caps.clone()),
        ] {
            let podman = Podman::new(Some(stale));
            assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
            assert_eq!(podman.verbs(), ["container", "rm", "run"]);
        }
    }

    #[test]
    fn git_mounts_follow_the_folders_and_change_the_label() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let mut with_git = spec(&root);
        with_git.git = vec!["/repo/.git:/repo-git/0:ro".into()];
        let volumes = with_git.volumes();
        assert_eq!(volumes.last().unwrap(), "/repo/.git:/repo-git/0:ro");
        assert_ne!(mounts_label(&volumes), mounts_label(&spec(&root).volumes()));
        assert_eq!(mounts_label(&volumes).len(), 16);
    }

    #[test]
    fn removing_a_box_tolerates_one_already_gone() {
        let podman = Podman::new(None);
        assert_eq!(remove_box(&podman, "chat-1"), Ok(()));
        assert_eq!(podman.jobs.lock().unwrap()[0], ["rm", "-f", "--ignore", "ducky-chat-1"]);
    }
}
