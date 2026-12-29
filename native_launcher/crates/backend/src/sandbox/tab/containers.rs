//! The tab's rows: the list itself, a row's logs, figures, shell, processes, files, limits and
//! its buttons (the VM's and an image's too, which run through the same `row_action`).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::inventory::{Inventory, Row};
use crate::sandbox::panel::{arg, asking_chat, count_word, find_row, limit, no_engine, ok, refusal, row_action, unsupported};
use crate::sandbox::walls::level;

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_rows",
    "sandbox_logs",
    "sandbox_metrics",
    "sandbox_processes",
    "sandbox_preview",
    // Served through `connect_row_actions`, which sandbox/mod.rs calls.
    "sandbox_action",
    "sandbox_image_remove",
    "sandbox_vm_start",
    "sandbox_vm_stop",
    "sandbox_stop_container",
    "sandbox_set_limits",
    "sandbox_shell",
    "sandbox_terminals",
    "sandbox_debug_shell",
    "sandbox_inspect",
    "sandbox_files",
    "sandbox_file_open",
    "sandbox_copy_out",
    "sandbox_transfer",
    "sandbox_service_publish",
    "sandbox_gpu",
    "sandbox_devices",
];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::{copy_in, debug_shell, devices, file_edit, gpu, inventory, publish, rows};
    match name {
        // The engine's rows and this PC's own sandboxes and apps (S9.12).
        "sandbox_rows" => {
            let native = tokio::task::spawn_blocking(rows::native_rows).await.unwrap_or_default();
            let inv = inventory::shared();
            if inv.is_none() && native.iter().all(|s| s.rows.is_empty()) {
                no_engine()
            } else {
                let mut out = ok(rows::rows_with(inv.as_deref(), native, &arg(&args, "cursor"), limit(&args, 100), &arg(&args, "kind")));
                let mut titles = std::collections::HashMap::new();
                for chat in row_chats(&out) {
                    let title = crate::sandbox::chat_title(&api, &chat).await;
                    titles.insert(chat, title);
                }
                name_rows(&mut out, &titles, &|chat| TAB_SIZES.shown(chat));
                out
            }
        }
        "sandbox_logs" => logs_answer(inventory::shared(), &args).await,
        "sandbox_metrics" => {
            use crate::sandbox::{resource_control, stats, watchdog};
            tokio::task::spawn_blocking(move || {
                // Containers too (the watchdog's own list): a running service has a row.
                let (apps, containers) = (watchdog::app_rows(), inventory::watched());
                // The tab's own ask (no row, no chat) also gets every row's cap.
                let all = args.get("row_ids").and_then(Value::as_array).is_none_or(Vec::is_empty) && asking_chat(&args).is_empty();
                let caps = all.then(|| resource_control::shown_caps(&apps, &containers.iter().map(|w| w.target.sandbox.clone()).collect()));
                let targets: Vec<stats::Target> = apps.into_iter().chain(watchdog::pid_rows()).chain(containers).map(|w| w.target).collect();
                let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                let mut out = metrics_answer(stats::meter(), &stats::Live, &targets, &rows, &args);
                if let Some(caps) = caps.filter(|_| out["ok"] == true) {
                    out["limits"] = json!(caps);
                }
                out
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        "sandbox_processes" => {
            let inv = inventory::shared();
            let rows: Vec<Row> = inv.as_ref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
            // After a start or stop the cached state is old until the next listing.
            let stale = inv.as_ref().and_then(|inv| inv.snapshot("service")).is_some_and(|s| s.stale);
            // `podman top` runs only on a ready machine; a sleeping one stays asleep.
            tokio::task::spawn_blocking(move || {
                processes_answer(&rows, stale, &asking_chat(&args), &arg(&args, "row_id"), &arg(&args, "cursor"), |container| {
                    top_reply(crate::sandbox::vm::podman_quiet_output(&crate::sandbox::vm::machine_with(container), &["top", container, "pid", "comm"].map(String::from)))
                })
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        // The inventory's last snapshot only: no engine call, the VM is never woken.
        "sandbox_preview" => {
            let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
            row_preview_answer(&rows, &arg(&args, "row_id"))
        }
        "sandbox_action" | "sandbox_image_remove" | "sandbox_vm_start" | "sandbox_vm_stop" => {
            let answer = row_action(name, args).await;
            if let Some(word) = count_word(name, &answer) {
                crate::api::usage_events::sandbox_images(&api, word, answer["ok"] == true).await;
            }
            answer
        }
        // The Apps menu's Stop: the same stop as the tab's for that container, stack or pod.
        "sandbox_stop_container" => {
            let rows = inventory::shared().map(|inv| rows::container_rows(&inv)).unwrap_or_default();
            let ids: Vec<Row> = inventory::shared().and_then(|inv| inv.snapshot("service")).map(|s| s.rows).unwrap_or_default();
            match stop_target(&arg(&args, "conv_id"), &arg(&args, "name"), &rows, &ids) {
                Ok(row_id) => {
                    let click = Fields::from_iter([("row_id".to_string(), json!(row_id)), ("action".to_string(), json!("stop"))]);
                    row_action("sandbox_action", click).await
                }
                Err(no) => no,
            }
        }
        // A row's Limits: the agents' own change (`vm::limits::change`) for the row's chat.
        "sandbox_set_limits" => {
            let inv = inventory::shared();
            let answer = tokio::task::spawn_blocking(move || set_limits_answer(inv.as_deref(), &args, &crate::sandbox::resource_control::set_limits))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
            crate::api::usage_events::sandbox_limits_set("row", "person", &answer);
            answer
        }
        "sandbox_shell" => shell_answer(&api, inventory::shared(), &arg(&args, "row_id"), args.get("options").unwrap_or(&Value::Null)).await,
        "sandbox_terminals" => terminals_answer(inventory::shared().as_deref(), &arg(&args, "row_id")),
        "sandbox_debug_shell" => debug_shell::tab(api, name, args).await,
        "sandbox_transfer" => copy_in::tab(api, name, args).await,
        "sandbox_file_open" => file_edit::tab(api, name, args).await,
        "sandbox_service_publish" => publish::tab(api, name, args).await,
        "sandbox_gpu" => gpu::tab(api, name, args).await,
        "sandbox_devices" => devices::tab(api, name, args).await,
        "sandbox_inspect" | "sandbox_files" | "sandbox_copy_out" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || inspect_answer(name, &args, inv.as_deref()))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        _ => unsupported(name),
    }
}

/// The sandboxes' sizes on disk, as the tab shows them (`overview::Sizes::shown`).
static TAB_SIZES: std::sync::LazyLock<Arc<crate::sandbox::overview::Sizes>> = std::sync::LazyLock::new(crate::sandbox::overview::Sizes::production);

/// The chats a page of rows belongs to, once each.
fn row_chats(out: &Value) -> Vec<String> {
    let chats: std::collections::BTreeSet<&str> = out["items"].as_array().into_iter().flatten().filter_map(|r| r["owner_chat"].as_str()).filter(|c| !c.is_empty()).collect();
    chats.into_iter().map(String::from).collect()
}

/// Each row says its chat's title (a sandbox was listed by its chat's id), and a sandbox its
/// size on disk once that was measured.
fn name_rows(out: &mut Value, titles: &std::collections::HashMap<String, String>, size: &dyn Fn(&str) -> Option<u64>) {
    for row in out["items"].as_array_mut().into_iter().flatten() {
        let chat = row["owner_chat"].as_str().unwrap_or_default().to_string();
        let title = titles.get(&chat).filter(|title| !title.trim().is_empty());
        if let Some(title) = title {
            row["chat_title"] = json!(title);
        }
        if row["kind"] == "sandbox" {
            if let Some(title) = title {
                row["name"] = json!(title);
            }
            if let Some(bytes) = size(&chat) {
                row["disk_mb"] = json!((bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0);
            }
        }
    }
}

/// `sandbox_logs(row_id, cursor, limit, since, until)`; no inventory: the typed `unsupported` refusal.
async fn logs_answer(inv: Option<Arc<Inventory>>, args: &Fields) -> Value {
    use crate::sandbox::logs;
    let Some(inv) = inv else { return unsupported("sandbox_logs") };
    let row = arg(args, "row_id");
    // `stack:<chat>/<project>` and `pod:<chat>/<pod>` name their chat themselves.
    let in_id = || row.split_once(':').and_then(|(_, rest)| rest.split_once('/')).map(|(chat, _)| chat.to_string());
    let chat = Some(arg(args, "chat_id")).filter(|c| !c.is_empty()).or_else(|| find_row(&inv, &row).map(|row| row.owner_chat)).or_else(in_id).unwrap_or_default();
    let engine = crate::sandbox::vm::production_for(&chat);
    let limit = limit(args, logs::PANEL_LIMIT_DEFAULT).min(logs::PANEL_LIMIT_MAX);
    logs::panel_logs_within(&inv, engine.as_deref(), &arg(args, "chat_id"), &row, &arg(args, "cursor"), limit, &arg(args, "since"), &arg(args, "until")).await
}

// ── the Stats page: its range and a cluster's pods (S8.33) ─────────────────────────

/// The containers behind a row the tab names: a service row's own container, and for
/// `stack:<chat>/<compose project>` every container of that project. Ducky's rows only, and
/// with an asking chat (`chat`) only its own. None: not a container row.
fn row_containers(rows: &[Row], id: &str, chat: &str) -> Option<Vec<String>> {
    let allowed = |owner: &str| !owner.is_empty() && (chat.is_empty() || owner == chat);
    let project = |r: &Row| serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["project"].as_str().map(String::from)).unwrap_or_default();
    if let Some((owner, wanted)) = id.strip_prefix(crate::sandbox::STACK_ROW).and_then(|rest| rest.split_once('/')) {
        let mine = allowed(owner) && !wanted.is_empty();
        return Some(rows.iter().filter(|r| mine && r.kind == "service" && r.owner_chat == owner && project(r) == wanted).map(|r| r.name.clone()).collect());
    }
    let row = rows.iter().find(|r| r.kind == "service" && r.id == id)?;
    Some(if allowed(&row.owner_chat) { vec![row.name.clone()] } else { Vec::new() })
}

/// The meter's own name of a row the tab names: an app's row id is `app:<chat>/<name>`, its
/// meter `<chat>/<name>`.
fn meter_name(id: &str) -> &str {
    id.strip_prefix("app:").unwrap_or(id)
}

/// `sandbox_metrics(row_ids, since, range)`: today's figures, and `series` keyed by each asked
/// row id (what the tab's Stats page reads): a service row its container, a stack row the sum
/// of its containers, any other row the meter's own name. `marks` has, by the same ids, their
/// starts, stops and memory kills. `range` (`10m`, `1h`, `24h`, `7d`, default 10m) also fills
/// `history` by name. An asking chat gets only its own rows.
fn metrics_answer(meter: &crate::sandbox::stats::Meter, src: &dyn crate::sandbox::stats::Source, targets: &[crate::sandbox::stats::Target], rows: &[Row], args: &Fields) -> Value {
    use crate::sandbox::stats::{Mark, Range};
    use crate::sandbox::stats_tool;
    let word = arg(args, "range");
    let range = match word.trim() {
        "" => None,
        w => match Range::parse(w) {
            Some(range) => Some(range),
            None => return refusal("invalid", stats_tool::RANGES.into(), None),
        },
    };
    let now = std::time::Instant::now();
    let chat = asking_chat(args);
    let mut snap = meter.snapshot(src, targets, None, true, now);
    snap.rows.extend(service_rows(meter, &snap, targets));
    if !chat.is_empty() {
        snap.rows.retain(|r| r.sandbox == chat);
        snap.sandboxes.retain(|name, _| *name == chat);
    }
    let mut out = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    // A meter name an asking chat may read: one of its own rows.
    let named = |id: &str| chat.is_empty() || snap.rows.iter().any(|r| r.name == meter_name(id));
    let ids: Vec<String> = args.get("row_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let span = range.unwrap_or(Range::TenMinutes);
    let owner_of = |name: &str| {
        let listed = rows.iter().find(|r| r.kind == "service" && r.name == name).map(|r| r.owner_chat.clone());
        listed.or_else(|| snap.rows.iter().find(|r| r.name == name).map(|r| r.sandbox.clone())).unwrap_or_default()
    };
    let mut happened: std::collections::BTreeMap<String, Vec<Mark>> = std::collections::BTreeMap::new();
    let (mut series, mut marks) = (Map::new(), Map::new());
    for id in &ids {
        let names = row_containers(rows, id, &chat).unwrap_or_else(|| if named(id) { vec![meter_name(id).to_string()] } else { Vec::new() });
        series.insert(id.clone(), json!(stats_tool::series(meter, &names, span, now)));
        // Only a row the asker may read has names, so another chat's marks never get here.
        let owner = names.first().map(|name| owner_of(name)).unwrap_or_default();
        if !owner.is_empty() {
            let of_owner = happened.entry(owner.clone()).or_insert_with(|| meter.marks(src, &owner, span));
            marks.insert(id.clone(), json!(stats_tool::row_marks(of_owner, &owner, &names[0], &names)));
        }
    }
    out["series"] = Value::Object(series);
    out["marks"] = Value::Object(marks);
    if let Some(range) = range {
        let history: Map<String, Value> = ids.iter().filter(|id| named(id)).map(|id| (id.clone(), json!(meter.history_range(meter_name(id), range, now)))).collect();
        out["history"] = Value::Object(history);
        out["range"] = json!(range.word());
        out["history_note"] = json!(stats_tool::HISTORY_NOTE);
    }
    ok(out)
}

/// A stack's services as meter rows: the meter measures a stack as one row and keeps each
/// container's own figures apart, but the tab finds a service's meter by its container's
/// name. Under the stack's chat; the chat's sums already count them.
fn service_rows(meter: &crate::sandbox::stats::Meter, snap: &crate::sandbox::stats::Snapshot, targets: &[crate::sandbox::stats::Target]) -> Vec<crate::sandbox::stats::Row> {
    use crate::sandbox::stats::{Measure, Row as MeterRow};
    targets
        .iter()
        .filter(|t| t.kind == "stack")
        .flat_map(|t| match &t.measure {
            Measure::Containers(names) => names.iter().map(|n| (t.sandbox.clone(), n.clone())).collect(),
            Measure::Tree(_) => Vec::new(),
        })
        .filter(|(_, name)| !snap.rows.iter().any(|r| r.name == *name))
        .filter_map(|(sandbox, name)| {
            let (cpu_percent, memory_mb) = *snap.parts.get(&name)?;
            let peak_mb = meter.history(&name).iter().map(|p| p.memory_mb).max().unwrap_or(0).max(memory_mb);
            Some(MeterRow { name, kind: "service".into(), sandbox, cpu_percent, memory_mb, limit_mb: None, peak_mb, pids: 0 })
        })
        .collect()
}

/// `sandbox_shell(row_id, options)`: a container row's shell (`podman exec`), or a chat's folder
/// shell for the tab's own row ids (see [`shell_row`]). `options` (one more shell, a user, a
/// folder, variables) is checked by `ShellOptions::read`. `terminals::manager` refuses another
/// chat's or a stopped container.
async fn shell_answer(api: &Arc<Api>, inv: Option<Arc<Inventory>>, row_id: &str, options: &Value) -> Value {
    use crate::terminals::manager::{ShellOptions, MANAGER};
    let options = match ShellOptions::read(options) {
        Ok(options) => options,
        Err(why) => return refusal("invalid", why, None),
    };
    match shell_place(inv.as_deref(), row_id) {
        Some((chat, name)) => MANAGER.sandbox_shell_with(api, &chat, &name, "", &options).await,
        None if inv.is_none() => unsupported("sandbox_shell"),
        None => no_shell_row(row_id),
    }
}

/// `sandbox_terminals(row_id)`: the row's open shells, oldest first; opens and starts nothing.
fn terminals_answer(inv: Option<&Inventory>, row_id: &str) -> Value {
    match shell_place(inv, row_id) {
        Some((chat, name)) => json!({"ok": true, "terminals": crate::terminals::manager::MANAGER.for_target(&chat, &name, "")}),
        None => no_shell_row(row_id),
    }
}

fn no_shell_row(row_id: &str) -> Value {
    refusal("not_found", format!("No sandbox or container row '{row_id}'."), None)
}

/// The chat and the container or app name a row's shells belong to.
fn shell_place(inv: Option<&Inventory>, row_id: &str) -> Option<(String, String)> {
    if let Some(row) = inv.and_then(|inv| find_row(inv, row_id)) {
        return Some((row.owner_chat, row.name));
    }
    let (conv, app) = shell_row(row_id);
    crate::sandbox::paths::valid_conv(conv).ok().map(|conv| (conv, app.to_string()))
}

/// The chat and app a tab row names: `sandbox:<chat>` (the chat's shell), `app:<chat>/<name>`
/// (its shell in the app's folder) or a bare chat id. The tab sent these row ids and got
/// `not_found` (S9.12 #3, #8): only the container inventory and bare ids were read.
fn shell_row(row_id: &str) -> (&str, &str) {
    if let Some(chat) = row_id.strip_prefix("sandbox:") {
        return (chat, "");
    }
    match row_id.strip_prefix("app:") {
        Some(app) => app.split_once('/').unwrap_or((app, "")),
        None => (row_id, ""),
    }
}

/// What the Apps menu's Stop names (`conv_id`, `name`) as the row `sandbox_action` takes: the
/// chat's stack or Kubernetes-file pod by its group, else its container.
fn stop_target(chat: &str, name: &str, rows: &[crate::sandbox::vm::logs::ContainerRow], ids: &[Row]) -> Result<String, Value> {
    let found = rows.iter().find(|r| !chat.is_empty() && r.conv_id == chat && (r.name == name || r.container == name));
    let Some(row) = found else {
        return Err(refusal("not_found", format!("Nothing named '{name}' runs in that chat's sandbox."), None));
    };
    match row.kind.as_str() {
        "stack" => Ok(format!("stack:{chat}/{}", row.name)),
        "kube" => Ok(format!("pod:{chat}/{}", row.name)),
        "cluster" => Err(refusal("unsupported", "A cluster is stopped on the Sandbox tab's Clusters page.".into(), None)),
        _ => ids
            .iter()
            .find(|r| r.owner_chat == chat && r.name == row.container)
            .map(|r| r.id.clone())
            .ok_or_else(|| refusal("not_found", format!("'{name}' is no longer listed."), None)),
    }
}

/// `sandbox_set_limits(row_id, limits, force)`: the row's chat and name come from the inventory,
/// or from the tab's own id of an app (`app:<chat>/<name>`), never from the caller's text alone.
fn set_limits_answer(inv: Option<&Inventory>, args: &Fields, set: &dyn Fn(&str, &str, u64, f64, bool) -> Value) -> Value {
    let row_id = arg(args, "row_id");
    let (chat, name) = match inv.and_then(|inv| find_row(inv, &row_id)) {
        Some(row) => (row.owner_chat, row.name),
        None => match row_id.strip_prefix("app:").and_then(|id| id.split_once('/')) {
            Some((chat, name)) => (chat.to_string(), name.to_string()),
            None => return refusal("not_found", format!("No row '{row_id}' in the Sandbox tab: refresh it."), None),
        },
    };
    let limits = args.get("limits").unwrap_or(&Value::Null);
    let (memory_mb, cpus) = (limits["memory_mb"].as_u64().unwrap_or(0), limits["cpus"].as_f64().unwrap_or(0.0));
    if memory_mb == 0 && cpus == 0.0 {
        return refusal("invalid", "Give a memory cap in MB, a CPU cap in cores, or both.".into(), None);
    }
    set(&chat, &name, memory_mb, cpus, args.get("force").and_then(Value::as_bool).unwrap_or(false))
}

const PROCESS_PAGE: usize = 100;

/// `sandbox_processes(row_id, cursor)`: `InspectPage<InspectProcess>` for a container row.
/// Another chat's container is refused; a stopped one is an empty page; `top` reads
/// `podman top <container> pid comm` (header line first). With `stale` rows (a start or stop
/// since the last listing) the cached state is not trusted: `top` answers for it.
fn processes_answer(rows: &[Row], stale: bool, chat: &str, row_id: &str, cursor: &str, top: impl FnOnce(&str) -> Result<String, Value>) -> Value {
    let Some(row) = rows.iter().find(|r| r.id == row_id && r.kind == "service") else {
        return refusal("not_found", format!("No container row '{row_id}'."), None);
    };
    if !chat.is_empty() && row.owner_chat != chat {
        return refusal("forbidden", "That container belongs to another chat; nothing was read.".into(), None);
    }
    if row.state != "running" && !stale {
        return json!({"ok": true, "items": [], "next_cursor": null});
    }
    let text = match top(&row.name) {
        Ok(text) => text,
        Err(refused) => return refused,
    };
    let all: Vec<Value> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (pid, name) = line.trim().split_once(char::is_whitespace)?;
            Some(json!({"pid": pid.parse::<u64>().ok()?, "name": name.trim()}))
        })
        .collect();
    let from = cursor.parse::<usize>().unwrap_or(0).min(all.len());
    let to = (from + PROCESS_PAGE).min(all.len());
    json!({"ok": true, "items": &all[from..to], "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `podman top`'s answer for [`processes_answer`]. A machine that isn't ready answers an
/// empty page with its reason: the process list never wakes it.
fn top_reply(ran: Result<Vec<u8>, String>) -> Result<String, Value> {
    ran.map(|out| String::from_utf8_lossy(&out).into_owned())
        .map_err(|reason| json!({"ok": true, "items": [], "next_cursor": null, "reason": reason}))
}

/// `sandbox_preview(row_id)`: `{preview: SandboxPreview}` from the row's own detail: its
/// first published port as a loopback URL ('' when it serves nothing).
fn row_preview_answer(rows: &[Row], row_id: &str) -> Value {
    let Some(row) = rows.iter().find(|r| r.id == row_id) else {
        return refusal("not_found", format!("No row '{row_id}' in the Sandbox tab."), None);
    };
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let ports: Vec<u64> = detail["ports"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
    let url = match (row.state.as_str(), ports.first()) {
        ("running", Some(port)) => format!("http://127.0.0.1:{port}/"),
        _ => String::new(),
    };
    json!({"ok": true, "preview": {"row_id": row.id, "url": url, "picture": null}, "name": row.name, "image": detail["image"], "state": row.state, "ports": ports})
}

/// The Inspect pane (`sandbox_inspect`, `sandbox_files`, `sandbox_copy_out`) on the
/// engine of the row's chat. The owner is the asking chat (`chat_id`), else the row's own chat.
fn inspect_answer(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{inspect, paths, project_services, resources};
    let row_id = arg(args, "row_id");
    if let Some(app) = row_id.strip_prefix("app:") {
        return app_details(app, &arg(args, "chat_id"), name);
    }
    // Its settings read fine; its files are frozen with it.
    if let Some(paused) = crate::sandbox::container_life::refuse_paused_now(&row_id).filter(|_| name != "sandbox_inspect") {
        return paused;
    }
    let chat = Some(arg(args, "chat_id")).filter(|c| !c.is_empty()).or_else(|| inv.and_then(|inv| find_row(inv, &row_id)).map(|row| row.owner_chat)).unwrap_or_default();
    if chat.is_empty() {
        return refusal("not_found", format!("No container row '{row_id}'."), None);
    }
    let project = Some(arg(args, "project")).filter(|p| !p.is_empty()).unwrap_or_else(|| chat.clone());
    let engine = project_services::inspect_engine(&crate::sandbox::vm::machine_of(&chat));
    let index = match resources::Index::load(&resources::index_path()) {
        Ok(index) => index,
        Err(error) => return refusal("unknown", error, None),
    };
    let caller = match index.owner(&engine.engine_id, &chat, &project, 0) {
        Ok(caller) => caller,
        Err(error) => return refusal("forbidden", error, None),
    };
    let work_dir = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir.join("work"),
        Err(error) => return refusal("invalid", error, None),
    };
    let ctx = inspect::Ctx { index: &index, caller: &caller, engine: &engine, work_dir: &work_dir };
    let ticket = inspect::SELECTIONS.select(&inspect::selection_key(&caller));
    match name {
        "sandbox_inspect" => inspect::summary(&ctx, &row_id),
        // A clicked file comes here too (the page's `readFile`): its text, not "not a folder".
        "sandbox_files" => inspect::files(&ctx, &row_id, &arg(args, "path"), &arg(args, "cursor"), &ticket),
        _ => inspect::copy_out(&ctx, &row_id, &arg(args, "path"), args.get("dry_run").and_then(Value::as_bool).unwrap_or(false), &ticket),
    }
}

/// Details of an app row (`app:<chat>/<name>`, `sandbox_rows`' native rows): the running
/// program itself; no container, so no files to list or copy.
fn app_details(app: &str, chat: &str, method: &str) -> Value {
    use crate::sandbox::{paths, programs, walls_tag};
    let Some((conv, name)) = app.split_once('/') else { return refusal("not_found", format!("No app row 'app:{app}'."), None) };
    if !chat.is_empty() && chat != conv {
        return refusal("forbidden", "That app belongs to another chat's sandbox.".into(), None);
    }
    if method != "sandbox_inspect" {
        return refusal("unsupported", "An app's files are its sandbox's: open the sandbox folder.".into(), None);
    }
    let Some(prog) = programs::of(conv).into_iter().find(|p| p.name == name && p.alive()) else {
        return refusal("not_found", format!("The app '{name}' is not running."), None);
    };
    let procs = crate::proc::table();
    let tree = prog.tree(&procs);
    let bytes: u64 = tree.iter().filter_map(|pid| procs.get(pid)).map(|p| p.rss).sum();
    let mut out = app_summary(&prog.row(None), &prog.argv, &prog.cwd, tree.len(), bytes, prog.memory_cap_mb(), walls_tag(&level::level_for(conv)));
    let events = paths::sandbox_dir(conv, false).map(|dir| paths::events(&dir)).unwrap_or_default();
    out["env_names"] = json!(launch_env_names(&events, prog.pid));
    ok(out)
}

/// The names of the env vars this run's launch set (its record in the sandbox's manifest),
/// sorted; never their values. Details showed no "Env names" line (S9.12 #9).
fn launch_env_names(events: &[Value], pid: u32) -> Vec<String> {
    let launch = events.iter().rev().find(|e| e["kind"] == "launch" && e["pid"].as_u64() == Some(u64::from(pid)));
    let mut names: Vec<String> = match launch.map(|e| &e["env"]) {
        Some(Value::Object(env)) => env.keys().cloned().collect(),
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(|e| e.split('=').next().unwrap_or_default().to_string()).collect(),
        _ => Vec::new(),
    };
    names.sort();
    names
}

fn app_summary(row: &Value, argv: &[String], cwd: &str, processes: usize, bytes: u64, cap_mb: i64, walls: &str) -> Value {
    let mut out = row.clone();
    out["kind"] = json!("app");
    out["command"] = json!(argv);
    out["cwd"] = json!(cwd);
    out["processes"] = json!(processes);
    out["memory_mb"] = json!(((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0);
    out["memory_cap_mb"] = json!(cap_mb.max(0));
    out["walls"] = json!(walls);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::panel::tests::{api, body_in, container, fields};
    use crate::sandbox::panel::{call, Caller};

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("containers.rs"), name)
    }

    #[test]
    fn an_app_rows_details_come_from_its_program() {
        let code = |v: Value| v["code"].as_str().unwrap_or_default().to_string();
        let inspect = |row: &str, chat: &str| inspect_answer("sandbox_inspect", &Fields::from_iter([("row_id".to_string(), json!(row)), ("chat_id".to_string(), json!(chat))]), None);
        assert_eq!(code(inspect("app:chat-a/web", "chat-b")), "forbidden", "another chat's app");
        assert_eq!(code(inspect("app:chat-a", "")), "not_found", "no app name");
        assert_eq!(code(inspect("app:chat-s912-none/web", "")), "not_found", "not running");
        assert_eq!(code(app_details("chat-a/web", "chat-a", "sandbox_files")), "unsupported");
        let row = json!({"pid": 4242, "name": "web", "alive": true});
        let out = app_summary(&row, &["node".into(), "server.js".into()], "/w", 3, 64 * 1024 * 1024, 512, "native");
        assert_eq!((&out["kind"], &out["pid"], &out["processes"]), (&json!("app"), &json!(4242), &json!(3)));
        assert_eq!((&out["memory_mb"], &out["memory_cap_mb"], &out["walls"]), (&json!(64.0), &json!(512), &json!("native")));
        assert_eq!(out["command"], json!(["node", "server.js"]));
    }

    #[test]
    fn the_tabs_row_ids_name_their_chat_and_app() {
        assert_eq!(shell_row("sandbox:31aa"), ("31aa", ""));
        assert_eq!(shell_row("app:31aa/devapp"), ("31aa", "devapp"));
        assert_eq!(shell_row("app:31aa"), ("31aa", ""));
        assert_eq!(shell_row("31aa"), ("31aa", ""), "a bare chat id still works");
        assert!(body_of("shell_place").contains("valid_conv(conv)"), "the parsed chat is the one checked");
        assert_eq!(shell_place(None, "app:31aa/devapp"), Some(("31aa".to_string(), "devapp".to_string())));
        assert_eq!(shell_place(None, ""), None);
    }

    #[tokio::test]
    async fn a_shells_options_are_checked_before_anything_opens() {
        let bad = shell_answer(&api(), None, "sandbox:31aa", &json!({"user": "--privileged"})).await;
        assert_eq!(bad["code"], "invalid", "{bad}");
        let none = terminals_answer(None, "sandbox:panel-no-shell-chat");
        assert_eq!(none, json!({"ok": true, "terminals": []}), "a row with no shell");
    }

    /// `sandbox_debug_shell` and `sandbox_service_publish` are left out: their features come last.
    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        let nothing = fields(&[("row_id", json!("sandbox:panel-none-chat")), ("action", json!("nope")), ("direction", json!("in")), ("path", json!("/x"))]);
        for name in ["sandbox_transfer", "sandbox_terminals", "sandbox_file_open", "sandbox_gpu", "sandbox_devices"] {
            assert!(SERVED.contains(&name), "{name}");
            let out = call(api(), name, nothing.clone(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
        }
        for name in ["sandbox_debug_shell", "sandbox_service_publish", "sandbox_gpu", "sandbox_devices", "sandbox_transfer"] {
            assert_eq!(call(api(), name, nothing.clone(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
    }

    #[test]
    fn an_apps_details_name_its_env_and_never_show_a_value() {
        let events = [
            json!({"kind": "launch", "pid": 7, "env": {"OLD": "x"}}),
            json!({"kind": "launch", "pid": 9, "env": {"S912_TOKEN": "secret-value-1", "API_URL": "http://x"}}),
            json!({"kind": "exited", "pid": 9, "env": {"NOT": "me"}}),
        ];
        let names = launch_env_names(&events, 9);
        assert_eq!(names, ["API_URL", "S912_TOKEN"]);
        let mut out = app_summary(&json!({"pid": 9, "name": "envapp"}), &["node".into()], "/w", 1, 0, 0, "native");
        out["env_names"] = json!(names);
        let text = out.to_string();
        assert!(!text.contains("secret-value-1") && !text.contains("http://x"), "{text}");
        assert!(launch_env_names(&events, 5).is_empty(), "no launch record: no names");
        assert_eq!(launch_env_names(&[json!({"kind": "launch", "pid": 3, "env": ["A=1"]})], 3), ["A"]);
    }

    #[tokio::test]
    async fn logs_without_an_inventory_are_unsupported() {
        let out = logs_answer(None, &fields(&[("row_id", json!("svc-1"))])).await;
        assert_eq!(out["code"], "unsupported", "{out}");
        assert_eq!(out["unavailable"], true);
    }

    #[test]
    fn a_range_reaches_the_history() {
        use crate::sandbox::stats::tests::{p, set, Fake};
        use crate::sandbox::stats::{Measure, Meter, Target};
        let (fake, meter) = (Fake::default(), Meter::default());
        set(&fake, &[p(10, 1, "node", 612, 0.0)]);
        let shop = [Target { name: "shop".into(), kind: "app".into(), sandbox: "s1".into(), measure: Measure::Tree(10), limit_mb: None }];
        let today = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("row_ids", json!(["shop"]))]));
        assert_eq!(today["ok"], true, "{today}");
        assert!(today.get("history").is_none(), "no range: today's answer only: {today}");
        let day = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("row_ids", json!(["shop"])), ("range", json!("24h"))]));
        assert_eq!(day["range"], "24h", "{day}");
        assert!(day["history"]["shop"].is_array(), "{day}");
        assert_eq!(day["history_note"], crate::sandbox::stats_tool::HISTORY_NOTE);
        let week = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("row_ids", json!(["shop"])), ("range", json!("7d"))]));
        assert_eq!(week["range"], "7d", "{week}");
        let bad = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("range", json!("1w"))]));
        assert_eq!((&bad["code"], &bad["error"]), (&json!("invalid"), &json!(crate::sandbox::stats_tool::RANGES)), "{bad}");
    }

    #[test]
    fn an_app_rows_line_is_found_by_its_meters_name() {
        use crate::sandbox::stats::tests::{p, set, Fake};
        use crate::sandbox::stats::{Measure, Meter, Target};
        let (fake, meter) = (Fake::default(), Meter::default());
        set(&fake, &[p(10, 1, "node", 612, 0.0)]);
        let app = [Target { name: "c1/web".into(), kind: "app".into(), sandbox: "c1".into(), measure: Measure::Tree(10), limit_mb: None }];
        let ask = |chat: &str| metrics_answer(&meter, &fake, &app, &[], &fields(&[("row_ids", json!(["app:c1/web"])), ("range", json!("10m")), ("chat_id", json!(chat))]));
        let out = ask("c1");
        let line = out["series"]["app:c1/web"].as_array().unwrap();
        assert_eq!(line.len(), 1, "{out}");
        // Network and disk are part of a point; nobody measures an app's, and that is not 0.
        assert!(line[0]["memory_mb"].as_u64().is_some() && line[0].get("net_in").is_some_and(Value::is_null), "{out}");
        assert!(out["marks"]["app:c1/web"].is_array(), "{out}");
        let other = ask("c2");
        assert_eq!(other["series"]["app:c1/web"], json!([]), "another chat's app");
        assert!(other["marks"].get("app:c1/web").is_none(), "{other}");
    }

    #[test]
    fn processes_of_another_chats_container_are_refused() {
        let rows = [container("web", "chat-a", "running"), container("db", "chat-a", "exited")];
        let out = processes_answer(&rows, false, "chat-b", "web", "", |_| panic!("another chat's container is never read"));
        assert_eq!(out["code"], "forbidden", "{out}");
        let page = processes_answer(&rows, false, "chat-a", "web", "", |name| {
            assert_eq!(name, "ducky-web");
            Ok("PID   COMMAND\n1     nginx\n29    nginx\n".into())
        });
        assert_eq!(page["items"][1], json!({"pid": 29, "name": "nginx"}), "{page}");
        assert_eq!(page["next_cursor"], Value::Null);
        let stopped = processes_answer(&rows, false, "chat-a", "db", "", |_| panic!("a stopped container runs no podman"));
        assert_eq!((stopped["ok"].clone(), stopped["items"].clone()), (json!(true), json!([])), "{stopped}");
        // Started from the tab since the last listing: the cache still says exited, top answers.
        let started = processes_answer(&rows, true, "chat-a", "db", "", |_| Ok("PID COMMAND\n1 nginx\n".into()));
        assert_eq!(started["items"], json!([{"pid": 1, "name": "nginx"}]), "{started}");
    }

    #[test]
    fn the_apps_menus_stop_names_the_row_the_tab_would_stop() {
        use super::{stop_target, Row};
        use crate::sandbox::vm::logs::ContainerRow;
        let part = |chat: &str, kind: &str, name: &str, container: &str| ContainerRow { conv_id: chat.into(), kind: kind.into(), name: name.into(), container: container.into(), running: true, ..Default::default() };
        let rows = [
            part("c1", "stack", "shop", "shop-web-1"),
            part("c1", "container", "ducky-c1-redis", "ducky-c1-redis"),
            part("c1", "kube", "api-pod", "api-pod-web"),
            part("c1", "cluster", "demo", "demo-control-plane"),
            part("c2", "container", "theirs", "theirs"),
        ];
        let ids = [Row { id: "abc123".into(), kind: "service".into(), name: "ducky-c1-redis".into(), owner_chat: "c1".into(), ..Default::default() }];
        assert_eq!(stop_target("c1", "shop", &rows, &ids).unwrap(), "stack:c1/shop");
        assert_eq!(stop_target("c1", "ducky-c1-redis", &rows, &ids).unwrap(), "abc123");
        assert_eq!(stop_target("c1", "api-pod", &rows, &ids).unwrap(), "pod:c1/api-pod");
        assert_eq!(stop_target("c1", "demo", &rows, &ids).unwrap_err()["code"], "unsupported");
        for (chat, name) in [("c1", "theirs"), ("", "theirs"), ("c1", "gone")] {
            assert_eq!(stop_target(chat, name, &rows, &ids).unwrap_err()["code"], "not_found", "{chat}/{name}");
        }
    }

    #[test]
    fn a_rows_limits_reach_its_own_chat_and_name() {
        use super::set_limits_answer;
        let asked = std::cell::RefCell::new(Vec::new());
        let set = |chat: &str, name: &str, mb: u64, cpus: f64, force: bool| {
            asked.borrow_mut().push((chat.to_string(), name.to_string(), mb, cpus, force));
            json!({"ok": true})
        };
        let args = |v: serde_json::Value| v.as_object().cloned().unwrap().into_iter().collect::<super::Fields>();
        let ok = set_limits_answer(None, &args(json!({"row_id": "app:c1/ducky-ui-dev", "limits": {"memory_mb": 1024, "cpus": 1.5}, "force": true})), &set);
        assert_eq!(ok["ok"], true);
        assert_eq!(*asked.borrow(), [("c1".to_string(), "ducky-ui-dev".to_string(), 1024, 1.5, true)]);
        // An unknown row, and a call with nothing to change, reach nothing.
        assert_eq!(set_limits_answer(None, &args(json!({"row_id": "nope", "limits": {"memory_mb": 512}})), &set)["code"], "not_found");
        assert_eq!(set_limits_answer(None, &args(json!({"row_id": "app:c1/x", "limits": {}})), &set)["code"], "invalid");
        assert_eq!(asked.borrow().len(), 1);
    }

    #[test]
    fn metrics_and_stats_measure_the_chats_containers() {
        // `inventory::watched` turns each lone container, stack and cluster into a
        // `Measure::Containers` target (inventory's own test); both reads must ask for them.
        assert!(include_str!("containers.rs").contains(&["(watchdog::app_rows(), ", "inventory::watched())"].concat()));
        assert!(include_str!("containers.rs").contains(&["chain(watchdog::pid_rows())", ".chain(containers)"].concat()));
        assert!(include_str!("../tools.rs").contains(&["rows.extend(super::super::inventory::", "watched());"].concat()));
    }

    #[test]
    fn a_stack_row_and_its_service_rows_get_their_figures_and_another_chats_dont() {
        use crate::sandbox::stats::{tests::Fake, Meter};
        let ps = json!([
            {"Id": "w1", "Names": ["ducky-aaaa1111-shop-web-1"], "State": "running", "Labels": {"ducky.chat": "chat-a", "com.docker.compose.project": "ducky-aaaa1111-shop"}},
            {"Id": "d1", "Names": ["ducky-aaaa1111-shop-db-1"], "State": "running", "Labels": {"ducky.chat": "chat-a", "com.docker.compose.project": "ducky-aaaa1111-shop"}},
            {"Id": "b1", "Names": ["ducky-bbbb2222-blog-web-1"], "State": "running", "Labels": {"ducky.chat": "chat-b", "com.docker.compose.project": "ducky-bbbb2222-blog"}},
        ])
        .to_string();
        let rows = crate::sandbox::rows::parse_ps(&ps).unwrap();
        let fake = Fake::default();
        fake.ready.set(true);
        let line = |name: &str, mb: u64| format!(r#"{{"Name":"{name}","CPUNano":0,"MemUsage":{},"MemLimit":0,"PIDs":1}}"#, mb * 1024 * 1024);
        *fake.podman.borrow_mut() = [line("ducky-aaaa1111-shop-web-1", 300), line("ducky-aaaa1111-shop-db-1", 200), line("ducky-bbbb2222-blog-web-1", 700)].join("\n");
        let meter = Meter::default();
        let stack_a = "stack:chat-a/ducky-aaaa1111-shop";
        let stack_b = "stack:chat-b/ducky-bbbb2222-blog";
        let ask = |chat: &str| {
            let mut args = vec![("row_ids", json!(["w1", "d1", "b1", stack_a, stack_b])), ("range", json!("10m"))];
            if !chat.is_empty() {
                args.push(("chat_id", json!(chat)));
            }
            metrics_answer(&meter, &fake, &[], &rows, &fields(&args))
        };
        let mb = |out: &Value, id: &str| out["series"][id].as_array().unwrap().iter().map(|p| p["memory_mb"].as_u64().unwrap()).collect::<Vec<_>>();
        let tab = ask("");
        assert_eq!((mb(&tab, "w1"), mb(&tab, "d1"), mb(&tab, stack_a), mb(&tab, stack_b)), (vec![300], vec![200], vec![500], vec![700]), "{tab}");
        assert!(tab["series"]["w1"][0]["at"].as_u64().unwrap() > 1_000_000_000, "unix seconds");
        // chat-a asking: its own rows only; chat-b's service and stack answer nothing.
        let a = ask("chat-a");
        assert_eq!((mb(&a, stack_a), mb(&a, "b1"), mb(&a, stack_b)), (vec![500], vec![], vec![]), "{a}");
        assert!(a["history"].get("b1").is_none() && a["rows"].as_array().unwrap().is_empty(), "{a}");
    }

    #[test]
    fn each_stack_service_gets_its_containers_meter_row() {
        use crate::sandbox::stats::{tests::Fake, Measure, Meter, Target};
        let fake = Fake::default();
        fake.ready.set(true);
        let line = |name: &str, mb: u64| format!(r#"{{"Name":"{name}","CPUNano":0,"MemUsage":{},"MemLimit":0,"PIDs":1}}"#, mb * 1024 * 1024);
        *fake.podman.borrow_mut() = [line("shop-web-1", 300), line("shop-db-1", 200), line("blog-web-1", 700)].join("\n");
        let stack = |name: &str, chat: &str, containers: &[&str]| Target {
            name: name.into(),
            kind: "stack".into(),
            sandbox: chat.into(),
            measure: Measure::Containers(containers.iter().map(|c| c.to_string()).collect()),
            limit_mb: None,
        };
        let targets = [stack("shop", "chat-a", &["shop-web-1", "shop-db-1"]), stack("blog", "chat-b", &["blog-web-1"])];
        let meter = Meter::default();
        let ask = |args: &[(&str, Value)]| metrics_answer(&meter, &fake, &targets, &[], &fields(args));
        let row = |out: &Value, name: &str| out["rows"].as_array().unwrap().iter().find(|r| r["name"] == name).cloned();
        let tab = ask(&[]);
        let web = row(&tab, "shop-web-1").unwrap_or_else(|| panic!("{tab}"));
        assert_eq!((&web["sandbox"], &web["memory_mb"], &web["peak_mb"], &web["kind"]), (&json!("chat-a"), &json!(300), &json!(300), &json!("service")), "{tab}");
        assert_eq!(row(&tab, "shop-db-1").unwrap()["memory_mb"], 200);
        assert_eq!(row(&tab, "shop").unwrap()["memory_mb"], 500, "the stack's own row stays");
        assert_eq!(tab["sandboxes"]["chat-a"]["memory_mb"], 500, "services aren't counted twice");
        let a = ask(&[("chat_id", json!("chat-a"))]);
        assert!(row(&a, "shop-web-1").is_some() && row(&a, "blog-web-1").is_none(), "{a}");
    }

    #[test]
    fn a_row_says_its_chats_title_and_a_sandbox_its_size() {
        use crate::sandbox::rows;
        let native = rows::native_snapshots(vec![rows::sandbox_row("chat-a", "native"), rows::sandbox_row("chat-b", "off"), rows::app_row("chat-a", "vite", 7, 120.0, "native")]);
        let mut out = rows::rows_with(None, native, "", 100, "");
        assert_eq!(row_chats(&out), ["chat-a", "chat-b"], "one title read per chat");
        let titles = std::collections::HashMap::from([("chat-a".to_string(), "Build shop API".to_string()), ("chat-b".to_string(), String::new())]);
        name_rows(&mut out, &titles, &|chat| (chat == "chat-a").then_some(5 * 1024 * 1024));
        let row = |id: &str| out["items"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
        let shop = row("sandbox:chat-a");
        assert_eq!((&shop["name"], &shop["chat_title"], &shop["disk_mb"]), (&json!("Build shop API"), &json!("Build shop API"), &json!(5.0)));
        let untitled = row("sandbox:chat-b");
        assert!(untitled.get("chat_title").is_none() && untitled.get("disk_mb").is_none(), "nothing made up: {untitled}");
        let app = row("app:chat-a/vite");
        assert_eq!((&app["name"], &app["chat_title"]), (&json!("vite"), &json!("Build shop API")), "an app keeps its own name");
    }

    #[test]
    fn a_row_preview_never_wakes_the_vm() {
        let mut web = container("web", "chat-a", "running");
        web.detail = json!({"image": "nginx:1", "ports": [8080]}).to_string();
        let out = row_preview_answer(&[web], "web");
        assert_eq!(out["preview"], json!({"row_id": "web", "url": "http://127.0.0.1:8080/", "picture": null}), "{out}");
        assert_eq!(row_preview_answer(&[], "web")["code"], "not_found");
        let body = body_of("row_preview_answer");
        assert!(!body.contains("vm::") && !body.contains("podman"), "no engine call");
    }

    #[test]
    fn a_running_containers_processes_are_listed() {
        let rows = [container("web", "chat-a", "running")];
        let page = processes_answer(&rows, false, "chat-a", "web", "", |name| top_reply(Ok(format!("PID COMMAND\n7 {name}\n").into_bytes())));
        assert_eq!(page["items"], json!([{"pid": 7, "name": "ducky-web"}]), "{page}");
        let source = include_str!("containers.rs");
        assert!(source.contains(&["machine_with(container), &[\"top\", container, \"pid\", \"comm\"]"].concat()), "production reads podman top");
    }

    #[test]
    fn processes_of_a_sleeping_machine_answer_empty() {
        let rows = [container("web", "chat-a", "running")];
        let page = processes_answer(&rows, false, "chat-a", "web", "", |_| top_reply(Err("Ducky's VM is asleep.".into())));
        assert_eq!((page["ok"].clone(), page["items"].clone()), (json!(true), json!([])), "{page}");
        assert_eq!(page["reason"], "Ducky's VM is asleep.");
    }

    #[test]
    fn inspect_uses_the_engine_of_the_rows_chat() {
        assert!(body_of("inspect_answer").contains("project_services::inspect_engine(&crate::sandbox::vm::machine_of(&chat))"));
        assert!(body_of("inspect_answer").contains("\"sandbox_files\" => inspect::files("), "a clicked file is read, not listed as a folder");
        for name in ["sandbox_inspect", "sandbox_files", "sandbox_copy_out"] {
            assert!(SERVED.contains(&name), "{name}");
        }
    }
}
