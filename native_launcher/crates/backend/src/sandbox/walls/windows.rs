//! Windows walls rules (S3.1, S1.18e): the folder and network lists MXC's ProcessContainer
//! enforces for one sandbox.
//!
//! The person's profile and Ducky's own data are denied as a whole (S1.1: no ACL is changed,
//! a bad policy is an error, never an unwalled run). With native walls each sandbox sits on
//! its own drive letter (`walls::drives`, S1.18): a list rule covers its whole subtree, so the
//! only listed folders are the sandbox itself, `<S>:\` and its real path; nothing above it.
//! Rules are path strings and git, libgit2, uv and pip resolve to the real path, so every
//! grant is written both ways. Pure: the caller passes the letters, the profile and the
//! person's Allow for local servers, so this branch runs and is tested on any OS.
//!
//! Not measured by S1.1: folders already open to ALL APPLICATION PACKAGES. S9.2 checks it.

use std::path::{Path, PathBuf};

use super::super::paths;
use super::drives::spell;
use super::{Loopback, Policy, POLICY_VERSION};

/// The sandbox folders its programs write.
const WORK_FOLDERS: [&str; 5] = ["work", "downloads", "home", "appdata", "temp"];

/// The drive letters `walls::drives` leased for one walled run: the sandbox's own, the shared
/// tools letter, and the shared build letter when this sandbox builds in the shared target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Letters {
    pub sandbox: char,
    pub tools: char,
    pub build: Option<char>,
}

/// Loopback from the person's Allow for this sandbox (S3.13). Open loopback lets every local
/// port of the PC answer and Windows then ignores port blocks, so only the person opens it.
pub fn win_loopback(local_servers: bool) -> Loopback {
    if local_servers {
        Loopback::Open
    } else {
        Loopback::Closed
    }
}

