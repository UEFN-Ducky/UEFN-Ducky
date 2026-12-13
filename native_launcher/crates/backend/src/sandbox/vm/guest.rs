//! One container per sandbox in Ducky's Linux VM (S6.4), for hosts without native walls.
//!
//! The box `ducky-<chat id>` starts from the box image (S6.9) and sees only the sandbox's own
//! folders, one mount each (never the sandbox root: `manifest.json` and `worktrees.json` stay
//! out of reach), plus the git mounts of S6.8. It is capped (memory, pids), never privileged,
//! never on the host network: Ducky reaches its servers through the relay (S3.6).
//!
//! The caller runs S6.1's `ensure_ready()` first and hands the engine in. Blocks: call from
//! `spawn_blocking`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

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

const TIMEOUT: Duration = Duration::from_secs(120);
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
    /// S6.8's git mounts as `-v` values (`mounts::git_mounts(sandbox)` mapped by `Mount::volume`).
    pub git: Vec<String>,
}

impl BoxSpec<'_> {
    /// Every `-v` value: the sandbox folders one by one, then the git mounts.
    pub fn volumes(&self) -> Vec<String> {
        let folders = FOLDERS.iter().map(|(name, read_only)| {
            format!("{}:{BOX_ROOT}/{name}{}", self.sandbox.join(name).to_string_lossy(), if *read_only { ":ro" } else { "" })
        });
        folders.chain(self.git.iter().cloned()).collect()
    }
}

/// The [`MOUNTS_LABEL`] value: the same fingerprint as S6.8's `mounts::label`.
pub fn mounts_label(volumes: &[String]) -> String {
    Sha256::digest(volumes.join("\n").as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The `podman run` arguments that make the box from `image`.
pub fn run_args(spec: &BoxSpec, image: &str) -> Vec<String> {
    let volumes = spec.volumes();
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
        "--userns=keep-id".into(),
        "--memory".into(),
        format!("{}m", spec.memory_mb),
        "--pids-limit".into(),
        PIDS_LIMIT.to_string(),
        "--security-opt".into(),
        "no-new-privileges".into(),
    ];
    for volume in volumes {
        args.extend(["-v".to_string(), volume]);
    }
    args.extend(["-w".to_string(), format!("{BOX_ROOT}/work"), image.to_string(), "sleep".into(), "infinity".into()]);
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
    let image = match image::ensure_box_image(engine)? {
        BoxImage::SettingUp => return Ok(BoxReady::SettingUp),
        BoxImage::Ready(tag) => tag,
    };
    let name = box_name(spec.conv_id);
    let want = mounts_label(&spec.volumes());
    let format = format!("{{{{.State.Running}}}} {{{{index .Config.Labels \"{MOUNTS_LABEL}\"}}}} {{{{index .Config.Labels \"{IMAGE_LABEL}\"}}}}");
    let seen = podman(engine, &["container", "inspect", "--format", &format, &name])?;
    if seen.exit_code == 0 {
        let said = String::from_utf8_lossy(&seen.stdout);
        let words: Vec<&str> = said.split_whitespace().collect();
        let same = words.get(1) == Some(&want.as_str()) && words.get(2) == Some(&image.as_str());
        if same && words.first() == Some(&"true") {
            return Ok(BoxReady::Ready(name));
        }
        if same {
            ok(podman(engine, &["start", &name])?, "started")?;
            return Ok(BoxReady::Ready(name));
        }
        ok(podman(engine, &["rm", "-f", &name])?, "replaced")?;
    }
    let args = run_args(spec, &image);
    ok(podman(engine, &args.iter().map(String::as_str).collect::<Vec<_>>())?, "made")?;
    Ok(BoxReady::Ready(name))
}

/// Remove the chat's box. A box already gone counts as removed. The caller resolves the exact
/// owned disposable box first (S6.17).
pub fn remove_box(engine: &dyn Commands, conv_id: &str) -> Result<(), String> {
    ok(podman(engine, &["rm", "-f", "--ignore", &box_name(conv_id)])?, "removed")
}

fn podman(engine: &dyn Commands, args: &[&str]) -> Result<JobResult, String> {
    let op = OperationKey(format!("box:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec {
        program: "podman".into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        timeout: TIMEOUT,
    };
    engine.run(&op, &OwnerKey::new("ducky", "box"), &job).map_err(|e| e.to_string())
}

fn ok(out: JobResult, what: &str) -> Result<(), String> {
    if out.exit_code == 0 {
        return Ok(());
    }
    let text = |b: &[u8]| String::from_utf8_lossy(b).lines().map(str::trim).filter(|l| !l.is_empty()).last().map(String::from);
    let line = text(&out.stderr).or_else(|| text(&out.stdout)).unwrap_or_else(|| format!("exit code {}", out.exit_code));
    Err(format!("The sandbox box could not be {what}: {line}"))
}

#[cfg(test)]
mod tests {
    use super::super::contracts::VmResult;
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Scripted Podman with one box: absent, or (running, mounts label, image label).
    struct Podman {
        state: Mutex<Option<(bool, String, String)>>,
        jobs: Mutex<Vec<Vec<String>>>,
    }

    impl Podman {
        fn new(state: Option<(bool, String, String)>) -> Self {
            Self { state: Mutex::new(state), jobs: Mutex::new(Vec::new()) }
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
            match a[0] {
                "container" => match &*state {
                    Some((running, mounts, image)) => done(0, format!("{running} {mounts} {image}\n")),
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
                "run" => done(0, "abc123\n".into()),
                _ => done(0, String::new()),
            }
        }
    }

    fn spec(sandbox: &Path) -> BoxSpec<'_> {
        BoxSpec { conv_id: "chat-1", sandbox, memory_mb: 4096, git: Vec::new() }
    }

    fn current(spec: &BoxSpec) -> (String, String) {
        (mounts_label(&spec.volumes()), image::box_image())
    }

    #[test]
    fn a_box_mounts_the_work_folders_never_the_root() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let args = run_args(&spec(&root), "ducky-box:000000000000");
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

    #[test]
    fn a_box_is_capped_and_never_privileged() {
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let args = run_args(&spec(&root), "ducky-box:000000000000");
        let joined = args.join(" ");
        assert!(joined.contains("--memory 4096m"));
        assert!(joined.contains("--pids-limit 2048"));
        assert!(joined.contains("--security-opt no-new-privileges"));
        assert!(joined.contains("--userns=keep-id"));
        assert!(joined.contains("--name ducky-chat-1"));
        assert!(joined.contains("--label ducky.chat=chat-1"));
        assert!(!joined.contains("--privileged"));
        assert!(!args.iter().any(|a| a.starts_with("--network") || a.starts_with("--net=")), "the default network only");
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
    fn a_stopped_box_is_started_not_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image) = current(&spec(&root));
        let podman = Podman::new(Some((false, mounts, image)));
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "start"]);
        // Running now: nothing more to do.
        assert_eq!(ensure_box(&podman, &spec(&root)), Ok(BoxReady::Ready("ducky-chat-1".into())));
        assert_eq!(podman.verbs(), ["container", "start", "container"]);
    }

    #[test]
    fn a_box_with_other_mounts_or_an_old_image_is_made_again() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = PathBuf::from("/data/sandboxes/chat-1");
        let (mounts, image) = current(&spec(&root));
        for stale in [(true, "0000".to_string(), image.clone()), (true, mounts.clone(), "ducky-box:old".to_string())] {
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
