//! The toolchain folders a walled program may read (S2.8). The walls close the real
//! profile, but rustup, nvm, pyenv and friends install there: without these read-only
//! grants `cargo`, `node` or `python` from the person's PATH fail inside the walls.
//! Pure: the caller passes the real profile (never the sandbox's redirected one), the
//! sandbox's PATH, the folders the probes found (`available_tools_policy`, S1.4, S1.7,
//! S1.8: Ducky's `tools\sandbox`, a C toolchain) and an `exists` check.
//!
//! Windows grants nothing inside the profile (S1.18c): a toolchain there only runs walled when
//! the rules list the user folder, which the person ruled out. Walled programs use Ducky's own
//! copies under the tools root (passed in `found`) and PATH folders outside the profile.

use super::Os;
use std::path::{Path, PathBuf};

/// The person's real profile folders (`%APPDATA%` / `%LOCALAPPDATA%` only on Windows, where
/// nothing inside any of the three is granted).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    pub home: PathBuf,
    pub appdata: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
}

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

/// The comparison form of a path: Windows names are case-insensitive, and on a Mac `/tmp`,
/// `/var` and `/etc` are links into `/private` (one folder, two spellings).
fn key(os: Os, p: &Path) -> PathBuf {
    match os {
        Os::Windows => PathBuf::from(p.to_string_lossy().to_lowercase()),
        Os::Mac => super::macos::real(p),
        Os::Linux => p.to_path_buf(),
    }
}

/// rustup's home for a walled program on macOS and Linux: the folder `RUSTUP_HOME` already
/// names (`set`), else the person's own `~/.rustup` when it is there. A walled program's `HOME`
/// is the sandbox's, and rustup looks for its toolchains under `HOME`: without this the `cargo`
/// on the person's PATH finds none. Read-only inside the walls (a toolchain grant).
pub fn rustup_home(set: Option<PathBuf>, home: &Path, is_dir: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    match set.filter(|dir| dir.is_absolute()) {
        Some(dir) => Some(dir),
        None => Some(under(home, ".rustup")).filter(|dir| home.is_absolute() && is_dir(dir)),
    }
}

/// The known toolchain homes for `os` (whether or not they exist); none on Windows.
pub fn known_homes(os: Os, profile: &Profile) -> Vec<PathBuf> {
    let at = |base: Option<&PathBuf>, rels: &[&str]| -> Vec<PathBuf> {
        base.map(|b| rels.iter().map(|r| under(b, r)).collect()).unwrap_or_default()
    };
    match os {
        Os::Windows => Vec::new(),
        Os::Mac => [at(Some(&profile.home), UNIX_HOME), MAC_SYSTEM.iter().map(PathBuf::from).collect()].concat(),
        Os::Linux => at(Some(&profile.home), UNIX_HOME),
    }
}

