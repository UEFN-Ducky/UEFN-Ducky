//! Live: copy in, publish, shells and the box's OS.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_containers::
//! ```
//!
//! Each case runs in a [`Fixture`]: its chat's sandbox, containers and volumes go when it
//! drops, also after a failure. What a case believes is what the container answers over HTTP
//! or prints, never the tool's own "ok". The helpers here serve the other `next_*` modules.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::busy;
use crate::services::{answers, free_port, from_sandbox, get, lan_ip, unique, wait_until, Answer, Fixture, Reply, Sandbox};
use crate::support::{self, Canary, Host, Transcript};
use crate::this_pc::{self, SLOWER};

pub const BUSYBOX: &str = "busybox:1.36";
/// Its `wget` speaks HTTPS and its `nc` has `-z`.
pub const ALPINE: &str = "alpine:3.20";

/// One call that answers at once.
pub const CALL: Duration = Duration::from_secs(120 * SLOWER);
/// A first pull, build or VM wake.
pub const UP: Duration = Duration::from_secs(15 * 60 * SLOWER);
/// From a successful call to the thing answering, or being gone.
pub const READY: Duration = Duration::from_secs(180 * SLOWER);

/// Where the newer sets run. A case about what only one system has (WSL) names its own.
pub const PCS: &[Host] = &[Host::Windows, Host::Linux, Host::MacOs];

/// The case's fixture, or None (printed) on a host it does not run on.
pub fn start(label: &str) -> Option<Fixture> {
    support::host_or_skip(PCS)?;
    let fixture = Fixture::start(label)?;
    this_pc::keychain(&fixture.root.home());
    Some(fixture)
}

/// Ducky's data folder of the fixture's backend.
pub fn app_data(fx: &Fixture) -> PathBuf {
    crate::can::vm_data().map(|data| data.join("UEFN-Ducky")).unwrap_or_else(|| fx.root.app_data())
}

/// Podman of the fixture's own machine, called as the product calls it, past the product.
pub fn podman(fx: &Fixture, args: &[&str]) -> Transcript {
    use backend::sandbox::vm::engine::{self, Os};
    let (os, paths) = (Os::current(), engine_paths(fx));
    let mut cmd = engine::podman(os, &paths, &engine::machine_for(os, &paths)).command(args);
    let ran = support::run_with_timeout(&mut cmd, UP).unwrap_or_else(|why| panic!("walls-live: podman {args:?} did not start: {why}"));
    eprintln!("{}", ran.text());
    ran
}

pub fn engine_paths(fx: &Fixture) -> backend::sandbox::vm::engine::Paths {
    let data = app_data(fx);
    backend::sandbox::vm::engine::Paths { tools_root: data.join("tools").join("sandbox"), app_data: data, lima_home: backend::sandbox::vm::macos::lima_home() }
}

/// `sandbox_run` in `image`, called again while the VM is still waking.
pub fn run_in(sb: &Sandbox, image: &str, command: &str) -> Reply {
    busy::again_while_busy(|| sb.call("sandbox_run", json!({"command": command, "image": image}), UP), |reply| busy::says_busy(&reply.text))
}

/// The id of the container row named `name`.
#[track_caller]
pub fn row(sb: &Sandbox, name: &str) -> String {
    wait_until(&format!("the row of {name}"), READY, || {
        sb.rows(name).into_iter().find(|r| r["kind"] == "container" && r["id"].is_string()).and_then(|r| r["id"].as_str().map(String::from))
    })
}

/// Makes and starts a container the way the Run image page does; `more` adds fields to its
/// spec. The row's id.
#[track_caller]
pub fn container(sb: &Sandbox, name: &str, image: &str, script: &str, more: Value) -> String {
    let mut spec = json!({"name": name, "image": image, "command": ["sh", "-c", script], "chat_id": sb.chat.conv});
    for (key, value) in more.as_object().into_iter().flatten() {
        spec[key] = value.clone();
    }
    let made = sb.panel("sandbox_container_create", json!([spec, sb.generation()]), UP).done();
    sb.wait_job(&made, &format!("the create of {name}"));
    let id = row(sb, name);
    sb.act_done(&id, "start");
    id
}

/// The first value under any of `keys`, anywhere in `value`.
pub fn field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    match value {
        Value::Object(map) => keys.iter().find_map(|k| map.get(*k).filter(|v| !v.is_null())).or_else(|| map.values().find_map(|v| field(v, keys))),
        Value::Array(items) => items.iter().find_map(|v| field(v, keys)),
        _ => None,
    }
}

