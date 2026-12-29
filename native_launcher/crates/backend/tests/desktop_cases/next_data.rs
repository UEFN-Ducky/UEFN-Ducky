//! Live: restore in place, project move, cleanup and start with Ducky (`kept_live_*`).
//!
//!   cargo test -p backend --test desktop_cases -- --ignored next_data::
//!
//! Each case counts the rows in the database file itself, inside the engine. The database is
//! made with a stamp of its own: a volume that was emptied and filled again also has 42
//! orders, but never the same stamp.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::next_builds::*;
use crate::support::*;
use crate::this_pc::SLOWER;

/// Makes the 42 orders when the volume has none, then waits.
const DB: &str = "import sqlite3, time; c = sqlite3.connect('/data/orders.db'); c.execute('CREATE TABLE IF NOT EXISTS orders (id INTEGER PRIMARY KEY, stamp INTEGER)'); n = c.execute('SELECT count(*) FROM orders').fetchone()[0]; t = time.time_ns(); n or c.executemany('INSERT INTO orders VALUES (?, ?)', [(i, t) for i in range(1, 43)]); c.commit(); c.close(); time.sleep(10**8)";
/// Prints `<orders> <stamp>`; opens the file read only.
const COUNT: &str = "import sqlite3; print(*sqlite3.connect('file:/data/orders.db?mode=ro', uri=True).execute('SELECT count(*), min(stamp) FROM orders').fetchone())";
const ADD_ONE: &str = "import sqlite3; c = sqlite3.connect('/data/orders.db'); c.execute('INSERT INTO orders SELECT max(id) + 1, min(stamp) FROM orders'); c.commit()";

/// A shop: `db` with the orders in the volume `data`, and `web` beside it on `port`.
fn shop(b: &Bench, port: u16) -> String {
    let image = b.image("PYTHON_IMAGE");
    // JSON is YAML, and it quotes the program for us.
    json!({
        "services": {
            "db": {"image": image, "init": true, "command": ["python3", "-c", DB], "volumes": ["data:/data"]},
            "web": {"image": image, "init": true, "command": ["python3", "-m", "http.server", "8080"], "ports": [format!("127.0.0.1:{port}:8080")]},
        },
        "volumes": {"data": {}},
    })
    .to_string()
}

/// Starts a shop as the stack `name` and waits for its 42 orders; their stamp.
fn open_shop(b: &Bench, name: &str, port: u16) -> String {
    b.folder(name, &[("compose.yaml", &shop(b, port))]);
    b.stack_up(name, &sandbox_rel(&b.work, &format!("{name}/compose.yaml"))).unwrap();
    let (count, stamp) = wait_for("the 42 orders", READY, || orders(b, name).and_then(|(n, stamp)| if n == 42 { Ok((n, stamp)) } else { Err(format!("{n} orders")) }));
    assert_eq!(count, 42);
    stamp
}

/// `<orders> <stamp>` as [`COUNT`] prints it.
fn counted(said: &str) -> R<(u64, String)> {
    let mut words = said.split_whitespace();
    let count = words.next().and_then(|n| n.parse().ok()).ok_or_else(|| format!("no count in {said:?}"))?;
    Ok((count, words.next().unwrap_or_default().to_string()))
}

/// The orders `db` of the stack `name` sees, and their stamp.
fn orders(b: &Bench, name: &str) -> R<(u64, String)> {
    let (db, _) = b.service(name, "db")?;
    counted(&b.podman(&["exec", &db, "python3", "-c", COUNT])?)
}

/// This chat's volume of the project `name` on the Volumes page: its id and the page's generation.
fn volume(b: &Bench, name: &str) -> R<(String, Value)> {
    let page = page_again(|| b.panel("sandbox_volumes", json!({})))?;
    let mine = page["volumes"].as_array().into_iter().flatten().find(|v| v["owner"]["conv_id"] == b.conv.as_str() && v["owner"]["project"] == name);
    let id = mine.and_then(|v| v["id"].as_str()).ok_or_else(|| format!("{name} has no volume on the page: {page}"))?;
    Ok((id.to_string(), page["generation"].clone()))
}

