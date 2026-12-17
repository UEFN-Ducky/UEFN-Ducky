//! Read and change one row's caps (S8.26): `sandbox_limits` for the agent, and the tab's
//! `sandbox_set_limits` for any chat. The budgets themselves are settings (S8.23), never this.
//!
//! A container, a stack's service (`shop/api`) or a cluster (its node container) is changed
//! now with `podman update` and kept, so the next `sandbox_stack_up` writes it into the
//! checked model; the new cap is read back from the container's cgroup (`memory.max`,
//! `cpu.max`), never from `podman inspect`, which shows the new numbers even when crun
//! failed to apply them. An app or a sandbox terminal is kept and used at its next start
//! (S8.32 makes it apply at once). At caps level `watched` (S6.14: rootless cgroupfs) the OS
//! holds nothing and `podman update` fails in crun, so it is never called there: the cap is
//! kept, `held_by` is ducky and the watchdog (S8.31) holds it.
//!
//! The name is matched against this chat's rows; only the row's own container name ever
//! reaches a command, never the name as typed.

use serde_json::{json, Value};

use super::caps::CapsLevel;
use super::contracts::Budget;

/// The smallest memory cap a row may get.
pub const MIN_MB: u64 = 64;
/// The smallest CPU cap a row may get.
pub const MIN_CPUS: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Container,
    /// A stack's service, named `stack/service`.
    Service,
    /// A Kubernetes cluster: its cap goes to its node container.
    Cluster,
    App,
    Terminal,
}

/// Who holds a row's cap: the OS (cgroups) or Ducky's watchdog (S6.14, S8.32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldBy {
    Os,
    Ducky,
}

impl HeldBy {
    pub fn as_str(self) -> &'static str {
        match self {
            HeldBy::Os => "os",
            HeldBy::Ducky => "ducky",
        }
    }
}

/// One of this chat's rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub kind: RowKind,
    pub memory_mb: u64,
    pub cpus: f64,
    /// Memory it uses now (0 when unknown or stopped).
    pub used_mb: u64,
    /// Who holds it on a machine that can hold caps; `watched` makes every row ducky.
    pub held_by: HeldBy,
    /// The engine's container for this row (the node container for a cluster); `None` for
    /// apps and terminals.
    pub container: Option<String>,
}

impl Row {
    fn held(&self, level: CapsLevel) -> HeldBy {
        if level == CapsLevel::Watched { HeldBy::Ducky } else { self.held_by }
    }
}

/// The three budgets (S8.23), resolved to numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    pub containers: Budget,
    pub clusters: Budget,
    pub apps: Budget,
}

impl Budgets {
    fn of(&self, kind: RowKind) -> Budget {
        match kind {
            RowKind::Container | RowKind::Service => self.containers,
            RowKind::Cluster => self.clusters,
            RowKind::App | RowKind::Terminal => self.apps,
        }
    }
}

/// What the tool needs from one chat; the engine wiring implements it, tests fake it.
pub trait LimitsHost {
    /// This chat's rows (in this project) only.
    fn rows(&self) -> Vec<Row>;
    /// Runs `podman <args>` in the VM.
    fn podman(&self, args: &[String]) -> Result<(), String>;
    /// The container's cgroup files as text: (`memory.max`, `cpu.max`).
    fn cgroup(&self, container: &str) -> Result<(String, String), String>;
    /// Keeps the cap: in the stack manifest, the container's record, or the app's settings.
    fn keep(&self, name: &str, memory_mb: u64, cpus: f64) -> Result<(), String>;
}

/// `podman update` for one container: memory in MB, CPUs as cores.
pub fn update_args(container: &str, memory_mb: u64, cpus: f64) -> Vec<String> {
    ["update", "--memory", &format!("{memory_mb}m"), "--cpus", &fmt_cpus(cpus), container].map(String::from).to_vec()
}

/// A cap from cgroup v2 files: `memory.max` in bytes, `cpu.max` as `<quota> <period>`;
/// `max` (no cap) or anything unreadable is `None`.
pub fn parse_cgroup(memory_max: &str, cpu_max: &str) -> (Option<u64>, Option<f64>) {
    let mem = memory_max.trim().parse::<u64>().ok().map(|b| b / (1024 * 1024));
    let mut parts = cpu_max.split_whitespace();
    let cpus = match (parts.next().and_then(|q| q.parse::<f64>().ok()), parts.next().and_then(|p| p.parse::<f64>().ok())) {
        (Some(q), Some(p)) if p > 0.0 => Some(q / p),
        _ => None,
    };
    (mem, cpus)
}

