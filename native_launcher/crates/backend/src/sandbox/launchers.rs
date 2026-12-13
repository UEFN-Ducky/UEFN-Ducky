//! Every way into a sandbox (terminal, app, git, relay, MCP) joined to the same walls.
//!
//! The walls themselves live in [`super::walls`]; each launcher's own hook is plugged there by
//! [`super::walls::connect`]. This file is the one startup call that plugs them all, the one
//! route every launcher takes for this machine's walls level, the one refusal answer they all
//! give, and the `open_ports` every program row carries (look, launch, status, http).

use serde_json::{json, Value};

use super::walls::level::Level;
use super::{http, walls};

/// The entry points that start or reach something inside a sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launcher {
    Terminal,
    App,
    Git,
    Relay,
    Mcp,
}

impl Launcher {
    pub const ALL: [Launcher; 5] = [Launcher::Terminal, Launcher::App, Launcher::Git, Launcher::Relay, Launcher::Mcp];

    pub fn as_str(self) -> &'static str {
        match self {
            Launcher::Terminal => "terminal",
            Launcher::App => "app",
            Launcher::Git => "git",
            Launcher::Relay => "relay",
            Launcher::Mcp => "mcp",
        }
    }
}

/// Where a launcher's program runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Inside the OS walls, through the `sandbox-exec` wrapper with a tracked pid.
    Native,
    /// Inside the chat's box in Ducky's Linux VM.
    Vm,
    /// `DUCKY_SANDBOX_WALLS=off` in a debug build only.
    Unwalled,
}

/// Plug the walls into every launcher. The host calls this once at startup, before any sandbox
/// call; a second call changes nothing (each hook is a `OnceLock`).
pub fn connect() {
    walls::connect();
}

/// The route every launcher takes at `level`; `vm_engine` = Ducky's Linux VM engine is there.
/// Never a fallback without walls: missing walls, or a VM level with no engine, is refused
/// with the fix, the same for every launcher.
pub fn route(level: &Level, vm_engine: bool) -> Result<Route, String> {
    match level {
        Level::Native(_) => Ok(Route::Native),
        Level::Vm if vm_engine => Ok(Route::Vm),
        Level::Vm => Err(walls::NO_VM_BOX.to_string()),
        Level::Missing(why) => Err(why.clone()),
        Level::Off => Ok(Route::Unwalled),
    }
}

/// This machine's route, for entry points that check before they start (look, http, session).
pub fn this_route() -> Result<Route, String> {
    route(walls::level::level(), super::vm::production().is_some())
}

/// The answer every launcher gives when the walls refuse it: the fix, never a run without walls.
pub fn refused(launcher: Launcher, fix: &str) -> Value {
    json!({"ok": false, "error": fix, "refused_by": "walls", "launcher": launcher.as_str()})
}

/// `this_route()` as an entry point uses it: `Err` is the answer to send back.
pub fn check(launcher: Launcher) -> Result<Route, Value> {
    this_route().map_err(|fix| refused(launcher, &fix))
}

/// The ports a program row listens on: `listening` when the row has detail, else the values of
/// its `ports` map. Sorted, each once (a port reused by a restarted program counts once).
pub fn ports_of(row: &Value) -> Vec<u16> {
    let mut ports: Vec<u16> = match row.get("listening").and_then(Value::as_array) {
        Some(listening) => listening.iter().filter_map(Value::as_u64).collect(),
        None => row.get("ports").and_then(Value::as_object).map(|map| map.values().filter_map(Value::as_u64).collect()).unwrap_or_default(),
    }
    .into_iter()
    .filter_map(|port| u16::try_from(port).ok())
    .filter(|port| *port != 0)
    .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// A program row with `open_ports`: the port to open from outside the walls for each port it
/// listens on (through the relay when the loopback is closed). Look, launch, status and the
/// http entry point all call this, so they name the same ports.
pub async fn with_open_ports(conv_id: &str, row: Value) -> Value {
    let open = http::open_ports(conv_id, &ports_of(&row)).await;
    http::with_open_ports(row, &open)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_launcher_is_refused_with_the_same_fix_when_walls_are_missing() {
        let missing = Level::Missing("Turn on Windows Sandbox features.".into());
        for launcher in Launcher::ALL {
            let fix = route(&missing, true).unwrap_err();
            let answer = refused(launcher, &fix);
            assert_eq!(answer["ok"], json!(false));
            assert_eq!(answer["error"], json!("Turn on Windows Sandbox features."));
            assert_eq!(answer["launcher"], json!(launcher.as_str()));
            assert_eq!(answer["refused_by"], json!("walls"));
        }
    }

    #[test]
    fn a_vm_level_without_an_engine_is_refused_never_run_on_the_pc() {
        assert_eq!(route(&Level::Vm, false), Err(walls::NO_VM_BOX.to_string()));
        assert_eq!(route(&Level::Vm, true), Ok(Route::Vm));
    }

    #[test]
    fn native_walls_route_every_launcher_through_the_wrapper() {
        assert_eq!(route(&Level::Native("processcontainer"), false), Ok(Route::Native));
        assert_eq!(route(&Level::Off, false), Ok(Route::Unwalled));
    }

    #[test]
    fn launcher_names_are_distinct() {
        let names: std::collections::BTreeSet<_> = Launcher::ALL.iter().map(|l| l.as_str()).collect();
        assert_eq!(names.len(), Launcher::ALL.len());
    }

    #[test]
    fn a_reused_port_is_named_once() {
        let row = json!({"ports": {"PORT": 5173, "HMR": 5173, "API": 8080}});
        assert_eq!(ports_of(&row), vec![5173, 8080]);
        let detailed = json!({"ports": {"PORT": 5173}, "listening": [9000, 5173, 9000]});
        assert_eq!(ports_of(&detailed), vec![5173, 9000]);
        assert!(ports_of(&json!({"ports": {"PORT": 0, "BAD": 70000}})).is_empty());
    }

    #[tokio::test]
    async fn a_row_with_no_ports_gets_an_empty_open_ports() {
        let row = with_open_ports("chat-1", json!({"name": "build", "ports": {}})).await;
        assert_eq!(row["open_ports"], json!([]));
        assert_eq!(row["name"], json!("build"));
    }
}