/// A change made with the page's generation; when another change made it stale, the page is
/// read again, as the person does.
fn with_generation(b: &Bench, name: &str, mut change: impl FnMut(Value) -> R<Value>) -> R<Value> {
    for _ in 0..STALE_LOOKS {
        match change(volume(b, name)?.1) {
            Err(why) if why.contains("stale_generation") => continue,
            done => return done,
        }
    }
    Err("the Volumes page stayed stale".into())
}

/// Backs the shop's volume up as the person does: `db` stopped, the backup, `db` started.
fn back_up(b: &Bench, name: &str) -> String {
    let db = |action: &str| b.change("sandbox_service_action", json!({"service": "db", "project": name, "action": action, "chat_id": b.conv})).unwrap();
    db("stop");
    let (id, _) = volume(b, name).unwrap();
    // The stop's job can end before its container is down: only that refusal is asked again.
    let began = Instant::now();
    let made = wait_for("the backup", READY, || match b.panel("sandbox_backup", json!({"row_id": id, "label": "42 orders"})).and_then(|made| b.settled("sandbox_backup", &made).map(|_| made)) {
        Err(why) if !why.contains("stop the writers first") => panic!("the backup failed after {} s: {why}", began.elapsed().as_secs()),
        made => made,
    });
    db("start");
    let id = [&made["backup_id"], &made["job"]["id"], &made["backup"]["id"], &made["id"]].into_iter().find_map(Value::as_str);
    id.unwrap_or_else(|| panic!("the backup has no id: {made}")).to_string()
}

#[test]
fn kept_cases_are_discoverable() {
    check_cases(include_str!("next_data.rs"), "kept_", 4);
    assert_eq!(counted("42 1798115242\n"), Ok((42, "1798115242".into())));
    assert!(counted("").is_err());
    // Compose reads `$` as a variable and the engine's shell on Windows cuts at a quote.
    for program in [DB, COUNT, ADD_ONE] {
        assert!(!program.contains(['$', '"', '\n']), "{program}");
    }
}

/// 42, 43, 42, 43.
#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn kept_live_a_restore_brings_42_orders_back_and_undo_brings_43() {
    let Some(b) = Bench::start("kept_live_a_restore_brings_42_orders_back_and_undo_brings_43") else { return };
    let stamp = open_shop(&b, "fx-shop", stack_port().unwrap());
    let backup = back_up(&b, "fx-shop");
    let db = wait_for("db back after its backup", READY, || orders(&b, "fx-shop").and_then(|_| b.service("fx-shop", "db"))).0;
    b.podman(&["exec", &db, "python3", "-c", ADD_ONE]).unwrap();
    assert_eq!(orders(&b, "fx-shop").unwrap(), (43, stamp.clone()));
    let web = b.service("fx-shop", "web").unwrap();

    let restore = |id: &str| with_generation(&b, "fx-shop", |generation| b.change("sandbox_restore", json!({"backup_id": id, "generation": generation}))).unwrap();
    let after = |n: u64| wait_for(&format!("{n} orders"), READY, || orders(&b, "fx-shop").and_then(|got| if got == (n, stamp.clone()) { Ok(()) } else { Err(format!("{got:?}")) }));
    let done = restore(&backup);
    after(42);
    // The data of before the restore was kept; going back to it is the undo.
    let before = done["kept_id"].as_str().unwrap_or_else(|| panic!("the restore names no backup to undo it: {done}")).to_string();
    restore(&before);
    after(43);
    assert_eq!(b.service("fx-shop", "web").unwrap(), web, "web doesn't use the volume and was stopped all the same");
}

/// Follows an export or import to its end; its result.
fn moved(b: &Bench, args: Value) -> Value {
    let started = b.panel("sandbox_project_move", args).unwrap();
    let id = started["job"]["id"].as_str().unwrap_or_else(|| panic!("the move made no job: {started}")).to_string();
    wait_for("the move", UP, || {
        let job = b.panel("sandbox_project_move", json!({"action": "status", "project": id}))?["job"].clone();
        match job["state"].as_str() {
            Some("done") => Ok(job["result"].clone()),
            Some("running") => Err(job.to_string()),
            _ => panic!("the move ended badly: {job}"),
        }
    })
}

