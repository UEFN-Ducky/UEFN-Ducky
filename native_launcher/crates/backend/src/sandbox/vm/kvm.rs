//! What a Linux PC needs for Ducky's Linux VM (Lima with QEMU, `vm::macos`): a usable
//! `/dev/kvm` and the PC's own QEMU. Without them the VM answers `cannot` with a fix a person
//! can follow; a container never falls back to the PC's own Docker or Podman. Also where the
//! PC's addresses are read for the guest firewall (`ip -o addr`).
//!
//! Only file checks and parsing here; `engine::PodmanDriver::probe` gathers the facts.

use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// The state of `/dev/kvm` for this account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kvm {
    Ready,
    /// No `/dev/kvm`: virtualization is off in the firmware, the CPU has none, or this Linux
    /// itself runs in a VM without nested virtualization.
    Missing,
    /// `/dev/kvm` is there but this account may not open it (not in the `kvm` group).
    NoAccess,
}

pub const KVM_DEVICE: &str = "/dev/kvm";

pub const KVM_MISSING: &str = "KVM is not available on this PC (/dev/kvm is missing: virtualization is off, or not passed to this Linux), so Ducky's Linux VM can't run and no container starts";
/// How to get KVM: the better way, and the only one once the slow VM is on.
pub const VIRTUALIZATION_FIX: &str = "Turn on virtualization (Intel VT-x or AMD-V/SVM) in the PC's BIOS/UEFI settings and restart. If this Linux runs in a VM, turn on nested virtualization for it. Then check that /dev/kvm exists.";
/// [`VIRTUALIZATION_FIX`] and the offer of the slow VM (`sandbox::slow_vm`), which only the person turns on.
pub const KVM_MISSING_FIX: &str = "Turn on virtualization (Intel VT-x or AMD-V/SVM) in the PC's BIOS/UEFI settings and restart. If this Linux runs in a VM, turn on nested virtualization for it. Then check that /dev/kvm exists. Or use the slow VM: turn it on in the Sandbox tab; containers then run without virtualization, many times slower.";
pub const KVM_NO_ACCESS: &str = "This account can't use KVM (/dev/kvm is not readable and writable for it), so Ducky's Linux VM can't run and no container starts";
pub const KVM_NO_ACCESS_FIX: &str = "Add your account to the kvm group: run `sudo usermod -aG kvm $USER`, then log out and back in.";
/// No `ip` program: the PC's addresses can't be listed, so they can't be blocked.
pub const NO_IP: &str = "the `ip` program (iproute2) is not on this PC, so its addresses can't be listed";

/// `/dev/kvm` at `device`: missing, or whether `can_open` (read and write for this account) holds.
pub fn kvm_at(device: &Path, can_open: impl FnOnce(&Path) -> bool) -> Kvm {
    if !device.exists() {
        Kvm::Missing
    } else if can_open(device) {
        Kvm::Ready
    } else {
        Kvm::NoAccess
    }
}

/// This PC's `/dev/kvm`.
pub fn kvm() -> Kvm {
    kvm_at(Path::new(KVM_DEVICE), read_write)
}

/// `kvm` as the VM's checks count it: a missing KVM is no obstacle once the person turned the
/// slow VM on. A closed `/dev/kvm` stays one: its fix is the group, not a slow VM.
pub fn allowed(kvm: Kvm, slow_vm_on: bool) -> Kvm {
    if kvm == Kvm::Missing && slow_vm_on { Kvm::Ready } else { kvm }
}

