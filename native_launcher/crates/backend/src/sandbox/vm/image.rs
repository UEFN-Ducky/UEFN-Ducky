//! The image every VM sandbox box starts from (S6.9): git, nc, curl and
//! certificates baked in once, so a box starts in seconds without the network.
//! The tag follows the recipe's hash, so a changed recipe builds a new image.

use super::contracts::{Commands, JobSpec, OperationKey, OwnerKey};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// The recipe, built inside the VM by Podman.
pub const RECIPE: &str = include_str!("../box.Containerfile");

const REPO: &str = "ducky-box";
const BUILD_TIMEOUT: Duration = Duration::from_secs(900);
const QUICK_TIMEOUT: Duration = Duration::from_secs(60);

/// One build at a time; everyone else gets "setting up" meanwhile.
static BUILDING: AtomicBool = AtomicBool::new(false);
/// Fresh operation keys per call: a failed build must run again, never replay.
static SEQ: AtomicU64 = AtomicU64::new(0);

// ponytail: BUILDING is process-wide; every test that reaches ensure_box_image holds this.
#[cfg(test)]
pub(crate) static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoxImage {
    /// The image is there; start boxes from this tag.
    Ready(String),
    /// Another caller is building it right now (S6.1's "setting up" answer).
    SettingUp,
}

/// `ducky-box:<first 12 hex of the recipe's SHA-256>`.
pub fn box_image() -> String {
    tag_for(RECIPE)
}

/// The recipe with LF endings: a Windows checkout (CRLF) gives the same tag
/// as macOS/Linux and writes no `\r` into the VM.
fn recipe_lf(recipe: &str) -> String {
    recipe.replace("\r\n", "\n")
}

fn tag_for(recipe: &str) -> String {
    let hash = Sha256::digest(recipe_lf(recipe).as_bytes());
    let hex: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{REPO}:{hex}")
}

/// Make sure the box image exists in the VM, building it the first time.
/// Errors are the person-facing sentence; nothing is remembered, so the next
/// call tries the build again.
pub fn ensure_box_image(engine: &dyn Commands) -> Result<BoxImage, String> {
    let tag = box_image();
    if run(engine, "exists", "podman", &["image", "exists", &tag], QUICK_TIMEOUT).map(|(c, _)| c == 0) == Ok(true) {
        return Ok(BoxImage::Ready(tag));
    }
    if BUILDING.swap(true, Ordering::AcqRel) {
        return Ok(BoxImage::SettingUp);
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            BUILDING.store(false, Ordering::Release);
        }
    }
    let _done = Done;

    let failed = |why: String| format!("The sandbox image could not be built: {why}");
    // Inside the VM, under /var/tmp: outside every sandbox's mounted folders.
    let dir = format!("/var/tmp/{}", tag.replace(':', "-"));
    let write = r#"rm -rf "$1" && mkdir -p "$1" && printf %s "$2" > "$1/Containerfile""#;
    let recipe = recipe_lf(RECIPE);
    let built = run(engine, "write", "sh", &["-c", write, "sh", &dir, &recipe], QUICK_TIMEOUT)
        .and_then(|(code, last)| if code == 0 { Ok(()) } else { Err(last) })
        .and_then(|()| run(engine, "build", "podman", &["build", "-t", &tag, &dir], BUILD_TIMEOUT))
        .and_then(|(code, last)| if code == 0 { Ok(()) } else { Err(last) });
    let _ = run(engine, "cleanup", "rm", &["-rf", &dir], QUICK_TIMEOUT);
    built.map_err(failed)?;

    remove_older(engine, &tag);
    Ok(BoxImage::Ready(tag))
}

/// Best effort: an old image left behind only costs disk until next time.
fn remove_older(engine: &dyn Commands, keep: &str) {
    let list = ["images", "--format", "{{.Repository}}:{{.Tag}}", "--filter", "reference=ducky-box"];
    let Ok(out) = job(engine, "list", "podman", &list, QUICK_TIMEOUT) else { return };
    for name in String::from_utf8_lossy(&out.stdout).lines().map(str::trim) {
        let bare = name.strip_prefix("localhost/").unwrap_or(name);
        if bare.starts_with("ducky-box:") && bare != keep {
            let _ = run(engine, "rmi", "podman", &["rmi", name], QUICK_TIMEOUT);
        }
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
    let last = |b: &[u8]| String::from_utf8_lossy(b).lines().map(str::trim).filter(|l| !l.is_empty()).last().map(String::from);
    let line = last(&out.stderr).or_else(|| last(&out.stdout)).unwrap_or_else(|| format!("exit code {}", out.exit_code));
    Ok((out.exit_code, line))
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
    }

    impl Podman {
        fn new(images: &[&str], fail_builds: u32) -> Self {
            Self {
                images: Mutex::new(images.iter().map(|s| s.to_string()).collect()),
                fail_builds: Mutex::new(fail_builds),
                jobs: Mutex::new(Vec::new()),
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
            let mut line = vec![job.program.clone()];
            line.extend(job.args.iter().cloned());
            self.jobs.lock().unwrap().push(line);
            let a: Vec<&str> = job.args.iter().map(String::as_str).collect();
            let mut images = self.images.lock().unwrap();
            match (job.program.as_str(), a.as_slice()) {
                ("podman", ["image", "exists", t]) => ok(if images.iter().any(|i| i == t) { 0 } else { 1 }, "", ""),
                ("podman", ["build", "-t", t, _]) => {
                    let mut fails = self.fail_builds.lock().unwrap();
                    if *fails > 0 {
                        *fails -= 1;
                        return ok(125, "STEP 2/3: RUN apt-get update\n", "Error: temporary failure resolving 'deb.debian.org'\n");
                    }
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
        assert_eq!(podman.count("build"), 0);
        assert_eq!(podman.jobs.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_failed_build_is_reported_and_tried_again() {
        let _s = serial();
        let podman = Podman::new(&[], 1);
        assert_eq!(
            ensure_box_image(&podman),
            Err("The sandbox image could not be built: Error: temporary failure resolving 'deb.debian.org'".into())
        );
        // The temp folder is cleaned up even after a failure.
        assert!(podman.jobs.lock().unwrap().iter().any(|j| j[0] == "rm" && j[2].starts_with("/var/tmp/ducky-box-")));
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!(podman.count("build"), 2);
    }

    #[test]
    fn older_box_images_are_removed() {
        let _s = serial();
        let podman = Podman::new(&["ducky-box:000000000000", "ducky-box:111111111111"], 0);
        assert_eq!(ensure_box_image(&podman), Ok(BoxImage::Ready(box_image())));
        assert_eq!(*podman.images.lock().unwrap(), vec![box_image()]);
    }

    #[test]
    fn a_second_caller_waits_while_one_builds() {
        let _s = serial();
        BUILDING.store(true, Ordering::Release);
        let podman = Podman::new(&[], 0);
        let answer = ensure_box_image(&podman);
        BUILDING.store(false, Ordering::Release);
        assert_eq!(answer, Ok(BoxImage::SettingUp));
        assert_eq!(podman.count("build"), 0);
    }
}
