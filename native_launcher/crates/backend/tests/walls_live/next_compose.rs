//! Live: Compose 5 takes over what Compose 2.40.3 started, waits for copies, runs jobs, and
//! refuses its new keys that open a wall.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_compose::
//! ```
//!
//! The older Compose is the real one: downloaded with `curl`, checked by its hash, and pointed
//! at the case's own engine. What a case believes is a page, a container's label or a job's
//! output, never the tool's own "ok".

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use backend::sandbox::vm::compose::{npipe_host, pipe_from_machine_inspect, COMPOSE_VERSION};
use backend::sandbox::vm::engine::{self, Os};

use crate::next_containers::{app_data, engine_paths, podman, start, BUSYBOX, CALL, READY, UP};
use crate::services::{bad_stack, free_port, from_sandbox, get, orders_volume, unique, wait_until, web_api_db, Fixture, Reply, Sandbox};
use crate::support;

/// What an older Ducky pinned, with the sums that Ducky had.
const OLD: &str = "2.40.3";

/// The older Compose's file for this PC's engine: its Windows build, or the one for the VM.
fn old_build() -> (&'static str, &'static str) {
    match (cfg!(windows), cfg!(target_arch = "aarch64")) {
        (true, false) => ("docker-compose-windows-x86_64.exe", "4c864dd7f879dd40366e087e68a8a02cbcf018be0128867b13369898e67e1532"),
        (true, true) => ("docker-compose-windows-aarch64.exe", "881a70b6d6e9ea1637746b0d5dbdaf83032b2f7952d4ee4b69f8f38b816909d1"),
        (false, false) => ("docker-compose-linux-x86_64", "dba9d98e1ba5bfe11d88c99b9bd32fc4a0624a30fafe68eea34d61a3e42fd372"),
        (false, true) => ("docker-compose-linux-aarch64", "d26373b19e89160546d15407516cc59f453030d9bc5b43ba7faf16f7b4980137"),
    }
}

/// Compose 2.40.3 at the fixture's engine, past the product.
struct OldCompose {
    file: PathBuf,
    /// Windows: the machine's API pipe.
    host: String,
}

