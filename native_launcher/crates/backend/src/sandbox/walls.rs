//! Sandbox walls (`backend/sandbox/walls`): the OS-enforced fence around what a sandbox
//! starts. This file is the interface every wall author builds against: the versioned
//! [`Policy`], the [`CommandSpec`] / [`Inherit`] / [`GitGrant`] / [`Os`] input shapes, the
//! native self-test result ([`Probe`]), the chosen [`Level`], the launch shape
//! ([`WrapSpec`]) and the per-OS [`Adapter`].
//!
//! There is no unwalled fallback: a sandbox run with no registered adapter for this OS
//! is refused ([`adapter_for`]), and a failed native self-test picks Ducky's Linux VM only
//! when every VM requirement holds ([`select`]), else [`Level::Missing`] with the fix.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// The implementation modules. Each stays gated until its owner's file is on main and the
// wall-link step registers it here (a gated `mod` is never looked up, so main builds).
#[cfg(any())]
mod policy; // to_json / from_json / MXC request / policy_for (S2.4)
#[cfg(any())]
mod quote; // MXC commandLine quoting (S2.4, S2.6)
#[cfg(any())]
mod level; // the real native self-test feeding `select` (S2.9)
#[cfg(any())]
mod wrapper; // wrap / for_path / command / tokio_command (S2.9)
pub mod denials; // what a traced run's walls denied (S3.9)

/// The rules format this build reads and writes. A policy with any other `v` is refused.
pub const POLICY_VERSION: u32 = 1;

/// Whether walled code may reach the host's own loopback (S1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Loopback {
    Closed,
    Open,
}

/// One sandbox's rules, as passed to the walled child in `DUCKY_WALLS_POLICY`.
/// Unknown fields are refused, so a newer Ducky's rules never half-apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub v: u32,
    /// Collision-checked container ID bound to the full owner and engine.
    pub container: String,
    pub rw: Vec<PathBuf>,
    pub ro: Vec<PathBuf>,
    pub deny: Vec<PathBuf>,
    /// Folders that may be listed but not read.
    pub list: Vec<PathBuf>,
    /// Outbound network allowed by default.
    pub egress: bool,
    /// Inbound connections from the local network allowed.
    pub lan: bool,
    pub loopback: Loopback,
    pub deny_ports: Vec<u16>,
    /// The child may open windows (MXC `ui.disable = !windows`).
    pub windows: bool,
    pub env_keep: Vec<String>,
    pub pidfile: Option<PathBuf>,
    /// Record denials (MXC `processContainer.captureDenials`).
    pub trace: bool,
}

impl Policy {
    /// Fail closed on a rules version this build does not know.
    pub fn check_version(&self) -> Result<(), String> {
        if self.v == POLICY_VERSION {
            Ok(())
        } else {
            Err(format!(
                "sandbox rules version {} is not supported (this Ducky reads version {POLICY_VERSION}); update Ducky",
                self.v
            ))
        }
    }
}

/// What to start inside the walls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Passed as `KEY=VALUE`; nothing else is inherited (`inheritDefaultEnv: false`).
    pub env: Vec<(String, String)>,
}

/// What a wrapped child carries over from the launcher (S2.9 `Wrapper::wrap`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inherit {
    pub env_keep: Vec<String>,
    pub pidfile: Option<PathBuf>,
    pub trace: bool,
}

/// A git repository a sandbox may use: its worktree read-write, the shared repo
/// read-only unless `write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitGrant {
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Windows,
    Mac,
    Linux,
}

impl Os {
    /// The OS this build runs on; `None` where Ducky has no walls at all.
    pub fn host() -> Option<Os> {
        if cfg!(target_os = "windows") {
            Some(Os::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Os::Mac)
        } else if cfg!(target_os = "linux") {
            Some(Os::Linux)
        } else {
            None
        }
    }
}

/// What Ducky's Linux VM needs before it can stand in for native walls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmReq {
    pub virtualization: bool,
    pub installed: bool,
    pub image: bool,
}

