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
