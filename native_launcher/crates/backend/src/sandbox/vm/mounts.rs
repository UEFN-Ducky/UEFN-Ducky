//! Git worktrees in the VM box (S6.8): a worktree's `.git` lives in the person's repo, outside
//! the sandbox folders, so the box sees it only through these mounts, with S3.2's limits.
//!
//! Repo n's `.git` is mounted read-only at `/repo-git/<n>`, then its `objects`, `refs`,
//! `logs`, `lfs` and each recorded `worktrees/<name>` read-write over it. Two worktrees of
//! one repo share one `/repo-git/<n>`. A worktree's `.git` file names a host path, so git
//! in the box is pointed at the mount with `GIT_DIR` / `GIT_COMMON_DIR` ([`git_env`]).
//!
//! `ensure_box` labels the box `ducky.mounts=<`[`label`]`>` and makes it again when
//! [`needs_new_box`] says the list changed (a worktree made after the box). Fetch and push
//! still run in the project, on the PC (S3.10). Touches the disk: call it from `spawn_blocking`.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::super::{file_sync, gitops};

/// Where repo n's `.git` appears in the box.
pub const GIT_ROOT: &str = "/repo-git";
/// The box label holding [`label`] of the mounts it was made with.
pub const LABEL_KEY: &str = "ducky.mounts";
/// Where, with WSL automount off (S6.2), each repo's `.git` is mounted into the machine first.
pub const MACHINE_GIT_ROOT: &str = "/mnt/ducky-git";

/// One bind mount: `source` (a PC path, or a machine path after [`in_machine`]) at `guest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub source: String,
    pub guest: String,
    pub read_only: bool,
}

impl Mount {
    /// The `podman run -v` value.
    pub fn volume(&self) -> String {
        format!("{}:{}{}", self.source, self.guest, if self.read_only { ":ro" } else { "" })
    }
}

