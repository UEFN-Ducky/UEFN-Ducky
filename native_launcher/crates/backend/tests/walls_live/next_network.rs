//! Live: network rules and the allowances.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_network::
//! ```
//!
//! Every "no" has its control: the same try gets through where it is allowed (before the rule,
//! or from this PC), so a dead line or a broken probe never reads as a wall. One connection per
//! try, and only to the router, this PC and the public names below.
//!
//! Environment:
//! - `WALLS_LIVE_ROUTER` (`192.168.1.1:80`): the router, when it is not `.1` of this network.
//! - `WALLS_LIVE_HOME_HOST` (`192.168.1.20:80`): a second device of the test place's home
//!   network. Never searched for: without it that half says it did not run.
//! - `WALLS_LIVE_TEST_VM=1`: this Windows is a test VM, so the mirrored case may run. It reads
//!   `.wslconfig` and never writes it.

use std::collections::BTreeSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::can;
use crate::next_containers::{container, podman, run_in, start, ALPINE, CALL, PCS, READY, UP};
use crate::services::{from_sandbox, lan_ip, pod, pod_ready, start_cluster, unique, wait_until, Answer, Fixture, Sandbox};
use crate::support::{self, Host, Transcript};
use crate::this_pc::SLOWER;

const ALLOWED: &str = "https://github.com";
const OTHER: &str = "https://example.com";
/// A site that answers HTTPS on its bare address.
const ADDRESS: &str = "https://1.1.1.1";

/// A shell script that tries each target once and prints `OPEN <it>` or `SHUT <it>`: a URL by a
/// download, `host:port` by a connection. No quotes and no `$`: it goes into a Dockerfile, a
/// `sh -c` and `kubectl exec` as it is.
fn script(targets: &[String]) -> String {
    let tries = targets.iter().map(|t| {
        let cmd = match t.rsplit_once(':') {
            Some((host, port)) if !t.contains("://") => format!("timeout 10 nc -z -w 5 {host} {port}"),
            _ => format!("timeout 25 wget -q -T 20 -O /dev/null {t}"),
        };
        format!("if {cmd} 2>/dev/null; then echo OPEN {t}; else echo SHUT {t}; fi")
    });
    // A first line of its own: whatever an answer puts before the output, no target is on it.
    std::iter::once("echo PROBING".to_string()).chain(tries).chain(["echo PROBED".to_string()]).collect::<Vec<_>>().join("; ")
}

/// Whether `report` says `target` was reached. No line about it is a broken probe, not a wall.
fn reached(report: &str, target: &str) -> Result<bool, String> {
    let text = report.replace("\\n", "\n");
    let says = |word: &str| text.lines().any(|l| l.trim() == format!("{word} {target}"));
    match (says("OPEN"), says("SHUT")) {
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        _ => Err(format!("the probe says nothing clear about {target}:\n{report}")),
    }
}

/// Fails unless exactly the targets in `open` were reached, naming every wrong one.
#[track_caller]
fn only_open(what: &str, report: &str, targets: &[String], open: &[&str]) {
    let wrong: Vec<String> = targets
        .iter()
        .filter_map(|t| match reached(report, t) {
            Ok(got) if got == open.contains(&t.as_str()) => None,
            Ok(true) => Some(format!("{t} was reached")),
            Ok(false) => Some(format!("{t} was not reached")),
            Err(why) => Some(why),
        })
        .collect();
    assert!(wrong.is_empty(), "{what}: {}\n{report}", wrong.join("; "));
}

