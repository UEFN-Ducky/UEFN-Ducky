//! The AppArmor rule that lets bubblewrap make user namespaces (S5.4). Ubuntu 23.10 and
//! newer refuse unprivileged user namespaces to any program no profile allows, so bwrap
//! fails there without one.
//!
//! The .deb and .rpm install `build/linux/apparmor/uefn-ducky-bwrap` for the system's
//! `/usr/bin/bwrap` themselves. The AppImage has no installer: [`allow`] (the panel's
//! `walls_allow_apparmor`, on the person's click only) copies the bundled bwrap to the fixed
//! path [`APPIMAGE_BWRAP`] and installs the profile for it with one `pkexec` call. The
//! caller clears the walls level cache after `Ok`, so the next sandbox call is walled.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::process::Command;

/// The profile's name and its file name under [`PROFILES`].
pub const NAME: &str = "uefn-ducky-bwrap";
/// The bwrap the .deb and .rpm use.
pub const SYSTEM_BWRAP: &str = "/usr/bin/bwrap";
/// Where [`allow`] puts the AppImage's bwrap: a profile must name a fixed path.
pub const APPIMAGE_BWRAP: &str = "/opt/uefn-ducky/bwrap";
pub const PROFILES: &str = "/etc/apparmor.d";
const RESTRICT: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

/// The profile allowing `bwrap` to make user namespaces, and nothing else changed.
pub fn profile(bwrap: &str) -> String {
    format!(
        "abi <abi/4.0>,\ninclude <tunables/global>\n\nprofile {NAME} {bwrap} flags=(unconfined) {{\n  userns,\n\n  include if exists <local/{NAME}>\n}}\n"
    )
}

/// The kernel blocks user namespaces for programs no profile allows (Ubuntu 23.10+).
pub fn restricted() -> bool {
    std::fs::read_to_string(RESTRICT).is_ok_and(|v| v.trim() == "1")
}

/// The bwrap inside the running AppImage, if this is one.
pub fn bundled_bwrap() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("APPDIR")?).join("usr/bin/bwrap");
    path.is_file().then_some(path)
}

/// A profile in `dir` (ours or the distro's) that already attaches to `bwrap`.
pub fn existing_profile(dir: &Path, bwrap: &str) -> Option<PathBuf> {
    let attaches = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let path = if words.first() == Some(&"profile") { words.get(2) } else { words.first() };
        path.is_some_and(|p| p.trim_end_matches('{') == bwrap)
    };
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_file()).find(|p| {
        std::fs::read_to_string(p).is_ok_and(|text| text.lines().any(attaches))
    })
}

/// The one admin call: copy `bundled` to [`APPIMAGE_BWRAP`], install `profile_file` as
/// [`NAME`] and load it. Paths go in as `$1`/`$2`, never into the script text.
pub fn install_command(bundled: &Path, profile_file: &Path) -> (String, Vec<String>) {
    let dst = format!("{PROFILES}/{NAME}");
    let script = format!(r#"set -e; install -Dm755 "$1" {APPIMAGE_BWRAP}; install -Dm644 "$2" {dst}; apparmor_parser -r {dst}"#);
    let args = ["/bin/sh", "-c", &script, "sh"].map(String::from).into_iter();
    let paths = [bundled, profile_file].map(|p| p.display().to_string());
    ("pkexec".to_string(), args.chain(paths).collect())
}

/// What [`allow`] does on this PC.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// The kernel does not restrict user namespaces: no rule needed.
    NotNeeded,
    /// A profile already allows this bwrap (ours from before, or the distro's): left alone.
    Already(PathBuf),
    Install,
}

pub fn plan(restricted: bool, dir: &Path, bwrap: &str) -> Plan {
    if !restricted {
        Plan::NotNeeded
    } else if let Some(found) = existing_profile(dir, bwrap) {
        Plan::Already(found)
    } else {
        Plan::Install
    }
}