/// Each repo's `.git` once, in the order its first worktree was recorded, with its worktrees.
fn repos(sandbox: &Path) -> Vec<(PathBuf, Vec<gitops::Checked>)> {
    let mut out: Vec<(PathBuf, Vec<gitops::Checked>)> = Vec::new();
    for checked in gitops::checked_worktrees(sandbox) {
        match out.iter_mut().find(|(git_dir, _)| *git_dir == checked.git_dir) {
            Some((_, trees)) => trees.push(checked),
            None => out.push((checked.git_dir.clone(), vec![checked])),
        }
    }
    out
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The mounts `sandbox`'s worktrees need, read-only parent first so the writable parts sit over it.
pub fn git_mounts(sandbox: &Path) -> Vec<Mount> {
    let mut out = Vec::new();
    for (n, (git_dir, trees)) in repos(sandbox).into_iter().enumerate() {
        let root = format!("{GIT_ROOT}/{n}");
        let mount = |source: &Path, guest: String, read_only| Mount { source: source.to_string_lossy().into_owned(), guest, read_only };
        out.push(mount(&git_dir, root.clone(), true));
        for part in gitops::SHARED_RW.iter().filter(|part| git_dir.join(part).is_dir()) {
            out.push(mount(&git_dir.join(part), format!("{root}/{part}"), false));
        }
        for checked in &trees {
            out.push(mount(&checked.entry, format!("{root}/worktrees/{}", name_of(&checked.entry)), false));
        }
    }
    out
}

/// What git in the box needs when a terminal, an app or Ducky's own git starts in `cwd` (a PC
/// path): `GIT_DIR`, `GIT_COMMON_DIR` and `GIT_WORK_TREE` for the worktree holding `cwd`,
/// nothing anywhere else. `guest_of` maps a sandbox folder to its path in the box (S6.4).
pub fn git_env(sandbox: &Path, cwd: &Path, guest_of: &dyn Fn(&Path) -> Option<String>) -> Vec<(String, String)> {
    let cwd = super::super::paths::norm(cwd);
    for (n, (_, trees)) in repos(sandbox).into_iter().enumerate() {
        let Some(checked) = trees.iter().find(|checked| cwd.starts_with(&checked.tree)) else { continue };
        let Some(work_tree) = guest_of(&checked.tree) else { return Vec::new() };
        let root = format!("{GIT_ROOT}/{n}");
        return vec![
            ("GIT_DIR".into(), format!("{root}/worktrees/{}", name_of(&checked.entry))),
            ("GIT_COMMON_DIR".into(), root),
            // With GIT_DIR set, git takes the cwd as the top of the work tree unless told.
            ("GIT_WORK_TREE".into(), work_tree),
        ];
    }
    Vec::new()
}

/// A short fingerprint of the mount list, the box's [`LABEL_KEY`] value.
pub fn label(mounts: &[Mount]) -> String {
    let joined = mounts.iter().map(Mount::volume).collect::<Vec<_>>().join("\n");
    Sha256::digest(joined.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// The box labelled `current` (None: no label, or no box) must be made again for `mounts`.
pub fn needs_new_box(current: Option<&str>, mounts: &[Mount]) -> bool {
    current != Some(label(mounts).as_str())
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// With WSL automount off (S6.2): the shell commands that mount each repo's `.git` into the
/// machine (`podman machine ssh <name> -- sh -c <command>`), and `mounts` with their sources
/// moved to those machine paths. Every git mount lies under its repo's read-only root.
pub fn in_machine(mounts: &[Mount]) -> (Vec<String>, Vec<Mount>) {
    let mut commands = Vec::new();
    let mut moved = Vec::new();
    let mut roots: Vec<(String, String)> = Vec::new(); // (PC source of a repo root, its machine path)
    for mount in mounts {
        if mount.read_only {
            let at = format!("{MACHINE_GIT_ROOT}/{}", roots.len());
            commands.push(format!("sudo mkdir -p {at} && sudo mount -t drvfs {} {at}", sh_quote(&mount.source)));
            roots.push((mount.source.clone(), at));
        }
        // Text, not `Path`: these are Windows paths, and the tests also run on Linux.
        let under = |pc: &str| mount.source.strip_prefix(pc).filter(|rest| rest.is_empty() || rest.starts_with(['\\', '/']));
        let Some((rest, at)) = roots.iter().rev().find_map(|(pc, at)| under(pc).map(|rest| (rest.trim_start_matches(['\\', '/']).replace('\\', "/"), at.clone()))) else {
            continue; // ponytail: git_mounts always puts a repo's read-only root first, so this never drops one
        };
        let source = if rest.is_empty() { at } else { format!("{at}/{rest}") };
        moved.push(Mount { source, ..mount.clone() });
    }
    (commands, moved)
}

/// A bind of `path` inside a synced folder: the volume that holds its copy and the path in it.
/// None: the folder isn't synced, so the bind stays as it is. Waits for the folder's first
/// copy (`file_sync::copy_of`): call it from `spawn_blocking`.
pub fn synced(path: &Path) -> Option<(String, String)> {
    file_sync::copy_of(path)
}

/// Podman's arguments for a lone container's bind of the PC folder `source` at `target`: the
/// synced copy when there is one, else the bind as it always was.
pub fn bind_args(source: &str, target: &str, read_only: bool) -> [String; 2] {
    // `--mount` separates its fields with commas, so a path with one keeps the plain bind.
    let plain = |text: &str| !text.contains([',', '"']);
    match synced(Path::new(source)).filter(|(_, sub)| plain(sub) && plain(target)) {
        Some((volume, sub)) => {
            let ro = if read_only { ",ro=true" } else { "" };
            ["--mount".into(), format!("type=volume,source={volume},destination={target},subpath={sub}{ro}")]
        }
        None => ["-v".into(), format!("{source}:{target}{}", if read_only { ":ro" } else { "" })],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};
    use crate::sandbox::paths;

    fn temp_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-vm-git-{tag}-{}", crate::api::uuid4()))
    }

    fn guests(mounts: &[Mount]) -> Vec<(&str, bool)> {
        mounts.iter().map(|mount| (mount.guest.as_str(), mount.read_only)).collect()
    }

    #[test]
    fn a_worktrees_git_is_mounted_read_only_with_its_writable_parts() {
        let base = temp_base("ro");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        let mounts = git_mounts(&sandbox);
        assert_eq!(mounts[0].source, paths::norm(&repo.join(".git")).to_string_lossy());
        let got = guests(&mounts);
        assert_eq!(got[0], ("/repo-git/0", true));
        for part in ["objects", "refs", "logs", "worktrees/wt"] {
            assert!(got.contains(&(format!("/repo-git/0/{part}").as_str(), false)), "{part}: {got:?}");
        }
        assert!(got.iter().all(|(guest, ro)| *ro || !guest.contains("hooks") && !guest.ends_with("config")), "{got:?}");
        assert!(mounts[0].volume().ends_with(":/repo-git/0:ro"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn git_is_pointed_at_the_mount_only_inside_its_worktree() {
        let base = temp_base("env");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        let guest_of = |_: &Path| Some("/sandbox/work/wt".to_string());
        let env = git_env(&sandbox, &tree.join("src"), &guest_of);
        assert!(env.contains(&("GIT_DIR".into(), "/repo-git/0/worktrees/wt".into())), "{env:?}");
        assert!(env.contains(&("GIT_COMMON_DIR".into(), "/repo-git/0".into())));
        assert!(env.contains(&("GIT_WORK_TREE".into(), "/sandbox/work/wt".into())));
        assert_eq!(git_env(&sandbox, &sandbox.join("work"), &guest_of), Vec::new());
        assert_eq!(git_env(&sandbox, &repo, &guest_of), Vec::new());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_new_worktree_makes_the_box_again_once() {
        let base = temp_base("label");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        let before = label(&git_mounts(&sandbox));
        assert!(!needs_new_box(Some(&before), &git_mounts(&sandbox)));
        record_rows(&sandbox, &[(&repo, &tree)]);
        assert!(needs_new_box(Some(&before), &git_mounts(&sandbox)), "the new worktree changes the mounts");
        let after = label(&git_mounts(&sandbox));
        assert!(!needs_new_box(Some(&after), &git_mounts(&sandbox)), "and only once");
        assert!(needs_new_box(None, &git_mounts(&sandbox)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn two_worktrees_of_one_repo_share_one_mount() {
        let base = temp_base("two");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        let second = sandbox.join("work").join("wt2");
        run_git(&["worktree", "add", "-q", "--detach", &second.to_string_lossy(), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &tree), (&repo, &second)]);
        let mounts = git_mounts(&sandbox);
        let got = guests(&mounts);
        assert_eq!(got.iter().filter(|(_, ro)| *ro).count(), 1, "{got:?}");
        assert!(got.iter().all(|(guest, _)| guest.starts_with("/repo-git/0")), "{got:?}");
        assert!(got.contains(&("/repo-git/0/worktrees/wt", false)) && got.contains(&("/repo-git/0/worktrees/wt2", false)), "{got:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A sandbox folder with `web/src` in it, `web` synced.
    fn synced_web(tag: &str, filled: bool) -> (PathBuf, std::sync::Arc<file_sync::Synced>) {
        let base = temp_base(tag);
        std::fs::create_dir_all(base.join("web/src")).unwrap();
        std::fs::create_dir_all(base.join("website")).unwrap();
        std::fs::write(base.join("web/one.conf"), "x").unwrap();
        let sync = file_sync::synced_for_test(&base.join("web"), filled);
        (base, sync)
    }

    /// Answers the rounds a mount asks for, until the test is over.
    fn play(sync: &std::sync::Arc<file_sync::Synced>, error: &'static str) {
        let sync = std::sync::Arc::clone(sync);
        std::thread::spawn(move || {
            for _ in 0..500 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                if sync.is_asked() {
                    sync.finish(error);
                }
            }
        });
    }

    #[test]
    fn a_sub_folder_uses_the_same_volume() {
        let (base, sync) = synced_web("sub", true);
        play(&sync, "");
        let volume = sync.volume().to_string();
        assert_eq!(synced(&base.join("web")), Some((volume.clone(), "files".into())));
        assert_eq!(synced(&base.join("web/src")), Some((volume.clone(), "files/src".into())));
        let source = base.join("web/src").to_string_lossy().into_owned();
        assert_eq!(bind_args(&source, "/app", true), ["--mount".to_string(), format!("type=volume,source={volume},destination=/app,subpath=files/src,ro=true")]);
        // One file, and a folder left out of the copy, are bound from the PC.
        assert_eq!(synced(&base.join("web/one.conf")), None);
        std::fs::write(base.join("web/.syncignore"), "src\n").unwrap();
        assert_eq!(synced(&base.join("web/src")), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn off_changes_no_mount() {
        let (base, sync) = synced_web("off", true);
        play(&sync, "");
        // The folder around it and one whose name only starts the same are not synced.
        for folder in [base.clone(), base.join("website")] {
            assert_eq!(synced(&folder), None);
            let source = folder.to_string_lossy().into_owned();
            assert_eq!(bind_args(&source, "/app", false), ["-v".to_string(), format!("{source}:/app")]);
            assert_eq!(bind_args(&source, "/app", true)[1], format!("{source}:/app:ro"));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_first_fill_is_waited_for() {
        let (base, sync) = synced_web("fill", false);
        let (web, done) = (base.join("web"), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let seen = std::sync::Arc::clone(&done);
        let mount = std::thread::spawn(move || {
            let out = synced(&web);
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            out
        });
        let began = std::time::Instant::now();
        while !sync.is_asked() {
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "nobody asked in 30 s");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst), "the first copy is not whole yet");
        sync.finish("");
        assert_eq!(mount.join().unwrap(), Some((sync.volume().to_string(), "files".into())));
        let _ = std::fs::remove_dir_all(&base);
        // A first copy that failed: the folder is bound from the PC, never a half copy.
        let (base, sync) = synced_web("fail", false);
        play(&sync, "the disk is full");
        assert_eq!(synced(&base.join("web")), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_arrives_whole() {
        // Unpacked beside the copy, then renamed into it: no other write names the copy.
        assert!(file_sync::UNPACK.contains("tar -C /v/stage ") && !file_sync::UNPACK.contains("tar -C /v/files"));
        assert!(file_sync::PLACE.contains(r#"rename "$s/f/$p", $t"#));
        assert!(!file_sync::PLACE.contains(">\"") && !file_sync::PLACE.contains("syswrite"));
        // Containers see `files` only, never what is still arriving.
        let (base, sync) = synced_web("whole", true);
        play(&sync, "");
        assert!(synced(&base.join("web")).unwrap().1.starts_with("files"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn with_automount_off_each_repo_is_mounted_into_the_machine_first() {
        let mounts = [
            Mount { source: r"c:\repo\.git".into(), guest: "/repo-git/0".into(), read_only: true },
            Mount { source: r"c:\repo\.git\objects".into(), guest: "/repo-git/0/objects".into(), read_only: false },
            Mount { source: r"c:\it's\.git".into(), guest: "/repo-git/1".into(), read_only: true },
        ];
        let (commands, moved) = in_machine(&mounts);
        assert_eq!(commands[0], r"sudo mkdir -p /mnt/ducky-git/0 && sudo mount -t drvfs 'c:\repo\.git' /mnt/ducky-git/0");
        assert!(commands[1].contains(r"'c:\it'\''s\.git'"), "{commands:?}");
        let sources: Vec<_> = moved.iter().map(|mount| mount.source.as_str()).collect();
        assert_eq!(sources, ["/mnt/ducky-git/0", "/mnt/ducky-git/0/objects", "/mnt/ducky-git/1"]);
    }
}
