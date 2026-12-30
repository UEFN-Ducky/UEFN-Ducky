//! Live: a sandbox's own Linux machine beside the shared one.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_own_machine::
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use backend::sandbox::vm::engine::{self, Machine, Os, Paths};
use serde_json::{json, Value};

use crate::busy;
use crate::next_containers::{container, engine_paths, podman, run_in, start, BUSYBOX, CALL, READY, UP};
use crate::services::{answers, free_port, get, unique, wait_until, Answer, Fixture, Reply, Sandbox};
use crate::support::{self, Transcript};

/// The switch in the sandbox's Details, as the page calls it.
fn own_machine(sb: &Sandbox, action: &str, own: Option<bool>) -> Reply {
    sb.panel("sandbox_own_machine", json!({"action": action, "chat_id": sb.chat.conv, "own": own}), CALL)
}

#[track_caller]
fn has_own(sb: &Sandbox) -> bool {
    own_machine(sb, "get", None).done().value["own"].as_bool().expect("own: true or false")
}

/// The folders of `sb`'s own machine; its data root says whether it is still there.
fn own_paths(fx: &Fixture, sb: &Sandbox) -> Paths {
    let shared = engine_paths(fx);
    Paths { app_data: Machine::own(&sb.chat.conv).expect("a chat's id").root(&shared.app_data), ..shared }
}

/// Podman of `sb`'s own machine, past the product.
fn own_podman(fx: &Fixture, sb: &Sandbox, args: &[&str]) -> Transcript {
    let (os, paths) = (Os::current(), own_paths(fx, sb));
    let mut cmd = engine::podman(os, &paths, &engine::machine_for(os, &paths)).command(args);
    let ran = support::run_with_timeout(&mut cmd, UP).unwrap_or_else(|why| panic!("walls-live: podman {args:?} did not start: {why}"));
    eprintln!("{}", ran.text());
    ran
}

/// GitHub's Mac freezes as soon as a second VM is on, Ducky's or not: there one is on at a time.
fn one_vm_at_a_time() -> bool {
    cfg!(target_os = "macos") && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
}

/// Stops `sb`'s own machine with its own program, as a crash or another program would.
fn stop_own(fx: &Fixture, sb: &Sandbox) {
    stop_machine(own_paths(fx, sb));
}

fn stop_machine(paths: Paths) {
    let os = Os::current();
    let name = engine::machine_for(os, &paths);
    let mut cmd = if os.lima() { engine::limactl(&paths).command(&["stop", &name]) } else { engine::podman(os, &paths, &name).command(&["machine", "stop", &name]) };
    let ran = support::run_with_timeout(&mut cmd, UP).unwrap_or_else(|why| panic!("walls-live: the stop of {name} did not start: {why}"));
    assert!(ran.ok(), "{}", ran.text());
}

/// The person's switch, on. The look needs the shared machine awake: one run wakes it. The first
/// run after the switch makes the new machine: past a job's wait it is told to come back.
#[track_caller]
fn give_own(fx: &Fixture, sb: &Sandbox) {
    wait_until("the shared machine awake", UP, || matches!(run_in(sb, BUSYBOX, "true").answer, Answer::Ok).then_some(()));
    wait_until("the switch to a machine of its own", READY, || {
        let reply = own_machine(sb, "set", Some(true));
        (!matches!(reply.value["code"].as_str(), Some("conflict" | "asleep"))).then_some(reply)
    })
    .done();
    if one_vm_at_a_time() {
        stop_machine(engine_paths(fx));
        eprintln!("walls-live: the shared machine is off, only the own one is on from here");
    }
    busy::again_while_busy(|| run_in(sb, BUSYBOX, "true"), |reply| reply.text.contains(engine::TRY_AGAIN)).ok();
}

/// The machine of `sb`'s deleted chat as the page lists it to `eye`.
fn left(eye: &Sandbox, sb: &Sandbox) -> Option<Value> {
    let listed = own_machine(eye, "get", None).value["left"].as_array().cloned().unwrap_or_default();
    listed.into_iter().find(|machine| machine["chat_id"] == sb.chat.conv.as_str())
}

