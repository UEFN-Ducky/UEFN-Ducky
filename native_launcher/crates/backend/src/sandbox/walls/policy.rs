//! The walls rules as JSON (`DUCKY_WALLS_POLICY`) and as one typed MXC 1.0.0 request (S2.4).
//!
//! Telemetry is not a request field in the typed API: every MXC call passes
//! [`TELEMETRY_OFF`] in its options. The typed API never asks MXC to change folder ACLs
//! (no learning mode, no extra capabilities), so `fallback.allowDaclMutation` stays off.

use super::quote;
use super::{adapter_for, CommandSpec, Loopback, Os, Policy};
use mxc_sdk::v1::configs::{CaptureDenials, ProcessContainerConfig, ProcessContainerFilesystem, SeatbeltConfig};
use mxc_sdk::v1::{
    ClipboardPolicy, ContainerRequest, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
    NetworkIngressPolicy, NetworkPolicy, NetworkPortPolicy, NetworkProtocol, NetworkRulePolicy, TelemetryConfig,
    UiPolicy,
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// The longest rules JSON, in UTF-16 units: Windows holds 32,767 per environment variable.
pub const MAX_JSON: usize = 30_000;

/// Passed in every MXC call's options.
pub const TELEMETRY_OFF: TelemetryConfig = TelemetryConfig { enabled: Some(false) };

/// The rules as the JSON the walled child reads.
pub fn to_json(policy: &Policy) -> Result<String, String> {
    policy.check_version()?;
    let json = serde_json::to_string(policy).map_err(|e| format!("the sandbox rules can't be written: {e}"))?;
    fits(&json)?;
    Ok(json)
}

/// The rules back from JSON; another version or an unknown field is refused.
pub fn from_json(json: &str) -> Result<Policy, String> {
    fits(json)?;
    let policy: Policy = serde_json::from_str(json).map_err(|e| format!("the sandbox rules can't be read: {e}"))?;
    policy.check_version()?;
    Ok(policy)
}

fn fits(json: &str) -> Result<(), String> {
    if json.encode_utf16().count() > MAX_JSON {
        return Err("too many folders in the sandbox rules".into());
    }
    Ok(())
}

/// The container ID for one sandbox: readable prefixes plus a hash of the full owner and
/// engine, so two owners that share a prefix never share a container.
pub fn container_name(owner: &str, engine: &str) -> String {
    let slug = |s: &str, n: usize| -> String {
        s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).take(n).collect()
    };
    let digest = Sha256::new()
        .chain_update(engine.as_bytes())
        .chain_update([0u8])
        .chain_update(owner.as_bytes())
        .finalize();
    let hash: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("ducky-{}-{}-{hash}", slug(engine, 12), slug(owner, 16))
}

/// The backend and its own settings for `os`.
pub fn containment_for(os: Os, policy: &Policy) -> Containment {
    match os {
        Os::Windows => {
            let mut fs = ProcessContainerFilesystem::default();
            fs.enumerate_paths = strings(&policy.list);
            let mut pc = ProcessContainerConfig::default();
            pc.filesystem = Some(fs);
            pc.capture_denials = policy.trace.then(CaptureDenials::default);
            Containment::ProcessContainer(pc)
        }
        Os::Mac => {
            // ponytail: `list` has no Seatbelt or bubblewrap twin; those folders stay unreadable there.
            let mut sb = SeatbeltConfig::default();
            sb.nested_pty = true;
            sb.keychain_access = false;
            sb.gui_access = false;
            Containment::Seatbelt(sb)
        }
        Os::Linux => Containment::Bubblewrap,
    }
}

