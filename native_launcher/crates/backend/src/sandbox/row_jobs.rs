//! What the buttons of a row do: start, stop and remove containers, pods, stacks and clusters.

use super::*;

/// What a cluster row's Remove answers: its guarded teardown (S7.10) has no adapter here yet.
pub(super) const CLUSTER_REMOVE: &str = "Remove a cluster from its Kubernetes page.";

/// `panel::RowActions`, on `row_action`'s blocking thread: the tab's Start / Remove, image
/// remove and VM start / stop. The row and its owner come from the inventory, never from the
/// caller's text.
pub(super) fn row_actions(name: &'static str, args: Fields) -> Value {
    // An image is removed where it is; the rest reads its engine by the row's chat below, and only
    // asks here whether any machine is set up.
    let engine = match name {
        "sandbox_image_remove" => vm::production_of(&inventory::find_image(&text(&args, "id"), "").1),
        _ => vm::every_vm().first().and_then(|(machine, _)| vm::production_of(machine)),
    };
    row_actions_with(name, &args, inventory::shared().as_deref(), engine.as_deref(), &tab_job)
}

/// Slow work a tab action hands off: its job key and the work. Production runs it as a
/// [`tab_job`]; a test runs it inline.
pub(super) type Defer<'a> = &'a dyn Fn(String, Box<dyn FnOnce() -> Value + Send>) -> Value;

/// The tab's Start, Stop and Restart, off the panel's call: a restart took about 45 s and a stop
/// up to 30 s, so the 30 s call answered "timed out" for work that went on and finished (S9.23
/// rerun 4). Keyed like the operation; read with `sandbox_job(job_id)` ([`tab_job_status`]).
pub(super) static TAB_JOBS: LazyLock<Mutex<TabJobs>> = LazyLock::new(Mutex::default);
pub(super) type TabJobs = Vec<(String, Value)>;
/// Finished tab jobs kept for the tab to read.
pub(super) const TAB_JOBS_KEPT: usize = 64;

/// Run `work` as tab job `key` and answer `{ok, job}` at once. That job still running (a double
/// click) is answered again, never run twice; a finished one runs again.
pub(super) fn tab_job(key: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
    tab_job_in(&mut locked(&TAB_JOBS), key, work)
}

/// [`tab_job`] for a caller that looked at the jobs first and holds them still.
pub(super) fn tab_job_in(jobs: &mut TabJobs, key: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
    let job = json!({"id": key, "state": "running", "started": compose_preview::now_secs(), "ended": null});
    if let Some((_, running)) = jobs.iter().find(|(id, job)| *id == key && job["state"] == "running") {
        return json!({"ok": true, "job": running});
    }
    jobs.retain(|(id, _)| *id != key);
    while jobs.len() >= TAB_JOBS_KEPT {
        let Some(at) = jobs.iter().position(|(_, job)| job["state"] != "running") else { break };
        jobs.remove(at);
    }
    jobs.push((key.clone(), job.clone()));
    std::thread::spawn(move || {
        let out = work();
        let mut jobs = locked(&TAB_JOBS);
        if let Some((_, job)) = jobs.iter_mut().find(|(id, _)| *id == key) {
            job["state"] = json!(if out["ok"] == true { "done" } else { "failed" });
            job["ended"] = json!(compose_preview::now_secs());
            job["error"] = out["error"].clone();
            job["result"] = out;
        }
    });
    json!({"ok": true, "job": job})
}

/// A tab job by its id (`sandbox_job`), or None for any other job id.
pub(crate) fn tab_job_status(id: &str) -> Option<Value> {
    locked(&TAB_JOBS).iter().find(|(key, _)| key == id).map(|(_, job)| job.clone())
}

/// Every kept tab job, oldest first: the Activity page lists them with the journal's.
pub(crate) fn tab_jobs_kept() -> Vec<Value> {
    locked(&TAB_JOBS).iter().map(|(_, job)| job.clone()).collect()
}

/// A VM start's answer with what stopped inside it and what runs again (`vm::Vm::what_is_down`).
pub(super) fn with_told(mut answer: Value, told: Option<Value>) -> Value {
    if let (Some(answer), Some(Value::Object(told))) = (answer.as_object_mut(), told) {
        answer.extend(told);
    }
    answer
}

