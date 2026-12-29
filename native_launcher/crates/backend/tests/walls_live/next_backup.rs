//! Live: a volume's backup by the clock.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_backup::
//! ```
//!
//! The case doesn't wait for midnight: it sets back the moment the schedule counts from, in the
//! fixture's own schedule file, and lets Ducky's clock find the backup due.

use std::fs;
use std::time::Duration;

use serde_json::{json, Value};

use crate::next_containers::{app_data, container, podman, start, BUSYBOX, CALL, READY, UP};
use crate::services::{free_port, get, unique, wait_until, Sandbox};

/// Ducky looks every five minutes; a build or a pull beside it costs one look.
const LOOKS: Duration = Duration::from_secs(12 * 60);

/// The chat's one volume as the Volumes page lists it, with the page's generation.
#[track_caller]
fn volume(sb: &Sandbox) -> (String, Value) {
    let page = sb.panel("sandbox_volumes", json!({}), CALL).done();
    let mine = page.value["volumes"].as_array().into_iter().flatten().find(|v| v["owner"]["conv_id"] == sb.chat.conv.as_str());
    let id = mine.and_then(|v| v["id"].as_str()).unwrap_or_else(|| panic!("the volume is not listed: {}", page.text));
    (id.to_string(), page.value["generation"].clone())
}

#[track_caller]
fn schedule(sb: &Sandbox, args: Value) -> Value {
    sb.panel("sandbox_backup_schedule", args, CALL).done().value["schedule"].clone()
}

/// The volume's backups: id and whether the clock made it, each one checked.
#[track_caller]
fn backups(sb: &Sandbox, id: &str) -> Vec<(String, bool)> {
    let page = sb.panel("sandbox_backups", json!({"row_id": id}), UP).done();
    let items = page.value["items"].as_array().cloned().unwrap_or_default();
    assert!(items.iter().all(|b| b["verified"] == true), "a backup does not match its manifest: {}", page.text);
    items.iter().map(|b| (b["id"].as_str().unwrap_or_default().to_string(), b["scheduled"] == true)).collect()
}

#[test]
#[ignore]
fn a_due_volume_is_backed_up_by_the_clock_and_restores() {
    let Some(mut fx) = start("next-backup") else { return };
    let sb = fx.sandbox("clock");
    let (name, port) = (unique("orders"), free_port());
    let script = "[ -f /data/orders ] || echo 42 > /data/orders; exec httpd -f -p 80 -h /data";
    container(&sb, &name, BUSYBOX, script, json!({"ports": [{"guest_port": 80, "host_port": port}], "volumes": [{"name": "orders", "guest": "/data"}]}));
    let orders = |what: &str, want: &str| wait_until(what, READY, || get(port, "/orders").filter(|text| text.trim() == want));
    orders("the first orders", "42");

    let (id, _) = volume(&sb);
    let off = schedule(&sb, json!({"action": "get", "volume_id": id}));
    assert_eq!((&off["rule"]["every"], &off["next"]), (&json!("off"), &Value::Null), "a schedule is on that nobody turned on: {off}");
    let set = schedule(&sb, json!({"action": "set", "volume_id": id, "rule": {"every": "day", "keep": 1, "stop": true}}));
    assert!(set["next"].is_u64() && set["due_since"].is_null(), "{set}");

    let file = app_data(&fx).join("sandbox-backup-schedule.json");
    let mut saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let entry = saved["volumes"].as_array_mut().unwrap().iter_mut().find(|e| e["engine"] == id.as_str()).expect("the rule in its file");
    entry["from"] = json!(entry["from"].as_u64().unwrap() - 2 * 86_400);
    fs::write(&file, saved.to_string()).unwrap();

    let made = wait_until("the scheduled backup", LOOKS, || {
        let now = schedule(&sb, json!({"action": "get", "volume_id": id}));
        assert!(now["failed"].is_null(), "the scheduled backup failed: {now}");
        (!now["last"].is_null() && now["running"] == false).then_some(now)
    });
    eprintln!("walls-live: made by the clock: {made}");
    let first = made["last"]["id"].as_str().unwrap().to_string();
    assert_eq!((&made["last"]["note"], &made["due_since"]), (&json!(""), &Value::Null), "{made}");
    assert_eq!(made["last"]["stopped"].as_array().map(Vec::len), Some(1), "the container was stopped for it, as chosen: {made}");
    assert_eq!(backups(&sb, &id), [(first.clone(), true)]);
    orders("the container running again after its backup", "42");

    // Other data, then the scheduled backup back in its place.
    let listed = podman(&fx, &["ps", "--format", "{{.Names}}"]);
    let inside = listed.stdout.lines().map(str::trim).find(|n| n.contains(&name)).unwrap_or_else(|| panic!("the container does not run: {}", listed.text()));
    assert!(podman(&fx, &["exec", inside, "sh", "-c", "echo 41 > /data/orders; sync"]).ok());
    orders("the changed orders", "41");
    let restored = wait_until("the restore with the page's generation", READY, || {
        let reply = sb.panel("sandbox_restore", json!({"backup_id": first, "generation": volume(&sb).1}), UP);
        (reply.value["code"] != "stale_generation").then_some(reply)
    })
    .done();
    sb.wait_job(&restored, "the restore");
    orders("the orders of the scheduled backup", "42");

    // The next one takes the first one's place. The one the restore kept is not the clock's.
    schedule(&sb, json!({"action": "try", "volume_id": id}));
    wait_until("the second scheduled backup", READY, || {
        let now = schedule(&sb, json!({"action": "get", "volume_id": id}));
        assert!(now["failed"].is_null(), "the second backup failed: {now}");
        (now["running"] == false && now["last"]["id"] != first.as_str()).then_some(())
    });
    let left = backups(&sb, &id);
    assert_eq!(left.iter().filter(|(_, scheduled)| *scheduled).count(), 1, "{left:?}");
    assert!(left.iter().all(|(id, _)| *id != first) && left.iter().any(|(_, scheduled)| !scheduled), "{left:?}");
    schedule(&sb, json!({"action": "set", "volume_id": id, "rule": {"every": "off"}}));
}
