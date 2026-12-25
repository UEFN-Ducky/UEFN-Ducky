//! The one checked place for run flags beyond Ducky's own: devices, GPU and network rules.
//!
//! Whoever returned a flag, [`check`] lets only the known forms through: an allow list, so a
//! flag nobody thought of is refused like `--privileged` is.

/// The Linux VM's devices a container may ever get.
const DEVICES: [&str; 3] = ["/dev/fuse", "/dev/kvm", "/dev/net/tun"];
/// The CDI kind of an NVIDIA GPU: `nvidia.com/gpu=all` or `=<number>`.
const GPU: &str = "nvidia.com/gpu=";
/// A project's own closed network (`net_rules`): `ducky-out-1a2b`.
const NETWORK: &str = "ducky-out-";

/// The run flags the person allowed for this project; empty = nothing allowed. An error stops
/// the run with its sentence.
pub fn flags(chat: &str, project: &str) -> Result<Vec<String>, String> {
    join([super::devices::flags(chat, project), super::gpu::flags(chat, project), super::net_rules::flags(chat, project)])
}

/// The providers' flags in their fixed order, checked as one list.
fn join(parts: [Result<Vec<String>, String>; 3]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for part in parts {
        out.extend(part?);
    }
    check(&out)?;
    Ok(out)
}

/// Only `--device <known device>`, one `--network <the project's own>` and, beside a device of
/// the VM, `devices::NO_LABEL`, each as two arguments.
fn check(flags: &[String]) -> Result<(), String> {
    let mut networks = 0;
    let device = flags.iter().any(|flag| DEVICES.contains(&flag.as_str()));
    let mut rest = flags.iter().map(String::as_str);
    while let Some(flag) = rest.next() {
        match (flag, rest.next()) {
            ("--device", Some(device)) if device_ok(device) => {}
            ("--network", Some(network)) if network_ok(network) => networks += 1,
            (option, Some(value)) if device && [option, value] == super::devices::NO_LABEL => {}
            (_, value) => return Err(refused(flag, value)),
        }
    }
    // A second network would be a way around the project's gate.
    if networks > 1 {
        return Err("Nothing was started: a container may join only one network of its project's rules.".into());
    }
    Ok(())
}

fn device_ok(device: &str) -> bool {
    let number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    DEVICES.contains(&device) || device.strip_prefix(GPU).is_some_and(|which| which == "all" || number(which))
}

fn network_ok(network: &str) -> bool {
    network.strip_prefix(NETWORK).is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

fn refused(flag: &str, value: Option<&str>) -> String {
    let asked = value.filter(|v| !v.starts_with('-')).map_or_else(|| flag.to_string(), |v| format!("{flag} {v}"));
    format!("Nothing was started: Ducky never gives a container `{asked}`.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn nothing_allowed_gives_no_flag() {
        assert_eq!(join([Ok(vec![]), Ok(vec![]), Ok(vec![])]), Ok(vec![]));
    }

    #[test]
    fn a_forbidden_flag_never_passes() {
        for bad in [
            &["--privileged"][..],
            &["--network", "host"],
            &["--network=host"],
            &["--network", "container:web"],
            &["--pid", "host"],
            &["--pid=host"],
            &["--userns", "host"],
            &["--cap-add", "SYS_ADMIN"],
            &["--cap-add=ALL"],
            &["-v", "/:/host"],
            &["--volume", "/:/host"],
            &["--mount", "type=bind,src=/,dst=/host"],
            &["--security-opt", "seccomp=unconfined"],
        ] {
            let why = check(&list(bad)).unwrap_err();
            assert!(why.contains(bad[0]), "{why}");
            // Behind allowed flags it is found too.
            let behind = [&["--device", "/dev/fuse"][..], bad].concat();
            assert!(check(&list(&behind)).is_err(), "{behind:?}");
        }
        // In the place of a value it is no value.
        assert!(check(&list(&["--device", "--privileged"])).is_err());
    }

    #[test]
    fn an_unknown_flag_is_refused() {
        for bad in [
            &["--something-new"][..],
            &["--device"],
            &["--device", ""],
            &["--device", "/dev/mem"],
            &["--device", "/dev/sda"],
            &["--device", "/dev/fuse:/dev/fuse:rwm"],
            &["--device", "/dev/../dev/fuse"],
            &["--device", "nvidia.com/gpu="],
            &["--device", "nvidia.com/gpu=0,1"],
            &["--network", "ducky-out-"],
            &["--network", "ducky-out-1a2b:ip=10.0.0.1"],
            &["--network", "bridge"],
            &["/dev/fuse"],
            &[""],
        ] {
            assert!(check(&list(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn three_providers_join_in_order() {
        let got = join([Ok(list(&["--device", "/dev/fuse"])), Ok(list(&["--device", "nvidia.com/gpu=all"])), Ok(list(&["--network", "ducky-out-1a2b"]))]);
        assert_eq!(got, Ok(list(&["--device", "/dev/fuse", "--device", "nvidia.com/gpu=all", "--network", "ducky-out-1a2b"])));
        let two = join([Ok(list(&["--device", "/dev/fuse"])), Ok(vec![]), Ok(list(&["--network", "ducky-out-1a2b"]))]);
        assert_eq!(two.unwrap().join(" "), "--device /dev/fuse --network ducky-out-1a2b");
    }

    #[test]
    fn the_label_goes_only_beside_a_device() {
        assert_eq!(check(&list(&["--device", "/dev/net/tun", "--security-opt", "label=disable"])), Ok(()));
        for bad in [
            &["--security-opt", "label=disable"][..],
            &["--device", "nvidia.com/gpu=all", "--security-opt", "label=disable"],
            &["--network", "ducky-out-1a2b", "--security-opt", "label=disable"],
            &["--device", "/dev/fuse", "--security-opt", "seccomp=unconfined"],
            &["--device", "/dev/fuse", "--security-opt", "label=type:spc_t"],
        ] {
            assert!(check(&list(bad)).unwrap_err().contains("--security-opt"), "{bad:?}");
        }
    }

    #[test]
    fn one_bad_flag_stops_the_run() {
        let fuse = || Ok(list(&["--device", "/dev/fuse"]));
        assert!(join([fuse(), Ok(list(&["--privileged"])), Ok(vec![])]).unwrap_err().contains("--privileged"));
        assert_eq!(join([fuse(), Ok(vec![]), Err("The gate is not up.".into())]), Err("The gate is not up.".to_string()), "a provider's own reason stays");
        // Two networks are no gate.
        assert!(join([Ok(vec![]), Ok(list(&["--network", "ducky-out-1"])), Ok(list(&["--network", "ducky-out-2"]))]).is_err());
    }
}