fn fmt_cpus(c: f64) -> String {
    let s = format!("{c:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn fail(code: &str, error: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "error": error.into()})
}

fn row_json(r: &Row, level: CapsLevel) -> Value {
    json!({"name": r.name, "memory_mb": r.memory_mb, "cpus": r.cpus, "held_by": r.held(level).as_str()})
}

fn budget_json(b: Budget) -> Value {
    json!({"memory_mb": b.memory_mb, "cpus": b.cpus})
}

/// Every row with its caps, the budgets and the caps level.
pub fn read(host: &dyn LimitsHost, budgets: Budgets, level: CapsLevel) -> Value {
    json!({
        "ok": true,
        "budgets": {
            "containers": budget_json(budgets.containers),
            "clusters": budget_json(budgets.clusters),
            "apps": budget_json(budgets.apps),
        },
        "caps": level.as_str(),
        "rows": host.rows().iter().map(|r| row_json(r, level)).collect::<Vec<_>>(),
    })
}

/// Changes one row's caps; 0 keeps that cap as it is. Both zero reads the row.
pub fn change(
    host: &dyn LimitsHost,
    budgets: Budgets,
    level: CapsLevel,
    name: &str,
    memory_mb: u64,
    cpus: f64,
    force: bool,
) -> Value {
    let Some(row) = host.rows().into_iter().find(|r| r.name == name) else {
        return fail("not_found", format!("No row {name} in this chat."));
    };
    if memory_mb == 0 && cpus == 0.0 {
        return json!({"ok": true, "row": row_json(&row, level)});
    }
    if !cpus.is_finite() || cpus < 0.0 {
        return fail("bad_argument", "cpus must be a number of cores.");
    }
    let budget = budgets.of(row.kind);
    let mem = if memory_mb > 0 { memory_mb } else { row.memory_mb };
    let cores = if cpus > 0.0 { cpus } else { row.cpus };
    if mem < MIN_MB {
        return fail("bad_argument", format!("A cap is at least {MIN_MB} MB."));
    }
    if cores < MIN_CPUS {
        return fail("bad_argument", "A cap is at least 0.1 core.");
    }
    if mem > budget.memory_mb || cores > budget.cpus as f64 {
        return fail(
            "over_budget",
            format!("{name}'s budget is {} MB and {} cores: raise it in Settings first.", budget.memory_mb, budget.cpus),
        );
    }
    if memory_mb > 0 && memory_mb < row.used_mb && !force {
        return fail(
            "below_use",
            format!("It uses {} MB now: a {memory_mb} MB cap would stop it. Pass force=true.", row.used_mb),
        );
    }
    let held = row.held(level);
    let live = matches!(row.kind, RowKind::Container | RowKind::Service | RowKind::Cluster) && held == HeldBy::Os;
    if live {
        let Some(container) = row.container.as_deref() else {
            return fail("engine_unavailable", format!("{name} has no container to update."));
        };
        if let Err(e) = host.podman(&update_args(container, mem, cores)) {
            return fail("engine_unavailable", e);
        }
        // The cgroup is the truth: `inspect` shows the new numbers even when crun failed.
        let back = host.cgroup(container).map(|(m, c)| parse_cgroup(&m, &c));
        let cpus_held = |c: Option<f64>| c.is_some_and(|c| (c - cores).abs() < 0.01);
        match back {
            Ok((Some(m), c)) if m == mem && cpus_held(c) => {}
            Ok((m, c)) => {
                let show = |v: Option<String>| v.unwrap_or_else(|| "no cap".into());
                return fail(
                    "engine_unavailable",
                    format!(
                        "Podman took the change but {name}'s cgroup holds {} MB and {} cores.",
                        show(m.map(|m| m.to_string())),
                        show(c.map(fmt_cpus)),
                    ),
                );
            }
            Err(e) => return fail("engine_unavailable", e),
        }
    }
    if let Err(e) = host.keep(&row.name, mem, cores) {
        return fail("engine_unavailable", e);
    }

    let mut said = format!("{name}: {mem} MB (was {})", row.memory_mb);
    if cores != row.cpus {
        said.push_str(&format!(", {} cores (was {})", fmt_cpus(cores), fmt_cpus(row.cpus)));
    }
    let note = match row.kind {
        RowKind::Cluster if live => Some("The cap holds now, but the cluster's node shows the old size until it restarts."),
        RowKind::Service => Some("A lower mem_limit in the compose file still wins."),
        RowKind::App | RowKind::Terminal => Some("Kept: it applies at its next start."),
        _ if !live => Some("Kept: Ducky's watchdog holds it on this PC."),
        _ => None,
    };
    let mut out = json!({
        "ok": true,
        "message": said,
        "row": row_json(&Row { memory_mb: mem, cpus: cores, ..row.clone() }, level),
        "applied": if live { "now" } else { "kept" },
    });
    if let Some(n) = note {
        out["note"] = n.into();
    }
    out
}

/// The agent tool: `sandbox_limits()` reads, `sandbox_limits(name, memory_mb, cpus, force)`
/// changes one row of the calling chat. The chat comes from the run, never from arguments.
pub fn sandbox_limits(host: &dyn LimitsHost, budgets: Budgets, level: CapsLevel, args: &Value) -> Value {
    if args.get("conv_id").is_some() {
        return fail("untrusted_caller", "sandbox_limits acts on this chat only.");
    }
    // A client that sends every argument (the Bridge's Python tool: `name=""`, `memory_mb=0`,
    // `cpus=0.0`) asks for no change: that is the read, as `{}` is on /mcp (S9.23 rerun 4).
    let unset = |key: &str| args.get(key).is_none_or(|v| v.is_null() || v.as_f64() == Some(0.0));
    let name = match args.get("name") {
        None | Some(Value::Null) => return read(host, budgets, level),
        Some(Value::String(s)) if s.is_empty() && unset("memory_mb") && unset("cpus") => return read(host, budgets, level),
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return fail("bad_argument", "name must be one of this chat's rows."),
    };
    let memory_mb = match args.get("memory_mb") {
        None | Some(Value::Null) => 0,
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => return fail("bad_argument", "memory_mb must be a whole number of MB."),
        },
    };
    let cpus = match args.get("cpus") {
        None | Some(Value::Null) => 0.0,
        Some(v) => match v.as_f64() {
            Some(n) => n,
            None => return fail("bad_argument", "cpus must be a number of cores."),
        },
    };
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    change(host, budgets, level, name, memory_mb, cpus, force)
}

