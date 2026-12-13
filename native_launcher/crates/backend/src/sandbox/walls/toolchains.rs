//! The toolchain folders a walled program may read (S2.8). The walls close the real
//! profile, but rustup, nvm, pyenv and friends install there: without these read-only
//! grants `cargo`, `node` or `python` from the person's PATH fail inside the walls.
//! Pure: the caller passes the real profile (never the sandbox's redirected one), the
//! sandbox's PATH, the folders the probes found (`available_tools_policy`, S1.4, S1.7,
//! S1.8: Ducky's `tools\sandbox`, a C toolchain) and an `exists` check.

use super::Os;
use std::path::{Path, PathBuf};

/// The person's real profile folders (`%APPDATA%` / `%LOCALAPPDATA%` only on Windows).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    pub home: PathBuf,
    pub appdata: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
}

const WINDOWS_HOME: &[&str] = &[
    ".rustup", ".cargo/bin", ".pyenv", ".bun/bin", ".deno/bin", ".jdks", ".dotnet", "go/bin", "scoop/shims", "scoop/apps",
];
const WINDOWS_APPDATA: &[&str] = &["nvm", "npm"];
const WINDOWS_LOCAL_APPDATA: &[&str] = &["Programs/Python", "pnpm", "Volta", "fnm_multishells", "Microsoft/WindowsApps"];
const UNIX_HOME: &[&str] = &[
    ".rustup", ".cargo/bin", ".nvm", ".volta", ".local/share/fnm", ".pyenv", ".bun/bin", ".deno/bin", ".local/bin", "go/bin",
    ".sdkman/candidates",
];
const MAC_SYSTEM: &[&str] = &["/opt/homebrew", "/usr/local", "/Library/Developer/CommandLineTools"];
/// Folders under the home that hold logins: never granted, nor any folder holding them.
const LOGIN_FOLDERS: &[&str] = &[".cargo", ".ssh", ".aws", ".config", ".docker", ".kube", ".gnupg", ".azure"];

fn under(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |p, part| p.join(part))
}

/// The comparison form of a path: Windows names are case-insensitive.
fn key(os: Os, p: &Path) -> PathBuf {
    if os == Os::Windows {
        PathBuf::from(p.to_string_lossy().to_lowercase())
    } else {
        p.to_path_buf()
    }
}

/// The known toolchain homes for `os` (whether or not they exist).
pub fn known_homes(os: Os, profile: &Profile) -> Vec<PathBuf> {
    let at = |base: Option<&PathBuf>, rels: &[&str]| -> Vec<PathBuf> {
        base.map(|b| rels.iter().map(|r| under(b, r)).collect()).unwrap_or_default()
    };
    match os {
        Os::Windows => [
            at(Some(&profile.home), WINDOWS_HOME),
            at(profile.appdata.as_ref(), WINDOWS_APPDATA),
            at(profile.local_appdata.as_ref(), WINDOWS_LOCAL_APPDATA),
        ]
        .concat(),
        Os::Mac => [at(Some(&profile.home), UNIX_HOME), MAC_SYSTEM.iter().map(PathBuf::from).collect()].concat(),
        Os::Linux => at(Some(&profile.home), UNIX_HOME),
    }
}

