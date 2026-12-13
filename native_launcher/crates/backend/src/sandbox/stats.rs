//! Live memory and CPU per row, sandbox, VM and PC (S8.24).
//!
//! No timer of its own: the tab, a tool or the watchdog (S8.31) asks. A snapshot is reused
//! for four seconds. CPU % is the change since the previous snapshot (what `proc::sample`
//! does, without its sleep). Containers come from ONE `podman stats` for all of them, only
//! while the machine is already `Ready`; measuring never starts it. The watchdog asks
//! without containers.
//!
//! History: the last 120 fresh snapshots in memory (ten minutes at 5 s).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::proc::{self, Table};

use super::vm::pod_stats::{self, Sample};
use super::vm::Budget;

pub const REUSE: Duration = Duration::from_secs(4);
pub const HISTORY: usize = 120;
const MB: u64 = 1024 * 1024;

/// What a row is made of.
#[derive(Clone, Debug, PartialEq)]
pub enum Measure {
    /// An app, background run or sandbox terminal: this process and everything it started.
    Tree(i64),
    /// Container names: a stack is all its services, a cluster its node container.
    Containers(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub name: String,
    /// `app`, `run`, `terminal`, `container`, `stack` or `cluster`.
    pub kind: String,
    pub sandbox: String,
    pub measure: Measure,
    /// The row's cap, when it has one.
    pub limit_mb: Option<u64>,
}

/// Where the numbers come from (the PC, or a fixture in tests).
pub trait Source {
    fn table(&self) -> Table;
    /// Total and available bytes.
    fn memory(&self) -> (u64, u64);
    fn machine_ready(&self) -> bool;
    fn podman_stats(&self) -> Option<String>;
    /// The VM's host process names, and its label.
    fn vm_processes(&self) -> (&'static [&'static str], &'static str);
}

/// The real PC.
pub struct Live;

impl Source for Live {
    fn table(&self) -> Table {
        proc::table()
    }
    fn memory(&self) -> (u64, u64) {
        proc::memory()
    }
    fn machine_ready(&self) -> bool {
        pod_stats::machine_ready()
    }
    fn podman_stats(&self) -> Option<String> {
        pod_stats::read()
    }
    fn vm_processes(&self) -> (&'static [&'static str], &'static str) {
        pod_stats::vm_processes(super::vm::engine::Os::current())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub name: String,
    pub kind: String,
    pub sandbox: String,
    pub cpu_percent: f64,
    pub memory_mb: u64,
    pub limit_mb: Option<u64>,
    /// Highest `memory_mb` this meter has seen for the row.
    pub peak_mb: u64,
    pub pids: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sums {
    pub cpu_percent: f64,
    pub memory_mb: u64,
    pub pids: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct VmBudget {
    pub memory_mb: u64,
    pub cpus: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Vm {
    pub memory_mb: u64,
    pub cpu_percent: f64,
    pub budget: Option<VmBudget>,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Pc {
    pub total_mb: u64,
    pub free_mb: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub at_ms: u64,
    /// Whether containers were measured (false: container rows are left out).
    pub containers: bool,
    pub rows: Vec<Row>,
    pub sandboxes: BTreeMap<String, Sums>,
    pub vm: Option<Vm>,
    pub pc: Pc,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Point {
    pub at_ms: u64,
    pub cpu_percent: f64,
    pub memory_mb: u64,
}

#[derive(Default)]
struct State {
    procs: Option<(Instant, Table)>,
    nanos: HashMap<String, (Instant, u64)>,
    last: Option<(Instant, Snapshot)>,
    history: VecDeque<Snapshot>,
    peaks: HashMap<String, u64>,
}

#[derive(Default)]
pub struct Meter {
    state: Mutex<State>,
}

/// The one meter this Ducky keeps.
pub fn meter() -> &'static Meter {
    static METER: OnceLock<Meter> = OnceLock::new();
    METER.get_or_init(Meter::default)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Each process's CPU % since `prev` (100 = one full core); new processes have none yet.
fn proc_cpu(prev: Option<&(Instant, Table)>, table: &Table, now: Instant) -> HashMap<i64, f64> {
    let Some((then, old)) = prev else { return HashMap::new() };
    let span = now.duration_since(*then).as_secs_f64().max(1e-3);
    table
        .iter()
        .filter_map(|(pid, p)| {
            // The same process, not a new one that got its pid.
            let o = old.get(pid).filter(|o| (o.started - p.started).abs() < 1.5)?;
            Some((*pid, (p.cpu_s - o.cpu_s).max(0.0) / span * 100.0))
        })
        .collect()
}

impl Meter {
    /// The numbers now, or the last snapshot when it is under four seconds old (and has
    /// containers, if asked for them).
    pub fn snapshot(
        &self,
        src: &dyn Source,
        targets: &[Target],
        budget: Option<Budget>,
        with_containers: bool,
        now: Instant,
    ) -> Snapshot {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, snap)) = &s.last {
            if now.duration_since(*at) < REUSE && (snap.containers || !with_containers) {
                return snap.clone();
            }
        }
        let table = src.table();
        let cpu = proc_cpu(s.procs.as_ref(), &table, now);
        let measured = with_containers && src.machine_ready();
        let samples: HashMap<String, Sample> = if measured {
            pod_stats::parse(&src.podman_stats().unwrap_or_default()).into_iter().map(|c| (c.name.clone(), c)).collect()
        } else {
            HashMap::new()
        };
        let mut container_cpu = HashMap::new();
        for (name, c) in &samples {
            if let Some((then, old)) = s.nanos.get(name) {
                let span = now.duration_since(*then).as_nanos().max(1) as f64;
                container_cpu.insert(name.clone(), c.cpu_nano.saturating_sub(*old) as f64 / span * 100.0);
            }
            s.nanos.insert(name.clone(), (now, c.cpu_nano));
        }

        let mut rows = Vec::new();
        for t in targets {
            let (cpu_percent, bytes, pids) = match &t.measure {
                Measure::Tree(root) => {
                    let tree = proc::tree(&table, *root);
                    // ponytail: working set, as the health report and S1.10 count it.
                    let bytes = tree.iter().map(|pid| table[pid].rss).sum::<u64>();
                    (tree.iter().filter_map(|pid| cpu.get(pid)).sum::<f64>(), bytes, tree.len() as u64)
                }
                Measure::Containers(_) if !measured => continue,
                Measure::Containers(names) => names.iter().filter_map(|n| samples.get(n)).fold((0.0, 0, 0), |a, c| {
                    (a.0 + container_cpu.get(&c.name).copied().unwrap_or(0.0), a.1 + c.mem, a.2 + c.pids)
                }),
            };
            let memory_mb = bytes / MB;
            let peak = s.peaks.entry(t.name.clone()).or_default();
            *peak = (*peak).max(memory_mb);
            rows.push(Row {
                name: t.name.clone(),
                kind: t.kind.clone(),
                sandbox: t.sandbox.clone(),
                cpu_percent: round1(cpu_percent),
                memory_mb,
                limit_mb: t.limit_mb,
                peak_mb: *peak,
                pids,
            });
        }

        let mut sandboxes: BTreeMap<String, Sums> = BTreeMap::new();
        for r in &rows {
            let sum = sandboxes.entry(r.sandbox.clone()).or_default();
            sum.cpu_percent = round1(sum.cpu_percent + r.cpu_percent);
            sum.memory_mb += r.memory_mb;
            sum.pids += r.pids;
        }

        let (names, label) = src.vm_processes();
        let vm_pids: Vec<i64> = table
            .values()
            .filter(|p| names.iter().any(|n| p.name.trim_end_matches(".exe").eq_ignore_ascii_case(n)))
            .map(|p| p.pid)
            .collect();
        let vm = (!vm_pids.is_empty()).then(|| Vm {
            memory_mb: vm_pids.iter().map(|pid| table[pid].rss).sum::<u64>() / MB,
            cpu_percent: round1(vm_pids.iter().filter_map(|pid| cpu.get(pid)).sum()),
            budget: budget.map(|b| VmBudget { memory_mb: b.memory_mb, cpus: b.cpus }),
            label: label.into(),
        });

        let (total, free) = src.memory();
        let snap = Snapshot {
            at_ms: now_ms(),
            containers: measured,
            rows,
            sandboxes,
            vm,
            pc: Pc { total_mb: total / MB, free_mb: free / MB },
        };
        s.procs = Some((now, table));
        s.last = Some((now, snap.clone()));
        s.history.push_back(snap.clone());
        while s.history.len() > HISTORY {
            s.history.pop_front();
        }
        snap
    }

    /// One row's, sandbox's, `vm`'s or `pc`'s figures over the kept snapshots, oldest first.
    pub fn history(&self, name: &str) -> Vec<Point> {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.history
            .iter()
            .filter_map(|snap| {
                let (cpu_percent, memory_mb) = if let Some(r) = snap.rows.iter().find(|r| r.name == name) {
                    (r.cpu_percent, r.memory_mb)
                } else if let Some(sum) = snap.sandboxes.get(name) {
                    (sum.cpu_percent, sum.memory_mb)
                } else if name == "vm" {
                    snap.vm.as_ref().map(|vm| (vm.cpu_percent, vm.memory_mb))?
                } else if name == "pc" {
                    (0.0, snap.pc.total_mb - snap.pc.free_mb.min(snap.pc.total_mb))
                } else {
                    return None;
                };
                Some(Point { at_ms: snap.at_ms, cpu_percent, memory_mb })
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::proc::Proc;
    use std::cell::{Cell, RefCell};

    /// A fixture PC: set the table and Podman's answer, count the calls.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub table: RefCell<Table>,
        pub ready: Cell<bool>,
        pub podman: RefCell<String>,
        pub tables: Cell<u32>,
        pub podman_calls: Cell<u32>,
    }

    impl Source for Fake {
        fn table(&self) -> Table {
            self.tables.set(self.tables.get() + 1);
            self.table.borrow().clone()
        }
        fn memory(&self) -> (u64, u64) {
            (16 * 1024 * MB, 9 * 1024 * MB)
        }
        fn machine_ready(&self) -> bool {
            self.ready.get()
        }
        fn podman_stats(&self) -> Option<String> {
            self.podman_calls.set(self.podman_calls.get() + 1);
            Some(self.podman.borrow().clone())
        }
        fn vm_processes(&self) -> (&'static [&'static str], &'static str) {
            (&["vmmemWSL"], "WSL's VM, shared with your own WSL distros")
        }
    }

    pub(crate) fn p(pid: i64, ppid: i64, name: &str, rss_mb: u64, cpu_s: f64) -> Proc {
        Proc { pid, ppid, name: name.into(), rss: rss_mb * MB, cpu_s, started: 100.0, ..Proc::default() }
    }

    pub(crate) fn set(fake: &Fake, procs: &[Proc]) {
        *fake.table.borrow_mut() = procs.iter().map(|p| (p.pid, p.clone())).collect();
    }

    fn container(name: &str, cpu_nano: u64, mem_mb: u64, pids: u64) -> String {
        format!(r#"{{"Name":"{name}","CPUNano":{cpu_nano},"MemUsage":{},"MemLimit":{},"PIDs":{pids}}}"#, mem_mb * MB, 8192 * MB)
    }

    fn app(name: &str, root: i64) -> Target {
        Target { name: name.into(), kind: "app".into(), sandbox: "s1".into(), measure: Measure::Tree(root), limit_mb: Some(1024) }
    }

    #[test]
    fn cpu_is_the_change_between_two_samples() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        let targets = [app("shop", 10)];
        set(&fake, &[p(10, 1, "node.exe", 400, 10.0), p(11, 10, "sh", 212, 1.0), p(1, 1, "init", 5, 0.0)]);
        let first = meter.snapshot(&fake, &targets, None, false, t0);
        assert_eq!(first.rows[0].cpu_percent, 0.0, "no baseline yet");
        assert_eq!((first.rows[0].memory_mb, first.rows[0].pids), (612, 2));
        // 0.56 s of CPU in 4 s across the tree = 14 %.
        set(&fake, &[p(10, 1, "node.exe", 400, 10.4), p(11, 10, "sh", 212, 1.16), p(1, 1, "init", 5, 9.0)]);
        let second = meter.snapshot(&fake, &targets, None, false, t0 + Duration::from_secs(4));
        assert_eq!(second.rows[0].cpu_percent, 14.0);
        assert_eq!(second.sandboxes["s1"], Sums { cpu_percent: 14.0, memory_mb: 612, pids: 2 });
        assert_eq!(second.pc, Pc { total_mb: 16384, free_mb: 9216 });
    }

    #[test]
    fn a_stack_is_the_sum_of_its_services() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        let stack = Target {
            name: "shop".into(),
            kind: "stack".into(),
            sandbox: "s1".into(),
            measure: Measure::Containers(vec!["shop-web".into(), "shop-db".into()]),
            limit_mb: None,
        };
        let lines = |a, b| format!("{}\n{}\n{}", container("shop-web", a, 300, 4), container("shop-db", b, 200, 6), container("other", 0, 999, 1));
        *fake.podman.borrow_mut() = lines(1_000_000_000, 0);
        meter.snapshot(&fake, std::slice::from_ref(&stack), None, true, t0);
        *fake.podman.borrow_mut() = lines(1_200_000_000, 200_000_000);
        let snap = meter.snapshot(&fake, &[stack], None, true, t0 + Duration::from_secs(4));
        let row = &snap.rows[0];
        assert_eq!((row.memory_mb, row.pids, row.cpu_percent), (500, 10, 10.0));
    }

    #[test]
    fn the_sample_from_the_spike_parses_to_numbers() {
        // S1.10 §3, `--format '{{json .}}'`.
        let line = r#"{"ContainerID":"4f1c","Name":"busy","CPU":108.6,"AvgCPU":97.1,"CPUNano":77269942000,"CPUSystemNano":1200,"SystemNano":99,"MemUsage":53358592,"MemLimit":12543315968,"MemPerc":0.42,"PIDs":15,"Network":{"eth0":{"RxBytes":10}}}"#;
        let want = Sample { name: "busy".into(), id: "4f1c".into(), cpu_nano: 77_269_942_000, mem: 53_358_592, limit: 12_543_315_968, pids: 15 };
        assert_eq!(pod_stats::parse(line), vec![want.clone()]);
        assert_eq!(pod_stats::parse(&format!("[{line}]")), vec![want]);
        assert!(pod_stats::parse("Error: no container").is_empty());
    }

    #[test]
    fn a_snapshot_is_reused_for_four_seconds() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        set(&fake, &[p(10, 1, "node", 100, 1.0)]);
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0);
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_millis(3900));
        meter.snapshot(&fake, &[app("a", 10)], None, false, t0 + Duration::from_secs(1));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (1, 1));
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_secs(4));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (2, 2));
        // A snapshot without containers doesn't answer one that wants them.
        meter.snapshot(&fake, &[app("a", 10)], None, false, t0 + Duration::from_secs(9));
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_secs(10));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (4, 3));
    }

    #[test]
    fn history_keeps_120() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        for i in 0..130u64 {
            set(&fake, &[p(10, 1, "node", i, 0.0), p(77, 4, "vmmemWSL", 1900, 0.0)]);
            meter.snapshot(&fake, &[app("shop", 10)], None, false, t0 + Duration::from_secs(5 * i));
        }
        let shop = meter.history("shop");
        assert_eq!(shop.len(), HISTORY);
        assert_eq!((shop[0].memory_mb, shop[119].memory_mb), (10, 129));
        assert_eq!(meter.history("s1").len(), HISTORY);
        assert_eq!(meter.history("vm")[0].memory_mb, 1900);
        assert!(meter.history("nobody").is_empty());
        // Peak survives the row shrinking.
        set(&fake, &[p(10, 1, "node", 3, 0.0)]);
        let snap = meter.snapshot(&fake, &[app("shop", 10)], None, false, t0 + Duration::from_secs(5000));
        assert_eq!((snap.rows[0].memory_mb, snap.rows[0].peak_mb), (3, 129));
    }

    #[test]
    fn no_podman_call_while_the_machine_is_stopped() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(77, 4, "vmmemWSL", 1945, 0.0)]);
        let node = Target { name: "kind".into(), kind: "cluster".into(), sandbox: "s1".into(), measure: Measure::Containers(vec!["kind-node".into()]), limit_mb: None };
        let budget = Budget { memory_mb: 8192, cpus: 4 };
        let snap = meter.snapshot(&fake, &[node], Some(budget), true, t0);
        assert_eq!(fake.podman_calls.get(), 0);
        assert!(!snap.containers && snap.rows.is_empty());
        let vm = snap.vm.unwrap();
        assert_eq!((vm.memory_mb, vm.budget), (1945, Some(VmBudget { memory_mb: 8192, cpus: 4 })));
        assert!(vm.label.contains("WSL distros"));
    }
}
