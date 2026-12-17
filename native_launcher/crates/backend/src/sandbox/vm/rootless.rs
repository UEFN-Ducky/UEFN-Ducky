//! The real cluster on Linux, the rootless way (kind on the person's own
//! rootless Podman). kind needs its own cgroup scope with delegated CPU
//! control and two Podman settings; this module builds those commands and
//! checks the host. Std only: callers run the commands (S7.10 owns `kind`).
//! Nothing of the PC is mounted into the node: no extra mounts are added here.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use super::contracts::Budget;
use std::path::{Path, PathBuf};
use std::process::Command;

/// kind picks its container engine from this variable.
pub const KIND_PROVIDER: &str = "KIND_EXPERIMENTAL_PROVIDER";
/// Adds Ducky's settings on top of the person's containers.conf. Never
/// `CONTAINERS_CONF`: that one replaces their config (S1.11).
pub const CONF_OVERRIDE: &str = "CONTAINERS_CONF_OVERRIDE";
/// Ducky's own Podman settings (`log_driver`, `pids_limit`).
pub const DUCKY_CONTAINERS_CONF: &str = include_str!("../containers.conf");
/// First systemd that delegates `cpu` to user services by default.
pub const MIN_SYSTEMD: u32 = 252;
/// Drop-in the .deb/.rpm post-install writes on an older systemd.
pub const DELEGATE_DROPIN_PATH: &str = "/etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf";
pub const DELEGATE_DROPIN: &str = "[Service]\nDelegate=yes\n";

/// iptables modules rootless kind needs; only root can load them (kind's
/// rootless page, S1.11). Ducky never loads them: the refusal names the command.
pub const KIND_KERNEL_MODULES: [&str; 4] = ["ip_tables", "iptable_nat", "ip6_tables", "ip6table_nat"];

const REFUSAL: &str = "A real cluster needs systemd 252 or newer here, or Ducky's package. Use sandbox_kube_apply.";

/// Writes Ducky's containers.conf into `dir` and returns its path.
pub fn write_containers_conf(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("containers.conf");
    std::fs::write(&path, DUCKY_CONTAINERS_CONF)?;
    Ok(path)
}

/// Ducky's Podman environment on Linux: the override file on top of the
/// person's config.
pub fn linux_podman_env(conf: &Path) -> Vec<(String, String)> {
    vec![(CONF_OVERRIDE.into(), conf.to_string_lossy().into_owned()), super::compose::provider()]
}

/// Environment for every `kind` call on every OS: Ducky's Podman environment
/// plus the Podman provider (any provider already in it is replaced).
pub fn kind_env(podman_env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env: Vec<_> = podman_env.iter().filter(|(k, _)| k != KIND_PROVIDER).cloned().collect();
    env.push((KIND_PROVIDER.into(), "podman".into()));
    env
}

/// `kind create cluster <args>` as program + argument array. On Linux it runs
/// in its own delegated user scope (kind's rootless page).
pub fn kind_create(linux: bool, args: &[String]) -> (String, Vec<String>) {
    let kind = ["kind", "create", "cluster"].map(String::from);
    if !linux {
        return (kind[0].clone(), kind[1..].iter().chain(args).cloned().collect());
    }
    let scope = ["--user", "--scope", "-p", "Delegate=yes"].map(String::from);
    ("systemd-run".into(), scope.into_iter().chain(kind).chain(args.iter().cloned()).collect())
}

/// `podman update` arguments that hold the node container to the clusters'
/// share (S6.13).
pub fn node_cap_args(node: &str, share: Budget) -> Vec<String> {
    vec![
        "update".into(),
        "--memory".into(),
        format!("{}m", share.memory_mb),
        "--cpus".into(),
        share.cpus.to_string(),
        node.into(),
    ]
}

/// What `linux_cluster_ready` reads from the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostFacts {
    /// `podman info` reports cgroups v2.
    pub cgroup_v2: bool,
    /// Major version from `systemctl --version`.
    pub systemd: Option<u32>,
    /// The user service's `cgroup.controllers` line.
    pub user_controllers: Option<String>,
    /// Running from the AppImage, which has no post-install step.
    pub appimage: bool,
    /// Entries of `KIND_KERNEL_MODULES` neither loaded nor built in.
    pub missing_modules: Vec<String>,
}

/// The kernel modules `is_present` does not find, in `KIND_KERNEL_MODULES` order.
pub fn missing_modules(is_present: impl Fn(&str) -> bool) -> Vec<String> {
    KIND_KERNEL_MODULES.iter().filter(|m| !is_present(m)).map(|m| m.to_string()).collect()
}