/// The read-only toolchain grants: existing `path` entries outside every sandbox, the
/// known homes that exist, and `found`; sorted, without duplicates or folders inside
/// another grant. Never the home folder, a drive root, a login folder or a folder holding one.
pub fn toolchain_grants(
    os: Os,
    path: &[PathBuf],
    profile: &Profile,
    found: &[PathBuf],
    sandboxes: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let home = key(os, &profile.home);
    let logins: Vec<PathBuf> = LOGIN_FOLDERS.iter().map(|l| key(os, &under(&profile.home, l))).collect();
    let sandboxes: Vec<PathBuf> = sandboxes.iter().map(|s| key(os, s)).collect();
    let safe = |p: &PathBuf| {
        let k = key(os, p);
        k.parent().is_some()
            && !home.starts_with(&k)
            && !logins.iter().any(|l| l.starts_with(&k))
            && !sandboxes.iter().any(|s| k.starts_with(s))
    };
    let mut grants: Vec<PathBuf> = path
        .iter()
        .cloned()
        .chain(known_homes(os, profile))
        .chain(found.iter().cloned())
        // A relative PATH entry (`.`) is the cwd: never a grant.
        .filter(|p| p.has_root() && safe(p) && exists(p))
        .collect();
    grants.sort_by_key(|p| key(os, p));
    let mut kept: Vec<PathBuf> = Vec::new();
    for p in grants {
        // Sorted, so a containing folder always comes before what lies inside it.
        if !kept.iter().any(|k| key(os, &p).starts_with(key(os, k))) {
            kept.push(p);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })
    }

    fn profile() -> Profile {
        let home = under(&root(), "Users/p");
        Profile {
            appdata: Some(under(&home, "AppData/Roaming")),
            local_appdata: Some(under(&home, "AppData/Local")),
            home,
        }
    }

    fn host() -> Os {
        Os::host().unwrap_or(Os::Linux)
    }

    #[test]
    fn path_folders_that_exist_are_granted() {
        let bin = under(&root(), "tools/bin");
        let gone = under(&root(), "gone/bin");
        let g = toolchain_grants(host(), &[bin.clone(), gone.clone()], &profile(), &[], &[], |p| p != gone.as_path());
        assert!(g.contains(&bin));
        assert!(!g.contains(&gone));
    }

    #[test]
    fn known_homes_are_added_per_os() {
        let p = profile();
        let all = |_: &Path| true;
        let win = toolchain_grants(Os::Windows, &[], &p, &[], &[], all);
        assert!(win.contains(&under(&p.home, ".rustup")));
        assert!(win.contains(&under(&p.home, ".cargo/bin")));
        assert!(!win.contains(&under(&p.home, ".cargo")));
        assert!(win.contains(&under(p.appdata.as_ref().unwrap(), "nvm")));
        assert!(win.contains(&under(p.local_appdata.as_ref().unwrap(), "Microsoft/WindowsApps")));
        assert!(!win.contains(&under(&p.home, ".nvm")));
        let mac = toolchain_grants(Os::Mac, &[], &p, &[], &[], all);
        assert!(mac.contains(&under(&p.home, ".nvm")));
        assert!(mac.contains(&PathBuf::from("/opt/homebrew")));
        let linux = toolchain_grants(Os::Linux, &[], &p, &[], &[], all);
        assert!(linux.contains(&under(&p.home, ".local/bin")));
        assert!(!linux.contains(&PathBuf::from("/opt/homebrew")));
        // Only those that exist.
        let rustup = under(&p.home, ".rustup");
        assert_eq!(toolchain_grants(Os::Linux, &[], &p, &[], &[], |x| x == rustup.as_path()), [rustup.clone()]);
    }

    #[test]
    fn the_home_folder_a_drive_root_and_login_folders_are_never_granted() {
        let p = profile();
        let bad = [
            p.home.clone(),
            root(),
            under(&root(), "Users"),
            under(&p.home, ".cargo"),
            under(&p.home, ".ssh"),
            under(&p.home, ".aws"),
            under(&p.home, ".config"),
        ];
        assert!(toolchain_grants(host(), &bad, &p, &bad, &[], |_| true).iter().all(|g| !bad.contains(g)));
        if host() == Os::Windows {
            // Case does not sneak the home past the check.
            let shouty = PathBuf::from(p.home.to_string_lossy().to_uppercase());
            assert!(!toolchain_grants(Os::Windows, &[shouty.clone()], &p, &[], &[], |_| true).contains(&shouty));
        }
    }

    #[test]
    fn a_folder_inside_a_granted_folder_is_dropped() {
        let tools = under(&root(), "tools");
        let inner = under(&tools, "bin");
        let g = toolchain_grants(host(), &[inner.clone(), tools.clone(), tools.clone()], &Profile::default(), &[inner], &[], |_| true);
        assert_eq!(g, [tools]);
    }

    #[test]
    fn a_path_entry_inside_a_sandbox_is_skipped() {
        let sbx = under(&root(), "sbx/one");
        let inside = under(&sbx, "work/.venv/bin");
        let outside = under(&root(), "opt/bin");
        let g = toolchain_grants(host(), &[inside.clone(), outside.clone()], &profile(), &[], &[sbx], |_| true);
        assert!(!g.contains(&inside));
        assert!(g.contains(&outside));
    }
}