#[test]
#[ignore = "live: Ducky's backend and two image VMs (the second is set up here), and the network"]
fn kept_live_a_project_moves_to_a_second_data_root() {
    let Some(b) = Bench::start("kept_live_a_project_moves_to_a_second_data_root") else { return };
    let stamp = open_shop(&b, "fx-shop", stack_port().unwrap());
    // Stopped, as before a real move: nothing writes while it is packed. The stack stays known.
    b.change("sandbox_service_action", json!({"service": "db", "project": "fx-shop", "action": "stop", "chat_id": b.conv})).unwrap();
    wait_for("db stopped", READY, || b.service("fx-shop", "db").map_or(Ok(()), |_| Err("still running".into())));
    let file = b.run.root.join("shop.duckyproject");
    let from = format!("{}/fx-shop", b.conv);
    let packed = moved(&b, json!({"action": "export", "project": from, "target": file}));
    assert!(std::fs::metadata(&file).is_ok_and(|m| m.len() > 0), "no file was written: {packed}");

    let other = b.second_root();
    assert_ne!(other.app_data(), b.app_data());
    let inside = other.panel("sandbox_project_move", json!({"action": "inspect", "project": other.conv, "target": file})).unwrap();
    assert_eq!(inside["suggested"], "fx-shop", "the name is free there: {inside}");
    moved(&other, json!({"action": "import", "project": format!("{}/fx-shop", other.conv), "target": file}));

    // Nothing starts by itself; the data is there. Read with a container of this case's own.
    assert!(other.service("fx-shop", "db").is_err(), "the import started the project");
    let (volume, _) = volume(&other, "fx-shop").unwrap();
    let image = other.image("PYTHON_IMAGE");
    let read = |b: &Bench, volume: &str| counted(&b.podman(&["run", "--rm", "--network", "none", "-v", &format!("{volume}:/data"), &image, "python3", "-c", COUNT]).unwrap()).unwrap();
    assert_eq!(read(&other, &volume), (42, stamp.clone()), "the orders on the new VM");
    assert!(other.work.join("fx-shop").join("compose.yaml").is_file(), "the compose file came along");

    // The old one still has its own: a move is a copy until the person deletes it.
    let (kept, _) = self::volume(&b, "fx-shop").unwrap();
    assert_eq!(read(&b, &kept), (42, stamp));
}