/// Loaded or built in: `/sys/module/<name>` exists, or the kernel's
/// `modules.builtin` lists it (built-ins without parameters have no sysfs dir).
pub fn module_present(name: &str, sys_module: &Path, builtin_list: &str) -> bool {
    sys_module.join(name).exists()
        || builtin_list.lines().any(|l| l.rsplit('/').next().and_then(|f| f.strip_suffix(".ko")) == Some(name))
}

/// Runs `start` (downloads, `kind create`) only when the host is ready, so a
/// refusal comes before anything is fetched or created.
pub fn ready_then<T>(facts: &HostFacts, start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    cluster_ready(facts)?;
    start()
}

/// Can a rootless kind cluster start here? Err is the refusal with its fix.
pub fn cluster_ready(f: &HostFacts) -> Result<(), String> {
    if !f.missing_modules.is_empty() {
        let names = f.missing_modules.join(" ");
        return Err(format!(
            "A real cluster needs these kernel modules loaded: {names}. Run: sudo modprobe -a {names}. Use sandbox_kube_apply meanwhile."
        ));
    }
    if !f.cgroup_v2 {
        return Err("A real cluster needs cgroup v2 here (Podman reports v1). Use sandbox_kube_apply.".into());
    }
    let new_systemd = f.systemd.is_some_and(|v| v >= MIN_SYSTEMD);
    let cpu = f.user_controllers.as_deref().is_some_and(|c| c.split_whitespace().any(|w| w == "cpu"));
    if new_systemd || cpu {
        return Ok(());
    }
    if !f.appimage {
        return Err(REFUSAL.into());
    }
    Err(format!(
        "{REFUSAL} Or run these two commands once, then log out and back in:\n  {}\n  sudo systemctl daemon-reload",
        dropin_command()
    ))
}

fn dropin_command() -> String {
    let dir = DELEGATE_DROPIN_PATH.rsplit_once('/').map_or("", |(d, _)| d);
    format!("sudo mkdir -p {dir} && printf '[Service]\\nDelegate=yes\\n' | sudo tee {DELEGATE_DROPIN_PATH}")
}

/// Shell for the .deb and .rpm post-install scripts: writes the delegate
/// drop-in only when systemd is older than 252, then reloads systemd.
pub fn postinstall_script() -> String {
    let dir = DELEGATE_DROPIN_PATH.rsplit_once('/').map_or("", |(d, _)| d);
    format!(
        "v=$(systemctl --version 2>/dev/null | awk 'NR==1{{print $2}}')\n\
         if [ -n \"$v\" ] && [ \"$v\" -lt {MIN_SYSTEMD} ] 2>/dev/null; then\n\
         \x20 mkdir -p {dir}\n\
         \x20 printf '[Service]\\nDelegate=yes\\n' > {DELEGATE_DROPIN_PATH}\n\
         \x20 systemctl daemon-reload || true\n\
         fi\n"
    )
}