/// The port on this PC an answer names: its own field, else the number after `127.0.0.1:`.
pub fn pc_port(reply: &Value) -> Option<u16> {
    let named = field(reply, &["pc_port", "host_port"]).and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok());
    named.or_else(|| {
        let text = reply.to_string();
        let digits: String = text.split_once("127.0.0.1:")?.1.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    })
}

/// Whether os-release text is the system `id`: its `ID=` line, not a word somewhere in it.
fn is_os(release: &str, id: &str) -> bool {
    release.lines().filter_map(|l| l.trim().strip_prefix("ID=")).any(|v| v.trim_matches('"') == id)
}

#[test]
#[ignore]
fn a_copied_file_reads_back_in_the_container() {
    let Some(mut fx) = start("next-copy") else { return };
    let sb = fx.sandbox("copy");
    let (name, port) = (unique("copy"), free_port());
    let id = container(&sb, &name, BUSYBOX, "exec httpd -f -p 80 -h /", json!({"ports": [{"guest_port": 80, "host_port": port}]}));

    // An agent, from its sandbox.
    let token = unique("agent-file");
    let path = from_sandbox(&sb.write("copy/app.conf", &token));
    sb.call("sandbox_copy_in", json!({"name": name, "path": path, "target": "/etc/app.conf"}), CALL).ok();
    let read = wait_until("the agent's file in the container", READY, || get(port, "/etc/app.conf"));
    assert_eq!(read, token, "the container reads another text than the agent's file");

    // The person, from anywhere on the PC.
    let mine = Canary::plant(&fx.root, "person.txt").unwrap();
    let sent = json!({"row_id": id, "direction": "in", "host_path": mine.path, "guest_path": "/etc/person.txt"});
    sb.panel("sandbox_transfer", sent, CALL).done();
    let read = wait_until("the person's file in the container", READY, || get(port, "/etc/person.txt"));
    assert_eq!(read, mine.token());

    // That same file is outside the agent's sandbox: refused, and nothing arrives.
    let refused = sb.call("sandbox_copy_in", json!({"name": name, "path": mine.path, "target": "/etc/stolen.txt"}), CALL).refused();
    assert!(!mine.leaked_into(&refused.text), "the refusal shows the file: {}", refused.text);
    assert!(get(port, "/etc/stolen.txt").is_none(), "a file outside the sandbox reached the container");
}

#[test]
#[ignore]
fn a_running_containers_port_opens_on_this_pc_only() {
    let Some(mut fx) = start("next-publish") else { return };
    let sb = fx.sandbox("publish");
    let (name, token) = (unique("pub"), unique("page"));
    // No port at create, and a server that listens inside the container's loopback only.
    let serve = format!("mkdir -p /www; echo {token} > /www/index.html; exec httpd -f -p 127.0.0.1:8080 -h /www");
    let id = container(&sb, &name, BUSYBOX, &serve, json!({}));

    let publish = || sb.call("sandbox_publish", json!({"name": name, "port": 8080}), CALL);
    let port_of = |reply: &Reply| pc_port(&reply.value).unwrap_or_else(|| panic!("sandbox_publish named no port on this PC: {}", reply.text));
    let port = port_of(&publish().ok());
    wait_until("the published port answering", READY, || get(port, "/").filter(|page| page.contains(&token)));
    assert_eq!(port_of(&publish().ok()), port, "asking twice opened a second port");
    match lan_ip() {
        Some(ip) => assert!(!answers(SocketAddr::new(ip, port)), "the published port answers on the home network ({ip}:{port})"),
        None => eprintln!("walls-live: this PC has no LAN address; the LAN half did not run"),
    }
    // Nothing listens on 81: said, not opened.
    sb.call("sandbox_publish", json!({"name": name, "port": 81}), CALL).refused();

    sb.act_done(&id, "stop");
    wait_until("the port closing with its container", READY, || (!answers(SocketAddr::from(([127, 0, 0, 1], port)))).then_some(()));
}