impl VmReq {
    pub fn holds(&self) -> bool {
        self.missing().is_empty()
    }

    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.virtualization {
            out.push("turn on virtualization (VT-x / AMD-V) in the PC's firmware");
        }
        if !self.installed {
            out.push("install Ducky's Linux VM");
        }
        if !self.image {
            out.push("download the VM's sandbox image");
        }
        out
    }
}

/// The request-aware native self-test's answer, plus what the VM fallback needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub os: Os,
    /// `Err(why)` when the native walls failed their self-test for this policy.
    pub native: Result<(), String>,
    pub vm: VmReq,
}

/// How a sandbox run is fenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Level {
    /// Walls are switched off: nothing is wrapped.
    Off,
    Native,
    Vm,
    /// No walls available: the run is refused with this fix.
    Missing(String),
}

/// Pick the level from a probe. Native first, the VM only if its requirements hold,
/// else refuse.
pub fn select(walls_on: bool, probe: &Probe) -> Level {
    if !walls_on {
        return Level::Off;
    }
    match &probe.native {
        Ok(()) => Level::Native,
        Err(_) if probe.vm.holds() => Level::Vm,
        Err(why) => Level::Missing(format!(
            "sandbox walls are not available: {why}. To fix: {}",
            probe.vm.missing().join("; ")
        )),
    }
}

/// The process to actually start: `program args…` with `env` added.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WrapSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// S2.9's name for the launch shape.
pub type Wrap = WrapSpec;

/// One OS's walls.
pub trait Adapter: Send + Sync {
    fn os(&self) -> Os;
    /// The request-aware self-test: can this policy be enforced here right now?
    fn probe(&self, policy: &Policy) -> Result<(), String>;
    /// The launch that runs `cmd` inside `policy`'s walls.
    fn wrap(&self, cmd: &CommandSpec, inherit: &Inherit, policy: &Policy) -> Result<WrapSpec, String>;
}

/// The production adapters. Empty until wall-link registers the platform modules, so
/// every sandbox run is refused until then. Private: only the test harness can fake one.
static REGISTERED: &[&(dyn Adapter)] = &[];

/// The registered adapter for `os`, or a refusal.
pub fn adapter_for(os: Os) -> Result<&'static dyn Adapter, String> {
    adapter_in(REGISTERED, os)
}

fn adapter_in<'a>(registry: &[&'a dyn Adapter], os: Os) -> Result<&'a dyn Adapter, String> {
    registry
        .iter()
        .copied()
        .find(|a| a.os() == os)
        .ok_or_else(|| format!("no sandbox walls are registered for {os:?}; sandbox runs are refused"))
}

