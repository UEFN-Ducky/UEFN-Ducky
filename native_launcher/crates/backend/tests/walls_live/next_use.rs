//! Live: a project's budget, file sync and a small model.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_use::
//! ```
//!
//! `WALLS_LIVE_GGUF` (`owner/repository/file.gguf`) names another model than the small default.
//! The model case waits out the 10 idle minutes, so it takes about a quarter of an hour.

use std::fs;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::next_containers::{start, BUSYBOX, CALL, PCS, READY, UP};
use crate::services::{answers, free_port, from_sandbox, get, http, unique, wait_until, Sandbox};
use crate::this_pc::SLOWER;

/// A 135M-parameter chat model, about 100 MB: the smallest that answers in words.
const MODEL: &str = "bartowski/SmolLM2-135M-Instruct-GGUF/SmolLM2-135M-Instruct-Q4_K_M.gguf";
/// The product's idle stop (`models::IDLE`) and its next look.
const IDLE_STOP: Duration = Duration::from_secs(13 * 60);

const FOLDERS: usize = 200;
const FILES_EACH: usize = 100;

fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// The engine's name of the chat's stack (`ducky-<hash>-<stack>`): what a budget is kept under.
#[track_caller]
fn project(sb: &Sandbox, stack: &str) -> String {
    let mine = format!("stack:{}/", sb.chat.conv);
    wait_until(&format!("the row of the stack {stack}"), READY, || {
        sb.rows(stack).iter().find_map(|r| r["id"].as_str()?.strip_prefix(&mine).map(String::from))
    })
}

/// The project budgets; dropping it takes them away again.
struct Budgets<'a>(&'a Sandbox);

impl Budgets<'_> {
    #[track_caller]
    fn set(&self, map: Value) {
        self.0.panel("sandbox_set_budget", json!({"patch": {"sandbox_project_budgets": map}}), CALL).done();
    }
}

impl Drop for Budgets<'_> {
    fn drop(&mut self) {
        let _ = self.0.panel("sandbox_set_budget", json!({"patch": {"sandbox_project_budgets": {}}}), CALL);
    }
}

/// A service that holds about `mb` MB of real memory and serves a page on `port`.
fn holder(name: &str, port: u16, mb: u32) -> String {
    let script = format!(
        "mkdir -p /www; echo up > /www/index.html; awk 'BEGIN {{ b = sprintf(\"%1048576s\", \"\"); for (i = 0; i < {mb}; i++) a[i] = b i; system(\"sleep 3600\") }}' & exec httpd -f -p 80 -h /www"
    );
    // A JSON string is a YAML string.
    format!("  {name}:\n    image: {BUSYBOX}\n    ports: [\"{port}:80\"]\n    command: [\"sh\", \"-c\", {}]\n", Value::String(script))
}

#[test]
#[ignore]
fn a_project_over_its_budget_loses_its_newest_container_only() {
    let Some(mut fx) = start("next-budget") else { return };
    let sb = fx.sandbox("budget");
    let (shop, blog) = (unique("shop"), unique("blog"));
    let (first, second, other) = (free_port(), free_port(), free_port());
    for (stack, services) in [(&shop, holder("first", first, 300) + &holder("second", second, 300)), (&blog, holder("other", other, 300))] {
        let file = from_sandbox(&sb.write(&format!("{stack}/compose.yaml"), &format!("name: {stack}\nservices:\n{services}")));
        sb.stack_up(&file, stack).ok();
    }
    let up = |port: u16| get(port, "/").is_some_and(|page| page.trim() == "up");
    wait_until("the three services", READY, || (up(first) && up(second) && up(other)).then_some(()));

    // The newest is the one that started last: `second`, started again some seconds later.
    std::thread::sleep(Duration::from_secs(5));
    let row = wait_until("the row of second", READY, || {
        sb.rows(&shop).iter().filter(|r| r["name"].as_str().is_some_and(|n| n.contains("second"))).find_map(|r| r["id"].as_str().map(String::from))
    });
    sb.act_done(&row, "restart");
    wait_until("second after its restart", READY, || up(second).then_some(()));

    // 600 MB are in use: over half a GB together, under it without the newest.
    let budgets = Budgets(&sb);
    let shop_project = project(&sb, &shop);
    budgets.set(json!({(shop_project): {"memory_gb": 0.5, "cores": 0}}));
    wait_until("the newest container being stopped", READY * 2, || (!answers(local(second))).then_some(()));
    // Long enough for more looks of the watchdog: nothing else may go.
    let settled = Instant::now();
    while settled.elapsed() < Duration::from_secs(45) {
        assert!(up(first), "the project's older container was stopped too");
        assert!(up(other), "a container of another project was stopped");
        std::thread::sleep(Duration::from_secs(5));
    }
    wait_until("the row saying why", READY, || sb.rows(&shop).iter().any(|r| r.to_string().contains("over its memory budget")).then_some(()));
}

