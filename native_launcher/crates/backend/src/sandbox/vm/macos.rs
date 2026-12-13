//! Ducky's Linux VM on macOS: Lima (`vmType: vz`) with Podman inside. Macs without
//! Seatbelt walls (macOS 13-14) run their sandboxes there, and every Mac runs images there.
//! Podman's own Mac installer is Apple silicon only; Lima also runs on Intel.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::runtimes::{self, Arch, Kind, Manifest, Os};
use super::super::paths;

pub const LIMA_VERSION: &str = "2.3.1";

/// Lima's release tarballs, checked against the release's `SHA256SUMS`.
pub const MANIFESTS: [Manifest; 2] = [
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Macos,
        arch: Arch::Arm64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Darwin-arm64.tar.gz",
        sha256: "79d2b6c357cfd1c4a93ead440d7f545c5b5e159d1c2090c4a2b418cfa4198bc1",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Macos,
        arch: Arch::X64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Darwin-x86_64.tar.gz",
        sha256: "56a2c9f6a78267d333ebd48da3e254898dc5dce81eb16757e8908404de909baf",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
];

/// The one Lima instance Ducky runs.
pub const INSTANCE: &str = "ducky";
const TEMPLATE: &str = include_str!("../lima.yaml");
const CPUS: u32 = 2;
/// Test-only: CI runners with fewer cores start the VM smaller (S9.17).
pub const CPU_OVERRIDE_ENV: &str = "DUCKY_TEST_VM_CPUS";
/// macOS `sun_path` is 104 bytes, terminator included.
const SOCKET_LIMIT: usize = 104;
/// Lima's longest socket under its home: `<home>/<instance>/sock/podman.sock`.
const LONGEST_SOCKET: &str = "sock/podman.sock";

/// `LIMA_HOME` under `home`: short on purpose, never under `Application Support`, so Lima's
/// sockets stay inside the 104-byte limit.
pub fn lima_home_in(home: &Path) -> PathBuf {
    home.join(".ducky-lima")
}

