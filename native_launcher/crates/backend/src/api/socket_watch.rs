//! Ducky's own processes never run the PC out of ports.
//!
//! 1.2.548's Python backend dialled its own public port about 1,700 times a second; nothing in
//! Ducky noticed, and Windows ran out of ports until the PC crashed (Dec 13 2026). Every 5 s this
//! counts the TCP sockets each process of this Ducky (the launcher's tree) holds. One past
//! [`CAP`] is a loop: the person gets an alert, the log a line, and a runaway plugin host is
//! restarted. Sandbox programs are left to the sandbox guard (`sandbox::ensure_socket_guard`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::api::Api;

/// Sockets one Ducky process may hold. A busy healthy one holds a few hundred.
pub const CAP: usize = 3000;
const EVERY: Duration = Duration::from_secs(5);
/// One alert per process this often at most, so a loop the restart can't end doesn't spam.
const ALERT_EVERY: Duration = Duration::from_secs(300);

/// (pid, name, sockets) of each process in `ours` past `cap`, most first.
pub fn over_cap(ours: &[i64], skip: &HashSet<i64>, names: &HashMap<i64, String>, counts: &HashMap<i64, usize>, cap: usize) -> Vec<(i64, String, usize)> {
    let mut out: Vec<(i64, String, usize)> = ours
        .iter()
        .filter(|pid| !skip.contains(pid))
        .filter_map(|pid| counts.get(pid).filter(|n| **n > cap).map(|n| (*pid, names.get(pid).cloned().unwrap_or_default(), *n)))
        .collect();
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

/// Start the watch (once per backend).
pub fn start(api: Arc<Api>) {
    let api = Arc::downgrade(&api);
    tokio::spawn(async move {
        let mut alerted: HashMap<i64, std::time::Instant> = HashMap::new();
        loop {
            tokio::time::sleep(EVERY).await;
            let Some(api) = api.upgrade() else { break };
            let sandboxed = crate::sandbox::programs::all();
            let Ok((ours, skip, names, counts, hosts)) = tokio::task::spawn_blocking(move || {
                let procs = crate::proc::table();
                let me = i64::from(std::process::id());
                // The launcher's tree is the whole of this Ducky; alone, this backend's own.
                let root = procs.get(&me).map(|p| p.ppid).filter(|ppid| procs.contains_key(ppid)).unwrap_or(me);
                let ours = crate::proc::tree(&procs, root);
                let skip: HashSet<i64> = sandboxed.iter().flat_map(|prog| prog.tree(&procs)).collect();
                let names = procs.iter().map(|(pid, p)| (*pid, p.name.clone())).collect::<HashMap<_, _>>();
                // This backend starts the plugin host (plugins/sidecar.rs); the Python backend is
                // the launcher's, its sibling.
                let hosts: HashSet<i64> = procs.values().filter(|p| p.ppid == me && p.name.to_ascii_lowercase().starts_with("uefn-ducky")).map(|p| p.pid).collect();
                (ours, skip, names, crate::sandbox::programs::sockets_by_pid(), hosts)
            })
            .await
            else {
                continue;
            };
            for (pid, name, held) in over_cap(&ours, &skip, &names, &counts, CAP) {
                tracing::error!(pid, name = %name, held, cap = CAP, "socket_watch: a Ducky process holds too many sockets (a connection loop)");
                if alerted.get(&pid).is_some_and(|at| at.elapsed() < ALERT_EVERY) {
                    continue;
                }
                alerted.insert(pid, std::time::Instant::now());
                let plugin_host = hosts.contains(&pid);
                if plugin_host {
                    if let Some(pool) = crate::plugins::pool() {
                        pool.stop();
                    }
                }
                let did = if plugin_host { " Ducky restarted its plugin host." } else { " If the PC gets slow, restart Ducky." };
                crate::notify::local_alert(
                    &api,
                    "Ducky stopped a connection loop",
                    &format!("{name} (pid {pid}) held {held} network connections, a loop that can run Windows out of ports.{did}"),
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_processes_past_the_cap_count_and_sandboxed_ones_are_left_out() {
        let counts = HashMap::from([(1, 50), (2, 3700), (3, 9000), (4, 5000)]);
        let names = HashMap::from([(2, "UEFN-Ducky.exe".to_string()), (3, "node.exe".to_string())]);
        let skip = HashSet::from([3]); // a sandbox program: the sandbox guard's
        let hits = over_cap(&[1, 2, 3], &skip, &names, &counts, CAP);
        assert_eq!(hits, vec![(2, "UEFN-Ducky.exe".to_string(), 3700)]); // 4 is not ours
        assert!(over_cap(&[1], &HashSet::new(), &names, &counts, CAP).is_empty());
    }
}