/// Counts and reads the files, writes what it took, edits one file, then serves everything.
/// It lies in the measured folder itself, so nothing in it goes through Compose.
const MEASURE: &str = r#"read a rest < /proc/uptime
n=$(find /app/files -type f -size -2 | wc -l)
read b rest < /proc/uptime
find /app/files -type f -exec cat {} + | wc -c > /dev/null
read c rest < /proc/uptime
echo "$TOKEN" > /app/files/1/1.txt
mkdir -p /www
ln -s /app /www/app
echo "$n $a $b $c" > /www/new
mv /www/new /www/result
exec httpd -f -p 80 -h /www
"#;

/// `files, seconds to list, seconds to read` from [`MEASURE`]'s line.
fn measured(line: &str) -> Option<(usize, f64, f64)> {
    let mut words = line.split_whitespace();
    let files = words.next()?.parse().ok()?;
    let mut time = || words.next()?.parse::<f64>().ok();
    let (a, b, c) = (time()?, time()?, time()?);
    Some((files, b - a, c - b))
}

/// The folder's sync; dropping it ends the sync (the PC's files stay).
struct Synced<'a> {
    sb: &'a Sandbox,
    folder: String,
}

impl Synced<'_> {
    fn ask(&self, action: &str) -> Value {
        json!({"action": action, "folder": self.folder, "chat_id": self.sb.chat.conv})
    }
    /// This folder's row.
    #[track_caller]
    fn row(&self) -> Value {
        let list = self.sb.panel("sandbox_sync", self.ask("list"), CALL).done();
        list.value["folders"].as_array().into_iter().flatten().find(|r| r["folder"] == self.folder.as_str()).cloned().unwrap_or_else(|| panic!("the folder is not in the list: {}", list.text))
    }
}

impl Drop for Synced<'_> {
    fn drop(&mut self) {
        let _ = self.sb.panel("sandbox_sync", self.ask("remove"), UP);
    }
}

#[test]
#[ignore]
fn twenty_thousand_files_sync_and_edits_go_both_ways() {
    let Some(mut fx) = start("next-sync") else { return };
    let sb = fx.sandbox("sync");
    let folder = sb.work.join("web/big");
    for d in 0..FOLDERS {
        let dir = folder.join("files").join(d.to_string());
        fs::create_dir_all(&dir).unwrap();
        for f in 0..FILES_EACH {
            fs::write(dir.join(format!("{f}.txt")), format!("file {d}/{f}\n")).unwrap();
        }
    }
    sb.write("web/big/measure.sh", MEASURE);

    // The same stack twice: on the VM's mount of the PC's folder, then on the synced copy.
    let measure = |stack: &str, token: &str, port: u16| {
        let file = format!("name: {stack}\nservices:\n  web:\n    image: {BUSYBOX}\n    environment: {{TOKEN: \"{token}\"}}\n    volumes: [\"./big:/app\"]\n    ports: [\"{port}:80\"]\n    command: [\"sh\", \"/app/measure.sh\"]\n");
        let file = from_sandbox(&sb.write("web/compose.yaml", &file));
        sb.stack_up(&file, stack).ok();
        let line = wait_until(&format!("the measure of {stack}"), UP, || get(port, "/result"));
        let (files, list, read) = measured(&line).unwrap_or_else(|| panic!("not a measure: {line}"));
        assert_eq!(files, FOLDERS * FILES_EACH, "the container does not see every file");
        (list, read)
    };
    let edited = folder.join("files/1/1.txt");
    let (stack, token) = (unique("mount"), unique("edit"));
    let mount = measure(&stack, &token, free_port());
    sb.call("sandbox_stack_down", json!({"name": stack}), UP).ok();

    let sync = Synced { sb: &sb, folder: from_sandbox("web/big") };
    let began = Instant::now();
    sb.panel("sandbox_sync", sync.ask("add"), UP).done();
    let row = wait_until("the first copy", UP, || {
        let row = sync.row();
        assert_ne!(row["state"], "problem", "the sync has a problem: {row}");
        (row["state"] == "watching").then_some(row)
    });
    let filled = began.elapsed().as_secs_f64();
    assert!(row["files"].as_u64().is_some_and(|n| n >= (FOLDERS * FILES_EACH) as u64), "not every file was copied: {row}");

    let (stack, token, port) = (unique("synced"), unique("edit"), free_port());
    let synced = measure(&stack, &token, port);
    // Else the second number is the mount's again.
    wait_until("the container using the synced copy", READY, || sync.row()["used_by"].as_array().is_some_and(|u| !u.is_empty()).then_some(()));
    let files = FOLDERS * FILES_EACH;
    println!("walls-live: list {files} files: mount {:.1} s, synced {:.1} s", mount.0, synced.0);
    println!("walls-live: read {files} files: mount {:.1} s, synced {:.1} s; the first copy took {filled:.1} s", mount.1, synced.1);

    // The container's edit reaches the PC, and the PC's reaches the container.
    let began = Instant::now();
    wait_until("the container's edit on the PC", READY, || fs::read_to_string(&edited).ok().filter(|text| text.contains(&token)));
    let mine = unique("from-the-pc");
    fs::write(folder.join("files/0/0.txt"), &mine).unwrap();
    wait_until("the PC's edit in the container", READY, || get(port, "/app/files/0/0.txt").filter(|text| text.contains(&mine)));
    println!("walls-live: an edit on each side arrived within {:.1} s", began.elapsed().as_secs_f64());
    assert!(sync.row()["conflicts"].as_array().is_none_or(Vec::is_empty), "two edits of two files became a conflict: {}", sync.row());
}

