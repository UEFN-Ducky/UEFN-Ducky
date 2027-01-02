//! Where an install keeps its parts, and where Ducky keeps the person's data.

use std::path::{Path, PathBuf};

/// The folder the Python app (`UEFN-Ducky.exe --plugin-host`) and its payload live in, under
/// an install that names the launcher `UEFN-Ducky.exe` (one image name for every process).
pub const HOST_DIR: &str = "host";

/// The PyInstaller payload of the install in `exe_dir`: `host/_internal`, else `_internal`
/// (the layout before the Python app moved into `host/`). A Mac app keeps its programs in
/// `Contents/MacOS` and the payload in `Contents/Frameworks` beside that.
pub fn bundle_dir(exe_dir: &Path) -> PathBuf {
    let host = exe_dir.join(HOST_DIR).join("_internal");
    if host.is_dir() {
        host
    } else if exe_dir.ends_with("Contents/MacOS") {
        exe_dir.with_file_name("Frameworks")
    } else {
        exe_dir.join("_internal")
    }
}

/// Ducky's data folder, where the Python backend looks for it (`frontend/app_paths.py`):
/// `%LOCALAPPDATA%\UEFN-Ducky`, `$XDG_DATA_HOME/UEFN-Ducky`, or
/// `~/Library/Application Support/UEFN-Ducky`.
pub fn app_data_dir() -> PathBuf {
    let dir = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = || dir("HOME").or_else(|| dir("USERPROFILE")).unwrap_or_default();
    // The Python tests' own redirect, followed on every OS as they follow it.
    let test_dir = || dir("LOCALAPPDATA").filter(|_| std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some());
    let base = if cfg!(windows) {
        dir("LOCALAPPDATA").or_else(|| dir("APPDATA")).unwrap_or_else(|| home().join("AppData").join("Local"))
    } else if let Some(test) = test_dir() {
        test
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support")
    } else {
        dir("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local").join("share"))
    };
    base.join("UEFN-Ducky")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_app_keeps_its_files_beside_its_programs() {
        let app = Path::new("/Applications/UEFN Ducky.app/Contents");
        assert_eq!(bundle_dir(&app.join("MacOS")), app.join("Frameworks"));
        assert_eq!(bundle_dir(Path::new("/opt/uefn-ducky")), Path::new("/opt/uefn-ducky/_internal"));
    }
}
