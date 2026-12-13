//! macOS walls (S4.1): the rules MXC's Seatbelt backend enforces with the kernel sandbox
//! on macOS 15+, no install and no admin.
//!
//! Seatbelt starts from deny-all and a denied path beats every grant under it, so these
//! rules deny no home folder (that would close the sandbox, which lives in
//! `~/Library/Application Support`); everything not granted here is already closed, which
//! is what keeps `~/.ssh` out. Pure functions: the branch runs and is tested on any OS.
//!
//! Left to others: process cleanup stays `Program::stop`'s process-group kill (Seatbelt
//! does not kill a walled child whose caller died); terminals start the shell itself
//! (`terminals/shells.rs` `resolve_shell`), never the setuid `/usr/bin/login`; window
//! capture is Windows-only (`sandbox/capture.rs`).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::super::paths;
use super::{Loopback, Policy, POLICY_VERSION};

/// The reason native walls are missing below macOS 15; the VM takes over (S6.3).
pub const NEEDS_MACOS_15: &str = "The walls need macOS 15 or newer.";

/// S1.8's answer: with host loopback denied, Seatbelt can't tell which process listens, so
/// two walled programs can't reach each other either. CI on a real Mac re-checks it (S9.4).
pub const WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED: bool = false;

/// What every process needs to start (dyld, libc, `/etc`), read-only. MXC may add these
/// itself; listing them again is harmless.
const SYSTEM_RO: &[&str] =
    &["/System", "/usr", "/bin", "/sbin", "/private/etc", "/private/var/db/dyld", "/private/var/db/timezone", "/dev"];

/// Toolchains outside the person's home (S1.8 §4), read-only.
const TOOLCHAINS_RO: &[&str] =
    &["/Library/Developer/CommandLineTools", "/Applications/Xcode.app", "/var/db/xcode_select_link", "/opt/homebrew", "/usr/local"];

/// Toolchains inside the person's home (S1.8 §4), read-only. Only `~/.cargo/bin`, never
/// `~/.cargo` (its `credentials.toml` holds registry tokens; `CARGO_HOME` points into the
/// sandbox). Caches are not here: `sandbox_env` points them into the sandbox.
const HOME_TOOLCHAINS_RO: &[&str] = &[
    ".rustup",
    ".cargo/bin",
    ".nvm",
    ".volta",
    ".pyenv",
    ".local/bin",
    ".local/share/uv",
    ".local/state/fnm_multishells",
    "Library/Application Support/fnm",
];

/// The sandbox folders its programs write: every `paths::SUBDIRS` entry but `logs`.
fn work_folders(sandbox: &Path) -> Vec<PathBuf> {
    paths::SUBDIRS.iter().filter(|sub| **sub != "logs").map(|sub| sandbox.join(sub)).collect()
}

/// Loopback from the spike answer: closed only if walled programs still reach each other
/// (then Ducky relays, S3.6); else open, with ingress allowed so Seatbelt lets
/// `localhost` through, and S2.5 guards Ducky's own server.
pub fn mac_loopback(walled_reach_each_other: bool) -> Loopback {
    if walled_reach_each_other {
        Loopback::Closed
    } else {
        Loopback::Open
    }
}

/// One sandbox's macOS rules. `toolchains` is S2.8's `toolchains()` list.
pub fn mac_rules(sandbox: &Path, home: &Path, toolchains: &[PathBuf], container: &str) -> Policy {
    let mut rw = work_folders(sandbox);
    // S3.11: the shared target only for a sandbox holding a checked worktree (build output is code).
    rw.push(paths::build_folder(sandbox));
    rw.push("/dev/null".into());
    let mut ro = vec![sandbox.join("logs"), paths::tools_root()];
    ro.extend(toolchains.iter().cloned());
    ro.extend(SYSTEM_RO.iter().chain(TOOLCHAINS_RO).map(PathBuf::from));
    ro.extend(HOME_TOOLCHAINS_RO.iter().map(|rel| home.join(rel)));
    let loopback = mac_loopback(WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED);
    Policy {
        v: POLICY_VERSION,
        container: container.into(),
        rw,
        ro,
        // ponytail: never a denied home; deny-all already closes what isn't granted.
        deny: vec![],
        list: vec![],
        egress: true,
        // Seatbelt's ingress is all-or-nothing: allowing it for loopback also lets the local
        // network reach a server on 0.0.0.0 (S8.1 tells the person).
        lan: loopback == Loopback::Open,
        loopback,
        deny_ports: vec![],
        windows: false,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    }
}