/// A downloaded model; dropping it stops it and deletes its file.
struct Model<'a> {
    sb: &'a Sandbox,
    id: String,
}

impl Model<'_> {
    fn call(&self, action: &str, args: Value, limit: Duration) -> crate::services::Reply {
        self.sb.panel("sandbox_models", json!({"action": action, "args": args}), limit)
    }
    /// The list's answer and this model's state; a failure ends the case with its reason.
    #[track_caller]
    fn list(&self) -> (Value, String) {
        let list = self.call("list", json!({}), CALL).done().value;
        let row = list["models"].as_array().into_iter().flatten().find(|m| m["id"] == self.id.as_str()).cloned().unwrap_or(Value::Null);
        assert!(row["error"].is_null(), "{}: {}", self.id, row["error"]);
        let state = row["state"].as_str().unwrap_or_default().to_string();
        (list, state)
    }
    #[track_caller]
    fn wait(&self, state: &str, limit: Duration) -> Value {
        wait_until(&format!("the model {state}"), limit, || {
            let (list, now) = self.list();
            (now == state).then_some(list)
        })
    }
}

impl Drop for Model<'_> {
    fn drop(&mut self) {
        let _ = self.call("cancel", json!({"id": self.id}), CALL);
        let _ = self.call("remove", json!({"id": self.id}), UP);
    }
}

#[test]
#[ignore]
fn a_small_model_answers_and_stops_when_idle() {
    let Some(mut fx) = start("next-model") else { return };
    let sb = fx.sandbox("model");
    let id = std::env::var("WALLS_LIVE_GGUF").unwrap_or_else(|_| MODEL.into());
    let (repo, file) = id.rsplit_once('/').expect("owner/repository/file.gguf");
    let (repo, file) = (repo.to_string(), file.to_string());
    let model = Model { sb: &sb, id };
    model.call("download", json!({"repo": repo, "file": file}), UP).done();
    model.wait("stopped", UP);
    model.call("start", json!({"id": model.id}), UP).done();
    let list = model.wait("running", UP);

    // As a program calls it: with the key an answer, without it 401 and no word of the model.
    let address = list["address"].as_str().expect("an address");
    let port: u16 = address.strip_prefix("http://127.0.0.1:").and_then(|rest| rest.split('/').next()).and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("not an address of this PC: {address}"));
    let key = list["key"].as_str().filter(|key| !key.is_empty()).expect("a key");
    let body = json!({"model": model.id, "max_tokens": 32, "messages": [{"role": "user", "content": "Say hello."}]}).to_string();
    let ask = |more: &[(&str, String)]| {
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        headers.extend_from_slice(more);
        http(local(port), "POST", "/v1/chat/completions", &headers, &body, Duration::from_secs(300 * SLOWER)).expect("the model's address answers")
    };
    let refused = ask(&[]);
    assert_eq!(refused.status, 401, "a call without the key: {}", refused.body);
    let answer = ask(&[("Authorization", format!("Bearer {key}"))]);
    assert_eq!(answer.status, 200, "{}", answer.body);
    let said: Value = serde_json::from_str(&answer.body).unwrap_or(Value::Null);
    let text = said["choices"][0]["message"]["content"].as_str().unwrap_or_default().trim().to_string();
    assert!(!text.is_empty(), "the model answered without a word: {}", answer.body);
    println!("walls-live: the model said: {text}");

    // Nobody asks it any more: it stops by itself, and not at once.
    let quiet = Instant::now();
    std::thread::sleep(Duration::from_secs(60));
    assert_eq!(model.list().1, "running", "the model stopped after one idle minute");
    model.wait("stopped", IDLE_STOP);
    println!("walls-live: the idle model stopped after {:.0} s", quiet.elapsed().as_secs_f64());
}

mod plain {
    use super::*;
    use crate::support::Host;

    #[test]
    fn a_measure_is_two_spans_of_one_clock() {
        let (files, list, read) = measured("20000 100.50 109.60 112.10\n").unwrap();
        assert_eq!(files, 20_000);
        assert!((list - 9.1).abs() < 1e-6 && (read - 2.5).abs() < 1e-6, "{list} {read}");
        assert!(measured("20000 100.5").is_none() && measured("").is_none());
    }

    #[test]
    fn the_services_command_is_one_yaml_string() {
        let text = holder("web", 61000, 300);
        let command = text.lines().find_map(|l| l.trim().strip_prefix("command: ")).unwrap();
        let words: Vec<String> = serde_json::from_str(command).expect("a JSON list is a YAML list");
        assert!(words[2].contains("i < 300") && !words[2].contains('$'), "Compose would fill in a $: {}", words[2]);
    }

    #[test]
    fn the_cases_run_where_the_features_are() {
        assert_eq!(PCS, [Host::Windows, Host::Linux, Host::MacOs]);
    }
}
