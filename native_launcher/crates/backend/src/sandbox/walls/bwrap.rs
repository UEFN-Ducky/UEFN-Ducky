//! The bubblewrap MXC's Linux walls run (S5.3). The PC's own `bwrap` wins; the AppImage
//! ships a pinned copy in `<app dir>/bwrap/` (`.github/workflows/linux-appimage.yml`) for
//! PCs without one. `exec_main` puts [`bwrap_dir`]'s answer first on the PATH MXC sees
//! ([`path_first`]).
//!
//! The AppImage's mount path changes each run, so an AppArmor rule can't name this copy:
//! S5.4 copies it to a fixed path for that case.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The folder to put first on MXC's PATH: `None` when the system has `bwrap`, else
/// `bundled` when it holds an executable `bwrap`.
pub fn bwrap_dir(system_has_bwrap: bool, bundled: &Path) -> Option<PathBuf> {
    if system_has_bwrap {
        return None;
    }
    is_executable(&bundled.join("bwrap")).then(|| bundled.to_path_buf())
}

/// Where the AppImage build puts its copy: `bwrap/` beside the running app binary.
pub fn bundled() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("bwrap"))
}

/// Whether an executable `bwrap` is on `path` (a PATH value).
pub fn on_path(path: Option<&OsStr>) -> bool {
    program_on_path("bwrap", path)
}

/// Whether an executable `name` is on `path` (a PATH value). Only looks at files: runs nothing.
pub fn program_on_path(name: &str, path: Option<&OsStr>) -> bool {
    path.is_some_and(|p| std::env::split_paths(p).any(|d| is_executable(&d.join(name))))
}

/// `path` with `dir` in front.
pub fn path_first(dir: &Path, path: Option<&OsStr>) -> OsString {
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(path.map(|p| std::env::split_paths(p).collect::<Vec<_>>()).unwrap_or_default());
    std::env::join_paths(dirs).unwrap_or_else(|_| dir.as_os_str().to_owned())
}

/// The PATH MXC sees: Ducky's namespace starter's folder first (S5.4,
/// `apparmor::starter_dir`), then the bundled bwrap's, then `path`. `None`: neither is
/// there and the PATH stays as it is.
pub fn mxc_path(path: Option<&OsStr>, bwrap: Option<&Path>, starter: Option<&Path>) -> Option<OsString> {
    let mut out: Option<OsString> = None;
    for dir in [bwrap, starter].into_iter().flatten() {
        out = Some(path_first(dir, out.as_deref().or(path)));
    }
    out
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with_bwrap(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ducky-bwrap-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("bwrap");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        d
    }

    #[test]
    fn the_systems_bwrap_wins() {
        let system = dir_with_bwrap("system");
        let bundled = dir_with_bwrap("bundled-a");
        assert!(on_path(Some(system.as_os_str())));
        assert_eq!(bwrap_dir(on_path(Some(system.as_os_str())), &bundled), None);
        std::fs::remove_dir_all(system).ok();
        std::fs::remove_dir_all(bundled).ok();
    }

    #[test]
    fn the_bundled_bwrap_is_the_fallback() {
        let bundled = dir_with_bwrap("bundled-b");
        let empty = std::env::temp_dir().join("ducky-bwrap-none-on-path");
        assert!(!on_path(Some(empty.as_os_str())));
        assert_eq!(bwrap_dir(false, &bundled), Some(bundled.clone()));
        let path = path_first(&bundled, Some(OsStr::new("/usr/bin")));
        assert_eq!(std::env::split_paths(&path).next(), Some(bundled.clone()));
        std::fs::remove_dir_all(bundled).ok();
    }

    #[test]
    fn the_namespace_starter_goes_before_everything_on_mxc_s_path() {
        let dirs = |p: Option<OsString>| p.map(|p| std::env::split_paths(&p).collect::<Vec<_>>());
        let raw = OsStr::new(if cfg!(windows) { "C:\\usr\\bin;C:\\bin" } else { "/usr/bin:/bin" });
        let system = Some(raw);
        let rest: Vec<PathBuf> = std::env::split_paths(raw).collect();
        let (starter, bwrap) = (Path::new("/opt/uefn-ducky"), Path::new("/app/bwrap"));
        // No starter (not installed, or not root's): the PATH is what it was before.
        assert_eq!(mxc_path(system, None, None), None);
        assert_eq!(dirs(mxc_path(system, Some(bwrap), None)), Some([vec![bwrap.to_path_buf()], rest.clone()].concat()));
        // With it: MXC's first `unshare` is Ducky's, also ahead of a bundled bwrap's folder.
        assert_eq!(dirs(mxc_path(system, None, Some(starter))), Some([vec![starter.to_path_buf()], rest.clone()].concat()));
        assert_eq!(
            dirs(mxc_path(system, Some(bwrap), Some(starter))),
            Some([vec![starter.to_path_buf(), bwrap.to_path_buf()], rest].concat())
        );
        assert_eq!(dirs(mxc_path(None, None, Some(starter))), Some(vec![starter.to_path_buf()]));
    }

    #[test]
    fn no_bwrap_at_all_gives_none() {
        let missing = std::env::temp_dir().join("ducky-bwrap-not-bundled");
        assert_eq!(bwrap_dir(false, &missing), None);
        assert!(!on_path(None));
    }

    #[cfg(unix)]
    #[test]
    fn a_bwrap_without_the_exec_bit_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let bundled = dir_with_bwrap("noexec");
        std::fs::set_permissions(bundled.join("bwrap"), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(bwrap_dir(false, &bundled), None);
        std::fs::remove_dir_all(bundled).ok();
    }
}