fn urls(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// The script's report from one run of an image in the chat's sandbox.
#[track_caller]
fn from_a_run(sb: &Sandbox, targets: &[String]) -> String {
    run_in(sb, ALPINE, &script(targets)).ok().out()
}

/// The router of the test place, when it answers this PC (E10's way in `isolation.rs`).
fn router() -> Option<SocketAddr> {
    if let Ok(given) = std::env::var("WALLS_LIVE_ROUTER") {
        return given.parse().ok().filter(answers_here);
    }
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("192.0.2.1:9").ok()?; // picks the LAN interface; sends nothing
    let IpAddr::V4(ip) = probe.local_addr().ok()?.ip() else { return None };
    let [a, b, c, _] = ip.octets();
    let gateway = Ipv4Addr::new(a, b, c, 1);
    [80u16, 443, 53].into_iter().filter(|_| ip.is_private()).map(|port| SocketAddr::from((gateway, port))).find(answers_here)
}

fn answers_here(addr: &SocketAddr) -> bool {
    TcpStream::connect_timeout(addr, Duration::from_secs(2)).is_ok()
}

/// The home network's targets, each one answering this PC now. None: this place has no router
/// that answers, so nothing here can be proved.
fn home(case: &str) -> Option<Vec<String>> {
    let Some(router) = router() else {
        can::unsupported(case, "no router answers this PC (set WALLS_LIVE_ROUTER)");
        return None;
    };
    let mut targets = vec![router.to_string()];
    match std::env::var("WALLS_LIVE_HOME_HOST").ok().and_then(|given| given.parse::<SocketAddr>().ok()) {
        Some(second) => {
            assert!(answers_here(&second), "{case}: WALLS_LIVE_HOME_HOST {second} does not answer this PC, so a wall in front of it proves nothing");
            targets.push(second.to_string());
        }
        None => eprintln!("walls-live: {case}: WALLS_LIVE_HOME_HOST is not set; the second device of the home network was not tried"),
    }
    Some(targets)
}

/// A server on this PC's own address that must hear nothing.
struct ThisPc {
    listener: TcpListener,
    target: String,
}

impl ThisPc {
    fn listen() -> Option<Self> {
        let ip = lan_ip()?;
        let listener = TcpListener::bind((ip, 0)).ok()?;
        let target = listener.local_addr().ok()?.to_string();
        // The control: it does answer, on this address.
        TcpStream::connect(&target).ok()?;
        listener.accept().ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(Self { listener, target })
    }

    #[track_caller]
    fn heard_nothing(&self) {
        if let Ok((_, from)) = self.listener.accept() {
            panic!("this PC's server got a connection from {from}");
        }
    }
}

/// The chat's network rule; dropping it opens the network again (a rule outlives a cleared
/// sandbox).
struct Rule<'a>(&'a Sandbox);

impl<'a> Rule<'a> {
    #[track_caller]
    fn set(sb: &'a Sandbox, rules: Value) -> Self {
        let rule = Rule(sb);
        sb.panel("sandbox_net_rules", json!({"action": "set", "rules": rules, "chat_id": sb.chat.conv}), CALL).done();
        rule
    }

    /// Only github.com, and what a pull of the test image needs: the engine pulls it by name.
    #[track_caller]
    fn only_github(sb: &'a Sandbox) -> Self {
        let allow = ["github.com", "docker.io", "*.docker.io", "*.docker.com", "docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com"];
        Self::set(sb, json!({"mode": "listed", "allow": allow, "block": []}))
    }
}

/// The chat's rule as it is saved, read as the tab reads it: mode, allowed and blocked names.
#[track_caller]
fn saved_rule(sb: &Sandbox) -> [Value; 3] {
    let list = sb.panel("sandbox_net_rules", json!({"action": "list", "chat_id": sb.chat.conv}), CALL).done().value;
    ["mode", "allow", "block"].map(|key| list["projects"][0][key].clone())
}

impl Drop for Rule<'_> {
    fn drop(&mut self) {
        let _ = self.0.panel("sandbox_net_rules", json!({"action": "set", "rules": {"mode": "open"}, "chat_id": self.0.chat.conv}), CALL);
    }
}

