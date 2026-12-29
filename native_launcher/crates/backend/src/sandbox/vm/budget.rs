//! Hold Ducky's Linux VMs under one memory and CPU budget each (S6.13).
//!
//! Settings keeps 0 as automatic (`settings.rs`). Automatic is a quarter of the PC's memory
//! (2 to 8 GB) and half its threads (at least 2) for containers, 4 GB and 2 cores for a
//! cluster's machine. Where the machine runs systemd's cgroup manager the budget is a
//! `ducky.slice` cap set as root; where Podman fell back to cgroupfs (S1.10: WSL with
//! another distro owning uid 1000's user manager) no cap holds, and the S6.14 watchdog
//! keeps the budget instead. Only Ducky's own slice is ever touched, never the person's
//! `.wslconfig`, another distro or `user-1000.slice`.

use serde_json::{json, Value};

use super::contracts::Budget;
use crate::sandbox::settings::Budget as Setting;

const AUTO_MIN_MB: u64 = 2048;
const AUTO_MAX_MB: u64 = 8192;
const AUTO_MIN_CPUS: u32 = 2;
const CLUSTER_MB: u64 = 4096;
const CLUSTER_CPUS: u32 = 2;
/// The guest's own share, kept out of what workloads may hold (as in `size.rs`).
const GUEST_RESERVE_MB: u64 = 512;
/// The slice every Ducky container runs under (`--cgroup-parent`, S1.11).
pub const SLICE: &str = "ducky.slice";

/// A budget as numbers, and whether it came from automatic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub budget: Budget,
    pub automatic: bool,
}

impl Resolved {
    /// `vm.state`'s `budget` / `cluster_budget`: `{memory_mb, cpus, automatic}`.
    pub fn state(&self) -> Value {
        json!({"memory_mb": self.budget.memory_mb, "cpus": self.budget.cpus, "automatic": self.automatic})
    }
}

/// This PC's threads (1 when the OS won't say).
pub fn pc_threads() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

/// The containers budget: the person's row, or automatic for a PC with `pc_mb` and `threads`.
pub fn budget(row: Setting, pc_mb: u64, threads: u32) -> Resolved {
    resolve(row, (pc_mb / 4).clamp(AUTO_MIN_MB, AUTO_MAX_MB), (threads / 2).max(AUTO_MIN_CPUS))
}

/// The cluster machine's own budget: its row, or 4 GB and 2 cores.
pub fn cluster_budget(row: Setting) -> Resolved {
    resolve(row, CLUSTER_MB, CLUSTER_CPUS)
}

fn resolve(row: Setting, auto_mb: u64, auto_cpus: u32) -> Resolved {
    Resolved {
        budget: Budget {
            memory_mb: if row.memory_gb > 0.0 { (row.memory_gb * 1024.0) as u64 } else { auto_mb },
            cpus: if row.cores > 0 { row.cores } else { auto_cpus },
        },
        automatic: row.memory_gb <= 0.0 && row.cores == 0,
    }
}

/// What a chat's own machine takes to begin with; it is given back when the machine stops.
const OWN_MACHINE_MB: u64 = 2048;

/// May one more machine start on a PC with `free_mb` of memory free? 0 is not known, and refused
/// by nobody.
pub fn room_for_one_more(free_mb: u64) -> Result<(), String> {
    if free_mb == 0 || free_mb >= OWN_MACHINE_MB {
        return Ok(());
    }
    Err(format!("This PC has {:.1} GB of memory free, and a Linux machine of its own needs {} GB to start.", free_mb as f64 / 1024.0, OWN_MACHINE_MB / 1024))
}

/// Who holds the budget in a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// The slice's `MemoryMax`/`CPUQuota` (systemd cgroup manager).
    Slice,
    /// No cap holds here: the S6.14 watchdog keeps the budget.
    Watchdog,
}

/// From `podman info --format json`: a slice cap holds only under systemd on cgroup v2.
pub fn held_by(podman_info_json: &str) -> Held {
    let info: Value = serde_json::from_str(podman_info_json).unwrap_or_default();
    let host = &info["host"];
    if host["cgroupManager"] == "systemd" && host["cgroupVersion"] == "v2" {
        Held::Slice
    } else {
        Held::Watchdog
    }
}

/// The root command that caps `slice` at `b`.
pub fn set_property(slice: &str, b: Budget) -> String {
    format!("systemctl set-property --runtime {slice} MemoryMax={}M CPUQuota={}%", b.memory_mb, b.cpus * 100)
}

/// What applying a budget needs from a machine; the engine runs the real commands, tests fake it.
pub trait Machine {
    /// `podman info --format json` in the machine.
    fn podman_info(&self) -> Result<String, String>;
    /// A shell command as root in the machine.
    fn as_root(&self, command: &str) -> Result<String, String>;
}

/// Applies one machine's budget: at every start, and from `sandbox_set_budget` /
/// `ensure_ready()` only when it changed since the last time.
#[derive(Debug, Default)]
pub struct Applier {
    last: Option<(Budget, Held)>,
}

impl Applier {
    /// After the machine started: always apply.
    pub fn on_start(&mut self, machine: &dyn Machine, b: Budget) -> Result<Held, String> {
        self.last = None;
        self.ensure(machine, b)
    }

    /// From `sandbox_set_budget` or `ensure_ready()`: apply only a changed budget.
    pub fn ensure(&mut self, machine: &dyn Machine, b: Budget) -> Result<Held, String> {
        if let Some((last, held)) = self.last {
            if last == b {
                return Ok(held);
            }
        }
        let held = held_by(&machine.podman_info()?);
        if held == Held::Slice {
            machine.as_root(&set_property(SLICE, b))?;
        }
        self.last = Some((b, held));
        Ok(held)
    }
}