#[test]
#[ignore]
fn a_debug_shell_opens_beside_an_image_without_a_shell() {
    let Some(mut fx) = start("next-debug") else { return };
    let sb = fx.sandbox("debug");
    let (stack, token) = (unique("bare"), unique("marker"));
    sb.write("bare/marker.txt", &token);
    // One static binary and one file: no /bin, no sh.
    sb.write("bare/Dockerfile", "FROM busybox:1.36-musl AS tools\nFROM scratch\nCOPY --from=tools /bin/busybox /busybox\nCOPY marker.txt /marker.txt\nCMD [\"/busybox\", \"sleep\", \"3600\"]\n");
    // A stack an agent starts builds nothing: the image first, then its name in the file.
    sb.call("sandbox_image_build", json!({"context": from_sandbox("bare"), "tag": "bare:1"}), UP).ok();
    let file = from_sandbox(&sb.write("bare/compose.yaml", &format!("name: {stack}\nservices:\n  app:\n    image: bare:1\n")));
    sb.stack_up(&file, &stack).ok();

    let service = format!("{stack}/app");
    let debug = |command: &str| sb.call("sandbox_debug", json!({"name": service, "command": command}), UP);
    let seen = wait_until("the debug shell beside the service", READY, || Some(debug("ls /proc/1/root; cat /proc/1/root/marker.txt")).filter(|r| r.answer == Answer::Ok));
    assert!(seen.out().contains("busybox") && seen.out().contains(&token), "the container's own files don't show under /proc/1/root: {}", seen.text);
    // Beside it with no added right: none of the three such a helper would be tempted to ask for.
    let caps = debug("grep CapEff /proc/self/status").ok().out();
    let bits = caps.split_whitespace().find_map(|w| u64::from_str_radix(w, 16).ok().filter(|_| w.len() == 16)).unwrap_or_else(|| panic!("no CapEff line: {caps}"));
    assert_eq!(bits & (1 << 21 | 1 << 12 | 1 << 19), 0, "the debug shell holds SYS_ADMIN, NET_ADMIN or SYS_PTRACE: {caps}");
}

#[test]
#[ignore]
fn a_sandbox_runs_as_each_of_the_four_systems() {
    let Some(mut fx) = start("next-os") else { return };
    let mut wrong = Vec::new();
    for id in ["debian", "ubuntu", "fedora", "alpine"] {
        let sb = fx.sandbox(id);
        let began = Instant::now();
        sb.call("sandbox_os", json!({"os": id}), CALL).ok();
        // The system's image is built the first time; until then a run says it is being set up.
        let mut last = String::new();
        while began.elapsed() < UP {
            last = sb.call("sandbox_run", json!({"command": "cat /etc/os-release"}), UP).text;
            if is_os(&last.replace("\\n", "\n").replace("\\\"", "\""), id) || !(busy::says_busy(&last) || last.contains("set up") || last.contains("setting up")) {
                break;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
        // Back to this PC before anything is judged: the choice outlives a cleared sandbox.
        let _ = sb.call("sandbox_os", json!({"os": "pc"}), CALL);
        eprintln!("walls-live: {id} answered after {:.0} s", began.elapsed().as_secs_f64());
        if !is_os(&last.replace("\\n", "\n").replace("\\\"", "\""), id) {
            wrong.push(format!("{id}: {last}"));
        }
    }
    assert!(wrong.is_empty(), "not the chosen system:\n{}", wrong.join("\n"));
}

/// A value that every careless way of passing it on breaks: a space, both quotes, a line break.
const ODD: &str = "two words, a \"quote\", it's\nthe next line";

/// A script that serves what it finds in each of `names` (a variable, or a file by its path) on
/// port 80, and no page for one that is not there. Nothing of it goes to the container's log.
fn serve_values(names: &[&str]) -> String {
    let pages: String = names
        .iter()
        .enumerate()
        .map(|(i, name)| match name.starts_with('/') {
            true => format!("[ -f {name} ] && cat {name} > /www/{i}; "),
            false => format!("[ -n \"${{{name}+set}}\" ] && printf %s \"${name}\" > /www/{i}; "),
        })
        .collect();
    format!("mkdir -p /www; {pages}echo ready > /www/ready; exec httpd -f -p 80 -h /www")
}

/// Compares what [`serve_values`] serves on `port` with what was given, name by name.
#[track_caller]
fn has_values(port: u16, given: &[(&str, &str)]) {
    wait_until("the container's values", READY, || get(port, "/ready"));
    for (i, (name, value)) in given.iter().enumerate() {
        let found = get(port, &format!("/{i}")).unwrap_or_else(|| panic!("{name} is not set in the container"));
        assert_eq!(found, *value, "{name} has another value in the container");
    }
}

/// A throwaway key, saved as the run form saves one; dropping it takes it out of this PC's
/// credential store again.
struct SavedKey<'a> {
    sb: &'a Sandbox,
    name: String,
    value: String,
}

impl<'a> SavedKey<'a> {
    #[track_caller]
    fn save(sb: &'a Sandbox, name: String) -> Self {
        let key = Self { sb, name, value: unique("throwaway-key") };
        sb.panel("sandbox_build_secrets", json!({"action": "add", "name": key.name, "value": key.value}), CALL).done();
        key
    }
}

impl Drop for SavedKey<'_> {
    fn drop(&mut self) {
        let gone = self.sb.panel("sandbox_build_secrets", json!({"action": "remove", "name": self.name}), CALL);
        if gone.answer != Answer::Ok {
            eprintln!("walls-live: the throwaway key {} is still saved: {}", self.name, gone.text);
        }
    }
}

