//! WSL pieces of Ducky's Podman machine on Windows (S6.2): the pinned Podman builds, the
//! WSL 2 check (S8.5's reason when it is missing) and the one-folder drvfs mount that
//! replaces the machine's automount of every drive (S1.3 step 6).

use std::path::Path;
use std::time::Duration;

use super::runtimes::{Arch, Kind, Manifest, Os};

pub const PODMAN_VERSION: &str = "6.2.1";

/// Podman's remote client for Windows (S1.3: checked 2026-12-13). `machine` drives WSL.
pub const MANIFESTS: [Manifest; 2] = [
    Manifest {
        name: "podman",
        version: PODMAN_VERSION,
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::Zip,
        url: "https://github.com/podman-container-tools/podman/releases/download/v6.2.1/podman-remote-release-windows_amd64.zip",
        sha256: "a42468966997bade4e161b8a5aac96f757f4f88e5d5aa8a4ccaa4e3c089bd55d",
        folder: "podman-6.2.1",
        strip: "podman-6.2.1",
        check: "usr/bin/podman.exe",
    },
    Manifest {
        name: "podman",
        version: PODMAN_VERSION,
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::Zip,
        url: "https://github.com/podman-container-tools/podman/releases/download/v6.2.1/podman-remote-release-windows_arm64.zip",
        sha256: "56fc19da947fbc62deaaf55ff09acb8607c017ee068f2cee879122a5d02bd15d",
        folder: "podman-6.2.1",
        strip: "podman-6.2.1",
        check: "usr/bin/podman.exe",
    },
];

/// S8.5's reason: the badge matches the whole word `WSL`, usage events the install line.
pub const NEEDS_WSL: &str = "Images on Windows run in Ducky's Linux VM, which needs WSL 2. Install WSL 2 with: wsl --install (then restart Windows).";

/// Refuse before any download or `machine init` when WSL 2 is missing.
pub fn gate(wsl_ok: bool) -> Result<(), String> {
    if wsl_ok {
        Ok(())
    } else {
        Err(NEEDS_WSL.into())
    }
}

/// `wsl --status` succeeds only once WSL 2 (its kernel) is installed. Never true off Windows.
pub async fn wsl2_ready() -> bool {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let mut command = tokio::process::Command::new(root.join("System32").join("wsl.exe"));
        command
            .arg("--status")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        matches!(tokio::time::timeout(Duration::from_secs(30), command.status()).await, Ok(Ok(status)) if status.success())
    }
    #[cfg(not(windows))]
    {
        let _ = Duration::ZERO;
        false
    }
}

/// `C:\a b\c` as `('c', "/a b/c")`; None for anything but a drive path.
fn drive_path(windows: &Path) -> Option<(char, String)> {
    let text = windows.to_string_lossy();
    let mut chars = text.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next() != Some(':') {
        return None;
    }
    let rest = text[2..].replace('\\', "/");
    let rest = rest.trim_end_matches('/');
    if !rest.starts_with('/') || rest.split('/').any(|part| part == "..") {
        return None;
    }
    Some((drive.to_ascii_lowercase(), rest.to_string()))
}

/// Where WSL (and so Podman's `-v` translation) sees `windows`: `/mnt/<drive>/...`.
pub fn mount_point(windows: &Path) -> Option<String> {
    drive_path(windows).map(|(drive, rest)| format!("/mnt/{drive}{rest}"))
}

fn fstab_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace(' ', "\\040").replace('\t', "\\011")
}