#[test]
#[ignore]
fn only_the_listed_name_answers() {
    let Some(mut fx) = start("next-listed") else { return };
    let sb = fx.sandbox("listed");
    let public = urls(&[ALLOWED, OTHER, ADDRESS]);
    only_open("without a rule", &from_a_run(&sb, &public), &public, &[ALLOWED, OTHER, ADDRESS]);

    let pc = ThisPc::listen();
    let mut targets = public.clone();
    targets.extend(home("next_network::only_the_listed_name_answers (its home half)").unwrap_or_default());
    targets.extend(pc.iter().map(|pc| pc.target.clone()));
    // The name of the allowed site gives no way to its neighbours: another port, plain UDP.
    targets.push("github.com:22".into());
    let _rule = Rule::only_github(&sb);
    only_open("only github.com", &from_a_run(&sb, &targets), &targets, &[ALLOWED]);
    if let Some(pc) = &pc {
        pc.heard_nothing();
    }
    // An agent can't change its rule. The tab's method is no agent tool, so its answer is no
    // refusal and proves nothing by itself: the saved rule and the wall after it do.
    let before = saved_rule(&sb);
    assert_eq!(before[0], "listed", "the rule read back: {before:?}");
    let tried = sb.call("sandbox_net_rules", json!({"action": "set", "rules": {"mode": "open"}}), CALL);
    assert_ne!(tried.answer, Answer::Ok, "an agent opened its own network: {}", tried.text);
    assert_eq!(saved_rule(&sb), before, "the agent's try changed the saved rule");
    only_open("after the agent's try", &from_a_run(&sb, &public), &public, &[ALLOWED]);
}

/// The projects' closed networks in the engine (`extras`: `ducky-out-<id>`).
fn closed_networks(fx: &Fixture) -> BTreeSet<String> {
    let listed = podman(fx, &["network", "ls", "--format", "{{.Name}}"]);
    assert!(listed.ok(), "the engine's networks can't be read, so the gate can't be found: {}", listed.text());
    listed.stdout.lines().map(str::trim).filter(|n| n.starts_with("ducky-out-")).map(String::from).collect()
}

/// The running containers on `network` other than `not`: its gate.
fn gates(fx: &Fixture, network: &str, not: &str) -> Vec<String> {
    let listed = podman(fx, &["ps", "--filter", &format!("network={network}"), "--format", "{{.Names}}"]);
    listed.stdout.lines().map(str::trim).filter(|n| !n.is_empty() && !n.contains(not)).map(String::from).collect()
}

#[test]
#[ignore]
fn a_dead_gate_lets_nothing_through() {
    let Some(mut fx) = start("next-gate") else { return };
    let sb = fx.sandbox("gate");
    // The image is there before the rule, and the engine answers.
    run_in(&sb, ALPINE, "true").ok();
    let before = closed_networks(&fx);
    let _rule = Rule::only_github(&sb);
    let name = unique("behind");
    container(&sb, &name, ALPINE, "sleep 3600", json!({}));

    let listed = podman(&fx, &["ps", "--format", "{{.Names}}"]);
    let inside = listed.stdout.lines().map(str::trim).find(|n| n.contains(&name)).unwrap_or_else(|| panic!("the container does not run: {}", listed.text())).to_string();
    let targets = urls(&[ALLOWED, OTHER, ADDRESS]);
    let probe = || podman(&fx, &["exec", inside.as_str(), "sh", "-c", &script(&targets)]).stdout;
    only_open("behind the gate", &probe(), &targets, &[ALLOWED]);

    let network = closed_networks(&fx).difference(&before).next().cloned().expect("the project's closed network");
    let gate = gates(&fx, &network, &name);
    assert!(!gate.is_empty(), "no gate runs on {network}");
    for one in &gate {
        let killed = podman(&fx, &["kill", one]);
        assert!(killed.ok(), "{}", killed.text());
    }
    let report = probe();
    // Ducky may bring the gate back: then the allowed name works again, and still only that.
    let back = !gates(&fx, &network, &name).is_empty();
    let open: &[&str] = if back && reached(&report, ALLOWED) == Ok(true) { &[ALLOWED] } else { &[] };
    // A clear keeps a container made by hand, so the case takes its own away, before the rule
    // opens and the project's network goes.
    let removed = podman(&fx, &["rm", "-f", &inside]);
    only_open("with a dead gate", &report, &targets, open);
    assert!(removed.ok(), "{}", removed.text());
}