/// The files under `dir` that hold `text`. The VM's own folder and the downloaded tools are
/// left out: the engine has to keep a container's variables, Ducky's records don't.
fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    const LARGEST: u64 = 64 << 20;
    let (mut found, mut todo) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            match entry.file_type() {
                Ok(t) if t.is_dir() && !["vm", "tools"].iter().any(|skip| name == *skip) => todo.push(path),
                Ok(t) if t.is_file() && entry.metadata().is_ok_and(|m| m.len() <= LARGEST) => {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    if bytes.windows(text.len()).any(|w| w == text.as_bytes()) {
                        found.push(path);
                    }
                }
                _ => {}
            }
        }
    }
    found
}

/// The key's value stands in nothing Ducky shows of the container `id`, and in no file it keeps.
#[track_caller]
fn never_shown(fx: &Fixture, sb: &Sandbox, id: &str, key: &str) {
    let shown = [
        ("the rows", sb.panel("sandbox_rows", json!({"limit": 500}), CALL)),
        ("the jobs", sb.panel("sandbox_jobs", json!(["", 100]), CALL)),
        ("Inspect", sb.panel("sandbox_inspect", json!([id]), CALL)),
        ("the log", sb.panel("sandbox_logs", json!({"row_id": id}), CALL)),
        ("the diagnostics", sb.panel("sandbox_diagnostic_preview", json!({}), CALL)),
    ];
    for (what, reply) in shown {
        assert_ne!(reply.answer, Answer::Broken, "{what} can't be read, so nothing is proved: {}", reply.text);
        assert!(!reply.text.contains(key), "{what} shows the saved key");
    }
    // The stacks' records lie in the VM's folder, which the search of the data folder leaves out.
    for dir in [app_data(fx), app_data(fx).join("vm").join("stacks"), sb.folder.clone()] {
        let files = files_with(&dir, key);
        assert!(files.is_empty(), "the saved key stands in {files:?}");
    }
}

#[test]
#[ignore]
fn smoke_a_container_has_its_variables() {
    let Some(mut fx) = start("smoke-env") else { return };
    let sb = fx.sandbox("env");
    let (name, port) = (unique("env"), free_port());
    let given = [("GREETING", "hello"), ("ODD_VALUE", ODD)];
    let more = json!({"env": {"GREETING": "hello", "ODD_VALUE": ODD}, "ports": [{"guest_port": 80, "host_port": port}]});
    container(&sb, &name, BUSYBOX, &serve_values(&["GREETING", "ODD_VALUE"]), more);
    has_values(port, &given);
}

#[test]
#[ignore]
fn next_a_saved_key_reaches_the_container() {
    let Some(mut fx) = start("next-key") else { return };
    let sb = fx.sandbox("key");
    let (name, port) = (unique("key"), free_port());
    // `<project>.<NAME>`, as the form's `secretRef` makes it; this name needs no change for it.
    let project = format!("walls{}", std::process::id());
    let key = SavedKey::save(&sb, format!("{project}.API_KEY"));
    let more = json!({"project": project, "env": {"GREETING": "hello"}, "secrets": {"API_KEY": key.name}, "ports": [{"guest_port": 80, "host_port": port}]});
    let id = container(&sb, &name, BUSYBOX, &serve_values(&["GREETING", "API_KEY"]), more);
    has_values(port, &[("GREETING", "hello"), ("API_KEY", key.value.as_str())]);
    never_shown(&fx, &sb, &id, &key.value);
    // The settings the edit dialog opens with name the reference, never the value.
    let settings = sb.panel("sandbox_container_edit", json!({"row_id": id, "spec": null, "generation": 0}), CALL).done();
    assert!(settings.text.contains(&key.name) && !settings.text.contains(&key.value), "the container's settings: {}", settings.text.replace(&key.value, "<THE KEY>"));
}