/// First line of `systemctl --version` ("systemd 255 (255.4-1)") → 255.
pub fn parse_systemd_version(out: &str) -> Option<u32> {
    let mut words = out.lines().next()?.split_whitespace();
    (words.next()? == "systemd").then_some(())?;
    words.next()?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

fn stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Probes this PC: cgroup v2 from `podman info`, systemd version, and the
/// user service's controllers file.
pub fn linux_cluster_ready() -> Result<(), String> {
    let cgroups = stdout("podman", &["info", "--format", "{{.Host.CgroupsVersion}}"]);
    let facts = HostFacts {
        cgroup_v2: cgroups.is_some_and(|v| v.trim() == "v2"),
        systemd: stdout("systemctl", &["--version"]).as_deref().and_then(parse_systemd_version),
        user_controllers: user_uid().and_then(|uid| {
            std::fs::read_to_string(format!(
                "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.controllers"
            ))
            .ok()
        }),
        appimage: std::env::var_os("APPIMAGE").is_some(),
        missing_modules: {
            let release = stdout("uname", &["-r"]).unwrap_or_default();
            let builtin = std::fs::read_to_string(format!("/lib/modules/{}/modules.builtin", release.trim()))
                .unwrap_or_default();
            missing_modules(|m| module_present(m, Path::new("/sys/module"), &builtin))
        },
    };
    cluster_ready(&facts)
}

#[cfg(unix)]
fn user_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn user_uid() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn kind_always_gets_the_podman_provider() {
        let podman = linux_podman_env(Path::new("/d/containers.conf"));
        for base in [podman.clone(), Vec::new(), vec![(KIND_PROVIDER.into(), "docker".into())]] {
            let env = kind_env(&base);
            let providers: Vec<_> = env.iter().filter(|(k, _)| k == KIND_PROVIDER).collect();
            assert_eq!(providers, [&(KIND_PROVIDER.to_string(), "podman".to_string())]);
        }
        assert!(kind_env(&podman).contains(&(CONF_OVERRIDE.into(), "/d/containers.conf".into())));
        assert!(!kind_env(&podman).iter().any(|(k, _)| k == "CONTAINERS_CONF"));
    }

    #[test]
    fn an_old_systemd_is_refused_with_the_fix() {
        let old = HostFacts {
            cgroup_v2: true,
            systemd: Some(249),
            user_controllers: Some("memory pids".into()),
            ..HostFacts::default()
        };
        assert_eq!(cluster_ready(&old), Err(REFUSAL.into()));
        let app = cluster_ready(&HostFacts { appimage: true, ..old.clone() }).unwrap_err();
        assert!(app.starts_with(REFUSAL) && app.contains(DELEGATE_DROPIN_PATH) && app.contains("sudo systemctl daemon-reload"));
        // The package's drop-in delegated cpu: an old systemd is fine then.
        assert_eq!(cluster_ready(&HostFacts { user_controllers: Some("cpuset cpu io memory pids".into()), ..old.clone() }), Ok(()));
        assert_eq!(cluster_ready(&HostFacts { systemd: Some(252), ..old.clone() }), Ok(()));
        assert!(cluster_ready(&HostFacts { cgroup_v2: false, systemd: Some(255), ..old }).unwrap_err().contains("cgroup v2"));
        assert_eq!(parse_systemd_version("systemd 255 (255.4-1ubuntu8)\n+PAM"), Some(255));
        assert_eq!(parse_systemd_version("systemd 249\n"), Some(249));
        assert_eq!(parse_systemd_version("other 1"), None);
        let post = postinstall_script();
        assert!(post.contains("-lt 252") && post.contains(DELEGATE_DROPIN_PATH) && post.contains("daemon-reload"));
    }

    #[test]
    fn on_linux_kind_starts_in_its_own_scope() {
        let args = s(&["--name", "ducky"]);
        let (prog, argv) = kind_create(true, &args);
        assert_eq!(prog, "systemd-run");
        assert_eq!(argv, s(&["--user", "--scope", "-p", "Delegate=yes", "kind", "create", "cluster", "--name", "ducky"]));
        assert_eq!(kind_create(false, &args), ("kind".into(), s(&["create", "cluster", "--name", "ducky"])));
        assert_eq!(
            node_cap_args("ducky-control-plane", Budget { memory_mb: 4096, cpus: 2 }),
            s(&["update", "--memory", "4096m", "--cpus", "2", "ducky-control-plane"])
        );
    }

    fn ready_host() -> HostFacts {
        HostFacts { cgroup_v2: true, systemd: Some(255), ..HostFacts::default() }
    }

    #[test]
    fn a_missing_kernel_module_is_refused_with_the_modprobe_line() {
        let missing = missing_modules(|m| m != "ip6table_nat" && m != "iptable_nat");
        assert_eq!(missing, s(&["iptable_nat", "ip6table_nat"]));
        let err = cluster_ready(&HostFacts { missing_modules: missing, ..ready_host() }).unwrap_err();
        assert_eq!(
            err,
            "A real cluster needs these kernel modules loaded: iptable_nat ip6table_nat. \
             Run: sudo modprobe -a iptable_nat ip6table_nat. Use sandbox_kube_apply meanwhile."
        );
        assert_eq!(cluster_ready(&ready_host()), Ok(()));
    }

    #[test]
    fn a_built_in_module_counts_as_loaded() {
        let sys = std::env::temp_dir().join(format!("ducky-sysmod-{}", std::process::id()));
        std::fs::create_dir_all(sys.join("ip_tables")).unwrap();
        let builtin = "kernel/net/ipv4/netfilter/iptable_nat.ko\nkernel/net/ipv6/netfilter/ip6_tables.ko\n";
        let missing = missing_modules(|m| module_present(m, &sys, builtin));
        std::fs::remove_dir_all(&sys).unwrap();
        assert_eq!(missing, s(&["ip6table_nat"]));
    }

    #[test]
    fn the_module_check_runs_before_any_download() {
        let mut fetched = false;
        let facts = HostFacts { missing_modules: s(&["ip_tables"]), ..ready_host() };
        let err = ready_then(&facts, || {
            fetched = true;
            Ok(())
        });
        assert!(err.unwrap_err().contains("sudo modprobe -a ip_tables"));
        assert!(!fetched);
        assert_eq!(ready_then(&ready_host(), || Ok(7)), Ok(7));
    }

    #[test]
    fn duckys_containers_conf_sets_both_options() {
        let lines: Vec<_> = DUCKY_CONTAINERS_CONF.lines().map(str::trim).collect();
        assert!(lines.contains(&"[containers]"));
        assert!(lines.contains(&"log_driver = \"k8s-file\""));
        assert!(lines.contains(&"pids_limit = 65536"));
        let dir = std::env::temp_dir().join(format!("ducky-conf-{}", std::process::id()));
        let path = write_containers_conf(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DUCKY_CONTAINERS_CONF);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
