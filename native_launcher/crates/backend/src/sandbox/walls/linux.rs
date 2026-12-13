//! Linux walls (S5.1): the rules MXC's bubblewrap backend enforces with user namespaces
//! and seccomp, plus the reasons shown when it can't run.
//!
//! bubblewrap starts from deny-all: MXC binds only `/bin /sbin /lib* /usr/{bin,sbin,lib*,
//! libexec,share} /etc`, `/dev`, `/proc` and a private `/tmp` (S1.4). Everything not granted
//! here stays invisible, which keeps `$HOME`, `~/.ssh` and the display sockets out. Pure
//! functions: the branch runs and is tested on any OS.
//!
//! Left to others: which `bwrap` MXC runs (first on PATH, S5.3), the AppArmor rule's button
//! (S5.4), the relay between walled programs (S3.6) and Ducky's own server guard (S2.5).

use std::path::{Path, PathBuf};

use super::super::paths;
use super::{Loopback, Policy, POLICY_VERSION};

/// S1.4's answer: with outbound allowed, MXC's bubblewrap always runs in its own network
/// namespace (slirp4netns), never the host's. CI on Linux re-checks it (S9.5).
pub const MXC_OWN_NETWORK_WITH_EGRESS: bool = true;

/// The reason when user namespaces are blocked (Ubuntu 24.04+ AppArmor); S5.4's button fixes it.
pub const ALLOW_APPARMOR: &str = "Allow Ducky's sandbox rule (AppArmor).";

/// Toolchains outside the home that MXC doesn't bind itself (S1.4 §1, §5), read-only.
const SYSTEM_RO: &[&str] = &["/usr/local", "/usr/include"];

/// Toolchains inside the home (S1.4 §5), read-only. Only `~/.cargo/bin`, never `~/.cargo`
/// (its `credentials.toml` holds registry tokens); caches point into the sandbox.
const HOME_TOOLCHAINS_RO: &[&str] =
    &[".rustup", ".cargo/bin", ".nvm", ".local/share/fnm", ".volta", ".pyenv", ".local/share/uv", ".local/bin", "go/bin"];

/// X11 and Wayland sockets (Wayland's live in `/run/user/<uid>`). Never bound.
pub const DISPLAY_SOCKETS: &[&str] = &["/tmp/.X11-unix", "/tmp/.ICE-unix", "/run/user"];

/// The sandbox folders its programs write: every `paths::SUBDIRS` entry but `logs`.
fn work_folders(sandbox: &Path) -> Vec<PathBuf> {
    paths::SUBDIRS.iter().filter(|sub| **sub != "logs").map(|sub| sandbox.join(sub)).collect()
}

/// Loopback from the spike answer: closed when MXC gives the wall its own network with
/// outbound internet (walled programs then reach each other through S3.6's relay); else the
/// host's network, open, with S2.5 guarding Ducky's own server and the person's other
/// localhost servers reachable (S8.1 says so).
pub fn linux_loopback(own_network_with_egress: bool) -> Loopback {
    if own_network_with_egress {
        Loopback::Closed
    } else {
        Loopback::Open
    }
}

/// One sandbox's Linux rules. `toolchains` is S2.8's `toolchains()` list.
pub fn linux_rules(sandbox: &Path, home: &Path, toolchains: &[PathBuf], container: &str) -> Policy {
    let mut rw = work_folders(sandbox);
    rw.push(paths::cargo_target_root());
    let mut ro = vec![sandbox.join("logs"), paths::tools_root()];
    ro.extend(toolchains.iter().cloned());
    ro.extend(SYSTEM_RO.iter().map(PathBuf::from));
    ro.extend(HOME_TOOLCHAINS_RO.iter().map(|rel| home.join(rel)));
    Policy {
        v: POLICY_VERSION,
        container: container.into(),
        rw,
        ro,
        // ponytail: deny-all already closes what isn't granted.
        deny: vec![],
        list: vec![],
        egress: true,
        // MXC's bubblewrap rejects `ingress.default: allow`: inbound stays denied.
        lan: false,
        loopback: linux_loopback(MXC_OWN_NETWORK_WITH_EGRESS),
        deny_ports: vec![],
        windows: false,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    }
}

/// The distro ids in `/etc/os-release`: `ID` first, then each `ID_LIKE` word.
fn distro_ids(os_release: &str) -> Vec<String> {
    let mut id = Vec::new();
    let mut like = Vec::new();
    for line in os_release.lines() {
        let Some((key, value)) = line.trim().split_once('=') else { continue };
        let words = value.trim().trim_matches(|c| c == '"' || c == '\'').split_whitespace().map(str::to_lowercase);
        match key.trim() {
            "ID" => id.extend(words),
            "ID_LIKE" => like.extend(words),
            _ => {}
        }
    }
    id.extend(like);
    id
}

/// How to install `package` on this distro, from `/etc/os-release`'s `ID` / `ID_LIKE`.
pub fn distro_install(os_release: &str, package: &str) -> String {
    for id in distro_ids(os_release) {
        let tool = match id.as_str() {
            "debian" | "ubuntu" => "apt install",
            "fedora" | "rhel" | "centos" => "dnf install",
            "arch" => "pacman -S",
            _ => continue,
        };
        return format!("Install {package}: sudo {tool} {package}");
    }
    format!("Install the {package} package.")
}