/// The read-only toolchain grants: existing `path` entries outside every sandbox, the
/// known homes that exist, and `found`; sorted, without duplicates or folders inside
/// another grant. Never the home folder, a drive root, a login folder or a folder holding one;
/// on Windows nothing inside the profile at all.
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
    let profile_folders: Vec<PathBuf> = match os {
        Os::Windows => [Some(&profile.home), profile.appdata.as_ref(), profile.local_appdata.as_ref()]
            .into_iter()
            .flatten()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| key(os, p))
            .collect(),
        _ => Vec::new(),
    };
    let safe = |p: &PathBuf| {
        let k = key(os, p);
        k.parent().is_some()
            && !home.starts_with(&k)
            && !profile_folders.iter().any(|f| k.starts_with(f))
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
        assert!(known_homes(Os::Windows, &p).is_empty());
        assert!(toolchain_grants(Os::Windows, &[], &p, &[], &[], all).is_empty());
        let mac = toolchain_grants(Os::Mac, &[], &p, &[], &[], all);
        assert!(mac.contains(&under(&p.home, ".nvm")));
        assert!(mac.contains(&PathBuf::from("/opt/homebrew")));
        let linux = toolchain_grants(Os::Linux, &[], &p, &[], &[], all);
        assert!(linux.contains(&under(&p.home, ".local/bin")));
        assert!(!linux.contains(&PathBuf::from("/opt/homebrew")));
        // Only those that exist.
        let rustup = under(&p.home, ".rustup");
        assert_eq!(toolchain_grants(Os::Linux, &[], &p, &[], &[], |x| x == rustup.as_path()), std::slice::from_ref(&rustup));
    }

    #[test]
    fn on_windows_nothing_under_the_profile_is_granted() {
        let p = profile();
        let rustup = under(&p.home, ".rustup/toolchains/stable");
        let cargo_bin = under(&p.home, ".cargo/bin");
        let node = under(p.local_appdata.as_ref().unwrap(), "UEFN-Ducky/tools/sandbox/node");
        let npm = under(p.appdata.as_ref().unwrap(), "npm");
        let tools = under(&root(), "ProgramData/UEFN-Ducky-S-1-5-21-1/tools/node");
        let system = under(&root(), "Windows/System32");
        let g = toolchain_grants(Os::Windows, &[cargo_bin, npm, system.clone()], &p, &[rustup, node, tools.clone()], &[], |_| true);
        assert_eq!(g, [tools, system]);
        // Case does not sneak a profile folder past the check.
        let shouty = PathBuf::from(under(&p.home, ".rustup").to_string_lossy().to_uppercase());
        assert!(toolchain_grants(Os::Windows, &[shouty], &p, &[], &[], |_| true).is_empty());
        // macOS and Linux keep their homes.
        assert!(toolchain_grants(Os::Linux, &[], &p, &[], &[], |_| true).contains(&under(&p.home, ".cargo/bin")));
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
            assert!(!toolchain_grants(Os::Windows, std::slice::from_ref(&shouty), &p, &[], &[], |_| true).contains(&shouty));
        }
    }

    #[test]
    fn a_folder_inside_a_granted_folder_is_dropped() {
        let tools = under(&root(), "tools");
        let inner = under(&tools, "bin");
        // Only these exist: on a Mac the known system homes (`/opt/homebrew`) would be granted too.
        let exists = |p: &Path| p.starts_with(&tools);
        let g = toolchain_grants(host(), &[inner.clone(), tools.clone(), tools.clone()], &Profile::default(), &[inner], &[], exists);
        assert_eq!(g, [tools]);
    }

    #[test]
    fn on_a_mac_a_path_spelled_through_the_var_link_is_the_same_folder() {
        let p = Profile { home: PathBuf::from("/Users/p"), ..Profile::default() };
        let grants = |path: &[&str], sandboxes: &[&str], exists: &dyn Fn(&Path) -> bool| {
            let path: Vec<PathBuf> = path.iter().map(PathBuf::from).collect();
            let sandboxes: Vec<PathBuf> = sandboxes.iter().map(PathBuf::from).collect();
            toolchain_grants(Os::Mac, &path, &p, &[], &sandboxes, exists)
        };
        let only_var = |x: &Path| x.to_string_lossy().contains("var");
        // A PATH folder inside a sandbox is skipped whichever way either is spelled.
        for (entry, sandbox) in [
            ("/var/folders/ab/T/sbx/c1/work/bin", "/private/var/folders/ab/T/sbx"),
            ("/private/var/folders/ab/T/sbx/c1/work/bin", "/var/folders/ab/T/sbx"),
        ] {
            assert!(grants(&[entry], &[sandbox], &only_var).is_empty(), "{entry} is inside {sandbox}");
        }
        // The same folder twice, and a folder inside it, are one grant.
        assert_eq!(grants(&["/private/var/tools", "/var/tools", "/var/tools/bin"], &[], &only_var).len(), 1);
        // Linux has no such links: there the two spellings are two folders.
        let linux = toolchain_grants(Os::Linux, &["/var/tools".into(), "/private/var/tools".into()], &p, &[], &[], only_var);
        assert_eq!(linux.len(), 2);
    }

    #[test]
    fn a_walled_program_finds_the_persons_rustup_home() {
        let p = profile();
        let own = under(&p.home, ".rustup");
        // No variable: the person's own folder, when it is there.
        assert_eq!(rustup_home(None, &p.home, |_| true), Some(own.clone()));
        assert_eq!(rustup_home(None, &p.home, |_| false), None, "no rustup on this PC: nothing is named");
        assert_eq!(rustup_home(None, Path::new(""), |_| true), None, "no home: nothing is named");
        // A place the person chose stays, there or not; a relative one never counts.
        let chosen = under(&root(), "opt/rustup");
        assert_eq!(rustup_home(Some(chosen.clone()), &p.home, |_| false), Some(chosen.clone()));
        assert_eq!(rustup_home(Some(PathBuf::from("rustup")), &p.home, |_| true), Some(own.clone()));
        // Granted read-only as a found toolchain: the chosen place too, never a login folder.
        let exists = |x: &Path| x == chosen.as_path();
        assert_eq!(toolchain_grants(Os::Linux, &[], &p, std::slice::from_ref(&chosen), &[], exists), [chosen]);
        let cargo = under(&p.home, ".cargo");
        assert!(toolchain_grants(Os::Linux, &[], &p, std::slice::from_ref(&cargo), &[], |x| x == cargo.as_path()).is_empty(), "RUSTUP_HOME=~/.cargo grants no tokens");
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