/// `path` as Windows spells it in full, when that differs: no 8.3 short names (`RUNNER~1`), no
/// drive letter from `subst`. A program that finds its helpers through its own resolved folder
/// runs them by this spelling: llvm-mingw's clang starts `ld.lld` from it, and a rule written
/// only as `C:\Users\RUNNER~1\...` or `T:\...` never matches `C:\Users\runneradmin\...`.
/// Same folder, so never a wider grant. `None` off Windows or for a folder not made yet.
fn long_name(path: &Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let full = std::fs::canonicalize(path).ok()?;
    let text = full.to_string_lossy();
    // `\\?\UNC\server\share` stays as given: a share has no short names to undo.
    let plain = PathBuf::from(text.strip_prefix(r"\\?\").filter(|rest| !rest.starts_with(r"UNC\"))?);
    (plain.to_string_lossy().to_lowercase() != path.to_string_lossy().to_lowercase()).then_some(plain)
}

/// One sandbox's Windows rules without drive letters (no native walls yet): real paths only.
pub fn win_rules(sandbox: &Path, profile: &Path, toolchains: &[PathBuf], container: &str, local_servers: bool) -> Policy {
    win_rules_on(sandbox, profile, toolchains, container, local_servers, None)
}

/// One sandbox's Windows rules. `profile` is the real `%USERPROFILE%`, `toolchains` S2.8's
/// `toolchains()` list, `local_servers` the person's Allow (S3.13), read by the caller;
/// `letters` the leased drive letters, every grant then written on the letter and as the real path.
pub fn win_rules_on(
    sandbox: &Path,
    profile: &Path,
    toolchains: &[PathBuf],
    container: &str,
    local_servers: bool,
    letters: Option<Letters>,
) -> Policy {
    let on = |letter: Option<char>, root: &Path, path: PathBuf| -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = letter.map(|l| spell(l, root, &path)).into_iter().filter(|p| *p != path).collect();
        out.extend(long_name(&path));
        out.push(path);
        out
    };
    let s = letters.map(|l| l.sandbox);
    let mut rw: Vec<PathBuf> = WORK_FOLDERS.iter().flat_map(|sub| on(s, sandbox, sandbox.join(sub))).collect();
    // S3.11: the shared target only for a sandbox holding a worktree; never cargo_target_root().
    let build = paths::build_folder(sandbox);
    let build_letter = letters.and_then(|l| l.build).filter(|_| build == paths::cargo_target_root());
    for dir in match build_letter {
        Some(b) => on(Some(b), &paths::cargo_target_root(), build),
        None => on(s, sandbox, build),
    } {
        if !rw.contains(&dir) {
            rw.push(dir);
        }
    }
    // ponytail: no grant for Ducky's own exe folder; S3.6b built no supervisor to need it.
    let tools = paths::tools_root();
    let mut ro = on(letters.map(|l| l.tools), &tools, tools.clone());
    ro.extend(on(s, sandbox, sandbox.join("logs")));
    for dir in toolchains {
        ro.extend(long_name(dir));
        ro.push(dir.clone());
    }
    Policy {
        v: POLICY_VERSION,
        container: container.into(),
        rw,
        ro,
        deny: vec![profile.to_path_buf(), crate::app_data_dir()],
        // Listed, not writable: its manifest.json, worktrees.json and .last_used stay Ducky's.
        // Never a folder above it: a list rule shows the whole subtree (S1.18).
        list: on(s, sandbox, sandbox.to_path_buf()),
        egress: true,
        lan: false,
        loopback: win_loopback(local_servers),
        deny_ports: vec![],
        windows: true,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::policy::request;
    use super::super::{fixtures::command, Os};
    use super::*;

    const PROFILE: &str = r"C:\Users\person";

    fn sbx(chat: &str) -> PathBuf {
        paths::root().join(chat)
    }

    fn rules(local_servers: bool) -> Policy {
        win_rules(
            &sbx("chatX"),
            Path::new(PROFILE),
            &[PathBuf::from(r"C:\Users\person\.rustup\toolchains\stable")],
            "ducky-sbx-chatX",
            local_servers,
        )
    }

    fn grants(p: &Policy) -> impl Iterator<Item = &PathBuf> {
        p.rw.iter().chain(&p.ro).chain(&p.list)
    }

    #[test]
    fn the_five_work_folders_are_writable_and_logs_is_read_only() {
        let p = rules(false);
        let s = sbx("chatX");
        for sub in ["work", "downloads", "home", "appdata", "temp"] {
            assert!(p.rw.contains(&s.join(sub)), "{sub} not writable");
        }
        assert!(p.rw.contains(&paths::build_folder(&s)));
        assert!(!p.rw.contains(&paths::cargo_target_root()), "no worktree here, so no shared target");
        assert!(!p.rw.iter().any(|g| s.join("logs").starts_with(g)), "logs is writable");
        for ro in [s.join("logs"), paths::tools_root(), r"C:\Users\person\.rustup\toolchains\stable".into()] {
            assert!(p.ro.contains(&ro), "{ro:?} not readable");
        }
    }

    #[test]
    fn the_sandbox_root_is_listed_and_its_own_files_are_not_writable() {
        let p = rules(false);
        let s = sbx("chatX");
        assert_eq!(p.list, vec![s.clone()]);
        for own in ["manifest.json", "worktrees.json", ".last_used"] {
            let f = s.join(own);
            assert!(!p.rw.iter().chain(&p.ro).any(|g| f.starts_with(g)), "{own} is granted");
        }
    }

    #[test]
    fn the_profile_and_ducky_data_are_denied_while_this_sandbox_is_granted() {
        let p = rules(false);
        assert_eq!(p.deny, vec![PathBuf::from(PROFILE), crate::app_data_dir()]);
        let s = sbx("chatX");
        assert!(p.rw.contains(&s.join("work")));
        // Windows keeps its sandboxes outside Ducky's data (S1.18); elsewhere the grant lies
        // inside the denied parent. Either way, nothing else of Ducky's data is granted.
        let data = crate::app_data_dir();
        if !cfg!(windows) {
            assert!(s.join("work").starts_with(&data), "the grant lies inside the denied parent");
        }
        for g in grants(&p).filter(|g| g.starts_with(&data)) {
            assert!(g.starts_with(&s) || g.starts_with(paths::tools_root()), "{g:?} opens Ducky's data");
        }
        // No grant opens a denied folder or one of its parents as a whole.
        for d in &p.deny {
            assert!(grants(&p).all(|g| !d.starts_with(g)), "{d:?} is granted whole");
        }
    }

    #[test]
    fn another_chats_sandbox_is_in_no_list() {
        let p = rules(false);
        let other = sbx("chatY");
        for g in grants(&p) {
            assert!(!other.starts_with(g) && !g.starts_with(&other), "{g:?} reaches chatY");
        }
        assert!(!p.container.contains("chatY"));
    }

    #[test]
    fn loopback_is_closed_unless_the_person_allowed_local_servers() {
        assert_eq!(rules(false).loopback, Loopback::Closed);
        assert_eq!(rules(true).loopback, Loopback::Open);
        // Open loopback ignores port blocks on Windows, so there are none to ignore.
        for p in [rules(false), rules(true)] {
            assert!(p.deny_ports.is_empty());
            assert!(request(Os::Windows, &p, &command()).is_ok());
        }
    }

    #[test]
    fn the_home_network_is_off_either_way() {
        for p in [rules(false), rules(true)] {
            assert!(p.egress && !p.lan);
        }
    }

    #[test]
    fn the_clipboard_and_input_injection_are_off() {
        let p = rules(false);
        assert!(p.windows);
        let ui = request(Os::Windows, &p, &command()).unwrap().ui.unwrap();
        assert!(!ui.disable && !ui.allow_input_injection);
        assert_eq!(ui.clipboard, mxc_sdk::v1::ClipboardPolicy::None);
    }

    // ---- the drive-letter layout (S1.18e) ----

    const LAID_OUT: &str = r"C:\ProgramData\UEFN-Ducky-S-1-5-21-1\sandboxes\abc";
    const LETTERS: Letters = Letters { sandbox: 'S', tools: 'T', build: None };

    fn lettered() -> Policy {
        win_rules_on(
            Path::new(LAID_OUT),
            Path::new(PROFILE),
            &[PathBuf::from(r"C:\ProgramData\UEFN-Ducky-S-1-5-21-1\tools\rustup")],
            "ducky-sbx-abc",
            false,
            Some(LETTERS),
        )
    }

    #[test]
    fn no_rule_lists_a_folder_above_the_sandbox() {
        let p = lettered();
        let sandbox = PathBuf::from(LAID_OUT);
        let drive = spell('S', &sandbox, &sandbox);
        assert_eq!(p.list, vec![drive.clone(), sandbox.clone()]);
        for entry in &p.list {
            assert!(*entry == drive || *entry == sandbox, "{entry:?} is not the sandbox");
        }
        if cfg!(windows) {
            assert_eq!(drive, PathBuf::from(r"S:\"));
        }
        // Without letters only the sandbox itself is listed, as before.
        assert_eq!(rules(false).list, vec![sbx("chatX")]);
    }

    #[test]
    fn writable_folders_are_granted_in_both_spellings() {
        let p = lettered();
        let sandbox = PathBuf::from(LAID_OUT);
        for sub in ["work", "downloads", "home", "appdata", "temp"] {
            let real = sandbox.join(sub);
            let on_letter = spell('S', &sandbox, &real);
            assert_ne!(on_letter, real);
            assert!(p.rw.contains(&real), "{sub} not writable as the real path");
            assert!(p.rw.contains(&on_letter), "{sub} not writable on S:");
        }
        let build = paths::build_folder(&sandbox);
        assert!(p.rw.contains(&build) && p.rw.contains(&spell('S', &sandbox, &build)));
        let logs = sandbox.join("logs");
        assert!(p.ro.contains(&logs) && p.ro.contains(&spell('S', &sandbox, &logs)));
        assert!(!p.rw.iter().any(|g| logs.starts_with(g)), "logs is writable");
        let tools = paths::tools_root();
        assert!(p.ro.contains(&tools) && p.ro.contains(&spell('T', &tools, &tools)));
        // The shared build letter is used only when the build folder is the shared target.
        let shared = win_rules_on(&sandbox, Path::new(PROFILE), &[], "c", false, Some(Letters { build: Some('B'), ..LETTERS }));
        assert!(!shared.rw.iter().any(|g| g.to_string_lossy().starts_with("B:")));
    }

    #[test]
    fn the_rules_spell_like_the_drives_module() {
        let p = lettered();
        let temp = Path::new(LAID_OUT).join("temp");
        let on_letter = super::super::drives::spell('S', Path::new(LAID_OUT), &temp);
        assert_ne!(on_letter, temp);
        assert!(p.rw.contains(&on_letter), "{on_letter:?} is not the granted spelling");
        if cfg!(windows) {
            assert_eq!(on_letter, PathBuf::from(r"S:\temp"));
        }
    }

    #[test]
    fn a_short_name_grant_is_also_written_in_full_so_clang_reaches_ld_lld() {
        assert_eq!(long_name(Path::new(r"C:\no-such-folder\ducky")), None, "a folder not made yet");
        // CI's tools folder sits under `C:\Users\RUNNER~1`; clang runs `ld.lld` by its full name.
        let short = PathBuf::from(r"C:\PROGRA~1");
        let Some(full) = long_name(&short) else {
            return eprintln!("no 8.3 names on this volume: nothing to undo");
        };
        assert_eq!(full, PathBuf::from(r"C:\Program Files"));
        let p = win_rules(&sbx("chatX"), Path::new(PROFILE), std::slice::from_ref(&short), "c", false);
        for exe in ["ld.lld.exe", "lld.exe", "aarch64-w64-mingw32-clang.exe"] {
            let linker = full.join("llvm-mingw-20261215").join("bin").join(exe);
            assert!(p.ro.iter().any(|g| linker.starts_with(g)), "{linker:?} not granted: {:?}", p.ro);
        }
        assert!(p.ro.contains(&short), "the given spelling stays");
        assert!(!p.rw.iter().any(|g| g.starts_with(&full)), "read only");
    }

    #[test]
    fn nothing_under_the_profile_is_granted() {
        let p = lettered();
        let profile = Path::new(PROFILE);
        for g in p.rw.iter().chain(&p.list) {
            assert!(!g.starts_with(profile) && !profile.starts_with(g), "{g:?} opens the profile");
        }
        for g in &p.ro {
            assert!(!g.starts_with(profile) && !profile.starts_with(g), "{g:?} opens the profile");
        }
        assert_eq!(p.deny, vec![profile.to_path_buf(), crate::app_data_dir()]);
    }
}