fn delete_chat(sb: &Sandbox) {
    sb.panel("delete_conversation", json!({"conv_id": sb.chat.conv}), UP).ok();
}

/// However the case ends: its chat is deleted, and its own machine goes with its data.
struct Goes<'a> {
    sb: &'a Sandbox,
    root: PathBuf,
}

impl<'a> Goes<'a> {
    fn at_the_end(fx: &Fixture, sb: &'a Sandbox) -> Self {
        Self { sb, root: own_paths(fx, sb).app_data }
    }
}

impl Drop for Goes<'_> {
    fn drop(&mut self) {
        if !self.root.exists() {
            return;
        }
        let _ = self.sb.panel("delete_conversation", json!({"conv_id": self.sb.chat.conv}), UP);
        let began = Instant::now();
        while self.root.exists() && began.elapsed() < UP {
            // Listed from the delete on; refused until then.
            let _ = own_machine(self.sb, "remove", None);
            std::thread::sleep(Duration::from_secs(10));
        }
        if self.root.exists() {
            eprintln!("walls-live: the case's own machine is left behind");
            assert!(std::thread::panicking(), "walls-live: the case's own machine could not be removed");
        }
    }
}

/// A web server that says `token` at `/` and its kernel's boot at `/boot`.
fn serve(token: &str) -> String {
    format!("mkdir -p /www; echo {token} > /www/index.html; cat /proc/sys/kernel/random/boot_id > /www/boot; exec httpd -f -p 80 -h /www")
}

#[test]
#[ignore]
fn a_sandbox_with_its_own_machine_runs_beside_the_shared_one() {
    if one_vm_at_a_time() {
        return eprintln!("walls-live: skipped, GitHub's Mac freezes with two VMs on: this case needs a real Mac");
    }
    let Some(mut fx) = start("next-own-beside") else { return };
    let (mine, theirs) = (fx.sandbox("mine"), fx.sandbox("theirs"));
    let _goes = Goes::at_the_end(&fx, &mine);
    give_own(&fx, &mine);

    let up = |sb: &Sandbox, label: &str| {
        let (name, token, port) = (unique(label), unique("page"), free_port());
        container(sb, &name, BUSYBOX, &serve(&token), json!({"ports": [{"guest_port": 80, "host_port": port}]}));
        wait_until(&format!("{label}'s page"), READY, || get(port, "/").filter(|page| page.contains(&token)));
        (name, port)
    };
    let ((a, a_port), (b, b_port)) = (up(&mine, "alpha"), up(&theirs, "beta"));

    let names = |ran: Transcript| {
        assert!(ran.ok(), "{}", ran.text());
        ran.stdout
    };
    let shared = names(podman(&fx, &["ps", "-a", "--format", "{{.Names}}"]));
    let own = names(own_podman(&fx, &mine, &["ps", "-a", "--format", "{{.Names}}"]));
    assert!(shared.contains(&b) && !shared.contains(&a), "the shared machine holds: {shared}");
    assert!(own.contains(&a) && !own.contains(&b), "the own machine holds: {own}");

    let boot = |port: u16| get(port, "/boot").expect("the kernel's boot id");
    if cfg!(windows) {
        // One kernel for all of WSL, as the page says; the machines are two distros.
        assert_eq!(boot(a_port), boot(b_port), "WSL gave a machine its own kernel: the page's sentence is wrong");
        let listed = support::run_with_timeout(std::process::Command::new("wsl.exe").args(["--list", "--running", "--quiet"]).env("WSL_UTF8", "1"), CALL).expect("wsl --list").stdout;
        for paths in [engine_paths(&fx), own_paths(&fx, &mine)] {
            let distro = format!("podman-{}", engine::machine_for(Os::Windows, &paths));
            assert!(listed.lines().any(|line| line.trim() == distro), "{distro} is not running: {listed}");
        }
    } else {
        assert_ne!(boot(a_port), boot(b_port), "both sandboxes run on one kernel");
    }

    stop_own(&fx, &mine);
    wait_until("the page of the stopped machine going away", READY, || get(a_port, "/").is_none().then_some(()));
    assert!(get(b_port, "/").is_some(), "the stop of one sandbox's machine took another's container down");
}