/// `LIMA_HOME` for this Mac's user.
pub fn lima_home() -> PathBuf {
    lima_home_in(&std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp")))
}

/// The longest socket path Lima makes for `instance` under `lima_home`.
pub fn longest_socket(lima_home: &Path, instance: &str) -> PathBuf {
    lima_home.join(instance).join(LONGEST_SOCKET)
}

fn socket_fits(lima_home: &Path, instance: &str) -> bool {
    longest_socket(lima_home, instance).as_os_str().len() < SOCKET_LIMIT
}

fn cpus(override_value: Option<&str>) -> u32 {
    override_value.and_then(|value| value.trim().parse::<u32>().ok()).filter(|count| (1..=CPUS).contains(count)).unwrap_or(CPUS)
}

/// The instance's `lima.yaml`: [`TEMPLATE`] with the sandboxes folder as its one mount.
pub fn render(sandboxes: &Path, cpu_override: Option<&str>) -> String {
    // A JSON string is a valid YAML double-quoted scalar: spaces and quotes stay safe.
    let location = Value::String(sandboxes.to_string_lossy().into_owned()).to_string();
    TEMPLATE.replace("@SANDBOXES@", &location).replace("@CPUS@", &cpus(cpu_override).to_string())
}

/// Start (first time: create) Ducky's Lima VM. Refuses off macOS.
pub async fn setup_macos(name: &str) -> Value {
    if !cfg!(target_os = "macos") {
        return json!({"ok": false, "error": "Lima is Ducky's VM on macOS only"});
    }
    let home = lima_home();
    if !socket_fits(&home, name) {
        return json!({"ok": false, "error": format!("{} is too long for Lima's sockets ({SOCKET_LIMIT} bytes)", longest_socket(&home, name).display())});
    }
    let lima = runtimes::setup("lima").await;
    if lima["ok"] != true {
        return lima;
    }
    let folder = PathBuf::from(lima["path"].as_str().unwrap_or_default());
    let (yaml, existing) = (home.join(format!("{name}.yaml")), home.join(name).join("lima.yaml"));
    let text = render(&paths::root(), std::env::var(CPU_OVERRIDE_ENV).ok().as_deref());
    let (at, quarantined) = (yaml.clone(), folder.clone());
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let prepared = tokio::task::spawn_blocking(move || {
        // Gatekeeper only asks about quarantined files; Ducky's own download has none, but clear it if present.
        let _ = std::process::Command::new("/usr/bin/xattr").args(["-dr", "com.apple.quarantine"]).arg(&quarantined).stdin(Stdio::null()).output();
        std::fs::create_dir_all(at.parent().unwrap_or(Path::new("."))).and_then(|()| std::fs::write(&at, text)).map(|()| existing.is_file())
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|done| done.map_err(|error| error.to_string()));
    let exists = match prepared {
        Ok(exists) => exists,
        Err(error) => return json!({"ok": false, "error": format!("could not write the Lima template: {error}")}),
    };
    let mut command = tokio::process::Command::new(folder.join("bin").join("limactl"));
    command.env("LIMA_HOME", &home).arg("start").arg("--tty=false");
    if exists {
        command.arg(name);
    } else {
        command.arg(format!("--name={name}")).arg(&yaml);
    }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(1800), command.output()).await {
        Ok(Ok(out)) if out.status.success() => json!({"ok": true, "vm": "lima", "name": name, "lima_home": home.to_string_lossy(), "version": LIMA_VERSION}),
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stderr);
            let said = said.trim();
            json!({"ok": false, "error": format!("limactl start failed: {}", said.chars().skip(said.chars().count().saturating_sub(800)).collect::<String>())})
        }
        Ok(Err(error)) => json!({"ok": false, "error": format!("limactl: {error}")}),
        Err(_) => json!({"ok": false, "error": "limactl start took longer than 1800 s"}),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn each_lima_row_has_a_url_and_a_sha256_per_arch() {
        for arch in [Arch::Arm64, Arch::X64] {
            let rows: Vec<&Manifest> = MANIFESTS.iter().filter(|spec| spec.arch == arch).collect();
            assert_eq!(rows.len(), 1, "{arch:?}");
            let spec = rows[0];
            let file = if arch == Arch::Arm64 { "arm64" } else { "x86_64" };
            assert_eq!((spec.name, spec.os, spec.kind), ("lima", Os::Macos, Kind::Tar));
            assert!(spec.url.starts_with("https://github.com/lima-vm/lima/releases/download/"));
            assert!(spec.url.ends_with(&format!("lima-{LIMA_VERSION}-Darwin-{file}.tar.gz")), "{}", spec.url);
            assert!(spec.sha256.len() == 64 && spec.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(spec.folder, format!("lima-{LIMA_VERSION}"));
            let tools = std::env::temp_dir();
            let mac = Some(runtimes::Target { os: Os::Macos, arch });
            assert!(runtimes::select_in(&MANIFESTS, "lima", mac, &tools).is_ok());
        }
    }

    #[test]
    fn lima_yaml_is_vz_and_mounts_only_the_sandboxes_folder() {
        let text = render(Path::new("/Users/a b/Library/Application Support/UEFN-Ducky/sandboxes"), None);
        assert!(text.contains("\nvmType: vz\n") && text.contains("\ncpus: 2\n") && text.contains("\nmemory: 2GiB\n") && text.contains("\ndisk: 20GiB\n"));
        assert!(!text.contains('@'), "an unfilled value: {text}");
        let mounts: Vec<&str> = text.lines().filter(|line| line.trim_start().starts_with("- location:")).collect();
        assert_eq!(mounts, ["- location: \"/Users/a b/Library/Application Support/UEFN-Ducky/sandboxes\""]);
        assert!(text.contains("  writable: true\n"));
        // No home mount: neither "~" nor the default-mounts base Lima adds it through.
        assert!(!text.contains("location: \"~\"") && !text.contains("_default/mounts"));
        assert!(text.contains("dnf -y install --best podman"));
        assert!(text.contains(r#"unqualified-search-registries = ["docker.io"]"#));
        assert!(text.contains("  hostLoopback: false\n"));
        // The test-only CPU override only ever shrinks the VM.
        assert!(render(Path::new("/s"), Some("1")).contains("\ncpus: 1\n"));
        for bad in ["0", "64", "two"] {
            assert!(render(Path::new("/s"), Some(bad)).contains("\ncpus: 2\n"), "{bad}");
        }
    }

    #[test]
    fn lima_yaml_forwards_ports_to_loopback_only() {
        let text = render(Path::new("/s"), None);
        let hosts: Vec<&str> = text.lines().map(str::trim).filter(|line| line.starts_with("hostIP:")).collect();
        assert_eq!(hosts, ["hostIP: 127.0.0.1"]);
        assert!(text.contains("hostSocket: \"{{.Dir}}/sock/podman.sock\""));
    }

    #[test]
    fn lima_yaml_rejects_the_host_gateway() {
        let text = render(Path::new("/s"), None);
        // Containers too (FORWARD), and on every boot: Lima reruns system provision scripts.
        for chain in ["OUTPUT", "FORWARD"] {
            assert!(text.contains(&format!("iptables -I {chain} 1 -d 192.168.5.2 -j REJECT")), "{chain}");
        }
        assert!(!text.contains("192.168.5.3 -j"), "DNS must stay open");
        assert!(text.contains("  hostLoopback: false\n"));
    }

    #[test]
    fn the_lima_home_is_short_enough_for_its_sockets() {
        // A 32-character macOS account name (the longest a short name gets).
        let home = lima_home_in(Path::new(&format!("/Users/{}", "u".repeat(32))));
        assert!(socket_fits(&home, INSTANCE), "{}", longest_socket(&home, INSTANCE).display());
        assert!(!home.to_string_lossy().contains("Application Support"));
        let support = Path::new("/Users/someone/Library/Application Support/UEFN-Ducky/vm/lima-home-folder");
        assert!(!socket_fits(support, "a-much-longer-instance-name"));
    }

    fn tar_gz(dir: &Path, folder: &str, out: &str) {
        #[cfg(windows)]
        let tar = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32").join("tar.exe");
        #[cfg(not(windows))]
        let tar = PathBuf::from("tar");
        let made = std::process::Command::new(tar).current_dir(dir).args(["-czf", out, folder]).status().unwrap();
        assert!(made.success());
    }

    #[test]
    fn a_tarball_unpacks_through_a_part_folder() {
        let dir = std::env::temp_dir().join(format!("ducky-lima-{}", crate::api::uuid4()));
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin").join("limactl"), "lima").unwrap();
        std::fs::create_dir_all(src.join("share")).unwrap();
        tar_gz(&src, ".", "../lima.tar.gz");
        std::fs::create_dir_all(src.join("empty")).unwrap();
        tar_gz(&src.join("empty"), ".", "../../broken.tar.gz");
        let dest = dir.join("tools").join(MANIFESTS[0].folder);
        // A leftover half-unpacked folder from an earlier try is replaced, never used.
        let part = dir.join("tools").join(format!("{}.part", MANIFESTS[0].folder));
        std::fs::create_dir_all(part.join("bin")).unwrap();
        std::fs::write(part.join("bin").join("limactl"), "stale").unwrap();
        let spec = &MANIFESTS[0];
        runtimes::install(&dir.join("lima.tar.gz"), &dest, spec.kind, spec.strip, spec.check).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join(spec.check)).unwrap(), "lima");
        assert!(!part.exists());
        // A tarball without limactl never replaces the ready folder.
        assert!(runtimes::install(&dir.join("broken.tar.gz"), &dest, spec.kind, spec.strip, spec.check).is_err());
        assert_eq!(std::fs::read_to_string(dest.join(spec.check)).unwrap(), "lima");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