/// `walls_allow_apparmor`: make the AppImage's bwrap usable. `Ok` says what happened.
pub fn allow() -> Result<String, String> {
    if !cfg!(target_os = "linux") {
        return Err("the AppArmor rule is for Linux only".into());
    }
    match plan(restricted(), Path::new(PROFILES), APPIMAGE_BWRAP) {
        Plan::NotNeeded => return Ok("this PC does not restrict user namespaces; no AppArmor rule is needed".into()),
        Plan::Already(found) => return Ok(format!("{} already allows {APPIMAGE_BWRAP}", found.display())),
        Plan::Install => {}
    }
    let bundled = bundled_bwrap().ok_or("this Ducky has no bundled bwrap; install the bubblewrap package")?;
    let temp = std::env::temp_dir().join(format!("{NAME}-{}", std::process::id()));
    std::fs::write(&temp, profile(APPIMAGE_BWRAP)).map_err(|e| format!("could not write the profile: {e}"))?;
    let (program, args) = install_command(&bundled, &temp);
    let status = Command::new(program).args(args).status();
    let _ = std::fs::remove_file(&temp);
    match status.map_err(|e| format!("pkexec could not start: {e}"))?.code() {
        Some(0) => Ok(format!("installed the AppArmor rule {NAME} for {APPIMAGE_BWRAP}")),
        Some(126 | 127) => Err("the admin prompt was dismissed or refused; nothing changed".into()),
        code => Err(format!("installing the AppArmor rule failed (exit {code:?})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-apparmor-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_profile_names_its_path_and_userns() {
        let text = profile(APPIMAGE_BWRAP);
        assert!(text.starts_with("abi <abi/4.0>,"));
        assert!(text.contains("profile uefn-ducky-bwrap /opt/uefn-ducky/bwrap flags=(unconfined) {"));
        assert!(text.contains("\n  userns,\n"));
        // The packaged file is the same rule for the system's bwrap.
        let shipped = include_str!("../../../../../build/linux/apparmor/uefn-ducky-bwrap").replace("\r\n", "\n");
        assert_eq!(shipped, profile(SYSTEM_BWRAP));
    }

    #[test]
    fn the_install_is_one_pkexec_call() {
        let (program, args) = install_command(Path::new("/tmp/.mount_x/usr/bin/bwrap"), Path::new("/tmp/it's"));
        assert_eq!(program, "pkexec");
        assert_eq!(&args[..2], ["/bin/sh", "-c"]);
        let script = &args[2];
        assert_eq!(script.matches("apparmor_parser -r /etc/apparmor.d/uefn-ducky-bwrap").count(), 1);
        assert!(script.contains(r#"install -Dm755 "$1" /opt/uefn-ducky/bwrap"#));
        assert!(!script.contains("it's") && !script.contains(".mount_x"), "paths are arguments, not script text");
        assert_eq!(&args[3..], ["sh", "/tmp/.mount_x/usr/bin/bwrap", "/tmp/it's"]);
    }

    #[test]
    fn an_existing_distro_profile_is_left_alone() {
        let dir = temp_dir("distro");
        std::fs::write(dir.join("bwrap-userns-restrict"), "abi <abi/4.0>,\nprofile bwrap /opt/uefn-ducky/bwrap flags=(attach_disconnected) {\n  userns,\n}\n").unwrap();
        std::fs::write(dir.join("other"), "profile chrome /opt/google/chrome/chrome {\n}\n").unwrap();
        assert_eq!(plan(true, &dir, APPIMAGE_BWRAP), Plan::Already(dir.join("bwrap-userns-restrict")));
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP), Plan::Install);
        assert_eq!(plan(false, &dir, SYSTEM_BWRAP), Plan::NotNeeded);
        // A bare attachment line (no `profile` keyword) counts too.
        std::fs::write(dir.join("bare"), "/usr/bin/bwrap{\n}\n").unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP), Plan::Already(dir.join("bare")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
