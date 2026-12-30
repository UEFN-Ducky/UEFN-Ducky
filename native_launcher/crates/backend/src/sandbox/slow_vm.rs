//! The VM on a Linux PC without KVM: it runs, many times slower.
//!
//! Only on the person's word (the setting [`SETTING`]), never as a silent fallback: off, such a
//! PC is refused with its fix as before (`vm::kvm`). A `/dev/kvm` this account may not open is
//! not this case; its fix is the group. QEMU itself is needed either way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::vm::kvm::{self, Kvm};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The settings field that keeps the person's choice.
pub const SETTING: &str = "sandbox_slow_vm";
/// How many times longer a time limit is on the slow VM.
const PATIENCE: u32 = 6;
/// Lima's own limit for `limactl start` (its `--timeout`): it gives up by itself after this.
const LIMA_START: Duration = Duration::from_secs(600);
const CPUS: u32 = 2;
const MEMORY: &str = "1536MiB";

/// The saved choice, for callers that can't read the settings. False until [`set_on`].
static ON: AtomicBool = AtomicBool::new(false);

/// The saved choice counts from now: at start-up and after each save.
pub fn set_on(on: bool) {
    ON.store(on, Ordering::SeqCst);
}

/// The person turned the slow VM on (whether or not this PC needs it).
pub fn on() -> bool {
    ON.load(Ordering::SeqCst)
}

/// False only when KVM is missing and the person turned the slow VM on.
pub fn accelerated() -> bool {
    !cfg!(target_os = "linux") || !slow_with(kvm::kvm(), on())
}

fn slow_with(kvm: Kvm, on: bool) -> bool {
    on && kvm == Kvm::Missing
}

/// A time limit as this PC needs it: longer on the slow VM.
pub fn patience(limit: Duration) -> Duration {
    patience_with(limit, !accelerated())
}

fn patience_with(limit: Duration, slow: bool) -> Duration {
    if slow { limit * PATIENCE } else { limit }
}

/// `limactl start`'s extra arguments: on the slow VM, more time than Lima's own ten minutes.
pub fn start_args() -> Vec<String> {
    start_args_with(!accelerated())
}

fn start_args_with(slow: bool) -> Vec<String> {
    if slow { vec![format!("--timeout={}s", patience_with(LIMA_START, true).as_secs())] } else { Vec::new() }
}

/// A rendered `lima.yaml` as this PC needs it: unchanged with KVM, [`tuned`] on the slow VM.
pub fn tune(yaml: String) -> String {
    if accelerated() { yaml } else { tuned(&yaml) }
}