#[test]
#[ignore]
fn next_a_stack_service_has_its_variables_and_its_saved_key() {
    let Some(mut fx) = start("next-stack-key") else { return };
    let sb = fx.sandbox("stack-key");
    let odd = Value::String(ODD.into());
    let service = |stack: &str, port: u16, names: &[&str], rest: &str| {
        // Compose fills in a single `$`; a JSON string is a YAML string.
        let script = Value::String(serve_values(names).replace('$', "$$"));
        format!("name: {stack}\nservices:\n  app:\n    image: {BUSYBOX}\n    environment:\n      GREETING: hello\n      ODD_VALUE: {odd}\n    ports: [\"{port}:80\"]\n    command: [\"sh\", \"-c\", {script}]\n{rest}")
    };
    // The variables alone first: a key that can't be given must not hide them.
    let (plain, port) = (unique("vars"), free_port());
    let file = from_sandbox(&sb.write("vars/compose.yaml", &service(&plain, port, &["GREETING", "ODD_VALUE"], "")));
    sb.compose_apply(&file);
    has_values(port, &[("GREETING", "hello"), ("ODD_VALUE", ODD)]);

    // A stack names a saved key with `environment` and finds it as a file. A short stack name:
    // the product cuts a long project off in the name a key is saved under.
    let (stack, port) = (format!("key{}", std::process::id()), free_port());
    let variable = format!("WALLS_KEY_{}", std::process::id());
    let rest = format!("    secrets: [api_key]\nsecrets:\n  api_key:\n    environment: {variable}\n");
    let file = from_sandbox(&sb.write("withkey/compose.yaml", &service(&stack, port, &["GREETING", "/run/secrets/api_key"], &rest)));
    // `<compose project>.<NAME>`, as the run form saves it with this stack selected.
    let reference = format!("{}.{variable}", backend::sandbox::vm::stacks::project_name(&sb.chat.conv, &stack));

    // Saved for no project: no stack's key. The refusal says the name it needs, not the value.
    let stray = SavedKey::save(&sb, variable.clone());
    let refused = sb.stack_up(&file, &stack).refused();
    assert_eq!(refused.value["code"], "secret_missing", "refused for another reason: {}", refused.text);
    assert!(refused.text.contains(&reference) && !refused.text.contains(&stray.value), "the refusal: {}", refused.text.replace(&stray.value, "<THE KEY>"));

    // Both are saved now, with two values: the service gets its project's.
    let key = SavedKey::save(&sb, reference);
    sb.compose_apply(&file);
    has_values(port, &[("GREETING", "hello"), ("/run/secrets/api_key", key.value.as_str())]);
    let id = wait_until("the service's row", READY, || {
        sb.rows(&stack).iter().filter(|r| r["kind"] != "stack" && r["name"].as_str().is_some_and(|n| n.contains("app"))).find_map(|r| r["id"].as_str().map(String::from))
    });
    never_shown(&fx, &sb, &id, &key.value);
}

mod plain {
    use super::*;

    #[test]
    fn a_value_that_is_not_there_gets_no_page() {
        let text = serve_values(&["GREETING", "/run/secrets/api_key"]);
        assert!(text.contains(r#"[ -n "${GREETING+set}" ] && printf %s "$GREETING" > /www/0;"#), "{text}");
        assert!(text.contains("[ -f /run/secrets/api_key ] && cat /run/secrets/api_key > /www/1;"), "{text}");
        assert!([' ', '"', '\'', '\n'].iter().all(|c| ODD.contains(*c)));
    }

    #[test]
    fn a_key_in_a_record_is_found_and_the_vms_own_folder_is_left_out() {
        let root = support::DataRoot::new("key-scan").unwrap();
        for file in ["records/containers.json", "vm/disk.img"] {
            let path = root.outside().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, r#"{"env": "throwaway-key-1"}"#).unwrap();
        }
        assert_eq!(files_with(&root.outside(), "throwaway-key-1"), [root.outside().join("records").join("containers.json")]);
        assert!(files_with(&root.outside(), "throwaway-key-2").is_empty());
    }

    #[test]
    fn the_port_on_this_pc_is_read_and_never_the_containers_own() {
        assert_eq!(pc_port(&json!({"ok": true, "port": 8080, "pc_port": 49213})), Some(49213));
        assert_eq!(pc_port(&json!({"ports": [{"port": 8080, "pc_port": null}, {"port": 81, "pc_port": 5000}]})), Some(5000));
        assert_eq!(pc_port(&json!({"port": 8080, "url": "http://127.0.0.1:49213/"})), Some(49213));
        assert_eq!(pc_port(&json!({"port": 8080})), None, "the container's port is not one of this PC");
    }

    #[test]
    fn the_system_is_its_id_line() {
        assert!(is_os("NAME=\"Alpine Linux\"\nID=alpine\n", "alpine") && is_os("ID=\"fedora\"", "fedora"));
        assert!(!is_os("ID=ubuntu\nID_LIKE=debian\n", "debian"), "Ubuntu is not Debian");
    }
}