/// macOS: the Lima VM's size is fixed (S6.12). A budget the VM can't give asks for a resize.
pub fn mac_fits(b: Budget, vm_mb: u64) -> Result<(), String> {
    if b.memory_mb > vm_mb.saturating_sub(GUEST_RESERVE_MB) {
        return Err(format!("The Mac's Linux VM has {} GB: resize it first.", vm_mb / 1024));
    }
    Ok(())
}

/// The `limactl edit` arguments that resize the Mac's VM `name` for `b` (S1.11): the guest
/// reserve on top of the budget, whole GB. The caller stops the VM, runs it, and starts it.
pub fn resize_args(name: &str, b: Budget) -> Vec<String> {
    let gb = (b.memory_mb + GUEST_RESERVE_MB).div_ceil(1024);
    ["edit", name, "--memory", &gb.to_string(), "--cpus", &b.cpus.to_string()].map(String::from).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const AUTO: Setting = Setting { memory_gb: 0.0, cores: 0 };
    const SYSTEMD: &str = r#"{"host":{"cgroupManager":"systemd","cgroupVersion":"v2"}}"#;
    const CGROUPFS: &str = r#"{"host":{"cgroupManager":"cgroupfs","cgroupVersion":"v2"}}"#;

    struct Fake {
        info: &'static str,
        ran: RefCell<Vec<String>>,
    }

    impl Machine for Fake {
        fn podman_info(&self) -> Result<String, String> {
            Ok(self.info.into())
        }
        fn as_root(&self, command: &str) -> Result<String, String> {
            self.ran.borrow_mut().push(command.into());
            Ok(String::new())
        }
    }

    fn fake(info: &'static str) -> Fake {
        Fake { info, ran: RefCell::new(Vec::new()) }
    }

    #[test]
    fn the_budget_is_the_setting_or_a_quarter_of_the_pc() {
        let b = budget(AUTO, 32 * 1024, 16);
        assert_eq!(b.budget, Budget { memory_mb: 8192, cpus: 8 });
        assert!(b.automatic);
        assert_eq!(budget(AUTO, 8 * 1024, 2).budget, Budget { memory_mb: 2048, cpus: 2 });
        assert_eq!(budget(AUTO, 64 * 1024, 32).budget.memory_mb, 8192);
        let set = budget(Setting { memory_gb: 6.0, cores: 0 }, 16 * 1024, 8);
        assert_eq!(set.budget, Budget { memory_mb: 6144, cpus: 4 });
        assert!(!set.automatic);
        assert_eq!(set.state(), json!({"memory_mb": 6144, "cpus": 4, "automatic": false}));
    }

    #[test]
    fn it_is_applied_at_start_and_after_a_change() {
        let m = fake(SYSTEMD);
        let mut a = Applier::default();
        let b = Budget { memory_mb: 8192, cpus: 8 };
        assert_eq!(a.on_start(&m, b), Ok(Held::Slice));
        assert_eq!(a.ensure(&m, b), Ok(Held::Slice));
        assert_eq!(m.ran.borrow().len(), 1, "unchanged budget is not applied again");
        a.ensure(&m, Budget { memory_mb: 4096, cpus: 2 }).unwrap();
        a.on_start(&m, Budget { memory_mb: 4096, cpus: 2 }).unwrap();
        assert_eq!(
            *m.ran.borrow(),
            [
                "systemctl set-property --runtime ducky.slice MemoryMax=8192M CPUQuota=800%",
                "systemctl set-property --runtime ducky.slice MemoryMax=4096M CPUQuota=200%",
                "systemctl set-property --runtime ducky.slice MemoryMax=4096M CPUQuota=200%",
            ]
        );
        // cgroupfs (S1.10's WSL): nothing is written, the watchdog holds it.
        let w = fake(CGROUPFS);
        assert_eq!(Applier::default().on_start(&w, b), Ok(Held::Watchdog));
        assert!(w.ran.borrow().is_empty());
    }

    #[test]
    fn one_more_machine_needs_two_free_gigabytes() {
        assert_eq!(room_for_one_more(2048), Ok(()));
        assert_eq!(room_for_one_more(0), Ok(()), "the OS doesn't say");
        assert_eq!(room_for_one_more(1536), Err("This PC has 1.5 GB of memory free, and a Linux machine of its own needs 2 GB to start.".into()));
    }

    #[test]
    fn the_cluster_machine_gets_its_own_share() {
        let c = cluster_budget(AUTO);
        assert_eq!(c.budget, Budget { memory_mb: 4096, cpus: 2 });
        assert!(c.automatic);
        assert_eq!(cluster_budget(Setting { memory_gb: 0.0, cores: 3 }).budget, Budget { memory_mb: 4096, cpus: 3 });
        // Its own applier and machine: the containers' budget never lands there.
        let (box_vm, cluster_vm) = (fake(SYSTEMD), fake(SYSTEMD));
        Applier::default().on_start(&box_vm, budget(AUTO, 32 * 1024, 16).budget).unwrap();
        Applier::default().on_start(&cluster_vm, c.budget).unwrap();
        assert!(cluster_vm.ran.borrow()[0].ends_with("MemoryMax=4096M CPUQuota=200%"));
        assert!(box_vm.ran.borrow()[0].ends_with("MemoryMax=8192M CPUQuota=800%"));
    }

    #[test]
    fn a_mac_budget_above_the_vm_asks_for_a_resize() {
        let b = Budget { memory_mb: 6144, cpus: 4 };
        assert_eq!(mac_fits(b, 4096), Err("The Mac's Linux VM has 4 GB: resize it first.".into()));
        assert_eq!(mac_fits(b, 8192), Ok(()));
        assert_eq!(resize_args("ducky", b), ["edit", "ducky", "--memory", "7", "--cpus", "4"]);
    }
}