pub(super) fn row_actions_with(name: &str, args: &Fields, inv: Option<&inventory::Inventory>, engine: Option<&dyn vm::Engine>, defer: Defer) -> Value {
    let refuse = |code: &str, error: String| json!({"ok": false, "code": code, "error": error});
    let action = text(args, "action");
    let served = match name {
        "sandbox_action" => matches!(action.as_str(), "start" | "delete" | "remove" | "stop" | "restart"),
        _ => matches!(name, "sandbox_image_remove" | "sandbox_vm_start" | "sandbox_vm_stop"),
    };
    if !served {
        let what = if name == "sandbox_action" { format!("the '{action}' action") } else { format!("'{name}'") };
        return refuse("unsupported", format!("The Sandbox tab's {what} isn't served yet."));
    }
    let click = match wsl::LocalClick::from_panel(true) {
        Ok(click) => click,
        Err(error) => return refuse("forbidden", error),
    };
    // Start is how the VM first comes up: it needs neither the inventory nor a running engine. The
    // button is the shared machine's; a sandbox's own one comes up with its first job.
    if name == "sandbox_vm_start" {
        let answer = actions::vm_start(&actions::START, &click, actions::START_ANSWER, || vm::vm().set_up_blocking());
        return if answer["ok"] == true { with_told(answer, vm::vm().what_is_down()) } else { answer };
    }
    let (Some(inv), Some(engine)) = (inv, engine) else {
        return refuse("disconnected", "Ducky's Linux VM is not set up on this PC yet.".into());
    };
    let target = if name == "sandbox_image_remove" { text(args, "id") } else { text(args, "row_id") };
    // Keyed by the rows as the backend has them now, never by what the tab sent: the tab sent
    // null, so every Start of a row had one key and replayed the first start's answer (S9.23).
    // Each start, stop and restart lists the rows again when it ends, so the next click is new;
    // a double click with nothing changed between still runs once.
    let current = rows::generation(Some(inv));
    let op = tab_op(name, &action, &target, inv);
    match name {
        // The person's stop, of every machine: whatever this run did with one, its failure said.
        "sandbox_vm_stop" => actions::vm_stop(inv, &click, actions::STOP_ANSWER, vm::stop_every_for_person),
        "sandbox_image_remove" => {
            // ponytail: an image row with no chat runs under the tab's own owner key.
            let owner = inv.snapshot("image").and_then(|s| s.rows.into_iter().find(|r| r.id == target || r.name == target)).map(|r| r.owner_chat).filter(|o| !o.is_empty()).unwrap_or_else(|| "sandbox-tab".into());
            let force = crate::store::pyjson::truthy(args.get("force").unwrap_or(&Value::Null));
            actions::image_remove(inv, Some(engine), &vm::OwnerKey::new(owner.clone(), owner), &click, &target, force, &op)
        }
        _ => {
            if let Some(id) = target.strip_prefix(STACK_ROW) {
                return stack_project_action(args, id, &action, "", op.0.clone(), defer, &owns_stack);
            }
            if let Some(id) = target.strip_prefix(POD_ROW) {
                return pod_action(args, id, &action, op.0.clone(), defer, &played_pods());
            }
            let Some(row) = inv.snapshots().into_iter().flat_map(|s| s.rows).find(|r| r.id == target) else {
                return refuse("not_found", format!("No row '{target}' in the Sandbox tab: refresh it."));
            };
            if let Some(no) = one_shot(&action, &row.name) {
                return no;
            }
            // One container of a Kubernetes-file pod: the pod's own start, stop or restart.
            if let Some(pod) = pod_of(&row).filter(|_| matches!(action.as_str(), "start" | "stop" | "restart")) {
                let id = format!("{}/{pod}", row.owner_chat);
                return pod_action(args, &id, &action, op.0.clone(), defer, &played_pods());
            }
            // One container of a stack: that service's own compose job, under the chat that owns it.
            if let Some((project, service)) = stack_service(&row).filter(|_| matches!(action.as_str(), "start" | "stop" | "restart")) {
                let id = format!("{}/{project}", row.owner_chat);
                return stack_project_action(args, &id, &action, &service, op.0.clone(), defer, &owns_stack);
            }
            // An image run's Delete is its Stop (`stop_image_run`: removed, and its background run
            // ended). `remove_container` removed the container but left the run's record, so the
            // tab still listed a "stopped" app for it (macOS walls-live, one-shot row).
            let run_delete = matches!(action.as_str(), "delete" | "remove") && vm::run_image::is_run_name(&row.name);
            if run_delete || matches!(action.as_str(), "stop" | "restart") {
                // A lone container is a `service` row in the inventory (`rows::parse_ps`): the
                // chat's saved container behind it stops here (`podman stop`, never compose).
                // Stacks, pods and clusters stop through their own pages.
                if !stoppable_here(&row) {
                    return refuse("unsupported", format!("The Sandbox tab's '{action}' on a {} row isn't served here.", row.kind));
                }
                if args.get("generation").and_then(Value::as_u64).is_some_and(|seen| seen != current) {
                    return json!({"ok": false, "code": "stale_generation", "error": "The Sandbox tab's rows changed since you picked them; nothing ran.", "fix": "Look at the rows again, then retry."});
                }
                let restart = action == "restart";
                return defer(op.0, Box::new(move || {
                    let out = stop_container_row(&row, restart);
                    // An image run's container goes with its stop.
                    if out["removed"] == true {
                        services_gone(move |r| r.id == row.id);
                    }
                    relist_shared();
                    out
                }));
            }
            let owner = vm::OwnerKey::new(row.owner_chat.clone(), row.owner_chat.clone());
            if action == "start" {
                // Checked here, run as a job: the start's own engine and rows are read again there.
                let key = op.0.clone();
                return defer(key, Box::new(move || {
                    let (Some(inv), Some(engine)) = (inventory::shared(), vm::production_for(&row.owner_chat)) else {
                        return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
                    };
                    let Ok(click) = wsl::LocalClick::from_panel(true) else { return json!({"ok": false, "code": "forbidden"}) };
                    let model = |_: &str, _: &str| -> Option<String> { None };
                    let ctx = actions::Ctx { inv: &inv, engine: Some(engine.as_ref()), owner: &owner, model: &model };
                    let out = actions::start_container(&ctx, &click, &row.owner_chat, &row.name, &op);
                    relist(&inv);
                    out
                }));
            }
            // Delete is a job too: `podman rm` and the relist after it took past the call's 30 s
            // in macOS's VM (each engine call goes through `limactl shell`), so the tab heard
            // "timed out" for a remove that went on and finished.
            // ponytail: no reader of the verified private compose / kube file on main yet, so a
            // stack or pod row answers `unsupported` from `start_job` / `remove_jobs`.
            defer(op.0.clone(), Box::new(move || {
                let (Some(inv), Some(engine)) = (inventory::shared(), vm::production_for(&row.owner_chat)) else {
                    return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
                };
                let Ok(click) = wsl::LocalClick::from_panel(true) else { return json!({"ok": false, "code": "forbidden"}) };
                let model = |_: &str, _: &str| -> Option<String> { None };
                let ctx = actions::Ctx { inv: &inv, engine: Some(engine.as_ref()), owner: &owner, model: &model };
                let out = actions::remove_container(&ctx, &click, &row.owner_chat, &row.name, &|_| Err(CLUSTER_REMOVE.to_string()), &op);
                // Before the rows are read again: a list without it means its volumes are free.
                if out["ok"] == true {
                    if let Err(why) = containers::live_volumes().and_then(|v| v.container_gone(&row.owner_chat, &row.name)) {
                        tracing::warn!(container = %row.name, %why, "a deleted container's volumes still name it");
                    }
                }
                relist(&inv);
                out
            }))
        }
    }
}

