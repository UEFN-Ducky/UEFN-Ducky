//! The gate of a project with a network rule: one small container in the VM on two networks,
//! the project's own (`ducky-out-<key>`) and the open one. The project's containers are on the
//! first alone, which has no route out, so the gate is the only way and a dead gate is no way.
//!
//! The project's network is a bridge without a default route, not an `--internal` one: on an
//! internal network Podman's name server answers "no such name" for everything outside, whatever
//! `--dns` says, and no wildcard could work. Here it still knows the project's own containers and
//! asks the gate for the rest. The gate (`gate.pl`) answers a name that may be reached with its
//! own address, reads the name again in the connection and connects to the real address itself.
//!
//! Known limits, for the text beside the rule: only web traffic has a name to check (ports 80
//! and 443, over TCP), and inside HTTPS it is the connection's name, not the request's: two
//! sites behind one shared front can't be told apart.

#![allow(clippy::disallowed_methods)] // sync code only: async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Mode, Rules};
use crate::sandbox::vm::caps::{limit_flags, CapsLevel};
use crate::sandbox::vm::image::{ensure_box_image, BoxImage};
use crate::sandbox::vm::networks::{free_range, network_named, ranges_of, vm_networks, Range};
use crate::sandbox::vm::{Commands, JobResult, JobSpec, OperationKey, OwnerKey};

const SCRIPT: &str = include_str!("gate.pl");
/// Every project's own closed network starts with this (`extras::check` lets only it through).
pub const PREFIX: &str = "ducky-out-";
/// The gate's and the helper's label: the rule they were made for.
const RULE_LABEL: &str = "ducky.rule";
const STEP: Duration = Duration::from_secs(60);
const LOOKS: u32 = 60;
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 250 });

/// One gate is made at a time: two starts of one project would remove each other's.
static ONE: Mutex<()> = Mutex::new(());

fn hash12(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The network of `chat`'s containers when they go through a gate.
pub fn network(chat: &str) -> String {
    format!("{PREFIX}{}", hash12(chat))
}

/// The network of `chat`'s containers when they have none: they still find each other.
pub fn closed_network(chat: &str) -> String {
    format!("{}-none", network(chat))
}

const GATE: &str = "net-gate-";
const HELPER: &str = "net-build-";

pub fn gate_name(chat: &str) -> String {
    format!("{GATE}{}", hash12(chat))
}

fn helper_name(chat: &str) -> String {
    format!("{HELPER}{}", hash12(chat))
}

/// Is this `podman ps --format json` row a gate or a build's helper? They do no work of their own
/// and no list shows them. By name and label: an image can bring the label along.
pub fn is_gate(row: &Value) -> bool {
    let named = |name: &str| [GATE, HELPER].iter().filter_map(|p| name.strip_prefix(p)).any(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    row["Labels"]["ducky.box"] == "gate" && row["Names"].as_array().into_iter().flatten().filter_map(Value::as_str).any(named)
}

/// Where a project's containers go under its rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Way {
    pub network: String,
    /// The gate's address, which is also the network's name server; None without a gate.
    pub gate: Option<String>,
}

fn podman(engine: &dyn Commands, args: &[&str]) -> Result<JobResult, String> {
    // A key of its own per call: the engine answers a known key from memory.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("net-gate:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: STEP };
    engine.run(&op, &OwnerKey::new("ducky", "net-gate"), &job).map_err(|e| e.to_string())
}

/// [`podman`] that must end well; what it printed.
fn must(engine: &dyn Commands, args: &[&str]) -> Result<String, String> {
    let out = podman(engine, args)?;
    if out.exit_code == 0 {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!("podman {}: {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "), said.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("it failed")))
}

/// The script as one line without its comments, so it fits a Windows command line.
fn script() -> String {
    SCRIPT.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect::<Vec<_>>().join(" ")
}

/// The gate's address in its network: the bridge has the first, the containers the upper half.
fn gate_address(subnet: &Range) -> String {
    subnet.address(2).to_string()
}

fn network_args(name: &str, rule: &str, subnet: &Range, gated: bool) -> Vec<String> {
    let mut args: Vec<String> = ["network", "create", "--label"].map(String::from).into();
    args.push(format!("{RULE_LABEL}={rule}"));
    args.extend(["--subnet".to_string(), subnet.to_string(), "--gateway".into(), subnet.address(1).to_string()]);
    args.extend(["--ip-range".to_string(), format!("{}/25", subnet.address(128))]);
    if gated {
        args.extend(["--opt".to_string(), "no_default_route=true".into(), "--dns".into(), gate_address(subnet)]);
    } else {
        args.push("--internal".into());
    }
    args.push(name.into());
    args
}

/// The subnet of a network that is as [`network_args`] makes it; None for any other.
fn good_shape(net: &Value, gated: bool) -> Option<Range> {
    let subnets = net["subnets"].as_array()?;
    let [only] = subnets.as_slice() else { return None };
    let subnet = Range::parse(only["subnet"].as_str()?)?;
    let bridge = net["driver"] == "bridge" && net["ipv6_enabled"] != true;
    let closed = if gated {
        let no_route = matches!(net["options"]["no_default_route"].as_str(), Some("true" | "1"));
        let asks_gate = net["network_dns_servers"].as_array().is_some_and(|d| d.len() == 1 && d[0] == gate_address(&subnet).as_str());
        no_route && asks_gate && net["routes"].as_array().is_none_or(Vec::is_empty)
    } else {
        net["internal"] == true
    };
    (bridge && closed).then_some(subnet)
}

