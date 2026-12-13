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

/// One row of the PC's TCP table: its owner (0 for TIME_WAIT), state and both ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpRow {
    pub pid: i64,
    pub state: u32,
    pub local: u16,
    pub remote: u16,
}

/// `MIB_TCP_STATE_LISTEN`.
pub const LISTEN: u32 = 2;
/// `MIB_TCP_STATE_TIME_WAIT`: a closed connection, kept about 120 s, owned by pid 0.
pub const TIME_WAIT: u32 = 11;

/// Every TCP row, IPv4 and IPv6, from one look (the sandbox watchdog's socket cap, S8.53).
/// Windows only, like `programs::sockets_by_pid`: elsewhere none.
pub fn tcp_rows() -> Vec<TcpRow> {
    #[cfg(windows)]
    return windows_rows();
    #[cfg(not(windows))]
    return Vec::new();
}

#[cfg(windows)]
fn windows_rows() -> Vec<TcpRow> {
    use std::ffi::c_void;
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(table: *mut c_void, size: *mut u32, order: i32, family: u32, class: u32, reserved: u32) -> u32;
    }
    let mut out = Vec::new();
    for (family, v6) in [(2u32, false), (23, true)] {
        let mut size = 0u32;
        // SAFETY: a null table asks for the size only. Class 5: TCP_TABLE_OWNER_PID_ALL.
        unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, family, 5, 0) };
        let mut buf = vec![0u8; size as usize + 4096];
        let mut size = buf.len() as u32;
        // SAFETY: `buf` holds `size` bytes.
        if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, family, 5, 0) } != 0 {
            continue;
        }
        out.extend(parse_rows(&buf[..size as usize], v6));
    }
    out
}

/// `MIB_TCPTABLE_OWNER_PID` (or the IPv6 one): a count, then rows; ports in network order.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_rows(buf: &[u8], v6: bool) -> Vec<TcpRow> {
    // (row size, state, local port, remote port, pid) offsets.
    let (row, state_at, local_at, remote_at, pid_at) = if v6 { (56, 48, 20, 44, 52) } else { (24, 0, 8, 16, 20) };
    let word = |at: usize| buf.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let port = |at: usize| {
        let raw = word(at);
        u16::from_be_bytes([raw as u8, (raw >> 8) as u8])
    };
    (0..word(0) as usize)
        .map(|i| 4 + i * row)
        .take_while(|start| start + row <= buf.len())
        .map(|s| TcpRow { pid: i64::from(word(s + pid_at)), state: word(s + state_at), local: port(s + local_at), remote: port(s + remote_at) })
        .collect()
}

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

    #[test]
    fn tcp_rows_keep_state_owner_and_both_ports() {
        let put = |buf: &mut Vec<u8>, at: usize, value: u32| buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
        // A port's two bytes in network order, low in the word.
        let net = |port: u16| u32::from(port.to_be_bytes()[0]) | (u32::from(port.to_be_bytes()[1]) << 8);
        let mut v4 = vec![0u8; 4 + 2 * 24];
        put(&mut v4, 0, 2);
        for (i, (state, local, remote, pid)) in [(LISTEN, 8080u16, 0u16, 42u32), (TIME_WAIT, 50123, 8080, 0)].into_iter().enumerate() {
            let s = 4 + i * 24;
            put(&mut v4, s, state);
            put(&mut v4, s + 8, net(local));
            put(&mut v4, s + 16, net(remote));
            put(&mut v4, s + 20, pid);
        }
        assert_eq!(parse_rows(&v4, false), vec![
            TcpRow { pid: 42, state: LISTEN, local: 8080, remote: 0 },
            TcpRow { pid: 0, state: TIME_WAIT, local: 50123, remote: 8080 },
        ]);
        let mut v6 = vec![0u8; 4 + 56];
        put(&mut v6, 0, 1);
        put(&mut v6, 4 + 20, net(443));
        put(&mut v6, 4 + 44, net(61000));
        put(&mut v6, 4 + 48, 5);
        put(&mut v6, 4 + 52, 7);
        assert_eq!(parse_rows(&v6, true), vec![TcpRow { pid: 7, state: 5, local: 443, remote: 61000 }]);
        // A count past the buffer stops at the last whole row.
        put(&mut v6, 0, 9);
        assert_eq!(parse_rows(&v6, true).len(), 1);
    }
}
