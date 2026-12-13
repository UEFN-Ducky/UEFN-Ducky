//! Windows walls rules (S3.1): the folder and network lists MXC's ProcessContainer
//! enforces for one sandbox.
//!
//! The person's profile and Ducky's own data are denied as a whole and this sandbox's
//! folders are granted back inside them (S1.1, 13 of 13: deny the parent, re-grant the
//! child; no ACL is changed, a bad policy is an error, never an unwalled run). Everything
//! else stays closed. Pure: the caller passes the person's Allow for local servers and the
//! profile folder, so this branch runs and is tested on any OS.
//!
//! Not measured by S1.1: a list-only child (`enumeratePaths`) under a denied parent, and
//! folders already open to ALL APPLICATION PACKAGES. S9.2 checks both on a real PC.

use std::path::{Path, PathBuf};

use super::super::paths;
use super::{Loopback, Policy, POLICY_VERSION};

/// The sandbox folders its programs write.
const WORK_FOLDERS: [&str; 5] = ["work", "downloads", "home", "appdata", "temp"];

/// Loopback from the person's Allow for this sandbox (S3.13). Open loopback lets every local
/// port of the PC answer and Windows then ignores port blocks, so only the person opens it.
pub fn win_loopback(local_servers: bool) -> Loopback {
    if local_servers {
        Loopback::Open
    } else {
        Loopback::Closed
    }
}

/// One sandbox's Windows rules. `profile` is the real `%USERPROFILE%`, `toolchains` S2.8's
/// `toolchains()` list, `local_servers` the person's Allow (S3.13), read by the caller.
pub fn win_rules(
    sandbox: &Path,
    profile: &Path,
    toolchains: &[PathBuf],
    container: &str,
    local_servers: bool,
) -> Policy {
    let mut rw: Vec<PathBuf> = WORK_FOLDERS.iter().map(|sub| sandbox.join(sub)).collect();
    // S3.11: the shared target only for a sandbox holding a worktree; never cargo_target_root().
    rw.push(paths::build_folder(sandbox));
    // ponytail: no grant for Ducky's own exe folder; S3.6b built no supervisor to need it.
    let mut ro = vec![sandbox.join("logs"), paths::tools_root()];
    ro.extend(toolchains.iter().cloned());
    Policy {
        v: POLICY_VERSION,
        container: container.into(),
        rw,
        ro,
        deny: vec![profile.to_path_buf(), crate::app_data_dir()],
        // Listed, not writable: its manifest.json, worktrees.json and .last_used stay Ducky's.
        list: vec![sandbox.to_path_buf()],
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
        assert!(s.join("work").starts_with(crate::app_data_dir()), "the grant lies inside the denied parent");
        assert!(p.rw.contains(&s.join("work")));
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
}
