//! The image every VM sandbox box starts from (S6.9): git, nc, curl and
//! certificates baked in once, so a box starts in seconds without the network.
//! The tag follows the recipe's hash, so a changed recipe builds a new image.
//! One recipe per Linux OS (OS1): Debian (the default, `box.Containerfile`),
//! Ubuntu, Fedora and Alpine, each pinned to its multi-arch index digest.

use super::contracts::{Commands, JobSpec, OperationKey, OwnerKey};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Debian's recipe, built inside the VM by Podman.
pub const RECIPE: &str = include_str!("../box.Containerfile");

const REPO: &str = "ducky-box";
const BUILD_TIMEOUT: Duration = Duration::from_secs(900);
const QUICK_TIMEOUT: Duration = Duration::from_secs(60);

/// One Linux OS a sandbox box can run.
#[derive(Debug, PartialEq, Eq)]
pub struct BoxOs {
    pub id: &'static str,
    pub label: &'static str,
    /// The `FROM` image, pinned to its multi-arch index digest.
    pub from: &'static str,
    /// The `RUN` line that installs bash, CA certificates, curl, git, nc and ps.
    pub install: &'static str,
    /// `"apt"`, `"dnf"` or `"apk"`.
    pub packages: &'static str,
}

const APT: &str = "apt-get update && apt-get install -y --no-install-recommends bash ca-certificates curl git netcat-openbsd procps && rm -rf /var/lib/apt/lists/*";

/// Digests read from Docker Hub on 2026-12-13 (OCI image index, x64 and ARM64).
pub const BOX_OSES: &[BoxOs] = &[
    BoxOs {
        id: "debian",
        label: "Debian (stable)",
        from: "docker.io/library/debian:stable-slim@sha256:a64d9dbf633e2a2503afac76be521dc25d9b5765150b30d31a3914d4ae969cab",
        install: APT,
        packages: "apt",
    },
    BoxOs {
        id: "ubuntu",
        label: "Ubuntu 24.04",
        from: "docker.io/library/ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391",
        install: APT,
        packages: "apt",
    },
    BoxOs {
        id: "fedora",
        label: "Fedora 45",
        from: "docker.io/library/fedora:45@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c",
        install: "dnf install -y bash ca-certificates curl git nmap-ncat procps-ng && dnf clean all",
        packages: "dnf",
    },
    BoxOs {
        id: "alpine",
        label: "Alpine 3.25",
        from: "docker.io/library/alpine:3.25@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc",
        install: "apk add --no-cache bash ca-certificates curl git netcat-openbsd procps",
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
         FROM {}\nRUN {}\nWORKDIR /sandbox/work\n",
        os.from, os.install
    )
}

/// One build at a time across every OS; everyone else gets "setting up" meanwhile.
// ponytail: one global build slot also spares the VM; per-OS slots if people build several at once.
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

/// `tag` (without `localhost/`) is a box image of `os`.
fn is_os_tag(tag: &str, os: &BoxOs) -> bool {
    let Some(rest) = tag.strip_prefix("ducky-box:") else { return false };
    match os.id {
        "debian" => rest.len() == 12 && rest.chars().all(|c| c.is_ascii_hexdigit()),
        id => rest.strip_prefix(id).is_some_and(|r| r.starts_with('-')),
    }
}

/// Debian's box image ([`ensure_box_image_for`]).
pub fn ensure_box_image(engine: &dyn Commands) -> Result<BoxImage, String> {
    ensure_box_image_for(engine, debian())
}

/// Make sure `os`'s box image exists in the VM, building it the first time.
/// Errors are the person-facing sentence; nothing is remembered, so the next
/// call tries the build again.
pub fn ensure_box_image_for(engine: &dyn Commands, os: &BoxOs) -> Result<BoxImage, String> {
    let tag = box_image_for(os);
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
    let recipe = recipe_for(os);
    let built = run(engine, "write", "sh", &["-c", write, "sh", &dir, &recipe], QUICK_TIMEOUT)
        .and_then(|(code, last)| if code == 0 { Ok(()) } else { Err(last) })
        .and_then(|()| run(engine, "build", "podman", &["build", "-t", &tag, &dir], BUILD_TIMEOUT))
        .and_then(|(code, last)| if code == 0 { Ok(()) } else { Err(last) });
    let _ = run(engine, "cleanup", "rm", &["-rf", &dir], QUICK_TIMEOUT);
    built.map_err(failed)?;

    remove_older(engine, os, &tag);
    Ok(BoxImage::Ready(tag))
}

/// Best effort: an old image of the same OS left behind only costs disk until next time.
fn remove_older(engine: &dyn Commands, os: &BoxOs, keep: &str) {
    let list = ["images", "--format", "{{.Repository}}:{{.Tag}}", "--filter", "reference=ducky-box"];
    let Ok(out) = job(engine, "list", "podman", &list, QUICK_TIMEOUT) else { return };
    for name in String::from_utf8_lossy(&out.stdout).lines().map(str::trim) {
        let bare = name.strip_prefix("localhost/").unwrap_or(name);
        if is_os_tag(bare, os) && bare != keep {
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
    fn an_unknown_os_is_none() {
        assert_eq!(box_os("windows"), None);
        assert_eq!(box_os("Ubuntu"), None);
        assert!(box_os("alpine").is_some());
    }
}