#[cfg(unix)]
fn read_write(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(text) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `text` is a NUL-terminated path that lives through the call.
    unsafe { libc::access(text.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn read_write(_path: &Path) -> bool {
    false
}

/// The QEMU programs Lima runs for this CPU: the system emulator and `qemu-img`.
pub fn qemu_programs(arm: bool) -> [&'static str; 2] {
    [if arm { "qemu-system-aarch64" } else { "qemu-system-x86_64" }, "qemu-img"]
}

/// The [`qemu_programs`] not on `path` (a PATH value). Only looks at files.
pub fn qemu_missing(arm: bool, path: Option<&OsStr>) -> Vec<String> {
    qemu_programs(arm).into_iter().filter(|name| !crate::sandbox::walls::bwrap::program_on_path(name, path)).map(String::from).collect()
}

/// This CPU is Arm (aarch64).
pub fn arm() -> bool {
    cfg!(target_arch = "aarch64")
}

/// The reason for a PC without the QEMU programs in `missing`.
pub fn qemu_reason(missing: &[String]) -> String {
    format!("QEMU is not installed on this PC ({} missing), so Ducky's Linux VM can't run and no container starts", missing.join(", "))
}

/// The fix for a Linux without QEMU, by distribution (`/etc/os-release`'s `ID` and `ID_LIKE`).
pub fn install_qemu_fix(distro: Option<&str>, arm: bool) -> String {
    let ids = distro.unwrap_or_default().to_lowercase();
    let has = |id: &str| ids.split_whitespace().any(|w| w == id);
    let line = if has("ubuntu") || has("debian") {
        if arm { "sudo apt install qemu-system-arm qemu-efi-aarch64 qemu-utils" } else { "sudo apt install qemu-system-x86 qemu-utils" }
    } else if has("fedora") || has("rhel") || has("centos") || has("rocky") || has("almalinux") {
        "sudo dnf install qemu-kvm qemu-img"
    } else if has("arch") || has("manjaro") {
        "sudo pacman -S qemu-base"
    } else if has("opensuse") || has("suse") || has("opensuse-tumbleweed") || has("opensuse-leap") {
        if arm { "sudo zypper install qemu-arm qemu-tools" } else { "sudo zypper install qemu-x86 qemu-tools" }
    } else if has("alpine") {
        if arm { "sudo apk add qemu-system-aarch64 qemu-img" } else { "sudo apk add qemu-system-x86_64 qemu-img" }
    } else {
        return "Install QEMU (the system emulator for this CPU and qemu-img) with your distribution's package manager, then try again.".into();
    };
    format!("Install QEMU: {line}, then try again.")
}

/// `/etc/os-release`'s `ID` and `ID_LIKE` words, unquoted (`ubuntu debian`).
pub fn distro_from(os_release: &str) -> Option<String> {
    let words: Vec<String> = os_release
        .lines()
        .filter_map(|line| line.strip_prefix("ID=").or_else(|| line.strip_prefix("ID_LIKE=")))
        .map(|value| value.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        .filter(|value| !value.is_empty())
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// This PC's distribution words, or None when `/etc/os-release` can't be read.
#[allow(clippy::disallowed_methods)] // one small file
pub fn distro() -> Option<String> {
    std::fs::read_to_string("/etc/os-release").ok().as_deref().and_then(distro_from)
}

/// Why this PC can't run Ducky's Linux VM at all, with the fix: `(reason, fix)` for a Linux
/// without a usable KVM (or the slow VM instead of it) or QEMU, None otherwise (and off Linux).
/// Files only: runs nothing.
pub fn host_refusal() -> Option<(String, String)> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let arm = arm();
    refusal_from(kvm(), crate::sandbox::slow_vm::on(), qemu_missing(arm, std::env::var_os("PATH").as_deref()), distro(), arm)
}

fn refusal_from(kvm: Kvm, slow_vm_on: bool, qemu_missing: Vec<String>, distro: Option<String>, arm: bool) -> Option<(String, String)> {
    let probes = super::engine::Probes { kvm: Some(allowed(kvm, slow_vm_on)), qemu_missing, distro, arm, ..Default::default() };
    match super::engine::state_from(super::engine::Os::Linux, "", &probes) {
        super::engine::MachineState::Cannot { reason, fix } => Some((reason, fix)),
        _ => None,
    }
}

/// The `ip` program: the first of the usual places that has it. Never a sandbox's.
pub fn ip_program() -> Option<PathBuf> {
    ["/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip", "/bin/ip"].into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// The addresses in `ip -o addr show` output
/// (`2: eth0    inet 192.168.1.20/24 brd … scope global eth0`, `inet6 fe80::1/64 …`).
pub fn ip_addr_addresses(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip_while(|w| *w != "inet" && *w != "inet6");
            words.next()?;
            words.next()
        })
        .filter_map(|word| word.split('/').next()?.split('%').next()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_is_missing_ready_or_closed_to_this_account() {
        let gone = std::env::temp_dir().join(format!("ducky-no-kvm-{}", crate::api::uuid4()));
        assert_eq!(kvm_at(&gone, |_| panic!("a missing device is never opened")), Kvm::Missing);
        let here = std::env::temp_dir();
        assert_eq!(kvm_at(&here, |_| true), Kvm::Ready);
        assert_eq!(kvm_at(&here, |_| false), Kvm::NoAccess);
        // The real check answers one of the three without panicking.
        let _ = kvm();
    }

    #[test]
    fn each_kvm_refusal_names_its_fix() {
        assert!(KVM_MISSING.contains("/dev/kvm") && KVM_MISSING_FIX.contains("BIOS/UEFI") && KVM_MISSING_FIX.contains("nested virtualization"));
        assert!(KVM_NO_ACCESS_FIX.contains("sudo usermod -aG kvm $USER") && KVM_NO_ACCESS_FIX.contains("log out"));
        // "virtualiz" in the missing reason: the walls level reads it as virtualization off
        // (`vm::req_from`); the group refusal is not about the firmware.
        assert!(KVM_MISSING.contains("virtualization") && !KVM_NO_ACCESS.to_lowercase().contains("virtualiz"));
    }

    #[test]
    fn off_refuses_as_before() {
        let (reason, fix) = refusal_from(Kvm::Missing, false, Vec::new(), None, false).unwrap();
        assert_eq!(reason, KVM_MISSING);
        // Virtualization first, then the offer.
        assert!(fix.starts_with(VIRTUALIZATION_FIX) && fix.contains("Or use the slow VM"), "{fix}");
        assert_eq!(refusal_from(Kvm::Ready, false, Vec::new(), None, false), None);
    }

    #[test]
    fn no_access_offers_the_group_not_the_slow_vm() {
        for on in [false, true] {
            let (reason, fix) = refusal_from(Kvm::NoAccess, on, Vec::new(), None, false).unwrap();
            assert_eq!((reason.as_str(), fix.as_str()), (KVM_NO_ACCESS, KVM_NO_ACCESS_FIX));
            assert!(!fix.contains("slow VM"));
        }
    }

    #[test]
    fn the_slow_vm_still_needs_qemu() {
        assert_eq!(refusal_from(Kvm::Missing, true, Vec::new(), None, false), None);
        let (reason, fix) = refusal_from(Kvm::Missing, true, vec!["qemu-img".into()], Some("debian".into()), false).unwrap();
        assert!(reason.contains("QEMU is not installed") && fix.contains("sudo apt install"), "{reason} {fix}");
    }

    #[test]
    fn qemu_is_looked_for_on_path_by_cpu() {
        assert_eq!(qemu_programs(false), ["qemu-system-x86_64", "qemu-img"]);
        assert_eq!(qemu_programs(true), ["qemu-system-aarch64", "qemu-img"]);
        let empty = std::env::temp_dir().join(format!("ducky-no-qemu-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(qemu_missing(false, Some(empty.as_os_str())), ["qemu-system-x86_64", "qemu-img"]);
        assert_eq!(qemu_missing(false, None), ["qemu-system-x86_64", "qemu-img"], "no PATH, nothing found");
        assert!(qemu_reason(&qemu_missing(true, Some(empty.as_os_str()))).contains("qemu-system-aarch64, qemu-img missing"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in qemu_programs(false) {
                let at = empty.join(name);
                std::fs::write(&at, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert!(qemu_missing(false, Some(empty.as_os_str())).is_empty());
        }
        let _ = std::fs::remove_dir_all(empty);
    }

    #[test]
    fn the_qemu_fix_is_the_distributions_own_line() {
        assert_eq!(install_qemu_fix(Some("ubuntu debian"), false), "Install QEMU: sudo apt install qemu-system-x86 qemu-utils, then try again.");
        assert!(install_qemu_fix(Some("ubuntu debian"), true).contains("qemu-efi-aarch64"));
        assert!(install_qemu_fix(Some("fedora"), false).contains("sudo dnf install qemu-kvm qemu-img"));
        assert!(install_qemu_fix(Some("arch"), false).contains("pacman -S qemu-base"));
        assert!(install_qemu_fix(Some("opensuse-leap suse"), false).contains("zypper"));
        assert!(install_qemu_fix(None, false).starts_with("Install QEMU (the system emulator"));
    }

    #[test]
    fn the_distribution_comes_from_os_release() {
        let ubuntu = "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(distro_from(ubuntu).as_deref(), Some("ubuntu debian"));
        assert_eq!(distro_from("ID=\"rhel\"\nID_LIKE=\"fedora centos\"\n").as_deref(), Some("rhel fedora centos"));
        assert_eq!(distro_from("NAME=x\n"), None);
        assert_eq!(install_qemu_fix(distro_from(ubuntu).as_deref(), false), install_qemu_fix(Some("ubuntu debian"), false));
    }

    #[test]
    fn every_address_of_the_pc_is_read_from_ip_addr() {
        let text = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever preferred_lft forever\n\
                    1: lo    inet6 ::1/128 scope host noprefixroute \\       valid_lft forever\n\
                    2: eth0    inet 192.168.1.20/24 metric 100 brd 192.168.1.255 scope global dynamic eth0\\       valid_lft 86000sec\n\
                    2: eth0    inet6 2001:db8::20/64 scope global dynamic mngtmpaddr \\       valid_lft 86000sec\n\
                    2: eth0    inet6 fe80::1c2:3/64 scope link \\       valid_lft forever\n\
                    3: docker0    inet 172.17.0.1/16 brd 172.17.255.255 scope global docker0\\       valid_lft forever\n\
                    4: virbr0    inet 192.168.122.1/24 brd 192.168.122.255 scope global virbr0\n";
        let found = ip_addr_addresses(text);
        let want: Vec<IpAddr> = ["127.0.0.1", "::1", "192.168.1.20", "2001:db8::20", "fe80::1c2:3", "172.17.0.1", "192.168.122.1"].iter().map(|ip| ip.parse().unwrap()).collect();
        assert_eq!(found, want);
        // Fed to the guest firewall: bridges and other engines' gateways are the PC too.
        let script = super::super::macos::host_block_rules_for(super::super::macos::QEMU, &found);
        for ip in ["192.168.1.20", "172.17.0.1", "192.168.122.1"] {
            assert!(script.contains(&format!("iptables -A DUCKY-HOST -d {ip} -j REJECT")), "{ip}\n{script}");
        }
        assert!(!script.contains("-d 127.0.0.1 "), "loopback stays out: the port forwards land there");
        assert!(ip_addr_addresses("garbage\n\n").is_empty());
    }

    /// The one real run on a Linux PC with KVM and QEMU, in a throwaway data root:
    /// `DUCKY_REAL_LINUX_VM=1 cargo test -p backend --lib real_linux_vm -- --ignored --nocapture`.
    /// Sets the VM up as the Sandbox tab does, runs a container in it, checks the guest and a
    /// container are refused the PC's own address and the gateway, then removes it all.
    #[test]
    #[ignore]
    #[allow(clippy::disallowed_methods)]
    fn real_linux_vm_sets_up_runs_blocks_the_pc_and_goes_away() {
        if std::env::var("DUCKY_REAL_LINUX_VM").as_deref() != Ok("1") || !cfg!(target_os = "linux") {
            eprintln!("skipped: set DUCKY_REAL_LINUX_VM=1 on a Linux PC with KVM and QEMU");
            return;
        }
        let data = std::env::temp_dir().join(format!("ducky-real-vm-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&data).unwrap();
        // SAFETY: this ignored test runs alone (`--ignored` with its own name), before any thread reads it.
        unsafe { std::env::set_var("XDG_DATA_HOME", &data) };
        assert!(host_refusal().is_none(), "this PC can't run the VM: {:?}", host_refusal());
        let vm = super::super::vm();
        let started = std::time::Instant::now();
        // As the Sandbox tab does: asked again while the set-up says "try again shortly".
        loop {
            match vm.set_up_blocking() {
                Ok(()) => break,
                Err(super::super::VmError::Refused { fix, .. }) if fix == super::super::engine::TRY_AGAIN && started.elapsed() < std::time::Duration::from_secs(2700) => {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                }
                Err(e) => panic!("set-up after {:?}: {e}", started.elapsed()),
            }
        }
        eprintln!("set up in {:?}; status {}", started.elapsed(), super::super::status());
        let machine = vm.engine().machine().to_string();
        let limactl = super::super::engine::limactl(&super::super::engine::Paths::this_ducky());
        // A container, in the VM.
        let out = vm.podman().command(&["run", "--rm", "docker.io/library/alpine:3.20", "echo", "in-the-vm"]).output().unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("in-the-vm"), "{out:?}");
        // Registry pulls through Ducky's runner: the auth file's bytes reach the guest over stdin.
        // A made-up login reaches Docker Hub and is turned down there (not "file not accessible").
        {
            use crate::sandbox::registry::{Client as _, PodmanClient, PullError, Reference, Secret};
            let client = PodmanClient::new(data.join("auth"), crate::sandbox::registry::podman_runner(super::super::Machine::Shared), Box::new(|| true));
            let r = Reference::parse("docker.io/library/busybox:1.36");
            let public = client.manifest(&r, "linux/amd64", None).unwrap_or_else(|e| panic!("public pull: {e:?}"));
            eprintln!("public pull: {} {}", public.digest, public.platform);
            let login = client.manifest(&r, "linux/amd64", Some(&Secret::new("ducky-test:not-a-real-token")));
            assert!(matches!(login, Ok(_) | Err(PullError::Denied)), "pull with a login: {login:?}");
            eprintln!("pull with a login: {login:?}");
            let left = limactl.command(&["shell", &machine, "sh", "-c", "ls -A \"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\""]).output().unwrap();
            let left = String::from_utf8_lossy(&left.stdout);
            assert!(!left.contains("ducky-file-"), "a guest copy is left: {left}");
            assert_eq!(std::fs::read_dir(data.join("auth")).map(|d| d.count()).unwrap_or(0), 0, "a PC copy is left");
            eprintln!("guest runtime folder after the pulls: {}", left.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        // A server on every address of the PC: neither the guest nor a container reaches it.
        let server = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let listed = std::process::Command::new(ip_program().expect("ip")).args(["-o", "addr", "show"]).output().unwrap();
        let pc = ip_addr_addresses(&String::from_utf8_lossy(&listed.stdout)).into_iter().find(|ip| ip.is_ipv4() && !ip.is_loopback()).expect("a PC address");
        for target in [pc.to_string(), super::super::macos::HOST_GATEWAY.to_string()] {
            let guest = limactl.command(&["shell", &machine, "timeout", "5", "bash", "-c", &format!("</dev/tcp/{target}/{port}")]).output().unwrap();
            assert!(!guest.status.success(), "the guest reached the PC at {target}:{port}");
            let boxed = vm.podman().command(&["run", "--rm", "docker.io/library/alpine:3.20", "nc", "-z", "-w", "5", &target, &port.to_string()]).output().unwrap();
            assert!(!boxed.status.success(), "a container reached the PC at {target}:{port}");
            eprintln!("{target}:{port} refused from the guest and from a container");
        }
        drop(server);
        // Removal, as `--remove-sandbox-vm` decides it.
        let facts = crate::cli::read_vm_facts();
        let (w, blockers) = crate::cli::vm_removal(&facts);
        let removed = super::super::uninstall::remove_everything(&w, &blockers, super::super::uninstall::run_program, |d| std::fs::remove_dir_all(d)).unwrap_or_else(|e| panic!("removal refused: {e}"));
        eprintln!("removed: {}", removed.to_json());
        assert!(removed.ok(), "{}", removed.to_json());
        assert!(!w.lima_home.join(&machine).exists(), "the VM's folder is still there");
        let _ = std::fs::remove_dir_all(&data);
    }
}