/// The tab's project rows: `stack:<chat>/<compose project>` (the rows' `detail.project`).
pub(super) const STACK_ROW: &str = "stack:";
/// The tab's Kubernetes-file pod rows: `pod:<chat>/<pod>` (`rows::chat_rows`).
pub(super) const POD_ROW: &str = "pod:";

/// The pods the chats' Kubernetes files made, as `(pod, chat)`: Ducky's own record.
pub(super) fn played_pods() -> Vec<(String, String)> {
    vm::kube_play::pod_owners(&vm::kube_play::runtime_dir())
}

/// The pod a container row belongs to (`rows::parse_ps` detail), when it has an owner.
pub(super) fn pod_of(row: &inventory::Row) -> Option<String> {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let pod = detail["pod"].as_str().unwrap_or_default();
    (row.kind == "service" && !pod.is_empty() && !row.owner_chat.is_empty() && detail["infra"] != true).then(|| pod.to_string())
}

/// `sandbox_action` on a pod row: start, stop or restart of that chat's pod (`podman pod …`) as
/// one tab job. The pod must be one this chat's played file made (`owners`, from
/// `kube_play::pod_owners`), never guessed from its name; another chat's is not found.
/// Taking it down is `sandbox_kube_delete`'s (its claims stay).
pub(super) fn pod_action(args: &Fields, id: &str, action: &str, key: String, defer: Defer, owners: &[(String, String)]) -> Value {
    let not_found = || json!({"ok": false, "code": "not_found", "error": format!("No row '{POD_ROW}{id}' in the Sandbox tab: refresh it.")});
    let Some((chat, pod)) = id.split_once('/').filter(|(chat, pod)| !chat.is_empty() && !pod.is_empty()) else {
        return not_found();
    };
    let asking = [text(args, "chat_id"), text(args, "conv_id")].into_iter().find(|c| !c.is_empty());
    if asking.is_some_and(|asking| asking != chat) || !owners.iter().any(|(p, c)| p == pod && c == chat) {
        return not_found();
    }
    if !matches!(action, "start" | "stop" | "restart") {
        return json!({"ok": false, "code": "unsupported", "error": "A Kubernetes-file pod is started, stopped or restarted here; sandbox_kube_delete takes it down (its claims stay)."});
    }
    let (chat, pod, action) = (chat.to_string(), pod.to_string(), action.to_string());
    defer(key, Box::new(move || {
        let Some(engine) = vm::production_for(&chat) else {
            return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
        };
        if action != "stop" {
            if let Some(why) = pod_start_refusal(&*engine, &chat, &pod, || net_rules::for_build(&chat, "")) {
                return json!({"ok": false, "code": "forbidden", "error": why});
            }
        }
        let job = vm::JobSpec { program: "podman".into(), args: pod_args(&action, &pod), cwd: None, env: Vec::new(), timeout: Duration::from_secs(120) };
        let op = vm::OperationKey(format!("tab-pod-{action}-{pod}-{}", crate::api::uuid4()));
        let out = match vm::Commands::run(&*engine, &op, &vm::OwnerKey::new(chat.clone(), String::new()), &job) {
            Ok(ran) if ran.exit_code == 0 => json!({"ok": true, "pod": pod, "action": action}),
            Ok(ran) => json!({"ok": false, "error": format!("podman pod {action} failed: {}", String::from_utf8_lossy(&ran.stderr).trim().chars().take(400).collect::<String>())}),
            Err(error) => json!({"ok": false, "error": error.to_string()}),
        };
        relist_shared();
        out
    }))
}