/// MXC's (and bwrap's) own refusal text, as of microsoft/mxc `3652dae` (S1.4 §3).
const NO_BWRAP: &str = "bwrap) is not installed";
const USERNS_BLOCKED: &[&str] = &[
    "unprivileged user and network namespaces",
    "apparmor_restrict_unprivileged_userns",
    "No permissions to create a new namespace",
    "Creating new namespace failed",
    "setting up uid map: Permission denied",
    "loopback: Failed RTM_NEWADDR",
];

/// The person-facing reason for MXC's error text; anything unknown is passed on as is.
pub fn linux_reason(mxc_error: &str, os_release: &str) -> String {
    if mxc_error.contains(NO_BWRAP) {
        distro_install(os_release, "bubblewrap")
    } else if USERNS_BLOCKED.iter().any(|t| mxc_error.contains(t)) {
        ALLOW_APPARMOR.into()
    } else {
        mxc_error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SBX: &str = "/home/p/.local/share/UEFN-Ducky/sandboxes/c1";

    fn rules() -> Policy {
        linux_rules(Path::new(SBX), Path::new("/home/p"), &[PathBuf::from("/home/p/.rustup/toolchains/stable")], "ducky-sbx-c1")
    }

    #[test]
    fn linux_rules_grant_the_work_folders() {
        let p = rules();
        let sbx = Path::new(SBX);
        for sub in ["work", "downloads", "home", "appdata/Local", "appdata/Roaming", "temp"] {
            assert!(p.rw.contains(&sbx.join(sub)), "{sub} not writable");
        }
        assert!(p.rw.contains(&paths::cargo_target_root()));
        assert!(!p.rw.contains(&sbx.join("logs")));
        for ro in [sbx.join("logs"), paths::tools_root(), "/home/p/.rustup/toolchains/stable".into(), "/usr/local".into()] {
            assert!(p.ro.contains(&ro), "{ro:?} not readable");
        }
        let home = Path::new("/home/p");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !home.starts_with(g)), "home or a parent of it is granted");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !g.starts_with(home.join(".ssh"))));
        assert!(!p.ro.contains(&home.join(".cargo")));
        assert_eq!(p.check_version(), Ok(()));
    }

    #[test]
    fn no_display_socket_is_bound() {
        let p = rules();
        assert!(!p.windows);
        for sock in DISPLAY_SOCKETS.iter().map(Path::new) {
            for g in p.rw.iter().chain(&p.ro) {
                assert!(!sock.starts_with(g) && !g.starts_with(sock), "{g:?} exposes {sock:?}");
            }
        }
        assert!(p.env_keep.iter().all(|k| k != "DISPLAY" && k != "WAYLAND_DISPLAY"));
    }

    #[test]
    fn a_missing_bwrap_names_the_package_for_this_distro() {
        let err = "Bubblewrap (bwrap) is not installed: it was not found on PATH or in /usr/local/sbin, /usr/local/bin, /usr/sbin, /usr/bin, /sbin, /bin. Install it via your package manager (e.g., apt install bubblewrap). Version 0.5.0 or newer is required.";
        let cases = [
            ("NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\nVERSION_ID=\"24.04\"\n", "Install bubblewrap: sudo apt install bubblewrap"),
            ("NAME=\"Fedora Linux\"\nID=fedora\nVERSION_ID=41\n", "Install bubblewrap: sudo dnf install bubblewrap"),
            ("NAME=\"Arch Linux\"\nID=arch\n", "Install bubblewrap: sudo pacman -S bubblewrap"),
            ("ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n", "Install bubblewrap: sudo dnf install bubblewrap"),
            ("ID=endeavouros\nID_LIKE=arch\n", "Install bubblewrap: sudo pacman -S bubblewrap"),
            ("ID=nixos\n", "Install the bubblewrap package."),
            ("", "Install the bubblewrap package."),
        ];
        for (os_release, want) in cases {
            assert_eq!(linux_reason(err, os_release), want, "{os_release:?}");
        }
    }

    #[test]
    fn blocked_user_namespaces_name_the_apparmor_rule() {
        let ubuntu = "ID=ubuntu\nID_LIKE=debian\n";
        for err in [
            "Bubblewrap: egress rules requires unprivileged user and network namespaces, which this host refused (unshare --user --net exited with 1). On Ubuntu 24.04+ this is usually AppArmor's 'kernel.apparmor_restrict_unprivileged_userns=1'",
            "bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.",
            "bwrap: Creating new namespace failed: Operation not permitted",
            "bwrap: setting up uid map: Permission denied",
            "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted",
        ] {
            assert_eq!(linux_reason(err, ubuntu), ALLOW_APPARMOR, "{err}");
        }
        assert_eq!(linux_reason("bwrap: execvp foo: No such file", ubuntu), "bwrap: execvp foo: No such file");
    }

    #[test]
    fn linux_loopback_follows_the_spike_answer() {
        assert_eq!(linux_loopback(true), Loopback::Closed);
        assert_eq!(linux_loopback(false), Loopback::Open);
        let p = rules();
        assert_eq!(p.loopback, linux_loopback(MXC_OWN_NETWORK_WITH_EGRESS));
        assert_eq!(p.loopback, Loopback::Closed);
        assert!(p.egress);
        // Never ask bubblewrap for inbound: MXC rejects `ingress.default: allow`.
        assert!(!p.lan);
    }
}