/// The one MXC request that runs `cmd` inside `policy` on `os`.
pub fn request(os: Os, policy: &Policy, cmd: &CommandSpec) -> Result<ContainerRequest, String> {
    policy.check_version()?;
    let mut argv = vec![cmd.program.display().to_string()];
    argv.extend(cmd.args.iter().cloned());
    let command = quote::command_line_for(&argv, os == Os::Windows).map_err(|e| e.0)?;
    Ok(ContainerRequest {
        command,
        filesystem: Some(FilesystemPolicy {
            readwrite_paths: strings(&policy.rw),
            readonly_paths: strings(&policy.ro),
            denied_paths: strings(&policy.deny),
            clear_policy_on_exit: Some(true),
        }),
        network: Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(action(policy.egress)),
                allow: None,
                deny: deny_ports(&policy.deny_ports),
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(action(policy.lan)),
                host_loopback: Some(action(policy.loopback == Loopback::Open)),
            }),
            runtime_config: None,
        }),
        ui: Some(UiPolicy { disable: !policy.windows, clipboard: ClipboardPolicy::None, allow_input_injection: false }),
        timeout_ms: None,
        containment: containment_for(os, policy),
        container_name: Some(policy.container.clone()),
        working_directory: Some(cmd.cwd.display().to_string()),
        environment: Some(cmd.env.clone()),
        inherit_default_environment: Some(false),
    })
}

/// The request for `os`, refused when no walls are registered for it.
pub fn policy_for(os: Os, policy: &Policy, cmd: &CommandSpec) -> Result<ContainerRequest, String> {
    adapter_for(os)?;
    request(os, policy, cmd)
}

fn action(allow: bool) -> NetworkAction {
    if allow {
        NetworkAction::Allow
    } else {
        NetworkAction::Deny
    }
}

fn deny_ports(ports: &[u16]) -> Option<Vec<NetworkRulePolicy>> {
    if ports.is_empty() {
        return None;
    }
    let ports = ports
        .iter()
        .flat_map(|&port| {
            [NetworkProtocol::Tcp, NetworkProtocol::Udp].map(|protocol| NetworkPortPolicy {
                protocol: Some(protocol),
                port: Some(port),
                end_port: None,
            })
        })
        .collect();
    Some(vec![NetworkRulePolicy { to: None, ports: Some(ports) }])
}