/// Where a new network may take its range from.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The range the person chose; None = any free one.
    pub within: Option<Range>,
    /// What this PC already routes elsewhere; asked only when a network is made (it takes a second).
    pub pc: fn() -> Vec<Range>,
}

/// Is nothing of the project on `net`? Its own gate and helper don't count.
fn unused(engine: &dyn Commands, chat: &str, net: &str) -> Result<bool, String> {
    let own = [gate_name(chat), helper_name(chat)];
    let on = must(engine, &["ps", "-a", "--filter", &format!("network={net}"), "--format", "{{.Names}}"])?;
    Ok(on.lines().map(str::trim).all(|n| n.is_empty() || own.iter().any(|o| o == n)))
}

fn remove_own(engine: &dyn Commands, chat: &str) -> Result<(), String> {
    must(engine, &["rm", "-f", "--ignore", &gate_name(chat), &helper_name(chat)]).map(drop)
}

/// `chat`'s network `name` in the shape its rule needs, made (again) when it is missing or
/// differs, or lies outside the person's range and nothing is on it. It is read back: a
/// network that could have a route out is an error, never used.
fn closed_net(engine: &dyn Commands, chat: &str, name: &str, gated: bool, place: &Place) -> Result<Range, String> {
    let nets = vm_networks(engine)?;
    if let Some(net) = network_named(&nets, name) {
        if let Some(subnet) = good_shape(net, gated) {
            if place.within.is_none_or(|range| range.holds(&subnet)) || !unused(engine, chat, name)? {
                return Ok(subnet);
            }
        }
        remove_own(engine, chat)?;
        must(engine, &["network", "rm", name]).map_err(|why| format!("this project's network has to be made again and is still in use ({why})"))?;
    }
    let mut taken = (place.pc)();
    taken.extend(nets.iter().filter(|n| n["name"] != name).flat_map(ranges_of));
    let subnet = free_range(place.within, &taken, 24).ok_or("no free address range is left for this project's network")?;
    let rule = if gated { "gate" } else { "none" };
    let args = network_args(name, rule, &subnet, gated);
    must(engine, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let made = vm_networks(engine)?;
    match network_named(&made, name).and_then(|net| good_shape(net, gated)) {
        Some(subnet) => Ok(subnet),
        None => {
            let _ = podman(engine, &["network", "rm", name]);
            Err("the project's closed network was not made as asked, so it is not used".into())
        }
    }
}

fn gate_args(name: &str, rule: &str, rules: &Rules, address: &str, level: CapsLevel, image: &str) -> Vec<String> {
    let list = |names: &BTreeSet<String>| names.iter().cloned().collect::<Vec<_>>().join(",");
    let mode = if rules.mode == Mode::Open { "open" } else { "listed" };
    let mut args: Vec<String> = ["run", "-d", "--name", name, "--network", "bridge"].map(String::from).into();
    args.extend(hardened(rule));
    // Its own network's names only: ports under 1024 without any right.
    args.extend(["--sysctl".to_string(), "net.ipv4.ip_unprivileged_port_start=0".into(), "--log-opt".into(), "max-size=2mb".into()]);
    args.extend(limit_flags(level, 256, 1.0, 600));
    for (key, value) in [("DUCKY_MODE", mode.to_string()), ("DUCKY_ALLOW", list(&rules.allow)), ("DUCKY_BLOCK", list(&rules.block)), ("DUCKY_SELF", address.to_string())] {
        args.extend(["-e".to_string(), format!("{key}={value}")]);
    }
    args.extend([image.to_string(), "perl".into(), "-e".into(), script()]);
    args
}

/// No rights at all, and `ducky.box` so it never keeps an idle VM up or reads as a chat's own.
fn hardened(rule: &str) -> Vec<String> {
    let mut args: Vec<String> = ["--label", "ducky.box=gate", "--label"].map(String::from).into();
    args.push(format!("{RULE_LABEL}={rule}"));
    args.extend(["--pull=never", "--restart=no", "--read-only", "--user", "65534:65534", "--cap-drop", "all", "--security-opt", "no-new-privileges"].map(String::from));
    args
}

/// `<running> <rule>` of a container, or None when there is none.
fn state(engine: &dyn Commands, name: &str) -> Result<Option<String>, String> {
    let format = format!("{{{{.State.Running}}}} {{{{index .Config.Labels \"{RULE_LABEL}\"}}}}");
    let out = podman(engine, &["container", "inspect", "--format", &format, name])?;
    Ok((out.exit_code == 0).then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

fn image(engine: &dyn Commands) -> Result<String, String> {
    match ensure_box_image(engine)? {
        BoxImage::Ready(tag) => Ok(tag),
        BoxImage::SettingUp => Err("Ducky's own image is still being set up; try again shortly".into()),
    }
}

/// The network `chat`'s containers start on under `rules`, with its gate running and holding
/// exactly these rules. Any step that fails is an error: the caller then starts nothing.
pub fn ready(engine: &dyn Commands, chat: &str, rules: &Rules, level: CapsLevel, place: &Place) -> Result<Way, String> {
    let closed = |why: String| -> String { format!("Nothing was started: this project's network rule ({}) could not be put in place: {why}.", rules.words()) };
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if rules.mode == Mode::Closed {
        let network = closed_network(chat);
        // A gate from the rule before would go on passing names for what is still behind it.
        remove_own(engine, chat).map_err(closed)?;
        closed_net(engine, chat, &network, false, place).map_err(closed)?;
        return Ok(Way { network, gate: None });
    }
    gated(engine, chat, rules, level, place).map_err(closed)
}

fn gated(engine: &dyn Commands, chat: &str, rules: &Rules, level: CapsLevel, place: &Place) -> Result<Way, String> {
    let (network, name) = (network(chat), gate_name(chat));
    let subnet = closed_net(engine, chat, &network, true, place)?;
    let address = gate_address(&subnet);
    let way = Way { network: network.clone(), gate: Some(address.clone()) };
    let rule = hash12(&format!("{}\n{address}\n{}", serde_json::to_string(rules).map_err(|e| e.to_string())?, script()));
    let running = format!("true {rule}");
    if state(engine, &name)?.as_deref() == Some(running.as_str()) {
        return Ok(way);
    }
    let image = image(engine)?;
    must(engine, &["rm", "-f", "--ignore", &name])?;
    let args = gate_args(&name, &rule, rules, &address, level, &image);
    let made = must(engine, &args.iter().map(String::as_str).collect::<Vec<_>>())
        // It reads its name servers before it joins the closed network, whose own server asks it.
        .and_then(|_| listening(engine, &name))
        .and_then(|()| must(engine, &["network", "connect", "--ip", &address, &network, &name]))
        .and_then(|_| match state(engine, &name)?.as_deref() {
            Some(now) if now == running => Ok(()),
            _ => Err("its gate ended at once".into()),
        });
    if let Err(why) = made {
        let _ = podman(engine, &["rm", "-f", "--ignore", &name]);
        return Err(why);
    }
    Ok(way)
}

/// Wait until the gate says it listens.
fn listening(engine: &dyn Commands, name: &str) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..LOOKS {
        let out = podman(engine, &["logs", name])?;
        if String::from_utf8_lossy(&out.stdout).lines().any(|l| l.starts_with("ready ")) {
            return Ok(());
        }
        last = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !last.is_empty() {
            break;
        }
        std::thread::sleep(LOOK);
    }
    Err(format!("its gate did not start ({})", if last.is_empty() { "no answer" } else { &last }))
}

/// The path of the network namespace a build of this project runs in: a container that only
/// sleeps, on the project's network alone. Never the gate's own, which is on the open network too.
pub fn build_helper(engine: &dyn Commands, chat: &str, way: &Way) -> Result<String, String> {
    let name = helper_name(chat);
    let look = |engine: &dyn Commands| -> Result<Option<String>, String> {
        let format = "{{.State.Running}} {{.NetworkSettings.SandboxKey}} {{range $name, $net := .NetworkSettings.Networks}}{{$name}} {{end}}";
        let out = podman(engine, &["container", "inspect", "--format", format, &name])?;
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        Ok(match said.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["true", path, network] if out.exit_code == 0 && path.starts_with('/') && *network == way.network => Some(path.to_string()),
            _ => None,
        })
    };
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(path) = look(engine)? {
        return Ok(path);
    }
    let image = image(engine)?;
    must(engine, &["rm", "-f", "--ignore", &name])?;
    let mut args: Vec<String> = ["run", "-d", "--name", &name, "--network", &way.network].map(String::from).into();
    args.extend(hardened("build"));
    args.extend([image, "sleep".into(), "infinity".into()]);
    must(engine, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    look(engine)?.ok_or_else(|| "the build's closed network did not come up".into())
}

/// `ps` as `{{.Names}}|{{.Networks}}`: which of the chat's containers are not where the rule
/// wants them, so they have to be made again. Another internal network is no way out.
pub fn outside(chat: &str, rules: &Rules, ps: &str, nets: &[Value], mine: &BTreeSet<String>) -> Vec<String> {
    let (gated, closed) = (network(chat), closed_network(chat));
    let fits = |net: &str| match rules.mode {
        _ if rules.is_open() => !net.starts_with(PREFIX),
        Mode::Closed => net == closed || network_named(nets, net).is_some_and(|n| n["internal"] == true),
        _ => net == gated || network_named(nets, net).is_some_and(|n| n["internal"] == true && !net.starts_with(PREFIX)),
    };
    ps.lines()
        .filter_map(|line| line.trim().split_once('|'))
        .filter(|(name, _)| mine.contains(*name))
        // No network named: Podman's own (pasta), which is open.
        .filter(|(_, on)| if on.is_empty() { !rules.is_open() } else { !on.split(',').all(|n| fits(n.trim())) })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// May `container` start as it was made? A container keeps the networks it was made with, so
/// one from before the rule would start open.
pub fn fits(engine: &dyn Commands, chat: &str, rules: &Rules, container: &str) -> Result<(), String> {
    let format = "{{range $name, $net := .NetworkSettings.Networks}}{{$name}},{{end}}";
    let on = must(engine, &["container", "inspect", "--format", format, container])?;
    let line = format!("{container}|{}", on.trim().trim_end_matches(','));
    if outside(chat, rules, &line, &vm_networks(engine)?, &BTreeSet::from([container.to_string()])).is_empty() {
        return Ok(());
    }
    Err(format!("{container} was made before this project's network rule ({}), so it was not started. Make it again to use the rule.", rules.words()))
}

/// Take a project's gate away once its rule is gone and nothing is on its networks any more.
pub fn tidy(engine: &dyn Commands, chat: &str) -> Result<(), String> {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !unused(engine, chat, &network(chat))? || !unused(engine, chat, &closed_network(chat))? {
        return Ok(());
    }
    remove_own(engine, chat)?;
    for net in [network(chat), closed_network(chat)] {
        let _ = podman(engine, &["network", "rm", &net]);
    }
    Ok(())
}

// ── what the gate saw ────────────────────────────────────────────────────────

/// One name a project's containers tried, as its gate wrote it down.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Try {
    /// `-` when the connection had no name.
    pub name: String,
    /// 53: only the name was asked for (a blocked name gets no address, so no connection follows).
    pub port: u16,
    pub passed: bool,
    pub why: String,
    pub count: u64,
    /// When last, as the engine wrote it (RFC 3339).
    pub last: String,
}

/// `podman logs --timestamps` of a gate, one row per name, port and answer, newest last.
pub fn tries(log: &str) -> Vec<Try> {
    let mut rows: BTreeMap<(String, u16, bool, String), (u64, String)> = BTreeMap::new();
    for line in log.lines() {
        let mut parts = line.trim().splitn(5, ' ');
        let (Some(at), Some(word), Some(port), Some(name), Some(why)) = (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
        let (Ok(port), true) = (port.parse(), matches!(word, "ok" | "no")) else { continue };
        let row = rows.entry((name.into(), port, word == "ok", why.into())).or_default();
        row.0 += 1;
        row.1 = at.into();
    }
    let mut rows: Vec<Try> = rows.into_iter().map(|((name, port, passed, why), (count, last))| Try { name, port, passed, why, count, last }).collect();
    rows.sort_by(|a, b| a.last.cmp(&b.last));
    rows
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::sandbox::vm::image::TEST_SERIAL;
    use crate::sandbox::vm::VmResult;

    pub fn rules(mode: Mode, allow: &[&str], block: &[&str]) -> Rules {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        Rules { mode, allow: set(allow), block: set(block) }
    }

    // ── the real script, over real sockets on 127.0.0.1 ──

    /// The gate's script in a Perl of this PC, a name server and one origin behind it.
    struct Gate {
        child: Child,
        lines: BufReader<std::process::ChildStdout>,
        /// udp 53, tcp 53, 80, 443.
        ports: Vec<u16>,
        /// Every name the outside name server was asked for.
        asked: Arc<Mutex<Vec<String>>>,
        /// Every request the origin got.
        got: Arc<Mutex<Vec<String>>>,
        file: std::path::PathBuf,
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.file);
        }
    }

    /// Linux and macOS have one; on Windows it is Git's alone: a Perl made for Windows (Strawberry)
    /// plays `fork` with threads, and a passed connection hangs in it.
    fn perl() -> Option<String> {
        let exe = if cfg!(windows) { std::env::var("ProgramFiles").map(|p| format!("{p}\\Git\\usr\\bin\\perl.exe")).unwrap_or_default() } else { "perl".into() };
        let works = |exe: &str| Command::new(exe).args(["-MIO::Socket::INET", "-e", "1"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        let found = Some(exe).filter(|exe| !exe.is_empty() && works(exe));
        assert!(found.is_some() || cfg!(windows), "these tests run the gate's script: install perl");
        found
    }

    fn question(name: &str, kind: u16) -> Vec<u8> {
        let mut q = vec![0, 77, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for part in name.split('.') {
            q.push(part.len() as u8);
            q.extend(part.bytes());
        }
        q.push(0);
        q.extend(kind.to_be_bytes());
        q.extend([0, 1]);
        q
    }

    /// `private.*` leads home, `none.*` nowhere, every other name to the internet.
    fn name_server(asked: Arc<Mutex<Vec<String>>>) -> u16 {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = socket.recv_from(&mut buf) {
                let (mut at, mut parts) = (12, Vec::new());
                while buf[at] != 0 {
                    parts.push(String::from_utf8_lossy(&buf[at + 1..at + 1 + buf[at] as usize]).into_owned());
                    at += buf[at] as usize + 1;
                }
                let name = parts.join(".");
                asked.lock().unwrap().push(name.clone());
                let found = !name.starts_with("none");
                let mut reply = vec![buf[0], buf[1], 0x81, 0x80, 0, 1, 0, u8::from(found), 0, 0, 0, 0];
                reply.extend(&buf[12..n]);
                if found {
                    reply.extend([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    reply.extend(if name.starts_with("private") { [192, 168, 1, 1] } else { [93, 184, 215, 14] });
                }
                let _ = socket.send_to(&reply, from);
            }
        });
        port
    }

    /// Takes one connection at a time, reads until it is quiet, then answers and closes.
    fn origin(got: Arc<Mutex<Vec<String>>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
                let (mut all, mut buf) = (Vec::new(), [0u8; 65536]);
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    all.extend(&buf[..n]);
                }
                got.lock().unwrap().push(String::from_utf8_lossy(&all).into_owned());
                let _ = stream.write_all(b"ORIGIN");
            }
        });
        port
    }

    fn gate(rules: &Rules) -> Option<Gate> {
        let perl = perl()?;
        let (asked, got) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (dns, web) = (name_server(asked.clone()), origin(got.clone()));
        static N: AtomicU64 = AtomicU64::new(0);
        let file = std::env::temp_dir().join(format!("ducky-gate-{}-{}.pl", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&file, script()).unwrap();
        // The same variables the container gets.
        let args = gate_args("n", "r", rules, "10.213.0.2", CapsLevel::Watched, "img");
        let env = args.windows(2).filter(|a| a[0] == "-e").filter_map(|a| a[1].split_once('=')).filter(|(k, _)| k.starts_with("DUCKY_"));
        let mut child = Command::new(perl)
            .arg(&file)
            .envs(env)
            .env("DUCKY_GATE_TEST", format!("upstream=127.0.0.1:{dns} dial80=127.0.0.1:{web} dial443=127.0.0.1:{web}"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap());
        let mut first = String::new();
        lines.read_line(&mut first).unwrap();
        let ports: Vec<u16> = first.split_whitespace().skip(1).map(|p| p.parse().unwrap()).collect();
        assert!(first.starts_with("ready ") && ports.len() == 4, "{first}");
        Some(Gate { child, lines, ports, asked, got, file })
    }

    impl Gate {
        /// The address the gate answers for `name`: Err = no such name.
        fn dns(&self, name: &str) -> Result<[u8; 4], ()> {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            socket.send_to(&question(name, 1), ("127.0.0.1", self.ports[0])).unwrap();
            let mut buf = [0u8; 1500];
            let n = socket.recv(&mut buf).expect("the gate answers at once, also for a blocked name");
            if buf[3] & 15 != 0 || buf[7] == 0 {
                return Err(());
            }
            Ok(buf[n - 4..n].try_into().unwrap())
        }

        fn send(&self, port: u16, data: &[u8]) -> String {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            stream.write_all(data).unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer);
            String::from_utf8_lossy(&answer).into_owned()
        }

        fn https(&self, name: &str) -> String {
            self.send(self.ports[3], &hello(name))
        }

        fn http(&self, request: &str) -> String {
            self.send(self.ports[2], request.as_bytes())
        }

        /// The next line that holds `text`.
        fn wrote(&mut self, text: &str) {
            loop {
                let mut line = String::new();
                assert!(self.lines.read_line(&mut line).unwrap() > 0, "no line with {text}");
                if line.contains(text) {
                    return;
                }
            }
        }
    }

    /// A TLS hello that asks for `name` ("" = without a name).
    fn hello(name: &str) -> Vec<u8> {
        let sized = |data: Vec<u8>| [(data.len() as u16).to_be_bytes().to_vec(), data].concat();
        let ext = if name.is_empty() { vec![0, 23, 0, 0] } else { [vec![0, 0], sized(sized([vec![0], sized(name.as_bytes().to_vec())].concat()))].concat() };
        let body = [vec![3, 3], vec![7; 32], vec![0, 0, 2, 0x13, 1, 1, 0], sized(ext)].concat();
        let message = [vec![1, 0], (body.len() as u16).to_be_bytes().to_vec(), body].concat();
        [vec![22, 3, 1], sized(message)].concat()
    }

    fn shop() -> Rules {
        rules(Mode::Listed, &["github.com", "*.example.com", "none.org"], &["telemetry.example.com"])
    }

    #[test]
    fn a_listed_name_passes() {
        let Some(mut g) = gate(&shop()) else { return };
        assert_eq!(g.dns("github.com"), Ok([10, 213, 0, 2]), "its own address, never the real one");
        assert_eq!(g.https("github.com"), "ORIGIN");
        g.wrote("ok 443 github.com passed");
        assert_eq!(g.https("a.b.example.com"), "ORIGIN");
        assert_eq!(g.http("GET / HTTP/1.1\r\nHost: GitHub.com:80\r\n\r\n"), "ORIGIN");
        assert_eq!(g.https("evil.com"), "");
        g.wrote("no 443 evil.com not on the list");
        assert!(g.http("GET / HTTP/1.1\r\nHost: evil.com\r\n\r\n").starts_with("HTTP/1.1 403"));
        assert_eq!(g.got.lock().unwrap().len(), 3, "nothing else reached the origin");
    }

    #[test]
    fn the_gate_and_the_rule_agree() {
        let hosts = ["github.com", "example.com", "x.example.com", "telemetry.example.com", "a.telemetry.example.com", "evilexample.com", "github.com.evil.com", "none.org", "org"];
        for rules in [shop(), rules(Mode::Open, &[], &["*.example.com"])] {
            let Some(g) = gate(&rules) else { return };
            for host in hosts.iter().filter(|h| h.contains('.')) {
                assert_eq!(g.dns(host).is_ok(), rules.may(host).is_ok(), "{host} under {}", rules.words());
            }
            assert!(g.dns("web").is_err(), "a short name is never looked for outside");
        }
    }

    #[test]
    fn a_name_that_resolves_to_a_private_address_is_refused() {
        let Some(mut g) = gate(&shop()) else { return };
        assert_eq!(g.https("private.example.com"), "");
        g.wrote("no 443 private.example.com leads to a private address");
        assert!(g.http("GET / HTTP/1.1\r\nHost: private.example.com\r\n\r\n").contains("leads to a private address"));
        assert!(g.got.lock().unwrap().is_empty());
    }

    #[test]
    fn no_name_no_pass() {
        // Also with everything open but one name: what can't be read can't be checked.
        let Some(g) = gate(&rules(Mode::Open, &[], &["telemetry.example.com"])) else { return };
        assert_eq!(g.https("example.com"), "ORIGIN");
        for data in [hello(""), hello("1.1.1.1"), b"SSH-2.0-OpenSSH_9.9\r\n".to_vec()] {
            assert_eq!(g.send(g.ports[3], &data), "");
        }
        for bad in [
            "GET / HTTP/1.0\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a.com\r\nHost: b.com\r\n\r\n",
            "GET http://b.com/ HTTP/1.1\r\nHost: a.com\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a.com\r\n Host: b.com\r\n\r\n",
            "GET / HTTP/1.1\nHost: a.com\n\n",
            "CONNECT a.com:443 HTTP/1.1\r\nHost: a.com\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: a.com\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert!(g.http(bad).starts_with("HTTP/1.1 400"), "{bad:?}");
        }
        assert_eq!(g.got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_blocked_name_is_not_resolved() {
        let Some(g) = gate(&shop()) else { return };
        assert!(g.dns("evil.com").is_err() && g.dns("telemetry.example.com").is_err());
        g.https("evil.com");
        g.https("telemetry.example.com");
        g.http("GET / HTTP/1.1\r\nHost: telemetry.example.com\r\n\r\n");
        g.https("github.com");
        assert_eq!(*g.asked.lock().unwrap(), ["github.com"], "the block list wins over *.example.com before anyone is asked");
    }

    #[test]
    fn the_second_request_on_a_connection_is_checked() {
        let Some(g) = gate(&shop()) else { return };
        let second = "GET /secret HTTP/1.1\r\nHost: evil.com\r\n\r\n";
        for first in [
            "GET /a HTTP/1.1\r\nHost: github.com\r\nConnection: keep-alive\r\n\r\n",
            "POST /b HTTP/1.1\r\nHost: github.com\r\nContent-Length: 5\r\n\r\nhello",
            "POST /c HTTP/1.1\r\nHost: github.com\r\nTransfer-Encoding: chunked\r\n\r\n5;x=1\r\nhello\r\n0\r\nX: y\r\n\r\n",
        ] {
            assert_eq!(g.http(&format!("{first}{second}")), "ORIGIN");
        }
        let got = g.got.lock().unwrap();
        assert_eq!(got.len(), 3);
        for request in got.iter() {
            assert!(!request.contains("evil.com") && request.contains("Connection: close\r\n"), "{request}");
        }
        assert!(got[1].ends_with("\r\n\r\nhello") && got[2].ends_with("5\r\nhello\r\n0\r\n\r\n"), "each body arrives whole");
    }

    #[test]
    fn udp_does_not_pass() {
        let Some(g) = gate(&shop()) else { return };
        // Only the name server listens on UDP: HTTP/3 (udp 443) finds nobody and falls back.
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(600))).unwrap();
        socket.send_to(&hello("github.com"), ("127.0.0.1", g.ports[0])).unwrap();
        assert!(socket.recv(&mut [0u8; 100]).is_err(), "what is no question gets no answer");
        assert_eq!(SCRIPT.matches("Proto => 'udp', LocalAddr").count(), 1);
        assert!(g.got.lock().unwrap().is_empty());
        // And the network itself has no route for UDP or ping to take.
        let net = Range::parse("10.213.0.0/24").unwrap();
        assert!(network_args("n", "gate", &net, true).contains(&"no_default_route=true".to_string()));
    }

    // ── the VM around it ──

    /// A Podman that remembers networks and containers and can fail one step.
    #[derive(Default)]
    pub struct Vm {
        pub nets: Mutex<Vec<Value>>,
        /// name to (running, rule label, networks)
        pub boxes: Mutex<BTreeMap<String, (bool, String, Vec<String>)>>,
        pub jobs: Mutex<Vec<Vec<String>>>,
        /// A job that starts with this fails.
        pub fails: Mutex<String>,
        /// A new network loses this option.
        pub drops_route_option: bool,
    }

    fn after(args: &[String], flag: &str) -> String {
        args.iter().position(|a| a == flag).map(|i| args[i + 1].clone()).unwrap_or_default()
    }

    impl Commands for Vm {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            let a = &job.args;
            self.jobs.lock().unwrap().push(a.clone());
            let (mut nets, mut boxes) = (self.nets.lock().unwrap(), self.boxes.lock().unwrap());
            let line = a.join(" ");
            let fails = self.fails.lock().unwrap().clone();
            let answer = |code: i32, out: String| Ok(JobResult { exit_code: code, stdout: out.into_bytes(), stderr: if code == 0 { vec![] } else { b"Error: refused".to_vec() } });
            if !fails.is_empty() && line.starts_with(&fails) {
                return answer(125, String::new());
            }
            let name = a.last().cloned().unwrap_or_default();
            match (a[0].as_str(), a[1].as_str()) {
                ("network", "ls") => return answer(0, Value::Array(nets.clone()).to_string()),
                ("network", "create") => {
                    let opt = after(a, "--opt");
                    let route = if self.drops_route_option { "" } else { opt.trim_start_matches("no_default_route=") };
                    let dns: Vec<String> = Some(after(a, "--dns")).filter(|d| !d.is_empty()).into_iter().collect();
                    nets.push(json!({"name": name, "driver": "bridge", "internal": a.iter().any(|x| x == "--internal"), "subnets": [{"subnet": after(a, "--subnet")}], "options": {"no_default_route": route}, "network_dns_servers": dns}));
                }
                ("network", "rm") => {
                    if boxes.values().any(|b| b.2.contains(&name)) {
                        return answer(2, String::new());
                    }
                    nets.retain(|n| n["name"] != name.as_str());
                }
                ("network", "connect") => {
                    let net = a[a.len() - 2].clone();
                    boxes.get_mut(&name).unwrap().2.push(net);
                }
                ("run", _) => {
                    let rule = a.windows(2).find_map(|w| w[1].strip_prefix("ducky.rule=")).unwrap_or_default().to_string();
                    boxes.insert(after(a, "--name"), (true, rule, vec![after(a, "--network")]));
                }
                ("rm", _) => boxes.retain(|n, _| !a.contains(n)),
                ("container", "inspect") => {
                    let Some((running, rule, on)) = boxes.get(&name) else { return answer(125, String::new()) };
                    let out = if a[3].contains("SandboxKey") { format!("{running} /run/user/1000/netns/netns-1 {} ", on.join(" ")) } else if a[3].contains("Networks") { format!("{},", on.join(",")) } else { format!("{running} {rule}\n") };
                    return answer(0, out);
                }
                ("logs", _) => return answer(0, "ready 53 53 80 443\n".into()),
                ("ps", _) => {
                    let net = after(a, "--filter").trim_start_matches("network=").to_string();
                    return answer(0, boxes.iter().filter(|(_, b)| b.2.contains(&net)).map(|(n, _)| format!("{n}\n")).collect());
                }
                _ => {}
            }
            answer(0, String::new())
        }
    }

    impl Vm {
        fn verbs(&self) -> Vec<String> {
            self.jobs.lock().unwrap().drain(..).map(|a| a[..2].join(" ")).collect()
        }
    }

    fn go(vm: &Vm, rules: &Rules) -> Result<Way, String> {
        let _s = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ready(vm, "chat-1", rules, CapsLevel::Watched, &Place { within: None, pc: Vec::new })
    }

    #[test]
    fn nothing_starts_before_the_rules_are_in() {
        let vm = Vm::default();
        let way = go(&vm, &shop()).unwrap();
        assert_eq!(way.network, network("chat-1"));
        assert!(way.network.starts_with(PREFIX));
        let jobs = vm.jobs.lock().unwrap().clone();
        let at = |start: &str| jobs.iter().position(|j| j.join(" ").starts_with(start)).unwrap_or_else(|| panic!("no {start}"));
        assert!(at("network create") < at("run -d") && at("run -d") < at("logs") && at("logs") < at("network connect"), "it listens before it joins");
        let run = &jobs[at("run -d")];
        for need in ["--cap-drop", "all", "--read-only", "no-new-privileges", "--pull=never", "DUCKY_ALLOW=*.example.com,github.com,none.org", "DUCKY_BLOCK=telemetry.example.com"] {
            assert!(run.iter().any(|a| a == need), "{need}");
        }
        assert!(!run.iter().any(|a| a == "--privileged" || a == "--cap-add" || a == "-v" || a == "-p" || a.contains('\n')));
        vm.jobs.lock().unwrap().clear();
        // The same rule again asks and changes nothing; another rule makes the gate again, not the network.
        go(&vm, &shop()).unwrap();
        assert_eq!(vm.verbs(), ["network ls", "container inspect"]);
        go(&vm, &rules(Mode::Listed, &["github.com"], &[])).unwrap();
        let verbs = vm.verbs();
        assert!(verbs.contains(&"rm -f".to_string()) && verbs.contains(&"run -d".to_string()) && !verbs.contains(&"network create".to_string()), "{verbs:?}");
        // Any step that fails starts nothing and leaves no half gate.
        for step in ["network create", "run -d", "network connect", "logs"] {
            let vm = Vm { fails: Mutex::new(step.into()), ..Vm::default() };
            let why = go(&vm, &shop()).unwrap_err();
            assert!(why.starts_with("Nothing was started"), "{step}: {why}");
            assert!(vm.boxes.lock().unwrap().is_empty(), "{step}");
        }
    }

    #[test]
    fn a_dead_gate_is_closed() {
        let vm = Vm::default();
        go(&vm, &shop()).unwrap();
        vm.boxes.lock().unwrap().get_mut(&gate_name("chat-1")).unwrap().0 = false;
        // The project's network has no way of its own; the next start brings the gate back or fails.
        assert!(good_shape(&vm.nets.lock().unwrap()[0], true).is_some());
        *vm.fails.lock().unwrap() = "run -d".into();
        assert!(go(&vm, &shop()).is_err());
        vm.fails.lock().unwrap().clear();
        assert!(go(&vm, &shop()).is_ok());
        assert!(vm.boxes.lock().unwrap()[&gate_name("chat-1")].0);
    }

    #[test]
    fn the_internal_network_has_no_route() {
        // A Podman that ignores the option: the network is read back and not used.
        let vm = Vm { drops_route_option: true, ..Vm::default() };
        assert!(go(&vm, &shop()).unwrap_err().contains("not made as asked"));
        assert!(vm.nets.lock().unwrap().is_empty() && vm.boxes.lock().unwrap().is_empty());
        // One somebody made under the same name is replaced.
        let vm = Vm::default();
        vm.nets.lock().unwrap().push(json!({"name": network("chat-1"), "driver": "bridge", "subnets": [{"subnet": "10.89.5.0/24"}], "options": {}}));
        go(&vm, &shop()).unwrap();
        let nets = vm.nets.lock().unwrap().clone();
        assert_eq!(nets.len(), 1);
        assert_eq!(good_shape(&nets[0], true).map(|r| r.to_string()).as_deref(), Some("10.213.0.0/24"));
        // Outside the person's range it moves as soon as nothing is on it.
        let moved = Place { within: Range::parse("172.20.0.0/16"), pc: Vec::new };
        {
            let _s = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            vm.boxes.lock().unwrap().insert("web".into(), (true, String::new(), vec![network("chat-1")]));
            assert_eq!(ready(&vm, "chat-1", &shop(), CapsLevel::Watched, &moved).unwrap().gate.as_deref(), Some("10.213.0.2"));
            vm.boxes.lock().unwrap().remove("web");
            assert_eq!(ready(&vm, "chat-1", &shop(), CapsLevel::Watched, &moved).unwrap().gate.as_deref(), Some("172.20.0.2"));
        }
        // No network at all is an internal one, without a gate.
        let vm = Vm::default();
        let way = go(&vm, &rules(Mode::Closed, &[], &[])).unwrap();
        assert_eq!((way.network.as_str(), way.gate), (closed_network("chat-1").as_str(), None));
        assert!(vm.boxes.lock().unwrap().is_empty() && vm.nets.lock().unwrap()[0]["internal"] == true);
    }

    #[test]
    fn no_network_takes_the_old_gate_away_at_once() {
        let vm = Vm::default();
        let way = go(&vm, &shop()).unwrap();
        vm.boxes.lock().unwrap().insert("web".into(), (true, String::new(), vec![way.network]));
        go(&vm, &rules(Mode::Closed, &[], &[])).unwrap();
        assert_eq!(vm.boxes.lock().unwrap().keys().collect::<Vec<_>>(), ["web"], "what still runs has lost its only way out");
        *vm.fails.lock().unwrap() = "rm -f".into();
        assert!(go(&vm, &rules(Mode::Closed, &[], &[])).is_err(), "not taken away is not closed");
    }

    #[test]
    fn a_build_runs_in_the_closed_network_alone() {
        let vm = Vm::default();
        let way = go(&vm, &shop()).unwrap();
        let _s = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(build_helper(&vm, "chat-1", &way).as_deref(), Ok("/run/user/1000/netns/netns-1"));
        assert_eq!(vm.boxes.lock().unwrap()[&helper_name("chat-1")].2, [network("chat-1")], "not the gate's, which is on the open network too");
        vm.jobs.lock().unwrap().clear();
        build_helper(&vm, "chat-1", &way).unwrap();
        assert_eq!(vm.verbs(), ["container inspect"]);
    }

    #[test]
    fn a_changed_rule_names_what_has_to_be_made_again() {
        let mine: BTreeSet<String> = ["web", "db", "new", "old"].map(String::from).into();
        let (out, none) = (network("c"), closed_network("c"));
        let nets = [json!({"name": "shop_default", "internal": false}), json!({"name": "shop_closed", "internal": true})];
        let ps = format!("web|shop_default\ndb|shop_closed\nnew|{out},shop_closed\nold|\nother|podman\n");
        assert_eq!(outside("c", &shop(), &ps, &nets, &mine), ["web", "old"]);
        assert_eq!(outside("c", &rules(Mode::Closed, &[], &[]), &ps, &nets, &mine), ["web", "new", "old"]);
        assert_eq!(outside("c", &rules(Mode::Closed, &[], &[]), &format!("web|{none}"), &nets, &mine), Vec::<String>::new());
        assert_eq!(outside("c", &Rules::default(), &ps, &nets, &mine), ["new"]);
    }

    #[test]
    fn a_container_from_before_the_rule_does_not_start() {
        let vm = Vm::default();
        let way = go(&vm, &shop()).unwrap();
        vm.boxes.lock().unwrap().insert("web".into(), (false, String::new(), vec!["podman".into()]));
        vm.boxes.lock().unwrap().insert("api".into(), (false, String::new(), vec![way.network]));
        assert!(fits(&vm, "chat-1", &shop(), "web").unwrap_err().contains("Make it again"));
        assert_eq!(fits(&vm, "chat-1", &shop(), "api"), Ok(()));
        // Its gate stays while something is on the project's network, and goes with the last one.
        tidy(&vm, "chat-1").unwrap();
        assert!(vm.boxes.lock().unwrap().contains_key(&gate_name("chat-1")));
        vm.boxes.lock().unwrap().remove("api");
        tidy(&vm, "chat-1").unwrap();
        assert!(!vm.boxes.lock().unwrap().contains_key(&gate_name("chat-1")) && vm.nets.lock().unwrap().is_empty());
    }

    #[test]
    fn a_full_rule_fits_a_command_line() {
        let names: Vec<String> = (0..200).map(|i| format!("registry-{i}.example-company.com")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let args = gate_args("n", "r", &rules(Mode::Listed, &names, &[]), "10.213.0.2", CapsLevel::Total, "img");
        let length: usize = args.iter().map(|a| a.len() + a.matches(['"', '\\']).count() + 3).sum();
        assert!(length < 30_000, "{length}");
        assert!(!script().contains('\n'));
    }

    #[test]
    fn the_log_is_counted_by_name() {
        let log = "2026-12-24T10:00:00Z ready 53 53 80 443\n2026-12-24T10:00:01Z no 53 telemetry.example not on the list\n2026-12-24T10:00:02Z ok 443 github.com passed\n2026-12-24T10:00:03Z no 53 telemetry.example not on the list\nnoise\n";
        let rows = tries(log);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].name.as_str(), rows[0].passed, rows[0].count), ("github.com", true, 1));
        assert_eq!((rows[1].name.as_str(), rows[1].count, rows[1].last.as_str(), rows[1].why.as_str()), ("telemetry.example", 2, "2026-12-24T10:00:03Z", "not on the list"));
    }
}
