//! S8.18: the VM commands behind the tab's Start, Remove, Remove image and the VM's
//! Start/Stop. Std only and no I/O: every command is an argv for [`super::Commands::run`],
//! never a shell string. `sandbox::actions` decides which row a click may touch.

use std::time::Duration;

use super::JobSpec;

pub const CLUSTER_START: &str = "Start a cluster with sandbox_k8s_start.";
pub const NO_VM_ON_LINUX: &str = "Containers run directly on Linux: there is no VM.";
pub const NO_MODEL: &str = "This stack's saved compose file is gone: bring the stack up again to recreate it.";

fn job(program: &str, args: &[&str]) -> JobSpec {
    JobSpec { program: program.into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: Duration::from_secs(120) }
}

/// The command that starts a stopped row of `kind`. `name` is the row's own engine name
/// (the compose project or the pod); `model` is the verified private compose file a stack
/// needs (S7.5).
pub fn start_job(kind: &str, name: &str, model: Option<&str>) -> Result<JobSpec, String> {
    match kind {
        "stack" => {
            let model = model.ok_or(NO_MODEL)?;
            Ok(job("docker-compose", &["-p", name, "-f", model, "start"]))
        }
        "kube" => Ok(job("podman", &["pod", "start", name])),
        "container" => Ok(job("podman", &["start", name])),
        "cluster" => Err(CLUSTER_START.into()),
        other => Err(format!("A {other} can't be started here.")),
    }
}

/// The commands that remove a row of `kind` and keep its named data: compose `down`
/// without `-v`, `kube down` without `--force`, `podman rm` without `-v`. A container is
/// stopped first. A cluster is never removed here (S7.10's guarded teardown owns that).
pub fn remove_jobs(kind: &str, name: &str, model: Option<&str>) -> Result<Vec<JobSpec>, String> {
    match kind {
        "stack" => Ok(vec![job("docker-compose", &["-p", name, "-f", model.ok_or(NO_MODEL)?, "down"])]),
        "kube" => Ok(vec![match model {
            Some(file) => job("podman", &["kube", "down", file]),
            // ponytail: the kube file is gone; removing the pod alone still keeps its volumes.
            None => job("podman", &["pod", "rm", "--force", name]),
        }]),
        "container" => Ok(vec![job("podman", &["stop", name]), job("podman", &["rm", name])]),
        "cluster" => Err("A cluster is removed through its own teardown.".into()),
        other => Err(format!("A {other} can't be removed here.")),
    }
}

/// Reads a container's owning chat label straight from the engine (the fresh check
/// before `podman rm`).
pub fn owner_job(name: &str) -> JobSpec {
    job("podman", &["inspect", "--format", "{{index .Config.Labels \"ducky.chat\"}}", name])
}

/// `podman rmi <id>`, never `--force` (Podman's force would remove containers too).
pub fn rmi_job(id: &str) -> JobSpec {
    job("podman", &["rmi", id])
}

/// Ducky's own box image needs the caller's `force`.
pub fn is_box_image(name: &str) -> bool {
    name.rsplit('/').next().unwrap_or(name).starts_with("ducky-box")
}

/// Whether a container's `image` field names the image `name` (or its `id`).
pub fn image_matches(used: &str, name: &str, id: &str) -> bool {
    !used.is_empty()
        && (used == name || used == id || (used.len() >= 12 && id.starts_with(used)) || name.ends_with(&format!("/{used}")) || name.strip_prefix("docker.io/library/") == Some(used))
}

/// `sandbox_vm_start()`: Linux has no machine; elsewhere `ensure` is `vm::ensure_ready()`
/// and its answer is passed on as `{ok, error?}`.
pub fn vm_start(linux: bool, ensure: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if linux {
        return Err(NO_VM_ON_LINUX.into());
    }
    ensure()
}

/// `sandbox_vm_stop()`: stops the machine and answers the containers that were running in
/// it (`running`, read before the stop).
pub fn vm_stop(linux: bool, running: Vec<String>, stop: impl FnOnce() -> Result<(), String>) -> Result<Vec<String>, String> {
    if linux {
        return Err(NO_VM_ON_LINUX.into());
    }
    stop()?;
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(j: &JobSpec) -> String {
        format!("{} {}", j.program, j.args.join(" "))
    }

    #[test]
    fn start_maps_to_the_right_command_per_kind() {
        let start = |kind: &str| start_job(kind, "ducky-chat-a-shop", Some("/m/shop.yml")).map(|j| cmd(&j));
        assert_eq!(start("stack").unwrap(), "docker-compose -p ducky-chat-a-shop -f /m/shop.yml start");
        assert_eq!(start("kube").unwrap(), "podman pod start ducky-chat-a-shop");
        assert_eq!(start("container").unwrap(), "podman start ducky-chat-a-shop");
        assert_eq!(start("cluster").unwrap_err(), CLUSTER_START);
        assert_eq!(start_job("stack", "shop", None).unwrap_err(), NO_MODEL, "a stack never starts from an unverified file");
        assert!(start("volume").is_err());
    }

    #[test]
    fn remove_keeps_named_data_per_kind() {
        let rm = |kind: &str, model: Option<&str>| remove_jobs(kind, "shop", model).unwrap().iter().map(cmd).collect::<Vec<_>>();
        assert_eq!(rm("stack", Some("/m/s.yml")), ["docker-compose -p shop -f /m/s.yml down"]);
        assert_eq!(rm("kube", Some("/m/k.yml")), ["podman kube down /m/k.yml"]);
        assert_eq!(rm("kube", None), ["podman pod rm --force shop"]);
        assert_eq!(rm("container", None), ["podman stop shop", "podman rm shop"]);
        for kind in ["stack", "kube", "container"] {
            for j in remove_jobs(kind, "shop", Some("/m/x.yml")).unwrap() {
                assert!(!j.args.iter().any(|a| a == "-v" || a == "--volumes"), "{kind} removes its data: {}", cmd(&j));
                assert!(!(j.args.contains(&"kube".to_string()) && j.args.contains(&"--force".to_string())), "kube down --force drops volumes");
            }
        }
        assert!(remove_jobs("cluster", "dev", None).is_err());
        assert!(!rmi_job("abc").args.iter().any(|a| a.contains("force")));
    }

    #[test]
    fn duckys_own_image_and_matching() {
        assert!(is_box_image("localhost/ducky-box:3"));
        assert!(!is_box_image("localhost/shop:latest"));
        assert!(image_matches("node:22", "docker.io/library/node:22", "sha"));
        assert!(image_matches("localhost/shop:latest", "localhost/shop:latest", "i1"));
        assert!(image_matches("abcdef123456", "x", "abcdef1234567890"));
        assert!(!image_matches("", "x", "i1"));
        assert!(!image_matches("node:2", "docker.io/library/node:22", "sha"));
    }

    #[test]
    fn stopping_the_machine_names_what_it_stopped() {
        let names = vec!["shop".to_string(), "api".to_string()];
        assert_eq!(vm_stop(false, names.clone(), || Ok(())).unwrap(), names);
        assert_eq!(vm_stop(false, names.clone(), || Err("busy".into())).unwrap_err(), "busy");
        let mut called = false;
        assert_eq!(vm_stop(true, names, || { called = true; Ok(()) }).unwrap_err(), NO_VM_ON_LINUX);
        assert_eq!(vm_start(true, || Ok(())).unwrap_err(), NO_VM_ON_LINUX);
        assert!(vm_start(false, || Ok(())).is_ok());
        assert!(!called, "Linux never runs a machine stop");
    }
}