/// The one drvfs line that mounts `windows` (and nothing else of the PC) as the machine's user.
pub fn fstab_line(windows: &Path) -> Option<String> {
    let (drive, rest) = drive_path(windows)?;
    let source = format!("{}:{}", drive.to_ascii_uppercase(), rest.replace('/', "\\"));
    Some(format!("{} {} drvfs rw,noatime,uid=1000,gid=1000 0 0", fstab_escape(&source), fstab_escape(&mount_point(windows)?)))
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Root shell script: keep the originals once, turn automount off (every other section of
/// `/etc/wsl.conf` stays), mount only `windows` through `/etc/fstab`. Takes effect on restart.
pub fn one_folder_script(windows: &Path) -> Option<String> {
    let line = fstab_line(windows)?;
    let point = mount_point(windows)?;
    Some(format!(
        "set -e; cp -n /etc/wsl.conf /etc/wsl.conf.ducky-orig; touch /etc/fstab; cp -n /etc/fstab /etc/fstab.ducky-orig; \
         awk '/^\\[/{{skip=($0==\"[automount]\")}} !skip' /etc/wsl.conf.ducky-orig > /etc/wsl.conf; \
         printf '\\n[automount]\\nenabled=false\\nmountFsTab=true\\n' >> /etc/wsl.conf; \
         grep -v ' drvfs ' /etc/fstab.ducky-orig > /etc/fstab || true; printf '%s\\n' {} >> /etc/fstab; mkdir -p {}",
        quote(&line),
        quote(&point)
    ))
}

/// Root shell script that puts automount back as it was (the fallback).
pub const RESTORE_SCRIPT: &str =
    "set -e; if [ -f /etc/wsl.conf.ducky-orig ]; then cp /etc/wsl.conf.ducky-orig /etc/wsl.conf; fi; if [ -f /etc/fstab.ducky-orig ]; then cp /etc/fstab.ducky-orig /etc/fstab; fi";

/// Prints `ducky-one-folder` only when `windows` is mounted and the drive itself is not.
pub fn check_script(windows: &Path) -> Option<String> {
    let (drive, _) = drive_path(windows)?;
    Some(format!("mountpoint -q {} && ! mountpoint -q /mnt/{drive} && echo ducky-one-folder", quote(&mount_point(windows)?)))
}

#[cfg(test)]
mod tests {
    use super::super::runtimes::{select_in, Selection, Target};
    use super::*;

    #[test]
    fn each_podman_row_has_an_https_url_and_a_sha256_per_arch() {
        for arch in [Arch::X64, Arch::Arm64] {
            let rows: Vec<_> = MANIFESTS.iter().filter(|row| row.arch == arch && row.os == Os::Windows).collect();
            assert_eq!(rows.len(), 1, "{arch:?}");
            let row = rows[0];
            assert!(row.url.starts_with("https://") && row.url.ends_with(".zip"), "{}", row.url);
            assert!(row.sha256.len() == 64 && row.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!((row.name, row.version, row.folder), ("podman", PODMAN_VERSION, "podman-6.2.1"));
        }
        assert_ne!(MANIFESTS[0].sha256, MANIFESTS[1].sha256);
    }

    #[test]
    fn the_row_for_this_arch_is_picked() {
        let dir = std::env::temp_dir().join(format!("ducky-wsl-{}", crate::api::uuid4()));
        for (arch, zip) in [(Arch::X64, "windows_amd64.zip"), (Arch::Arm64, "windows_arm64.zip")] {
            match select_in(&MANIFESTS, "podman", Some(Target { os: Os::Windows, arch }), &dir).unwrap() {
                Selection::Setup(row) => assert!(row.arch == arch && row.url.ends_with(zip), "{}", row.url),
                other => panic!("{other:?}"),
            }
        }
        if let Some(here) = Target::current().filter(|t| t.os == Os::Windows) {
            assert!(matches!(select_in(&MANIFESTS, "podman", Some(here), &dir).unwrap(), Selection::Setup(row) if row.arch == here.arch));
        }
        assert!(select_in(&MANIFESTS, "podman", Some(Target { os: Os::Linux, arch: Arch::X64 }), &dir).is_err());
    }

    #[test]
    fn without_wsl_the_gate_names_wsl_and_its_fix() {
        let reason = gate(false).unwrap_err();
        assert!(reason.split(|c: char| !c.is_alphanumeric()).any(|word| word == "WSL"));
        assert!(reason.contains("Install WSL 2 with: wsl --install"));
        assert!(gate(true).is_ok());
    }

    #[test]
    fn only_the_sandboxes_folder_is_mounted() {
        let root = Path::new(r"C:\Users\A B\AppData\Local\UEFN-Ducky\sandboxes");
        assert_eq!(mount_point(root).unwrap(), "/mnt/c/Users/A B/AppData/Local/UEFN-Ducky/sandboxes");
        assert_eq!(
            fstab_line(root).unwrap(),
            r"C:\\Users\\A\040B\\AppData\\Local\\UEFN-Ducky\\sandboxes /mnt/c/Users/A\040B/AppData/Local/UEFN-Ducky/sandboxes drvfs rw,noatime,uid=1000,gid=1000 0 0"
        );
        let script = one_folder_script(root).unwrap();
        assert!(script.contains("enabled=false") && script.contains("mountFsTab=true") && script.contains("/etc/wsl.conf.ducky-orig"));
        assert!(check_script(root).unwrap().contains("! mountpoint -q /mnt/c &&"));
        for bad in [r"\\server\share", r"C:", r"relative\path", r"C:\a\..\b"] {
            assert!(fstab_line(Path::new(bad)).is_none(), "{bad}");
        }
    }
}
