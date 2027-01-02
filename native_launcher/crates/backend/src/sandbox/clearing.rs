//! Clearing a chat's box, and who owns which port.

use super::*;

/// End the chat's work (`teardown::chat`: terminals, programs, forwards, worktrees, VM box),
/// then delete its sandbox folder. A teardown part that fails never stops the clear: the
/// answer names it (`box_error`, `could_not_remove`).
pub(super) async fn clear(api: &Arc<Api>, conv_id: &str) -> Result<Value, String> {
    // First: a clear that fails later still leaves no Allow behind (off is the safe side).
    let cid = conv_id.to_string();
    let _ = blocking(move || local_servers::forget(&cid)).await;
    // Its background runs end first: one that finished mid-delete wrote its record into the
    // folder and the delete failed (seen on CI Macs). Each run records, then says it is done.
    // What still waits for memory never starts.
    stop_waits(Some(conv_id));
    let running = |cid: &str| -> Vec<String> { locked(&BACKGROUND).iter().filter(|(_, run)| run.conv_id == cid && run.result.is_none()).map(|(id, _)| id.clone()).collect() };
    for sid in running(conv_id) {
        MANAGER.kill(api, &sid, true);
    }
    for _ in 0..50 {
        if running(conv_id).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sandbox = paths::sandbox_dir(conv_id, false)?;
    // Never opened and nothing of it runs: there is nothing to end, so nothing is asked
    // (the VM least of all: asking it for a box would set the VM up for a no-op).
    let folder = sandbox.clone();
    if !blocking(move || folder.is_dir()).await? && programs::of(conv_id).is_empty() {
        teardown::forget_choices(conv_id).await;
        return Ok(json!({"ok": true, "worktrees_removed": [], "could_not_remove": []}));
    }
    let cid = conv_id.to_string();
    let before = blocking(move || listed_rows(inventory::shared().as_deref(), &cid)).await.unwrap_or_default();
    // Its stacks and Kubernetes-file pods run in the VM, not in the folder: they go too.
    let cid = conv_id.to_string();
    let containers = blocking(move || {
        // What still starts a container ends first, and nothing new begins until they are gone.
        let jobs = tools::agent_actions::operations();
        let _ending = jobs.as_ref().map(|jobs| jobs.end_chat(&cid, Duration::from_secs(30)));
        let mut containers = clear_containers(&cid);
        if containers["removed"].as_array().is_some_and(|r| !r.is_empty()) {
            let left = settle_cleared(&cid);
            if !left.is_empty() {
                if let Some(failed) = containers["failed"].as_array_mut() {
                    failed.push(json!(format!("still listed after the clear: {}", left.join(", "))));
                }
            }
        }
        containers
    })
    .await
    .unwrap_or_else(|error| json!({"removed": [], "failed": [error]}));
    let mut answer = teardown::chat(Some(api), conv_id, teardown::Why::Clear).await;
    // The teardown's clusters stand beside the stacks and pods.
    let rows = |value: &Value| value.as_array().cloned().unwrap_or_default();
    answer["removed"] = json!([rows(&containers["removed"]), rows(&answer["clusters_removed"])].concat());
    let failed = [rows(&containers["failed"]), rows(&answer["clusters_kept"])].concat();
    if !failed.is_empty() {
        answer["containers_failed"] = json!(failed);
    }
    let failed = blocking(move || {
        let failed = paths::remove_tree(&sandbox);
        // Something outside Ducky still holds what stayed: gone to the person now, and the
        // prune (hourly, and the first sandbox call after a start) deletes it again.
        if !failed.is_empty() {
            paths::mark_gone(&sandbox);
        }
        failed
    })
    .await?;
    forget_size(conv_id);
    // Last, once the teardown ended its apps and its box too: the tab's next read has none of them.
    let cid = conv_id.to_string();
    let (gone, kept) = blocking(move || {
        let (inv, asleep) = (inventory::shared(), vm_asleep(vm::production_for(&cid).as_deref()));
        let gone = rows_gone(inv.as_deref(), &before, &app_rows_of(&cid), asleep);
        (gone, containers_kept(inv.as_deref(), &cid, asleep))
    })
    .await
    .unwrap_or_default();
    answer["gone"] = json!(gone);
    if !kept.is_empty() {
        answer["containers_kept"] = json!(kept);
        answer["note"] = json!("A clear keeps the containers made one by one (containers_kept), running or not. Delete them on the Sandbox tab when nobody needs them.");
    }
    answer["ok"] = json!(failed.is_empty());
    answer["could_not_remove"] = json!(failed.iter().take(10).collect::<Vec<_>>());
    Ok(answer)
}

/// The rows `sandbox_rows` lists for one chat, by id: the engine's with their kind, and its
/// running apps. The sandbox's own row is left out (its folder is what `ok` answers for).
#[derive(Default)]
pub(super) struct Listed {
    pub(super) engine: Vec<(String, String)>,
    pub(super) apps: Vec<String>,
}

/// From the inventory's cache and the process table: asks the engine nothing. Blocking.
pub(super) fn listed_rows(inv: Option<&inventory::Inventory>, conv_id: &str) -> Listed {
    let engine = inv.map(inventory::Inventory::snapshots).unwrap_or_default().into_iter().flat_map(|s| s.rows).filter(|r| r.owner_chat == conv_id).map(|r| (r.kind, r.id)).collect();
    Listed { engine, apps: app_rows_of(conv_id) }
}

pub(super) fn app_rows_of(conv_id: &str) -> Vec<String> {
    programs::of(conv_id).iter().filter(|p| p.alive()).map(|p| format!("app:{conv_id}/{}", p.name)).collect()
}

/// After a clear: every kind that held one of the chat's rows is listed again now, and the ids
/// no longer listed are answered. A sleeping VM (`asleep`) is asked nothing: its rows stay saved
/// and are listed again once it is up. Blocking.
pub(super) fn rows_gone(inv: Option<&inventory::Inventory>, before: &Listed, apps_now: &[String], asleep: bool) -> Vec<String> {
    let mut gone = Vec::new();
    if let Some(inv) = inv {
        for kind in before.engine.iter().map(|(kind, _)| kind.as_str()).collect::<std::collections::BTreeSet<_>>() {
            inv.invalidate(Some(kind));
            if !asleep {
                inv.refresh(kind);
            }
        }
        let now: Vec<inventory::Row> = inv.snapshots().into_iter().flat_map(|s| s.rows).collect();
        gone.extend(before.engine.iter().map(|(_, id)| id).filter(|id| !now.iter().any(|r| r.id == **id)).cloned());
    }
    gone.extend(before.apps.iter().filter(|id| !apps_now.contains(id)).cloned());
    gone
}

/// The chat's lone containers still listed after a clear, with their state: a clear takes only
/// stacks, pods and clusters, so the answer names what stays. A sleeping VM (`asleep`) is asked
/// nothing: the saved rows answer. Blocking.
pub(super) fn containers_kept(inv: Option<&inventory::Inventory>, conv_id: &str, asleep: bool) -> Vec<String> {
    let Some(inv) = inv else { return Vec::new() };
    if !asleep {
        inv.refresh("service");
    }
    let rows = inv.snapshots().into_iter().flat_map(|s| s.rows);
    rows.filter(|r| r.owner_chat == conv_id && stoppable_here(r)).map(|r| format!("{} ({})", r.name, r.state)).collect()
}

/// `sandbox_clear`'s containers: the chat's stacks (`vm::stacks::clear_live`, named data kept by
/// its rule) and the pods its Kubernetes files started (`vm::kube_play::clear`), only this
/// chat's. No VM running: none of them runs and nothing is asked. Blocking.
pub(super) fn clear_containers(conv_id: &str) -> Value {
    let Some(engine) = vm::production_for(conv_id) else { return json!({"removed": [], "failed": []}) };
    let (mut removed, mut failed) = (Vec::<Value>::new(), Vec::<Value>::new());
    let root = paths::sandbox_dir(conv_id, false).unwrap_or_default();
    let now = crate::clock::now_secs();
    match containers::with_live(conv_id, "", &root, |ctx| vm::stacks::clear_live(conv_id, ctx.volumes, now)) {
        Ok(stacks) => {
            removed.extend(stacks["removed"].as_array().cloned().unwrap_or_default());
            failed.extend(stacks["failed"].as_array().cloned().unwrap_or_default());
        }
        Err(error) => failed.push(json!(error)),
    }
    match vm::kube_play::clear(&*engine, &vm::OwnerKey::new(conv_id.to_string(), String::new()), &vm::kube_play::runtime_dir()) {
        Ok(pods) => removed.extend(pods.into_iter().map(|pod| json!(format!("pod {pod}")))),
        Err(error) => failed.push(json!(error)),
    }
    json!({"removed": removed, "failed": failed})
}

/// Ports sandbox programs own (one chat's, or every chat's): the ones they were given and the
/// ones their process trees listen on.
pub(super) async fn owned_ports(conv_id: &str) -> Vec<i64> {
    programs::reap().await;
    let progs = if conv_id.is_empty() { programs::all() } else { programs::of(conv_id) };
    let given: Vec<i64> = progs.iter().flat_map(|prog| prog.ports.values().filter_map(Value::as_i64).collect::<Vec<_>>()).collect();
    if progs.is_empty() {
        return given;
    }
    let (procs, listening) = blocking(table_and_ports(progs.clone())).await.unwrap_or_default();
    let trees: Vec<i64> = progs.iter().flat_map(|prog| prog.tree(&procs)).collect();
    ports_owned(given, &trees, &listening)
}

/// The ports of this PC the chat's running containers publish (`rows::published_ports`), from
/// the shared inventory, listed again when it is stale, or now with `list` (never woken).
pub(super) async fn published_ports(conv_id: &str, list: bool) -> Vec<u16> {
    let cid = conv_id.to_string();
    blocking(move || {
        let Some(inv) = inventory::shared() else { return Vec::new() };
        if list {
            inv.refresh("service");
        } else {
            tools::services_fresh(&inv);
        }
        rows::published_ports(&inv, &cid)
    })
    .await
    .unwrap_or_default()
}

/// Every port a page or a call may open for the chat: its programs', its containers' and the
/// ones opened later on this PC's loopback (`publish.rs`; never one open to the home network).
pub(super) async fn served_ports(conv_id: &str) -> Vec<i64> {
    let (owned, published) = (owned_ports(conv_id).await, published_ports(conv_id, false).await);
    // Asked last and never kept: a port closed meanwhile is not in it.
    served(conv_id, owned, published, |chat| publish::open_ports(chat).into_iter().chain(cluster_ports(&cluster_options::ports_of(chat))).collect())
}

/// The PC's side of a cluster's opened ports (`cluster_options::ports_of`'s rows).
pub(super) fn cluster_ports(rows: &[Value]) -> Vec<u16> {
    rows.iter().filter_map(|row| row["local"].as_u64().and_then(|port| u16::try_from(port).ok())).collect()
}

/// [`served_ports`] with the opened ports' list passed; each port once.
pub(super) fn served(conv_id: &str, mut ports: Vec<i64>, published: Vec<u16>, opened: impl Fn(&str) -> Vec<u16>) -> Vec<i64> {
    for port in published.into_iter().chain(opened(conv_id)).map(i64::from) {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

/// What the processes `trees` listen on, the `given` ones first: a port Ducky handed out that
/// nothing in the sandbox bound is not the sandbox's (another program may hold it), and a
/// test Ducky serves its panel API one below the port it was given (Dec 11 2026).
pub(super) fn ports_owned(given: Vec<i64>, trees: &[i64], listening: &BTreeMap<i64, Vec<u16>>) -> Vec<i64> {
    let bound: Vec<i64> = trees.iter().flat_map(|pid| listening.get(pid).into_iter().flatten()).map(|port| i64::from(*port)).collect();
    let mut owned: Vec<i64> = given.into_iter().filter(|port| bound.contains(port)).collect();
    owned.extend(bound.into_iter().filter(|port| !owned.contains(port)).collect::<Vec<_>>());
    owned
}

/// The process in `conv_id`'s program trees that listens on `port`: the relay connects in its
/// network namespace (`relay::Namespace`). Blocking.
pub(crate) fn listener_of(conv_id: &str, port: u16) -> Option<i64> {
    let progs = programs::of(conv_id);
    let (procs, listening) = table_and_ports(progs.clone())();
    let trees: Vec<i64> = progs.iter().flat_map(|prog| prog.tree(&procs)).collect();
    listener_in(&trees, &listening, port)
}

pub(super) fn listener_in(trees: &[i64], listening: &BTreeMap<i64, Vec<u16>>, port: u16) -> Option<i64> {
    trees.iter().copied().find(|pid| listening.get(pid).is_some_and(|ports| ports.contains(&port)))
}