/// Owned fixtures for every wall author's tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub fn policy() -> Policy {
        Policy {
            v: POLICY_VERSION,
            container: "ducky-sbx-owner-0001".into(),
            rw: vec![PathBuf::from("/sbx/work")],
            ro: vec![PathBuf::from("/tools")],
            deny: vec![],
            list: vec![PathBuf::from("/sbx")],
            egress: true,
            lan: false,
            loopback: Loopback::Closed,
            deny_ports: vec![445],
            windows: false,
            env_keep: vec!["PATH".into()],
            pidfile: None,
            trace: false,
        }
    }

    /// The whole home denied, one folder inside it granted back.
    pub fn denied_root_nested_grant() -> Policy {
        Policy {
            deny: vec![PathBuf::from("/home/person")],
            rw: vec![PathBuf::from("/home/person/sbx/work")],
            ..policy()
        }
    }

    pub fn command() -> CommandSpec {
        CommandSpec {
            program: "git".into(),
            args: vec!["status".into()],
            cwd: "/sbx/work/repo".into(),
            env: vec![("PATH".into(), "/usr/bin".into())],
        }
    }

    pub fn failed_probe(vm: VmReq) -> Probe {
        Probe { os: Os::Linux, native: Err("user namespaces are disabled".into()), vm }
    }

    pub fn vm_ready() -> VmReq {
        VmReq { virtualization: true, installed: true, image: true }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    /// Test-only backend: wraps as `<exe> sandbox-exec -- argv…` with the rules variable.
    struct Fake(Os, Result<(), String>);

    impl Adapter for Fake {
        fn os(&self) -> Os {
            self.0
        }
        fn probe(&self, policy: &Policy) -> Result<(), String> {
            policy.check_version()?;
            self.1.clone()
        }
        fn wrap(&self, cmd: &CommandSpec, _inherit: &Inherit, policy: &Policy) -> Result<WrapSpec, String> {
            self.probe(policy)?;
            let mut args = vec!["sandbox-exec".to_string(), "--".to_string(), cmd.program.display().to_string()];
            args.extend(cmd.args.iter().cloned());
            Ok(WrapSpec {
                program: "ducky".into(),
                args,
                env: vec![("DUCKY_WALLS_POLICY".into(), serde_json::to_string(policy).unwrap())],
            })
        }
    }

    #[test]
    fn rules_survive_a_json_round_trip() {
        for p in [policy(), denied_root_nested_grant()] {
            let back: Policy = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(back, p);
        }
        let j = serde_json::to_value(policy()).unwrap();
        assert_eq!(j["loopback"], "closed");
        assert_eq!(j["v"], 1);
    }

    #[test]
    fn a_nested_grant_under_a_denied_root_is_kept() {
        let p = denied_root_nested_grant();
        let back: Policy = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(back.rw[0].starts_with(&back.deny[0]));
    }

    #[test]
    fn another_rules_version_is_refused() {
        let p = Policy { v: 2, ..policy() };
        assert!(p.check_version().unwrap_err().contains("version 2"));
        assert!(Fake(Os::Linux, Ok(())).wrap(&command(), &Inherit::default(), &p).is_err());
    }

    #[test]
    fn unknown_rule_fields_are_refused() {
        let mut j = serde_json::to_value(policy()).unwrap();
        j["future_rule"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Policy>(j).is_err());
    }

    #[test]
    fn with_no_registered_adapter_a_sandbox_run_is_refused() {
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            assert!(adapter_for(os).is_err());
        }
        let linux = Fake(Os::Linux, Ok(()));
        let registry: [&dyn Adapter; 1] = [&linux];
        assert!(adapter_in(&registry, Os::Windows).is_err());
        assert_eq!(adapter_in(&registry, Os::Linux).unwrap().os(), Os::Linux);
    }

    #[test]
    fn a_failed_native_test_picks_the_vm_only_when_it_is_ready() {
        assert_eq!(select(true, &failed_probe(vm_ready())), Level::Vm);
        let no_vm = VmReq { installed: false, ..vm_ready() };
        match select(true, &failed_probe(no_vm)) {
            Level::Missing(why) => {
                assert!(why.contains("user namespaces"));
                assert!(why.contains("install Ducky's Linux VM"));
            }
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn a_passing_native_test_is_native_and_walls_off_is_off() {
        let ok = Probe { os: Os::Windows, native: Ok(()), vm: VmReq::default() };
        assert_eq!(select(true, &ok), Level::Native);
        assert_eq!(select(false, &failed_probe(VmReq::default())), Level::Off);
    }

    #[test]
    fn each_os_adapter_meets_the_same_contract() {
        let fakes = [Fake(Os::Windows, Ok(())), Fake(Os::Mac, Ok(())), Fake(Os::Linux, Ok(()))];
        let registry: Vec<&dyn Adapter> = fakes.iter().map(|f| f as &dyn Adapter).collect();
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            let w = adapter_in(&registry, os).unwrap().wrap(&command(), &Inherit::default(), &policy()).unwrap();
            assert_eq!(&w.args[..4], ["sandbox-exec", "--", "git", "status"]);
            let (k, v) = &w.env[0];
            assert_eq!(k, "DUCKY_WALLS_POLICY");
            assert_eq!(serde_json::from_str::<Policy>(v).unwrap(), policy());
        }
    }

    #[test]
    fn a_failed_probe_refuses_the_wrap() {
        let broken = Fake(Os::Mac, Err("seatbelt refused the profile".into()));
        assert!(broken.wrap(&command(), &Inherit::default(), &policy()).is_err());
    }
}