/// Makes Ducky's note of when it first saw `id` unused `days` older (the backend is stopped).
fn age(app_data: &Path, id: &str, days: u64) {
    let path = app_data.join("sandbox-schedule.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let bare = id.trim_start_matches("sha256:");
    let seen = saved["unused"].as_object_mut().expect("the note of what is unused").iter_mut().find(|(k, _)| k.trim_start_matches("sha256:") == bare);
    let (_, at) = seen.unwrap_or_else(|| panic!("Ducky didn't note {id} as unused"));
    *at = json!(at.as_u64().expect("a time in seconds") - days * 86_400);
    // At most one cleanup a day: an earlier run's on a shared data folder doesn't count here.
    saved["last"] = Value::Null;
    std::fs::write(&path, saved.to_string()).unwrap();
}

/// About 12 minutes: Ducky's own first look comes 10 minutes after its start, and that look is
/// what this case is about.
#[test]
#[ignore = "live: Ducky's backend and image VM; takes about 12 minutes"]
fn kept_live_cleanup_by_age_takes_an_old_image_and_no_volume() {
    let Some(mut b) = Bench::start("kept_live_cleanup_by_age_takes_an_old_image_and_no_volume") else { return };
    // A volume nobody uses any more: its stack is taken down and its data kept.
    let stamp = open_shop(&b, "fx-shop", stack_port().unwrap());
    let (data, _) = volume(&b, "fx-shop").unwrap();
    b.stack_down("fx-shop").unwrap();
    let base = b.image("PYTHON_IMAGE");
    let image_id = |b: &Bench, tag: &str| {
        let built = b.build(tag, &format!("FROM {base}\nRUN echo {tag} of {} > /which\n", b.run.ns), json!({})).unwrap();
        b.podman(&["image", "inspect", "--format", "{{.Id}}", built["image"].as_str().expect("the built image's name")]).unwrap().trim().to_string()
    };
    let (old, new) = (image_id(&b, "fx-old:1"), image_id(&b, "fx-new:1"));

    let rule = json!({"mode": "age", "days": 14});
    b.undo_in_panel("sandbox_schedule", json!({"action": "set", "rule": {"mode": "off"}}));
    b.panel("sandbox_schedule", json!({"action": "set", "rule": rule})).unwrap();
    // A preview only dates what is unused now: today, so nothing of ours is due.
    let preview = |b: &Bench| b.panel("sandbox_schedule", json!({"action": "preview"})).unwrap();
    assert!(!preview(&b).to_string().contains("fx-old"), "an image unused since today is due");

    // The end of Ducky switches its VM off, and a cleanup never wakes it: started again here,
    // and kept up by a project that runs.
    b.restart(|app_data| age(app_data, &old, 15));
    b.wake();
    open_shop(&b, "fx-awake", stack_port().unwrap());
    // Asked for the whole list, so an engine that doesn't answer is never "the image is gone".
    let there = |b: &Bench, id: &str| b.podman(&["images", "-a", "-q", "--no-trunc"]).map(|all| all.contains(id.trim_start_matches("sha256:")));
    assert_eq!(there(&b, &old), Ok(true), "the old image went before Ducky's first look");
    let page = wait_for("Ducky's own cleanup", Duration::from_secs(20 * 60 * SLOWER), || {
        std::thread::sleep(Duration::from_secs(13));
        if there(&b, &old)? {
            return Err("the old image is still there".into());
        }
        // The record is written once the whole cleanup is over, after the last image is gone.
        let page = b.panel("sandbox_schedule", json!({"action": "get"}))?;
        if page["last"].is_null() { Err("the old image is gone, the cleanup isn't on record yet".into()) } else { Ok(page) }
    });
    assert!(page["last"]["count"].as_u64().is_some_and(|n| n >= 1), "the cleanup isn't on record: {page}");
    assert_eq!(there(&b, &new), Ok(true), "an image unused for minutes went too");
    let left = counted(&b.podman(&["run", "--rm", "--network", "none", "-v", &format!("{data}:/data"), &base, "python3", "-c", COUNT]).unwrap()).unwrap();
    assert_eq!(left, (42, stamp), "the volume lost its data");
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn kept_live_a_listed_project_is_up_after_a_restart() {
    let Some(mut b) = Bench::start("kept_live_a_listed_project_is_up_after_a_restart") else { return };
    let (listed_port, other_port) = (stack_port().unwrap(), stack_port().unwrap());
    let stamp = open_shop(&b, "fx-listed", listed_port);
    open_shop(&b, "fx-other", other_port);
    let project = b.compose_project("fx-listed");
    let on = b.panel("sandbox_autostart", json!({"project": project, "on": true})).unwrap();
    b.undo_in_panel("sandbox_autostart", json!({"project": project, "on": false}));
    let chosen: Vec<&Value> = on["projects"].as_array().into_iter().flatten().filter(|p| p["chat_id"] == b.conv.as_str() && p["on"] == true).collect();
    assert!(chosen.len() == 1 && chosen[0]["name"] == "fx-listed", "{on}");

    // Both are stopped as a switched-off PC leaves them: by the engine, not by the person.
    for stack in ["fx-listed", "fx-other"] {
        for service in ["web", "db"] {
            let (id, _) = b.service(stack, service).unwrap();
            b.podman(&["stop", "-t", "5", &id]).unwrap();
        }
    }
    b.restart(|_| {});
    // A minute after its start Ducky begins, wakes its VM itself and starts the project.
    wait_for("the listed project", READY * 2, || {
        http_get(listed_port, "/")?;
        orders(&b, "fx-listed").and_then(|got| if got == (42, stamp.clone()) { Ok(()) } else { Err(format!("{got:?}")) })
    });
    assert!(b.service("fx-other", "web").is_err(), "a project nobody chose was started too");
}