/// The yaml for QEMU without acceleration: at most two CPUs, a smaller guest and a CPU model
/// that needs nothing of this PC's processor. Lima 2.3.1 picks software emulation by itself
/// (`tcg`, one thread per CPU) when `/dev/kvm` is missing, so no key names an accelerator.
/// `max` is every feature QEMU can emulate; with KVM it is the PC's own processor, so a VM made
/// here still runs well once virtualization is on. ARM without `pauth`: QEMU before 10 emulates
/// its QARMA5 signing of every return address, so slowly that the guest's disks missed systemd's
/// 45 seconds and each start ended in emergency mode (seen live). `pauth=off` is known with and
/// without KVM, `pauth-impdef` only without.
fn tuned(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len() + 120);
    for line in yaml.lines() {
        if let Some(count) = line.strip_prefix("cpus:") {
            let count = count.trim().parse::<u32>().map_or(CPUS, |n| n.clamp(1, CPUS));
            out.push_str(&format!("cpus: {count}"));
        } else if line.starts_with("memory:") {
            out.push_str(&format!("memory: {MEMORY}"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out.push_str("vmOpts:\n  qemu:\n    cpuType:\n      x86_64: \"max\"\n      aarch64: \"max,pauth=off\"\n");
    out
}

/// What the slow VM is not made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heavy {
    /// A Kubernetes cluster.
    Cluster,
    /// A build or run for another processor: emulation inside emulation.
    OtherPlatform,
}

/// Why this PC can't do `what`, with the fix: `(reason, fix)` on the slow VM, None otherwise.
pub fn refuses(what: Heavy) -> Option<(&'static str, &'static str)> {
    refuses_with(what, !accelerated())
}

fn refuses_with(what: Heavy, slow: bool) -> Option<(&'static str, &'static str)> {
    let why = match what {
        Heavy::Cluster => "This PC runs the slow VM (no virtualization), and a Kubernetes cluster is too heavy for it; nothing was started",
        Heavy::OtherPlatform => "This PC runs the slow VM (no virtualization), and building or running for another processor on top of that is too slow to finish; nothing was started",
    };
    slow.then_some((why, kvm::VIRTUALIZATION_FIX))
}

/// Why the slow VM can't be turned on here, or None.
fn cannot_turn_on(linux: bool, kvm: Kvm) -> Option<Value> {
    if !linux {
        return Some(refusal("unsupported", "The slow VM is for a Linux PC without virtualization; nothing was changed.".into(), None));
    }
    match kvm {
        Kvm::Missing => None,
        Kvm::Ready => Some(refusal("invalid", "Virtualization works on this PC, so the VM already runs at full speed; nothing was changed.".into(), None)),
        Kvm::NoAccess => Some(refusal("invalid", format!("{}; nothing was changed.", kvm::KVM_NO_ACCESS), Some(kvm::KVM_NO_ACCESS_FIX))),
    }
}

/// What the tab shows. `needed`: this PC has no KVM. `slow`: the VM runs without it now.
/// `qemu_fix`: what to install before either way works, empty when it is there.
fn status(linux: bool, kvm: Kvm, on: bool, qemu_fix: &str) -> Value {
    let needed = linux && kvm == Kvm::Missing;
    json!({
        "ok": true,
        "needed": needed,
        "on": on,
        "slow": needed && on,
        "virtualization_fix": if needed { kvm::VIRTUALIZATION_FIX } else { "" },
        "qemu_fix": if needed { qemu_fix } else { "" },
    })
}

/// [`status`] of this PC. Looks at files only.
fn status_here(on: bool) -> Value {
    let arm = kvm::arm();
    let linux = cfg!(target_os = "linux");
    let missing = linux && !kvm::qemu_missing(arm, std::env::var_os("PATH").as_deref()).is_empty();
    let fix = if missing { kvm::install_qemu_fix(kvm::distro().as_deref(), arm) } else { String::new() };
    status(linux, kvm::kvm(), on, &fix)
}

/// Save the choice. Off stops a VM that runs without KVM; its next start needs KVM.
async fn turn(api: &Api, on: bool) -> Result<(), Value> {
    if on {
        if let Some(no) = cannot_turn_on(cfg!(target_os = "linux"), kvm::kvm()) {
            return Err(no);
        }
    }
    let was_slow = !accelerated();
    let fields = Map::from_iter([(SETTING.to_string(), Value::Bool(on))]);
    crate::tools::panel::settings_schema::save(api, &fields)
        .await
        .map_err(|why| refusal("unknown", format!("The choice could not be saved: {why}"), None))?;
    set_on(on);
    if was_slow && !on {
        let stopped = tokio::task::spawn_blocking(super::vm::stop_every_for_person)
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
        if let Err(why) = stopped {
            return Err(refusal("unknown", format!("The slow VM is off from its next start, but the running one could not be stopped: {why}"), Some("Stop it with Stop in the bar below.")));
        }
    }
    Ok(())
}

/// `sandbox_slow_vm(on)`: the person's own click. Without `on` it only looks.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    match args.get("on") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(on)) => {
            if let Err(no) = turn(&api, *on).await {
                return no;
            }
        }
        Some(_) => return refusal("invalid", "'on' is true or false; nothing was changed.".into(), None),
    }
    match crate::api::settings::load(&api).await {
        Ok(saved) => {
            let on = saved.get(SETTING).as_bool().unwrap_or(false);
            set_on(on);
            tokio::task::spawn_blocking(move || status_here(on)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        Err(why) => refusal("unknown", why, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::engine::MachineOptions;
    use crate::sandbox::vm::macos::{render_as, QEMU};

    const MINUTE: Duration = Duration::from_secs(60);

    fn yaml() -> String {
        render_as(QEMU, std::path::Path::new("/home/me/sandboxes"), None, &MachineOptions::default())
    }

    #[test]
    fn slow_only_when_kvm_is_missing_and_the_person_said_so() {
        assert!(slow_with(Kvm::Missing, true));
        for (kvm, on) in [(Kvm::Missing, false), (Kvm::NoAccess, true), (Kvm::Ready, true), (Kvm::Ready, false)] {
            assert!(!slow_with(kvm, on), "{kvm:?} {on}");
        }
    }

    #[test]
    fn a_limit_is_six_times_longer_only_on_the_slow_vm() {
        assert_eq!(patience_with(6 * MINUTE, true), 36 * MINUTE);
        assert_eq!(patience_with(6 * MINUTE, false), 6 * MINUTE);
        // Lima gives up after ten minutes of its own, whatever Ducky waits.
        assert_eq!(start_args_with(true), ["--timeout=3600s"]);
        assert!(start_args_with(false).is_empty());
    }

    #[test]
    fn the_yaml_has_no_kvm() {
        let out = tuned(&yaml());
        let keys: Vec<&str> = out.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
        assert!(!keys.iter().any(|l| l.to_lowercase().contains("kvm") || l.contains("accel") || l.contains("\"host\"")), "{out}");
        for want in ["vmType: qemu", "cpus: 2", "memory: 1536MiB", "      x86_64: \"max\"", "      aarch64: \"max,pauth=off\""] {
            assert_eq!(keys.iter().filter(|l| **l == want).count(), 1, "{want}\n{out}");
        }
        for key in ["cpus:", "memory:", "vmOpts:"] {
            assert_eq!(keys.iter().filter(|l| l.starts_with(key)).count(), 1, "{key} stands once");
        }
        // The walls of the VM stay: the one mount, the closed gateway, loopback forwards.
        assert!(out.contains("/home/me/sandboxes") && out.contains("-d 192.168.5.2 -j REJECT") && out.contains("hostIP: 127.0.0.1"));
        assert!(tuned("cpus: 8\n").starts_with("cpus: 2\n") && tuned("cpus: 1\n").starts_with("cpus: 1\n"));
    }

    #[test]
    fn a_cluster_is_refused_with_why() {
        for what in [Heavy::Cluster, Heavy::OtherPlatform] {
            let (why, fix) = refuses_with(what, true).unwrap();
            assert!(why.contains("slow VM") && why.contains("no virtualization") && why.contains("nothing was started"), "{why}");
            assert!(fix.contains("BIOS/UEFI") && !fix.contains("slow VM"), "it is on already: {fix}");
            assert_eq!(refuses_with(what, false), None);
        }
    }

    #[test]
    fn it_is_turned_on_only_where_kvm_is_missing() {
        assert_eq!(cannot_turn_on(true, Kvm::Missing), None);
        assert_eq!(cannot_turn_on(true, Kvm::NoAccess).unwrap()["fix"], kvm::KVM_NO_ACCESS_FIX);
        assert_eq!(cannot_turn_on(true, Kvm::Ready).unwrap()["code"], "invalid");
        assert_eq!(cannot_turn_on(false, Kvm::Missing).unwrap()["code"], "unsupported");
    }

    #[test]
    fn the_status_offers_it_only_without_kvm() {
        let off = status(true, Kvm::Missing, false, "Install QEMU");
        assert_eq!((&off["needed"], &off["on"], &off["slow"], &off["qemu_fix"]), (&json!(true), &json!(false), &json!(false), &json!("Install QEMU")));
        assert_eq!(status(true, Kvm::Missing, true, "")["slow"], true);
        for (linux, kvm) in [(true, Kvm::Ready), (true, Kvm::NoAccess), (false, Kvm::Missing)] {
            let out = status(linux, kvm, true, "Install QEMU");
            assert_eq!((&out["needed"], &out["slow"], &out["qemu_fix"]), (&json!(false), &json!(false), &json!("")), "{linux} {kvm:?}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn another_os_is_always_accelerated() {
        // No `/dev/kvm` there either: that is not a slow PC.
        assert!(accelerated());
    }
}