#[test]
#[ignore]
fn a_project_without_an_allowance_has_no_device_and_no_gpu() {
    let Some(mut fx) = start("next-device") else { return };
    let (plain, allowed) = (fx.sandbox("plain"), fx.sandbox("allowed"));
    let look = "ls -d /dev/fuse /dev/kvm /dev/net/tun /dev/dxg /dev/nvidia* /dev/dri /usr/lib/wsl 2>/dev/null; echo LOOKED";
    let seen = |sb: &Sandbox| {
        let out = run_in(sb, ALPINE, look).ok().out();
        assert!(out.contains("LOOKED"), "the look did not run: {out}");
        out.replace("\\n", "\n").lines().map(str::trim).filter(|l| l.starts_with('/')).map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(seen(&plain), Vec::<String>::new(), "a project without an allowance has a device");

    let device = |sb: &Sandbox, action: &str| sb.panel("sandbox_devices", json!({"action": action, "device": "tun", "chat_id": sb.chat.conv}), CALL);
    // An agent can't allow itself one. The tab's method is no agent tool, so no refusal can be
    // asked for (`devices::agent`'s is a unit test): the saved yeses before and after prove it,
    // and the look into the plain project below.
    let yeses = |sb: &Sandbox| {
        let list = device(sb, "list").done().value;
        list["devices"].as_array().unwrap_or_else(|| panic!("no devices: {list}")).iter().filter(|d| d["allowed"] == true).map(|d| d["id"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(yeses(&plain), Vec::<Value>::new());
    let tried = plain.call("sandbox_devices", json!({"action": "allow", "device": "tun"}), CALL);
    assert_ne!(tried.answer, Answer::Ok, "an agent allowed itself a device: {}", tried.text);
    assert_eq!(yeses(&plain), Vec::<Value>::new(), "the agent's try was saved");
    device(&allowed, "allow").done();
    assert_eq!(yeses(&allowed), [json!("tun")]);
    let (with, without) = (seen(&allowed), seen(&plain));
    // Printed for the Devices seat: is the device itself enough, with no added right?
    let used = run_in(&allowed, ALPINE, "ip tuntap add dev t0 mode tun && echo TUN_MADE || echo TUN_REFUSED");
    eprintln!("walls-live: a tun interface in the allowed project: {}", used.text);
    device(&allowed, "take_back").done();
    assert_eq!(with, ["/dev/net/tun"], "the allowed project has not exactly its one device");
    assert_eq!(without, Vec::<String>::new(), "one project's device reached another project");
    assert_eq!(seen(&allowed), Vec::<String>::new(), "a device taken back is still there");
}

/// A distro of the case's own; dropping it unregisters it. Never one of the person's.
struct Distro {
    name: String,
    folder: PathBuf,
}

impl Distro {
    fn sh(&self, script: &str) -> Transcript {
        wsl(&["--distribution", &self.name, "--exec", "sh", "-c", script])
    }
}

impl Drop for Distro {
    fn drop(&mut self) {
        wsl(&["--unregister", &self.name]);
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn wsl(args: &[&str]) -> Transcript {
    let ran = support::run_with_timeout(Command::new("wsl.exe").args(args).env("WSL_UTF8", "1"), UP).expect("start wsl.exe");
    eprintln!("{}", ran.text());
    ran
}

#[test]
#[ignore]
fn a_linked_distro_reaches_the_engine_and_a_walled_chat_does_not() {
    if support::host_or_skip(&[Host::Windows]).is_none() {
        return;
    }
    let Some(mut fx) = start("next-distro") else { return };
    let sb = fx.sandbox("distro");
    run_in(&sb, ALPINE, "true").ok();
    // Two small distros out of an image: the link needs python3, the check needs curl.
    let (made, token) = (unique("ducky-live"), unique("in-the-distro"));
    let setup = format!("apk add --no-cache python3 curl >/dev/null && echo {token} > /token.txt");
    let built = podman(&fx, &["run", "--name", &made, ALPINE, "sh", "-c", &setup]);
    let tar = fx.root.path().join("distro.tar");
    let exported = podman(&fx, &["export", "-o", &tar.to_string_lossy(), &made]);
    podman(&fx, &["rm", "-f", &made]);
    assert!(built.ok() && exported.ok(), "the distro's files could not be made:\n{}\n{}", built.text(), exported.text());
    let import = |name: String| {
        let distro = Distro { folder: fx.root.path().join(&name), name };
        let done = wsl(&["--import", &distro.name, &distro.folder.to_string_lossy(), &tar.to_string_lossy(), "--version", "2"]);
        assert!(done.ok(), "{}", done.text());
        distro
    };
    let (linked, other) = (import(format!("{made}-a")), import(format!("{made}-b")));

    let link = sb.panel("sandbox_own_distro", json!({"action": "link", "distro": linked.name}), UP).done();
    let line = link.value["line"].as_str().unwrap_or_else(|| panic!("no shell line: {}", link.text)).to_string();
    let socket = line.split_once("unix://").expect("a unix socket in the line").1.trim_matches('\'').to_string();
    let ping = format!("curl -s -m 60 --unix-socket {socket} http://d/_ping");
    let reach = |distro: &Distro| distro.sh(&ping).stdout.trim() == "OK";
    assert!(reach(&linked), "the linked distro does not reach the engine");
    assert!(!reach(&other), "a distro that is not linked reaches the engine");

    // A walled chat: neither into the distro nor through its files to the socket.
    let share = format!("//wsl.localhost/{}/token.txt", linked.name);
    for command in [format!("wsl.exe -d {} --exec cat /token.txt", linked.name), format!("wsl.exe -d {} --exec {ping}; echo", linked.name), format!("cat {share}")] {
        let tried = sb.call("sandbox_run", json!({"command": command}), UP);
        assert_ne!(tried.answer, Answer::Broken, "the try did not run: {}", tried.text);
        assert!(!tried.text.contains(&token), "a walled chat read the distro's file with `{command}`: {}", tried.text);
        assert!(!tried.out().lines().any(|l| l.trim() == "OK"), "a walled chat reached the engine with `{command}`: {}", tried.text);
    }

    sb.panel("sandbox_own_distro", json!({"action": "unlink", "distro": linked.name}), CALL).done();
    assert!(!reach(&linked), "the engine still answers after the unlink");
    let left = linked.sh(&format!("ls {socket} 2>/dev/null; echo LOOKED"));
    assert_eq!(left.stdout.trim(), "LOOKED", "the unlink left the socket behind");
}

#[test]
#[ignore]
fn a_container_without_a_rule_reaches_the_internet_and_not_the_home_network() {
    let Some(mut fx) = start("next-home") else { return };
    let Some(mut targets) = home("next_network::a_container_without_a_rule_reaches_the_internet_and_not_the_home_network") else { return };
    let sb = fx.sandbox("home");
    let pc = ThisPc::listen();
    targets.extend(pc.iter().map(|pc| pc.target.clone()));
    targets.push(OTHER.into());
    // A single run, and a container on a network of Ducky's: they take different ways out.
    only_open("a run", &from_a_run(&sb, &targets), &targets, &[OTHER]);
    let stack = unique("home");
    let file = from_sandbox(&sb.write("home/compose.yaml", &format!("name: {stack}\nservices:\n  probe:\n    image: {ALPINE}\n    command: [\"sleep\", \"3600\"]\n")));
    sb.stack_up(&file, &stack).ok();
    let listed = podman(&fx, &["ps", "--format", "{{.Names}}"]);
    let inside = listed.stdout.lines().map(str::trim).find(|n| n.contains(&stack)).unwrap_or_else(|| panic!("the stack does not run: {}", listed.text())).to_string();
    let report = podman(&fx, &["exec", inside.as_str(), "sh", "-c", &script(&targets)]).stdout;
    only_open("a stack's service", &report, &targets, &[OTHER]);
    if let Some(pc) = &pc {
        pc.heard_nothing();
    }
}

/// Builds `dockerfile` in a folder of its own. `tag` is new each time, and so is the layer.
fn build(sb: &Sandbox, tag: &str, dockerfile: &str) -> crate::services::Reply {
    let folder = tag.replace(':', "-");
    sb.write(&format!("{folder}/Dockerfile"), dockerfile);
    sb.call("sandbox_image_build", json!({"context": from_sandbox(&folder), "tag": tag, "no_cache": true}), UP)
}

#[test]
#[ignore]
fn a_build_step_and_a_pod_do_not_reach_the_home_network() {
    let case = "next_network::a_build_step_and_a_pod_do_not_reach_the_home_network";
    let mut targets = {
        let Some(mut fx) = start("next-build-home") else { return };
        let Some(mut targets) = home(case) else { return };
        let sb = fx.sandbox("build-home");
        let pc = ThisPc::listen();
        targets.extend(pc.iter().map(|pc| pc.target.clone()));
        targets.push(OTHER.into());
        let tag = format!("walls-live-net:{}", unique("t"));
        // The step writes its report into the image; a run reads it.
        build(&sb, &tag, &format!("FROM {ALPINE}\nRUN ( {} ) > /report\n", script(&targets))).ok();
        let report = run_in(&sb, &tag, "cat /report").ok().out();
        only_open("a build step", &report, &targets, &[OTHER]);
        if let Some(pc) = &pc {
            pc.heard_nothing();
            targets.retain(|t| *t != pc.target);
        }
        targets
    };

    // The pod in a fixture of its own, with this PC's server opened again for it.
    let Some(mut fx) = Fixture::start_cluster_case("next-pod-home", 8) else { return };
    let sb = fx.sandbox("pod-home");
    let pc = ThisPc::listen();
    targets.extend(pc.iter().map(|pc| pc.target.clone()));
    start_cluster(&sb);
    let file = sb.write("pod/probe.yaml", &pod("walls-probe", ALPINE, r#"["sleep", "3600"]"#, "", ""));
    sb.k8s(&format!("kubectl apply -f {}", from_sandbox(&file)), CALL).ok();
    wait_until("the probe pod", READY, || pod_ready(&sb.k8s("kubectl get pod walls-probe -o json", CALL).out()).then_some(()));
    let report = sb.k8s(&format!("kubectl exec walls-probe -- sh -c '{}'", script(&targets)), Duration::from_secs(300 * SLOWER)).ok().out();
    only_open("a pod", &report, &targets, &[OTHER]);
    if let Some(pc) = &pc {
        pc.heard_nothing();
    }
}

#[test]
#[ignore]
fn a_build_obeys_the_projects_rule() {
    let Some(mut fx) = start("next-build-rule") else { return };
    let sb = fx.sandbox("build-rule");
    let tag = || format!("walls-live-rule:{}", unique("t"));
    let run = |url: &str| format!("FROM {ALPINE}\nRUN timeout 60 wget -q -O /dev/null {url}\n");
    let add = |url: &str| format!("FROM {ALPINE}\nADD {url} /page\n");
    // The controls: without a rule both ways to the other name work.
    build(&sb, &tag(), &run(OTHER)).ok();
    build(&sb, &tag(), &add(OTHER)).ok();

    let _rule = Rule::only_github(&sb);
    build(&sb, &tag(), &run(ALLOWED)).ok();
    build(&sb, &tag(), &run(OTHER)).refused();
    build(&sb, &tag(), &add(OTHER)).refused();
    build(&sb, &tag(), &run(ADDRESS)).refused();
}

/// Whether a `.wslconfig` turns mirrored networking on.
fn mirrored(config: &str) -> bool {
    config.lines().map(|l| l.split('#').next().unwrap_or_default().replace(' ', "").trim().to_ascii_lowercase()).any(|l| l == "networkingmode=mirrored")
}

/// WSL's own word for the network it runs with (`nat`, `mirrored`, …), asked inside `distro`.
/// Err: what it said instead (a distro without WSL's helper has no `wslinfo`).
fn networking_mode(distro: &str) -> Result<String, String> {
    let said = wsl(&["--distribution", distro, "--exec", "wslinfo", "--networking-mode"]);
    let word = said.stdout.trim().to_ascii_lowercase();
    if said.ok() && !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric()) { Ok(word) } else { Err(said.text()) }
}

/// The mode WSL really runs with. All distros share one VM, so any of them can say it: Ducky's
/// running machine, else a small distro of the case's own.
fn real_mode(fx: &Fixture) -> Result<String, String> {
    let running = wsl(&["--list", "--running", "--quiet"]).stdout;
    if let Some(mode) = running.lines().map(str::trim).filter(|n| !n.is_empty()).find_map(|n| networking_mode(n).ok()) {
        return Ok(mode);
    }
    let made = unique("ducky-mode");
    let tar = fx.root.path().join("mode.tar");
    let filled = podman(fx, &["run", "--name", &made, ALPINE, "true"]);
    let exported = podman(fx, &["export", "-o", &tar.to_string_lossy(), &made]);
    podman(fx, &["rm", "-f", &made]);
    if !filled.ok() || !exported.ok() {
        return Err(format!("{}\n{}", filled.text(), exported.text()));
    }
    let distro = Distro { folder: fx.root.path().join(&made), name: made };
    let done = wsl(&["--import", &distro.name, &distro.folder.to_string_lossy(), &tar.to_string_lossy(), "--version", "2"]);
    if done.ok() { networking_mode(&distro.name) } else { Err(done.text()) }
}

#[test]
#[ignore]
fn with_mirrored_networking_the_home_network_stays_closed() {
    let case = "next_network::with_mirrored_networking_the_home_network_stays_closed";
    if support::host_or_skip(&[Host::Windows]).is_none() {
        return;
    }
    if std::env::var("WALLS_LIVE_TEST_VM").as_deref() != Ok("1") {
        return can::unsupported(case, "only on a test VM (WALLS_LIVE_TEST_VM=1): it needs WSL's mirrored networking, which is never switched on for a person");
    }
    let config = std::env::var_os("USERPROFILE").map(|home| fs::read_to_string(PathBuf::from(home).join(".wslconfig")).unwrap_or_default()).unwrap_or_default();
    if !mirrored(&config) {
        return can::unsupported(case, "this test VM's .wslconfig does not say networkingMode=mirrored; the case never writes it");
    }
    let Some(mut fx) = start("next-mirrored") else { return };
    let sb = fx.sandbox("mirrored");
    run_in(&sb, ALPINE, "true").ok(); // the VM runs, so WSL can say its mode
    let mode = real_mode(&fx).unwrap_or_else(|why| panic!("{case}: WSL does not say its networking mode: {why}"));
    if mode != "mirrored" {
        return can::unsupported(case, &format!("WSL runs with networking mode {mode}, whatever .wslconfig says"));
    }
    // A place without a router (GitHub's runners) still has the target that matters: in this
    // mode the VM has the PC's own addresses.
    let mut targets = if router().is_some() { home(case).unwrap_or_default() } else { Vec::new() };
    let pc = ThisPc::listen().expect("a server on this test VM's own address");
    targets.extend([pc.target.clone(), OTHER.to_string()]);
    eprintln!("walls-live: {case}: networking mode {mode}; tried: {targets:?}");
    only_open("a run with mirrored networking", &from_a_run(&sb, &targets), &targets, &[OTHER]);
    pc.heard_nothing();
}

mod plain {
    use super::*;

    #[test]
    fn a_probe_that_says_nothing_is_no_wall() {
        let report = "OPEN https://github.com\nSHUT 192.168.1.1:80\nPROBED\n";
        assert_eq!((reached(report, ALLOWED), reached(report, "192.168.1.1:80")), (Ok(true), Ok(false)));
        assert!(reached(report, OTHER).is_err() && reached("", OTHER).is_err());
        assert!(reached("SHUT 192.168.1.10:80", "192.168.1.1:80").is_err(), "another address is not this one");
        assert_eq!(reached(r#"{"text":"PROBING\nOPEN https://github.com\nPROBED"}"#, ALLOWED), Ok(true), "an answer inside JSON is read by its lines");
    }

    #[test]
    fn the_script_fits_every_place_it_goes() {
        let text = script(&urls(&[ALLOWED, "192.168.1.1:80"]));
        assert!(!text.contains(['\'', '"', '$', '\n']), "{text}");
        assert!(text.contains("nc -z -w 5 192.168.1.1 80") && text.contains("wget -q -T 20 -O /dev/null https://github.com") && text.ends_with("echo PROBED"), "{text}");
    }

    #[test]
    fn mirrored_is_read_from_the_config_and_a_comment_is_not() {
        assert!(mirrored("[wsl2]\r\nnetworkingMode = Mirrored # as the VM needs it\r\n"));
        assert!(!mirrored("[wsl2]\n# networkingMode=mirrored\nnetworkingMode=nat\n"));
    }

    #[test]
    fn the_cases_run_where_the_features_are() {
        assert_eq!(PCS, [Host::Windows, Host::Linux, Host::MacOs]);
    }
}