#[test]
#[ignore]
fn a_deleted_chats_machine_goes_unless_it_holds_saved_data() {
    let Some(mut fx) = start("next-own-delete") else { return };
    let (eye, plain, saver) = (fx.sandbox("eye"), fx.sandbox("plain"), fx.sandbox("saver"));
    let _goes = [Goes::at_the_end(&fx, &plain), Goes::at_the_end(&fx, &saver)];

    give_own(&fx, &plain);
    container(&plain, &unique("idle"), BUSYBOX, "exec sleep 3600", Value::Null);
    let root = own_paths(&fx, &plain).app_data;
    assert!(root.is_dir(), "the own machine has no folder");
    delete_chat(&plain);
    wait_until("the deleted chat's machine going with it", UP, || (!root.exists()).then_some(()));
    assert_eq!(left(&eye, &plain), None);

    give_own(&fx, &saver);
    let (name, port) = (unique("orders"), free_port());
    let script = "echo 42 > /data/orders; exec httpd -f -p 80 -h /data";
    container(&saver, &name, BUSYBOX, script, json!({"ports": [{"guest_port": 80, "host_port": port}], "volumes": [{"name": "orders", "guest": "/data"}]}));
    wait_until("the orders", READY, || get(port, "/orders"));
    let root = own_paths(&fx, &saver).app_data;
    delete_chat(&saver);
    // Listed without its volumes while Ducky still looks whether it may go.
    let kept = wait_until("the machine with saved data in the page's list", UP, || left(&eye, &saver).filter(|machine| machine["volumes"].as_array().is_some_and(|names| !names.is_empty())));
    assert_eq!(kept["volumes"], json!(["orders"]), "{kept}");
    assert!(root.is_dir(), "a machine with saved data went without the person's yes");
    own_machine(&saver, "remove", None).ok();
    wait_until("the machine going once the person said yes", UP, || (!root.exists()).then_some(()));
    assert_eq!(left(&eye, &saver), None);
    assert!(!answers(std::net::SocketAddr::from(([127, 0, 0, 1], port))), "the removed machine's port is still open");
}

#[test]
#[ignore]
fn the_switch_waits_until_the_shared_machine_holds_nothing_of_the_sandbox() {
    let Some(mut fx) = start("next-own-switch") else { return };
    let sb = fx.sandbox("switch");
    let name = unique("notes");
    let off = own_machine(&sb, "get", None).done();
    assert_eq!((&off.value["own"], &off.value["left"]), (&json!(false), &json!([])), "on without the person: {}", off.text);
    assert_eq!(off.value["text"].as_str().is_some_and(|text| text.contains("its own kernel")), !cfg!(windows), "WSL's machines share one kernel: {}", off.text);

    let id = container(&sb, &name, BUSYBOX, "exec sleep 3600", Value::Null);
    let no = own_machine(&sb, "set", Some(true)).refused();
    assert!(no.value["code"] == "conflict" && no.text.contains(&name), "{}", no.text);
    assert!(!has_own(&sb), "a refused switch changed the choice");

    sb.act_done(&id, "delete");
    wait_until("the switch once the container is gone", READY, || {
        let reply = own_machine(&sb, "set", Some(true));
        (reply.value["code"] != "conflict").then_some(reply)
    })
    .done();
    assert!(has_own(&sb));
    // Nothing ran in it yet, so there is nothing to keep it for.
    let back = own_machine(&sb, "set", Some(false)).done();
    assert_eq!(back.value["own"], false, "{}", back.text);
    assert!(!has_own(&sb));
}