fn strings(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|p| p.display().to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::*;
    use super::*;

    #[test]
    fn rules_survive_a_json_round_trip() {
        for p in [policy(), denied_root_nested_grant()] {
            assert_eq!(from_json(&to_json(&p).unwrap()).unwrap(), p);
        }
        let other = serde_json::to_string(&Policy { v: 2, ..policy() }).unwrap();
        assert!(from_json(&other).unwrap_err().contains("version 2"));
    }

    #[test]
    fn rules_too_big_for_an_environment_variable_are_refused() {
        let rw = (0..400).map(|i| PathBuf::from(format!("/sbx/{}/{i}", "x".repeat(80)))).collect();
        let big = Policy { rw, ..policy() };
        assert_eq!(to_json(&big).unwrap_err(), "too many folders in the sandbox rules");
        let json = serde_json::to_string(&big).unwrap();
        assert_eq!(from_json(&json).unwrap_err(), "too many folders in the sandbox rules");
    }

    #[test]
    fn a_request_carries_each_list_and_switch() {
        let p = Policy {
            deny: vec!["/home/person".into()],
            egress: false,
            lan: true,
            loopback: Loopback::Open,
            windows: true,
            trace: true,
            ..policy()
        };
        let r = request(Os::Windows, &p, &command()).unwrap();
        assert_eq!(r.command, "git status");
        let fs = r.filesystem.as_ref().unwrap();
        assert_eq!(fs.readwrite_paths, strings(&p.rw));
        assert_eq!(fs.readonly_paths, strings(&p.ro));
        assert_eq!(fs.denied_paths, strings(&p.deny));
        let net = r.network.as_ref().unwrap();
        let egress = net.egress.as_ref().unwrap();
        assert_eq!(egress.default, Some(NetworkAction::Deny));
        let ports = egress.deny.as_ref().unwrap()[0].ports.as_ref().unwrap();
        assert!(ports.iter().all(|x| x.port == Some(445)) && ports.len() == 2);
        let ingress = net.ingress.as_ref().unwrap();
        assert_eq!(ingress.default, Some(NetworkAction::Allow));
        assert_eq!(ingress.host_loopback, Some(NetworkAction::Allow));
        let ui = r.ui.as_ref().unwrap();
        assert!(!ui.disable && !ui.allow_input_injection && ui.clipboard == ClipboardPolicy::None);
        assert_eq!(r.container_name.as_deref(), Some(p.container.as_str()));
        assert_eq!(r.working_directory.as_deref(), Some("/sbx/work/repo"));
        assert_eq!(r.environment, Some(vec![("PATH".to_string(), "/usr/bin".to_string())]));
        assert_eq!(r.inherit_default_environment, Some(false));
        let Containment::ProcessContainer(pc) = &r.containment else { panic!("{:?}", r.containment) };
        assert_eq!(pc.filesystem.as_ref().unwrap().enumerate_paths, strings(&p.list));
        assert!(pc.capture_denials.is_some());

        // The defaults: no egress deny list when no ports, loopback closed, no windows, no trace.
        let r = request(Os::Windows, &Policy { deny_ports: vec![], ..policy() }, &command()).unwrap();
        let net = r.network.unwrap();
        assert!(net.egress.unwrap().deny.is_none());
        assert_eq!(net.ingress.unwrap().host_loopback, Some(NetworkAction::Deny));
        assert!(r.ui.unwrap().disable);
        let Containment::ProcessContainer(pc) = r.containment else { panic!() };
        assert!(pc.capture_denials.is_none());
    }

    #[test]
    fn a_cmd_argument_cmd_would_misread_refuses_the_request() {
        let cmd = CommandSpec { program: "npm.cmd".into(), args: vec!["run".into(), "x & calc".into()], ..command() };
        assert!(request(Os::Windows, &policy(), &cmd).unwrap_err().contains("x & calc"));
        assert!(request(Os::Linux, &policy(), &cmd).is_ok());
    }

    #[test]
    fn telemetry_and_acl_changes_are_always_off() {
        assert_eq!(TELEMETRY_OFF.enabled, Some(false));
        let r = request(Os::Windows, &Policy { trace: true, ..policy() }, &command()).unwrap();
        let Containment::ProcessContainer(pc) = r.containment else { panic!() };
        assert!(!pc.learning_mode, "learning mode rewrites ACLs");
        assert!(pc.capabilities.is_empty());
        assert_eq!(r.filesystem.unwrap().clear_policy_on_exit, Some(true));
    }

    #[test]
    fn the_keychain_and_gui_access_are_always_off() {
        let p = Policy { windows: true, ..policy() };
        let Containment::Seatbelt(sb) = request(Os::Mac, &p, &command()).unwrap().containment else { panic!() };
        assert!(!sb.keychain_access && !sb.gui_access && sb.nested_pty);
        assert!(sb.profile_override.is_none() && sb.extra_mach_lookups.is_empty());
    }

    #[test]
    fn one_sandbox_has_one_container_name() {
        let a = container_name("chat-1", "processcontainer");
        assert_eq!(a, container_name("chat-1", "processcontainer"));
        assert_ne!(a, container_name("chat-10", "processcontainer"));
        assert_ne!(a, container_name("chat-1", "seatbelt"));
        // Same readable prefix, different full owner: still two containers.
        let long = "a".repeat(40);
        assert_ne!(container_name(&format!("{long}1"), "x"), container_name(&format!("{long}2"), "x"));
        for n in [a, container_name("Ünïcode owner / with spaces", "bubblewrap")] {
            assert!(n.len() <= 64 && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "{n}");
        }
    }

    #[test]
    fn each_os_gets_its_own_backend() {
        assert!(matches!(containment_for(Os::Windows, &policy()), Containment::ProcessContainer(_)));
        assert!(matches!(containment_for(Os::Mac, &policy()), Containment::Seatbelt(_)));
        assert_eq!(containment_for(Os::Linux, &policy()), Containment::Bubblewrap);
        assert_eq!(request(Os::Linux, &policy(), &command()).unwrap().command, "git status");
        // No adapter is registered yet, so no OS gets a request through policy_for.
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            assert!(policy_for(os, &policy(), &command()).is_err());
        }
    }

    #[test]
    fn mxc_answers_what_this_os_supports() {
        let support = mxc_sdk::v1::platform_support();
        if cfg!(windows) {
            assert!(support.available_methods.iter().any(|m| m == "processcontainer"), "{support:?}");
        }
    }
}