/// The tab's method: the same change for any chat. `host_of` finds that chat's host.
#[allow(clippy::too_many_arguments)]
pub fn sandbox_set_limits(
    host_of: impl Fn(&str) -> Option<Box<dyn LimitsHost>>,
    budgets: Budgets,
    level: CapsLevel,
    conv_id: &str,
    name: &str,
    memory_mb: u64,
    cpus: f64,
    force: bool,
) -> Value {
    match host_of(conv_id) {
        Some(host) => change(host.as_ref(), budgets, level, name, memory_mb, cpus, force),
        None => fail("not_found", format!("No chat {conv_id}.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const TOTAL: CapsLevel = CapsLevel::Total;

    /// Its cgroup answers whatever the last `podman update` asked for, unless `stuck` says
    /// what crun really left there.
    #[derive(Default)]
    struct Fake {
        rows: Vec<Row>,
        stuck: Option<(&'static str, &'static str)>,
        ran: RefCell<Vec<Vec<String>>>,
        kept: RefCell<Vec<(String, u64, f64)>>,
    }

    impl LimitsHost for Fake {
        fn rows(&self) -> Vec<Row> {
            self.rows.clone()
        }
        fn podman(&self, args: &[String]) -> Result<(), String> {
            self.ran.borrow_mut().push(args.to_vec());
            Ok(())
        }
        fn cgroup(&self, _container: &str) -> Result<(String, String), String> {
            if let Some((m, c)) = self.stuck {
                return Ok((m.into(), c.into()));
            }
            let ran = self.ran.borrow();
            let last = ran.last().ok_or("no update")?;
            let mb: u64 = last[2].trim_end_matches('m').parse().unwrap();
            let cpus: f64 = last[4].parse().unwrap();
            Ok(((mb * 1024 * 1024).to_string(), format!("{} 100000", (cpus * 100000.0) as u64)))
        }
        fn keep(&self, name: &str, memory_mb: u64, cpus: f64) -> Result<(), String> {
            self.kept.borrow_mut().push((name.into(), memory_mb, cpus));
            Ok(())
        }
    }

    fn row(name: &str, kind: RowKind, container: Option<&str>) -> Row {
        Row { name: name.into(), kind, memory_mb: 1024, cpus: 1.0, used_mb: 300, held_by: HeldBy::Os, container: container.map(String::from) }
    }

    fn fake() -> Fake {
        Fake {
            rows: vec![
                row("shop/db", RowKind::Service, Some("ducky-chat-shop-db")),
                row("web", RowKind::Container, Some("ducky-chat-run-1")),
                row("kind", RowKind::Cluster, Some("ducky-kind-control-plane")),
                row("vite", RowKind::App, None),
                row("term-1", RowKind::Terminal, None),
            ],
            ..Fake::default()
        }
    }

    const BUDGETS: Budgets = Budgets {
        containers: Budget { memory_mb: 8192, cpus: 8 },
        clusters: Budget { memory_mb: 4096, cpus: 2 },
        apps: Budget { memory_mb: 4096, cpus: 4 },
    };

    #[test]
    fn a_container_cap_changes_now_and_is_kept() {
        let f = fake();
        let out = sandbox_limits(&f, BUDGETS, TOTAL, &json!({"name": "shop/db", "memory_mb": 2048}));
        assert_eq!(out["message"], "shop/db: 2048 MB (was 1024)", "{out}");
        assert_eq!(out["applied"], "now");
        assert_eq!(f.ran.borrow()[0], ["update", "--memory", "2048m", "--cpus", "1", "ducky-chat-shop-db"]);
        assert_eq!(*f.kept.borrow(), [("shop/db".to_string(), 2048, 1.0)]);
        assert!(out["note"].as_str().unwrap().contains("mem_limit"));

        let out = change(&f, BUDGETS, TOTAL, "web", 0, 1.5, false);
        assert_eq!(out["message"], "web: 1024 MB (was 1024), 1.5 cores (was 1)", "{out}");
        assert_eq!(f.ran.borrow()[1], ["update", "--memory", "1024m", "--cpus", "1.5", "ducky-chat-run-1"]);
    }

    #[test]
    fn a_cluster_cap_goes_to_its_node_container() {
        let f = fake();
        let out = change(&f, BUDGETS, TOTAL, "kind", 3072, 2.0, false);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(f.ran.borrow()[0].last().unwrap(), "ducky-kind-control-plane");
        assert!(out["note"].as_str().unwrap().contains("old size until it restarts"));
    }

    #[test]
    fn an_apps_cap_is_kept() {
        let f = fake();
        for name in ["vite", "term-1"] {
            let out = change(&f, BUDGETS, TOTAL, name, 2048, 0.0, false);
            assert_eq!(out["applied"], "kept", "{out}");
            assert!(out["note"].as_str().unwrap().contains("next start"));
        }
        assert!(f.ran.borrow().is_empty());
        assert_eq!(f.kept.borrow().len(), 2);
    }

    #[test]
    fn a_cap_above_its_budget_or_below_use_is_refused() {
        let mut f = fake();
        f.rows[0].used_mb = 700;
        assert_eq!(change(&f, BUDGETS, TOTAL, "kind", 8192, 0.0, false)["code"], "over_budget", "the clusters' budget, not containers'");
        assert_eq!(change(&f, BUDGETS, TOTAL, "web", 0, 9.0, false)["code"], "over_budget");
        assert_eq!(change(&f, BUDGETS, TOTAL, "web", 32, 0.0, false)["code"], "bad_argument");
        assert_eq!(change(&f, BUDGETS, TOTAL, "web", 0, 0.05, false)["code"], "bad_argument");
        let below = change(&f, BUDGETS, TOTAL, "shop/db", 512, 0.0, false);
        assert_eq!(below["code"], "below_use");
        assert_eq!(below["error"], "It uses 700 MB now: a 512 MB cap would stop it. Pass force=true.");
        assert!(f.ran.borrow().is_empty() && f.kept.borrow().is_empty(), "refusals change nothing");
        assert_eq!(change(&f, BUDGETS, TOTAL, "shop/db", 512, 0.0, true)["ok"], true);
    }

    #[test]
    fn a_watched_machine_keeps_the_cap_without_update() {
        let f = fake();
        let watched = CapsLevel::Watched;
        for name in ["web", "shop/db", "kind"] {
            let out = change(&f, BUDGETS, watched, name, 512, 0.0, false);
            assert_eq!(out["applied"], "kept", "{out}");
            assert_eq!(out["row"]["held_by"], "ducky");
        }
        assert!(f.ran.borrow().is_empty(), "podman update fails in crun on rootless cgroupfs");
        assert_eq!(f.kept.borrow().len(), 3);
        let all = read(&f, BUDGETS, watched);
        assert_eq!(all["caps"], "watched");
        assert!(all["rows"].as_array().unwrap().iter().all(|r| r["held_by"] == "ducky"));
    }

    #[test]
    fn a_cap_is_read_back_from_the_cgroup() {
        assert_eq!(parse_cgroup("2147483648\n", "150000 100000\n"), (Some(2048), Some(1.5)));
        assert_eq!(parse_cgroup("max", "max 100000"), (None, None));
        // Podman said yes (and `inspect` would agree) but crun left the old cap: refused, not kept.
        let f = Fake { stuck: Some(("1073741824", "max 100000")), ..fake() };
        let out = change(&f, BUDGETS, TOTAL, "web", 2048, 0.0, false);
        assert_eq!(out["code"], "engine_unavailable", "{out}");
        assert_eq!(out["error"], "Podman took the change but web's cgroup holds 1024 MB and no cap cores.");
        assert!(f.kept.borrow().is_empty());
    }

    #[test]
    fn reads_and_names_stay_in_this_chat() {
        let f = fake();
        let all = sandbox_limits(&f, BUDGETS, TOTAL, &json!({}));
        assert_eq!(all["caps"], "total");
        // Every argument at its empty value (the Bridge's call) is the same read.
        assert_eq!(sandbox_limits(&f, BUDGETS, TOTAL, &json!({"name": "", "memory_mb": 0, "cpus": 0.0, "force": false})), all);
        // An empty name with a change still names the problem.
        assert_eq!(sandbox_limits(&f, BUDGETS, TOTAL, &json!({"name": "", "memory_mb": 512}))["code"], "bad_argument");
        assert_eq!(all["budgets"]["clusters"], json!({"memory_mb": 4096, "cpus": 2}));
        assert_eq!(all["rows"][0], json!({"name": "shop/db", "memory_mb": 1024, "cpus": 1.0, "held_by": "os"}));
        assert_eq!(sandbox_limits(&f, BUDGETS, TOTAL, &json!({"name": "shop/db"}))["row"]["name"], "shop/db");
        // A typed name never reaches a command: unknown rows are not_found.
        assert_eq!(change(&f, BUDGETS, TOTAL, "web; rm -rf /", 512, 0.0, false)["code"], "not_found");
        assert_eq!(sandbox_limits(&f, BUDGETS, TOTAL, &json!({"conv_id": "other"}))["code"], "untrusted_caller");
        assert_eq!(sandbox_limits(&f, BUDGETS, TOTAL, &json!({"name": "web", "memory_mb": -1}))["code"], "bad_argument");
        assert!(f.ran.borrow().is_empty());
    }

    #[test]
    fn the_tab_changes_any_chats_row() {
        let out = sandbox_set_limits(
            |c| (c == "chat-2").then(|| Box::new(fake()) as Box<dyn LimitsHost>),
            BUDGETS,
            TOTAL,
            "chat-2",
            "web",
            2048,
            0.0,
            false,
        );
        assert_eq!(out["message"], "web: 2048 MB (was 1024)", "{out}");
        let none = sandbox_set_limits(|_| None, BUDGETS, TOTAL, "gone", "web", 2048, 0.0, false);
        assert_eq!(none["code"], "not_found");
    }

    #[test]
    fn every_failure_code_is_in_the_contract() {
        use crate::mcp::catalog::FAILURE_CODES;
        let f = Fake { stuck: Some(("max", "max 100000")), ..fake() };
        let mut g = fake();
        g.rows[1].used_mb = 900;
        for out in [
            change(&f, BUDGETS, TOTAL, "nope", 512, 0.0, false),
            change(&f, BUDGETS, TOTAL, "web", 32, 0.0, false),
            change(&f, BUDGETS, TOTAL, "web", 99_999, 0.0, false),
            change(&g, BUDGETS, TOTAL, "web", 512, 0.0, false),
            change(&f, BUDGETS, TOTAL, "web", 512, 0.0, false),
            sandbox_limits(&f, BUDGETS, TOTAL, &json!({"conv_id": "x"})),
        ] {
            assert_eq!(out["ok"], false);
            assert!(FAILURE_CODES.contains(&out["code"].as_str().unwrap()), "{out}");
        }
    }
}