impl OldCompose {
    fn get(fx: &Fixture) -> Self {
        let (name, sum) = old_build();
        let file = fx.root.path().join(name);
        let url = format!("https://github.com/docker/compose/releases/download/v{OLD}/{name}");
        let mut curl = Command::new("curl");
        curl.args(["-fsSL", "--retry", "3", "-o"]).arg(&file).arg(&url);
        let got = support::run_with_timeout(&mut curl, UP).expect("curl starts");
        assert!(got.ok(), "{}", got.text());
        let have: String = Sha256::digest(fs::read(&file).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(have, sum, "the older Compose is not the one its maker released");
        if cfg!(windows) {
            let machine = engine::machine_for(Os::current(), &engine_paths(fx));
            let inspect = podman(fx, &["machine", "inspect", &machine]);
            let host = npipe_host(&pipe_from_machine_inspect(&inspect.stdout).expect("the machine's pipe"));
            return Self { file, host };
        }
        let old = Self { file, host: String::new() };
        old.in_guest(fx, "cat > /tmp/old-compose && chmod 755 /tmp/old-compose", &[], &old.file);
        old
    }

    /// `script` in the Lima VM, `input` on its stdin.
    fn in_guest(&self, fx: &Fixture, script: &str, args: &[&str], input: &Path) {
        let paths = engine_paths(fx);
        let machine = engine::machine_for(Os::current(), &paths);
        let mut all = vec!["shell", machine.as_str(), "sh", "-c", script, "old"];
        all.extend(args);
        ran(engine::limactl(&paths).command(&all), input);
    }

    /// One call of it, with the checked copy `model` on its stdin.
    fn call(&self, fx: &Fixture, args: &[&str], model: &Path) {
        if cfg!(windows) {
            let mut cmd = Command::new(&self.file);
            cmd.args(args).env("DOCKER_HOST", &self.host).env_remove("DOCKER_CONTEXT");
            return ran(cmd, model);
        }
        self.in_guest(fx, r#"DOCKER_HOST="unix:///run/user/$(id -u)/podman/podman.sock" exec /tmp/old-compose "$@""#, args, model);
    }
}

fn ran(mut cmd: Command, input: &Path) {
    let out = cmd.stdin(fs::File::open(input).unwrap()).output().unwrap_or_else(|why| panic!("{cmd:?}: {why}"));
    assert!(out.status.success(), "{cmd:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

/// The containers `podman ps` lists with `which`, each as `<id> <the Compose that made it>`.
/// Read as JSON: a `ps` template gets the labels as one text, not as a map.
fn made_by(fx: &Fixture, which: &[&str]) -> Vec<String> {
    let out = podman(fx, &[&["ps", "--format", "json"][..], which].concat());
    assert!(out.ok(), "{}", out.text());
    let rows: Vec<Value> = serde_json::from_str(out.stdout.trim()).unwrap_or_else(|why| panic!("{why}: {}", out.text()));
    let mut all: Vec<String> = rows.iter().map(|c| format!("{} {}", c["Id"].as_str().unwrap_or_default(), c["Labels"]["com.docker.compose.version"].as_str().unwrap_or_default())).collect();
    all.sort();
    all
}

/// The stack's containers.
fn containers(fx: &Fixture, project: &str) -> Vec<String> {
    made_by(fx, &["--all", "--filter", &format!("label=com.docker.compose.project={project}")])
}

/// Leaves `stack` as an older Ducky would: its containers made by the older Compose from the
/// same checked copy, and a ledger that doesn't say which Compose that was. Its project's name.
fn as_an_older_ducky_left_it(fx: &mut Fixture, sb: &mut Sandbox, stack: &str) -> String {
    let root = app_data(fx).join("vm").join("stacks");
    let ledger = root.join("stacks.json");
    let mut kept: Value = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
    let up = kept["up"].as_object().unwrap().values().find(|s| s["name"] == stack && s["chat"] == sb.chat.conv.as_str()).expect("the stack in the ledger").clone();
    let project = up["project"].as_str().unwrap().to_string();
    let model = root.join("checked").join(format!("{}.json", up["digest"].as_str().unwrap()));
    let old = OldCompose::get(fx);
    old.call(fx, &["-p", &project, "-f", "-", "down"], &model);
    old.call(fx, &["-p", &project, "-f", "-", "up", "-d", "--no-build", "--pull", "never"], &model);
    let made = containers(fx, &project);
    assert!(!made.is_empty() && made.iter().all(|c| c.ends_with(OLD)), "not the older Compose's containers: {made:?}");
    // The backend writes this file only when a stack changes: nothing does until it is stopped.
    kept.as_object_mut().unwrap().remove("compose");
    fs::write(&ledger, serde_json::to_vec_pretty(&kept).unwrap()).unwrap();
    fx.restart_backend(sb);
    // A restarted Ducky knows its VM once something asked for it.
    crate::next_containers::run_in(sb, BUSYBOX, "true").ok();
    project
}

fn notes(reply: &Reply) -> String {
    reply.value["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
}

fn order(port: u16, seed: &str) -> String {
    wait_until("the saved order", READY, || get(port, "/order").filter(|page| page.contains(seed)))
}

#[test]
#[ignore]
fn a_stack_of_the_older_compose_is_taken_over_with_its_data() {
    let Some(mut fx) = start("next-compose-old") else { return };
    let mut sb = fx.sandbox("takeover");
    let (stack, port, first, second) = (unique("old"), free_port(), unique("first"), unique("second"));
    let file = from_sandbox(&sb.write("old/compose.yaml", &web_api_db(&stack, port, &first)));
    sb.stack_up(&file, &stack).ok();
    order(port, &first);
    let project = as_an_older_ducky_left_it(&mut fx, &mut sb, &stack);
    order(port, &first);
    let before = containers(&fx, &project);

    // The new Compose starts it with another seed: the saved order is still the first one.
    sb.write("old/compose.yaml", &web_api_db(&stack, port, &second));
    let checked = sb.call("sandbox_stack_up", json!({"file": file, "name": stack}), UP).ok();
    assert!(notes(&checked).contains("earlier Docker Compose"), "the check doesn't say it: {}", checked.text);
    let done = sb.call("sandbox_stack_up", json!({"file": file, "name": stack, "revision": checked.value["revision"]}), UP).ok();
    assert!(!order(port, "order-42").contains(&second) && order(port, "order-42").contains(&first), "the volume was made new");
    let after = containers(&fx, &project);
    assert_eq!(after.len(), before.len(), "one container each: {before:?} then {after:?}");
    println!("walls-live: of {} containers {} were kept by Compose {COMPOSE_VERSION}", before.len(), after.iter().filter(|c| before.contains(c)).count());
    // `db` has another command, so at least that one is new, and the answer says so.
    assert!(notes(&done).contains(&format!("Docker Compose {COMPOSE_VERSION}")) && notes(&done).contains("db"), "{}", done.text);

    // Down keeps the volume, and the next start reads it.
    let down = sb.call("sandbox_stack_down", json!({"name": stack}), UP).ok();
    assert!(down.value["kept_volumes"].as_array().is_some_and(|kept| kept.iter().any(|v| v == "orders")), "{}", down.text);
    assert!(containers(&fx, &project).is_empty(), "containers left after down");
    let volume = orders_volume(&sb.chat.conv, &stack);
    assert!(podman(&fx, &["volume", "exists", &volume]).ok(), "{volume} went with down");
    let again = sb.stack_up(&file, &stack).ok();
    assert!(!notes(&again).contains("Made again"), "{}", again.text);
    order(port, &first);
}

#[test]
#[ignore]
fn a_compose_page_project_of_the_older_compose_keeps_its_data() {
    let Some(mut fx) = start("next-compose-page") else { return };
    let mut sb = fx.sandbox("page");
    let (stack, port, first, second) = (unique("page"), free_port(), unique("first"), unique("second"));
    let file = from_sandbox(&sb.write("page/compose.yaml", &web_api_db(&stack, port, &first)));
    sb.compose_apply(&file);
    order(port, &first);
    // The page's own volume is Compose's to make: its hash is what an update must not trip over.
    as_an_older_ducky_left_it(&mut fx, &mut sb, &stack);
    order(port, &first);
    sb.write("page/compose.yaml", &web_api_db(&stack, port, &second));
    sb.compose_apply(&file);
    let chat = format!("label=ducky.chat={}", sb.chat.conv);
    wait_until("db made again by the new Compose", UP, || {
        let db = made_by(&fx, &["--filter", &chat, "--filter", "label=com.docker.compose.service=db"]);
        db.iter().any(|c| c.ends_with(COMPOSE_VERSION)).then_some(())
    });
    assert!(order(port, "order-42").contains(&first), "the page's volume was made new");

    // The update still makes `web` again after `db`: nothing it wanted to start outlives a clear.
    let cleared = sb.call("sandbox_clear", json!({}), UP).ok();
    assert!(cleared.value["containers_failed"].is_null(), "{}", cleared.text);
    std::thread::sleep(Duration::from_secs(10));
    let left = made_by(&fx, &["--all", "--filter", &chat]);
    assert!(left.is_empty(), "started after the clear: {left:?}");
}

/// Three copies that are healthy only after some seconds, and two jobs of the new `jobs` part.
fn with_jobs(stack: &str, token: &str) -> String {
    format!(
        r#"name: {stack}
services:
  keep:
    image: {BUSYBOX}
    command: ["sleep", "3600"]
  worker:
    image: {BUSYBOX}
    command: ["sh", "-c", "sleep 8; touch /tmp/ready; exec sleep 3600"]
    scale: 3
    healthcheck: {{test: ["CMD", "test", "-f", "/tmp/ready"], interval: 1s, timeout: 2s, retries: 60}}
jobs:
  hello:
    image: {BUSYBOX}
    command: ["echo", "{token}"]
    depends_on: [worker]
    triggers: {{manual: true}}
  nightly:
    image: {BUSYBOX}
    command: ["true"]
    triggers: {{schedule: [{{cron: "0 3 * * *"}}]}}
"#
    )
}

#[test]
#[ignore]
fn a_manual_job_waits_for_every_copy_it_needs() {
    let Some(mut fx) = start("next-compose-jobs") else { return };
    let sb = fx.sandbox("jobs");
    let (stack, token) = (unique("jobs"), unique("said"));
    let file = from_sandbox(&sb.write("jobs/compose.yaml", &with_jobs(&stack, &token)));
    let checked = sb.call("sandbox_stack_up", json!({"file": file, "name": stack}), UP).ok();
    assert!(notes(&checked).contains("Job hello: runs when you ask for it.") && notes(&checked).contains("Job nightly: every day 03:00 UTC. It starts by itself only after you turn it on."), "{}", checked.text);
    sb.call("sandbox_stack_up", json!({"file": file, "name": stack, "revision": checked.value["revision"]}), UP).ok();
    let workers = |more: &[&str]| -> Vec<String> {
        let chat = format!("label=ducky.chat={}", sb.chat.conv);
        let mut args = vec!["ps", "--filter", chat.as_str(), "--filter", "label=com.docker.compose.service=worker", "--format", "{{.ID}}"];
        args.extend(more);
        podman(&fx, &args).stdout.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
    };
    let all = wait_until("three workers", READY, || Some(workers(&[])).filter(|all| all.len() == 3));
    // Stopped past the product: `up --wait` has to bring all three back, and wait for each.
    let mut stop = vec!["stop", "--time", "1"];
    stop.extend(all.iter().map(String::as_str));
    assert!(podman(&fx, &stop).ok());
    assert!(workers(&[]).is_empty());

    let started = sb.call("sandbox_stack_job", json!({"stack": stack, "service": "hello", "start_needed": true}), UP).ok();
    let id = started.value["run"]["id"].as_str().unwrap_or_else(|| panic!("no run: {}", started.text)).to_string();
    let run = wait_until("the job's end", UP, || {
        let run = sb.call("sandbox_stack_job", json!({"stack": stack, "job": id}), CALL).ok().value["run"].clone();
        (run["state"] != "running").then_some(run)
    });
    assert!(run["state"] == "done" && run["exit_code"] == 0 && run["output"].as_str().is_some_and(|said| said.contains(&token)), "{run}");
    assert_eq!(workers(&["--filter", "health=healthy"]).len(), 3, "the job ran before every copy was ready");
}

#[test]
#[ignore]
fn the_new_keys_that_open_a_wall_start_nothing() {
    let Some(mut fx) = start("next-compose-refuse") else { return };
    let sb = fx.sandbox("refuse");
    let job = |more: &str| format!("jobs:\n  backup:\n    image: {BUSYBOX}\n{more}");
    let bad: [(&str, String, &str); 6] = [
        ("socket", "    use_api_socket: true\n".into(), "use_api_socket"),
        ("umask", "    umask: '0027'\n".into(), "umask"),
        ("prestart", format!("    pre_start:\n      - image: {BUSYBOX}\n        command: [\"true\"]\n        volumes: [\"/etc:/pc\"]\n"), "pre_start"),
        ("zone", job("    triggers: {schedule: [{cron: \"0 3 * * *\", timezone: Europe/Paris}]}\n"), "timezone"),
        ("jobsocket", job("    use_api_socket: true\n    triggers: {manual: true}\n"), "jobs.backup.use_api_socket"),
        ("remote", "include: [\"oci://docker.io/library/walls-live:1\"]\n".into(), "address"),
    ];
    for (label, extra, says) in bad {
        let stack = unique(label);
        let file = from_sandbox(&sb.write(&format!("{label}/compose.yaml"), &bad_stack(&stack, &extra)));
        let no = sb.stack_up(&file, &stack).refused();
        assert!(no.text.contains(says), "{label}: refused for another reason: {}", no.text);
        assert!(sb.rows(&stack).is_empty(), "{label}: a row was made");
    }
}

mod plain {
    use super::*;

    #[test]
    fn the_older_build_is_not_this_duckys() {
        assert_ne!(OLD, COMPOSE_VERSION);
        let (name, sum) = old_build();
        assert!(name.ends_with(".exe") == cfg!(windows) && sum.len() == 64);
    }

    #[test]
    fn the_jobs_file_is_yaml_with_its_token() {
        let text = with_jobs("shop", "said-1");
        assert!(text.contains(r#"command: ["echo", "said-1"]"#) && text.contains("triggers: {schedule: [{cron:") && !text.contains("{{"), "{text}");
        assert!(UP > Duration::from_secs(60));
    }
}