/// MXC's `seatbelt` block: a pty for nested shells, no keychain, no windows.
pub fn seatbelt() -> Value {
    json!({ "nestedPty": true, "keychainAccess": false, "guiAccess": false })
}

/// Native walls need macOS 15+; `product_version` is `sw_vers -productVersion` ("15.1").
pub fn macos_supported(product_version: &str) -> Result<(), String> {
    match product_version.trim().split('.').next().and_then(|major| major.parse::<u32>().ok()) {
        Some(major) if major >= 15 => Ok(()),
        _ => Err(NEEDS_MACOS_15.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> Policy {
        mac_rules(
            Path::new("/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1"),
            Path::new("/Users/p"),
            &[PathBuf::from("/Users/p/.rustup/toolchains/stable")],
            "ducky-sbx-c1",
        )
    }

    #[test]
    fn mac_rules_grant_the_work_folders_and_deny_no_home() {
        let p = rules();
        let sbx = Path::new("/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1");
        for sub in ["work", "downloads", "home", "appdata/Local", "appdata/Roaming", "temp"] {
            assert!(p.rw.contains(&sbx.join(sub)), "{sub} not writable");
        }
        assert!(!p.rw.contains(&sbx.join("logs")));
        for ro in [sbx.join("logs"), paths::tools_root(), "/Users/p/.rustup/toolchains/stable".into()] {
            assert!(p.ro.contains(&ro), "{ro:?} not readable");
        }
        assert!(p.deny.is_empty());
        let home = Path::new("/Users/p");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !home.starts_with(g)), "home or a parent of it is granted");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !g.starts_with(home.join(".ssh"))));
        assert!(!p.ro.contains(&home.join(".cargo")));
        assert_eq!(p.check_version(), Ok(()));
    }

    #[test]
    fn a_mac_sandbox_without_a_worktree_gets_its_own_build_folder() {
        let p = rules();
        let sbx = Path::new("/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1");
        assert!(p.rw.contains(&sbx.join("temp").join("cargo-target")));
        assert!(!p.rw.contains(&paths::cargo_target_root()));
        assert!(!p.ro.contains(&paths::cargo_target_root()));
    }

    #[test]
    fn the_keychain_and_gui_stay_closed_on_macos() {
        assert_eq!(seatbelt(), json!({ "nestedPty": true, "keychainAccess": false, "guiAccess": false }));
        let p = rules();
        assert!(!p.windows);
        assert!(p.rw.iter().chain(&p.ro).all(|g| !g.ends_with("Library/Keychains")));
    }

    #[test]
    fn mac_loopback_follows_the_spike_answer() {
        assert_eq!(mac_loopback(true), Loopback::Closed);
        assert_eq!(mac_loopback(false), Loopback::Open);
        let p = rules();
        assert_eq!(p.loopback, mac_loopback(WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED));
        // Open loopback means ingress is allowed, and that ingress includes the LAN.
        assert_eq!(p.lan, p.loopback == Loopback::Open);
    }

    #[test]
    fn below_macos_15_the_reason_names_the_version() {
        for old in ["14.7.1", "13.0", "", "garbage"] {
            assert_eq!(macos_supported(old), Err(NEEDS_MACOS_15.to_string()));
        }
        for ok in ["15.0", "15.2.1", "26.1"] {
            assert_eq!(macos_supported(ok), Ok(()));
        }
    }
}