/// Why a pod may not start now: the project has a network rule (a pod would not pass its gate),
/// or the pod is from before Ducky closed the home network to containers. An answer that can't
/// be read is a refusal too. Blocking.
pub(super) fn pod_start_refusal(engine: &dyn vm::Engine, chat: &str, pod: &str, network: impl FnOnce() -> net_rules::BuildNetwork) -> Option<String> {
    if let Some(why) = vm::kind::network_refusal(&network(), "", None) {
        return Some(why);
    }
    let args = ["pod", "inspect", "--format", "{{.InfraContainerID}}", pod].map(String::from).to_vec();
    let job = vm::JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout: Duration::from_secs(60) };
    let op = vm::OperationKey(format!("pod-network-{}", crate::api::uuid4()));
    let infra = match vm::Commands::run(engine, &op, &vm::OwnerKey::new(chat, ""), &job) {
        Ok(ran) if ran.exit_code == 0 => String::from_utf8_lossy(&ran.stdout).trim().to_string(),
        Ok(ran) => return Some(format!("{pod}'s network could not be read, so it was not started: {}", String::from_utf8_lossy(&ran.stderr).trim())),
        Err(error) => return Some(format!("{pod}'s network could not be read, so it was not started: {error}")),
    };
    match containers::on_open_network(engine, chat, &infra) {
        Ok(false) => None,
        Ok(true) => Some(format!("{pod} was made before Ducky closed the home network to containers, so it was not started. Take it down with sandbox_kube_delete and apply its file again; its claims stay.")),
        Err(why) => Some(why),
    }
}

pub(super) fn pod_args(action: &str, pod: &str) -> Vec<String> {
    vec!["pod".into(), action.into(), pod.into()]
}

/// After a clear: the rows are listed again until none of the chat's stack or pod containers
/// is there (a bounded wait, `SETTLE`), so the tab never shows a cleared one as running. What
/// is still listed then is named. Blocking; no VM: nothing to wait for.
#[allow(clippy::disallowed_methods)] // sleeps on `clear`'s blocking thread only
pub(super) fn settle_cleared(conv_id: &str) -> Vec<String> {
    const SETTLE: Duration = Duration::from_secs(30);
    let Some(inv) = inventory::shared() else { return Vec::new() };
    let started = std::time::Instant::now();
    loop {
        let left = cleared_left(&inv.refresh("service").map(|s| s.rows).unwrap_or_default(), conv_id);
        if left.is_empty() || started.elapsed() >= SETTLE {
            return left;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The chat's stack and pod containers still in `rows` (a pod's infra container counts: it is
/// part of the pod that should be gone).
pub(super) fn cleared_left(rows: &[inventory::Row], conv_id: &str) -> Vec<String> {
    rows.iter()
        .filter(|r| r.owner_chat == conv_id)
        .filter(|r| {
            let d: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            ["project", "pod"].iter().any(|k| !d[*k].as_str().unwrap_or_default().is_empty())
        })
        .map(|r| format!("{} ({})", r.name, r.state))
        .collect()
}

/// `sandbox_action` on a project row: start, stop, restart or remove of that chat's whole
/// compose project as one tab job (`vm::stacks::stack_action` through the agents' own
/// `tools::stack_call`); with `service`, that one service's start, stop or restart. A project
/// the chat doesn't own, or another asking chat's, is not found, as an unknown container row
/// is; on Linux no container runs.
pub(super) fn stack_project_action(args: &Fields, id: &str, action: &str, service: &str, key: String, defer: Defer, owns: &dyn Fn(&str, &str) -> bool) -> Value {
    let not_found = || json!({"ok": false, "code": "not_found", "error": format!("No row '{STACK_ROW}{id}' in the Sandbox tab: refresh it.")});
    let Some((chat, project)) = id.split_once('/').filter(|(chat, project)| !chat.is_empty() && !project.is_empty()) else {
        return not_found();
    };
    let asking = [text(args, "chat_id"), text(args, "conv_id")].into_iter().find(|c| !c.is_empty());
    if asking.is_some_and(|asking| asking != chat) || !owns(chat, project) {
        return not_found();
    }
    if let Some(why) = vm::refusal_here(vm::Later::Stacks) {
        return json!({"ok": false, "code": "unsupported", "error": why});
    }
    let (chat, project, action, service) = (chat.to_string(), project.to_string(), action.to_string(), service.to_string());
    defer(key, Box::new(move || {
        let sandbox = match paths::sandbox_dir(&chat, false) {
            Ok(dir) => dir,
            Err(why) => return json!({"ok": false, "code": "not_found", "error": why}),
        };
        let me = tools::agent_reads::Caller { chat, project: String::new() };
        let out = tools::stack_call(&me, &sandbox, false, |ctx| vm::stacks::stack_action(ctx, &project, &action, &service));
        if out["ok"] == true && matches!(action.as_str(), "delete" | "remove") {
            services_gone(move |r| of_stack(r, &me.chat, &project));
        }
        relist_shared();
        out
    }))
}

/// A stack's container row: its compose project and service (`rows::parse_ps` detail). Pods'
/// and clusters' parts are not stack services.
pub(super) fn stack_service(row: &inventory::Row) -> Option<(String, String)> {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let field = |key: &str| detail[key].as_str().unwrap_or_default().to_string();
    let (project, service) = (field("project"), field("service"));
    (row.kind == "service" && !project.is_empty() && !service.is_empty() && field("pod").is_empty() && field("cluster").is_empty()).then_some((project, service))
}

/// Whether a container row is part of `chat`'s compose project `project`: what taking the
/// stack down removes.
pub(super) fn of_stack(row: &inventory::Row, chat: &str, project: &str) -> bool {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    row.owner_chat == chat && detail["project"] == project
}

/// What a container row is a part of: a Kubernetes-file pod or a stack's service. `None`: a
/// container of its own (or a cluster's node).
pub(super) enum Part {
    Pod(String),
    Service { project: String, service: String },
}

pub(super) fn part_of(row: &inventory::Row) -> Option<Part> {
    pod_of(row).map(Part::Pod).or_else(|| stack_service(row).map(|(project, service)| Part::Service { project, service }))
}

/// Start, stop or restart of a stack's service or a pod's container for the chat that owns it
/// (the agents' `sandbox_service_action`): the tab's own [`pod_action`] and
/// [`stack_project_action`], run here and answered when done. Blocking.
pub(super) fn part_action(row: &inventory::Row, action: &str) -> Value {
    let (args, now) = (Fields::new(), |_: String, work: Box<dyn FnOnce() -> Value + Send>| work());
    match part_of(row) {
        Some(Part::Pod(pod)) => pod_action(&args, &format!("{}/{pod}", row.owner_chat), action, String::new(), &now, &played_pods()),
        Some(Part::Service { project, service }) => stack_project_action(&args, &format!("{}/{project}", row.owner_chat), action, &service, String::new(), &now, &owns_stack),
        None => json!({"ok": false, "code": "unsupported", "error": format!("{} is a container of its own.", row.name)}),
    }
}

/// Whether `chat` has the stack `project` up (by compose project or stack name).
pub(super) fn owns_stack(chat: &str, project: &str) -> bool {
    vm::stacks::production().is_ok_and(|store| store.mine(chat).iter().any(|s| s.project == project || s.name == project))
}

/// A tab action's key: the rows' generation as the backend has it now.
pub(super) fn tab_op(name: &str, action: &str, target: &str, inv: &inventory::Inventory) -> vm::OperationKey {
    vm::OperationKey(format!("tab-{name}-{action}-{target}-{}", rows::generation(Some(inv))))
}

/// After a row action: the rows are listed again now, so the tab and the Apps menu show the
/// new state (they showed "stopped" for a container serving 200) and the next action's key and
/// generation are new.
pub(super) fn relist(inv: &inventory::Inventory) {
    inv.invalidate(None);
    for kind in inv.kinds() {
        inv.refresh(&kind);
    }
}

/// [`relist`] on the app's inventory, from a tab job's thread.
pub(super) fn relist_shared() {
    if let Some(inv) = inventory::shared() {
        relist(&inv);
    }
}

/// A delete ended well: its container rows leave the list now ([`inventory::Inventory::gone`]),
/// before the engine is asked again, which on a slow PC takes a minute.
pub(super) fn services_gone(deleted: impl Fn(&inventory::Row) -> bool + Send + 'static) {
    if let Some(inv) = inventory::shared() {
        inv.gone("service", deleted);
    }
}

/// A row the tab's Stop and Restart serve: a lone container, never a stack's, pod's or
/// cluster's part nor Ducky's own box.
pub(super) fn stoppable_here(row: &inventory::Row) -> bool {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let part_of = ["project", "pod", "cluster"].iter().any(|k| !detail[*k].as_str().unwrap_or_default().is_empty());
    row.kind == "container" || (row.kind == "service" && !part_of && detail["box"] != true && detail["infra"] != true)
}

/// What a Stop answers when the VM isn't running: nothing was woken to stop it.
pub(super) const ASLEEP_STOPPED: &str = "Ducky's Linux VM is asleep, so the container is already stopped.";

/// True when the VM runs no container now (asleep, stopping, absent): a stop wakes nothing.
pub(super) fn vm_asleep(engine: Option<&dyn vm::Engine>) -> bool {
    !matches!(engine.map(|engine| engine.state()), Some(vm::EngineState::Ready | vm::EngineState::Starting))
}

/// Stop (or restart) a plain container row: that chat's saved container (`containers::stop` /
/// `restart`, which never starts after a failed stop), under the row's own chat.
pub(super) fn stop_container_row(row: &inventory::Row, restart: bool) -> Value {
    let Ok(root) = paths::sandbox_dir(&row.owner_chat, false) else {
        return json!({"ok": false, "code": "not_found", "error": format!("The chat that owns '{}' has no sandbox now.", row.name)});
    };
    let (name, owner_chat) = (row.name.clone(), row.owner_chat.clone());
    containers::with_live(&row.owner_chat, "", &root, |ctx| {
        // An image run is never a saved container: its name reads like a service's (`run-3`).
        let saved = if vm::run_image::is_run_name(&name) { None } else { containers::known(ctx, &name).map(|rec| rec.spec.name) };
        let Some(saved) = saved else {
            if vm::run_image::is_run_name(&name) {
                return stop_image_run(ctx.engine, &owner_chat, &name, restart);
            }
            return json!({"ok": false, "code": "unsupported", "error": format!("'{name}' isn't one of this chat's saved containers, so Ducky can't stop it from here.")});
        };
        let asleep = !restart && vm_asleep(ctx.engine);
        let mut out = containers::saved_reply(&saved, if restart { containers::restart(ctx, &saved) } else { containers::stop(ctx, &saved) });
        if asleep && out["ok"] == true {
            out["note"] = json!(ASLEEP_STOPPED);
        }
        out
    })
    .unwrap_or_else(|error| json!({"ok": false, "code": "disconnected", "error": error}))
}

/// Start or Restart on an image run, refused at once (never from a job that answers later): a
/// run is one-shot, its Stop removes it.
pub(super) fn one_shot(action: &str, name: &str) -> Option<Value> {
    (matches!(action, "start" | "restart") && vm::run_image::is_run_name(name)).then(|| json!({"ok": false, "code": "unsupported", "error": IMAGE_RUN_ONE_SHOT}))
}

/// What the tab says about an image run: why its row goes when it stops and offers no Start.
pub(super) const IMAGE_RUN_ONE_SHOT: &str = "An image run is one-shot: stopping it removes its container, so there is nothing to start again. Run it again with sandbox_run.";

/// The tab's Stop on an image run (`sandbox_run` with an image): the run is stopped and its
/// container removed (`run_image::stop`, as `sandbox_stop` does), and its background run ends
/// as stopped. Restart is refused: a run is one-shot by design.
pub(super) fn stop_image_run(engine: Option<&dyn vm::Engine>, owner_chat: &str, name: &str, restart: bool) -> Value {
    if restart {
        return json!({"ok": false, "code": "unsupported", "error": IMAGE_RUN_ONE_SHOT});
    }
    let Some(engine) = engine else {
        return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
    };
    if !vm::run_image::stop(engine, &vm::OwnerKey::new(owner_chat, owner_chat), name) {
        return json!({"ok": false, "code": "stop_failed", "error": format!("Podman didn't remove '{name}'; it may still run. Try Stop again.")});
    }
    let session = locked(&BACKGROUND).iter().find(|(_, run)| run.conv_id == owner_chat && run.container.as_deref() == Some(name)).map(|(id, _)| id.clone());
    if let Some(session) = session {
        ended_by_stop(&session);
    }
    json!({"ok": true, "stopped": true, "removed": true, "container": name, "note": IMAGE_RUN_ONE_SHOT})
}

/// The VM's readiness from its engine's state, never waking it. No engine yet: not installed. The
/// question is whether this PC has the VM at all, so the shared machine answers for every chat.
pub(super) fn vm_req() -> walls::VmReq {
    vm::req_from(vm::production().map(|engine| engine.state()))
}

/// The agents' reads get the shared inventory's cached rows (S6.19b).
// ponytail: connected once at start-up; a VM first set up later feeds them after a restart.
pub(super) async fn connect_reads() {
    if let Ok(Some(inventory)) = blocking(inventory::shared).await {
        tools::agent_reads::connect(Arc::new(tools::InventoryFeed(inventory)));
    }
}
