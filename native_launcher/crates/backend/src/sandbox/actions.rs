//! S8.18: the Sandbox tab's lifecycle clicks. `sandbox_start_container`,
//! `sandbox_remove_container`, `sandbox_image_remove`, `sandbox_vm_start` and
//! `sandbox_vm_stop` are the person's own click on this PC (`Reach::ThisPc`, a
//! [`LocalClick`]), never agent tools. Each answers `{ok, error?}`.
//!
//! A click names a row; the row is resolved from the chat's current rows (label
//! `ducky.chat`), never from the caller's text. Named data always stays: no `-v`, no
//! `--volumes`, no forced `kube down`.

use std::sync::{Arc, Condvar, Mutex};

use serde_json::{json, Value};

use super::inventory::Inventory;
use super::locked;
use super::rows::chat_rows;
use super::vm::control::{self, image_matches, is_box_image, owner_job, remove_jobs, rmi_job, start_job};
use super::vm::{Engine, EngineState, JobSpec, OperationKey, OwnerKey, VmError, VmResult};
use super::wsl::LocalClick;

/// The `sandbox.images` kinds these clicks count under (S8.3).
pub const COUNT_START: &str = "start";
pub const COUNT_REMOVE: &str = "remove";
pub const COUNT_IMAGE_REMOVE: &str = "image_remove";

/// What a row click needs. `model` answers the verified private compose or kube file for
/// a `(kind, name)` row (S7.5 / S7.8), None when there is none.
pub struct Ctx<'a> {
    pub inv: &'a Inventory,
    pub engine: Option<&'a dyn Engine>,
    pub owner: &'a OwnerKey,
    pub model: &'a dyn Fn(&str, &str) -> Option<String>,
}

fn fail(code: &str, error: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "error": error.into()})
}

/// The engine, ready for a click (a sleeping one wakes on the run), or why not.
fn ready(engine: Option<&dyn Engine>) -> Result<&dyn Engine, Value> {
    let Some(engine) = engine else {
        return Err(fail("disconnected", "Ducky's Linux VM is not set up on this PC yet."));
    };
    match engine.state() {
        EngineState::Ready | EngineState::Starting | EngineState::Sleeping => Ok(engine),
        EngineState::Refused { reason, fix } => Err(fail("refused", format!("{reason}. Fix: {fix}."))),
        EngineState::Absent => Err(fail("refused", "Ducky's Linux VM is not installed: install it from Settings.")),
        EngineState::Stale => Err(fail("refused", "Ducky's Linux VM is out of date: update it in Settings.")),
        EngineState::Stopping => Err(fail("disconnected", "Ducky's Linux VM is stopping: try again in a moment.")),
    }
}

fn exec(engine: &dyn Engine, owner: &OwnerKey, op: &OperationKey, step: usize, job: &JobSpec) -> Result<String, Value> {
    match engine.run(&OperationKey(format!("{}-{step}", op.0)), owner, job) {
        Ok(done) if done.exit_code == 0 => Ok(String::from_utf8_lossy(&done.stdout).trim().to_string()),
        Ok(done) => Err(fail("unknown", String::from_utf8_lossy(&done.stderr).trim().to_string())),
        Err(e) => Err(fail("unknown", e.to_string())),
    }
}

fn find_row(inv: &Inventory, conv_id: &str, name: &str) -> Result<Value, Value> {
    chat_rows(inv)
        .into_iter()
        .find(|r| r["conv_id"] == conv_id && r["name"] == name)
        .ok_or_else(|| fail("not_found", format!("No container, stack or cluster '{name}' in this chat.")))
}

/// `sandbox_start_container(conv_id, name)`: starts the chat's own stopped stack, pod or
/// container. A cluster answers how to start one.
pub fn start_container(ctx: &Ctx, click: &LocalClick, conv_id: &str, name: &str, op: &OperationKey) -> Value {
    start_container_with(ctx, click, conv_id, name, op, &super::containers::start_live)
}

/// [`start_container`]; `remake` starts a container that is still on the open network, which a
/// plain `podman start` would put back on it (`containers::start`).
fn start_container_with(ctx: &Ctx, _click: &LocalClick, conv_id: &str, name: &str, op: &OperationKey, remake: &dyn Fn(&str, &str) -> Value) -> Value {
    let row = match find_row(ctx.inv, conv_id, name) {
        Ok(row) => row,
        Err(answer) => return answer,
    };
    let kind = row["kind"].as_str().unwrap_or_default();
    let mut job = match start_job(kind, name, (ctx.model)(kind, name).as_deref()) {
        Ok(job) => job,
        Err(why) => return fail("unsupported", why),
    };
    // Podman starts no paused container: its Start is a resume.
    let paused = |rows: Vec<super::inventory::Row>| rows.iter().any(|r| r.name == name && r.owner_chat == conv_id && r.state == "paused");
    if kind == "container" && ctx.inv.snapshot("service").is_some_and(|s| paused(s.rows)) {
        job.args = vec!["unpause".into(), name.into()];
    } else if kind == "container" {
        match ready(ctx.engine).and_then(|engine| super::containers::on_open_network(engine, conv_id, name).map_err(|why| fail("unknown", why))) {
            Ok(false) => {}
            Ok(true) => {
                let made = remake(conv_id, name);
                ctx.inv.invalidate(Some("service"));
                if made["ok"] != true {
                    return made;
                }
                return json!({"ok": true, "name": name, "kind": kind, "started": true, "remade": true});
            }
            Err(answer) => return answer,
        }
    }
    let done = ready(ctx.engine).and_then(|engine| exec(engine, ctx.owner, op, 0, &job));
    ctx.inv.invalidate(Some("service"));
    match done {
        Ok(_) => json!({"ok": true, "name": name, "kind": kind, "started": true}),
        Err(answer) => answer,
    }
}

/// `sandbox_remove_container(conv_id, name)`: removes the chat's own row and keeps its
/// named data. A cluster goes only through `teardown` (S7.10's guarded teardown), which
/// answers the impact it had. A container is checked against the engine itself right
/// before it is removed.
pub fn remove_container(
    ctx: &Ctx,
    _click: &LocalClick,
    conv_id: &str,
    name: &str,
    teardown: &dyn Fn(&str) -> Result<String, String>,
    op: &OperationKey,
) -> Value {
    let row = match find_row(ctx.inv, conv_id, name) {
        Ok(row) => row,
        Err(answer) => return answer,
    };
    let kind = row["kind"].as_str().unwrap_or_default();
    if kind == "cluster" {
        ctx.inv.invalidate(None);
        return match teardown(name) {
            Ok(impact) => json!({"ok": true, "name": name, "kind": kind, "removed": true, "impact": impact}),
            Err(why) => fail("unknown", why),
        };
    }
    let jobs = match remove_jobs(kind, name, (ctx.model)(kind, name).as_deref()) {
        Ok(jobs) => jobs,
        Err(why) => return fail("unsupported", why),
    };
    let engine = match ready(ctx.engine) {
        Ok(engine) => engine,
        Err(answer) => return answer,
    };
    if kind == "container" {
        match exec(engine, ctx.owner, op, 0, &owner_job(name)) {
            Ok(label) if label == conv_id => {}
            Ok(_) => return fail("not_found", format!("'{name}' is no longer this chat's: nothing was removed.")),
            Err(answer) => return answer,
        }
    }
    let done = jobs.iter().enumerate().try_for_each(|(i, job)| exec(engine, ctx.owner, op, i + 1, job).map(|_| ()));
    ctx.inv.invalidate(Some("service"));
    // On a slow PC the engine's next list takes a minute: the row goes now.
    if let (Ok(()), "container", Some(id)) = (&done, kind, row["id"].as_str().map(String::from)) {
        ctx.inv.gone("service", move |r| r.id == id);
    }
    match done {
        Ok(()) => json!({"ok": true, "name": name, "kind": kind, "removed": true, "kept": "named volumes"}),
        Err(answer) => answer,
    }
}

/// `sandbox_image_remove(id, force)`: removes one image the tab lists (S8.12). An image a
/// container uses (any chat, stopped too) or one listed more than once is never removed,
/// force or not; `force` only lets Ducky's own `ducky-box` image go.
pub fn image_remove(inv: &Inventory, engine: Option<&dyn Engine>, owner: &OwnerKey, _click: &LocalClick, id: &str, force: bool, op: &OperationKey) -> Value {
    // A run or build answers `sha256:<hex>`; the engine lists the bare hex.
    let wanted = id.strip_prefix("sha256:").unwrap_or(id);
    let is = |r: &&super::inventory::Row| r.id.strip_prefix("sha256:").unwrap_or(&r.id) == wanted || r.name == id;
    let listed = |rows: &[super::inventory::Row]| rows.iter().any(|r| is(&r));
    // `engine` is the machine the id names: a name or a user in another one is another image's.
    let (_, machine) = super::inventory::image_place(id);
    let here = |rows: Vec<super::inventory::Row>| rows.into_iter().filter(|r| super::inventory::machine_of(r) == machine).collect::<Vec<_>>();
    let mut images = here(inv.snapshot("image").map(|s| s.rows).unwrap_or_default());
    if !listed(&images) {
        // A run or pull since the last listing: look once more before saying no.
        images = inv.refresh("image").map(|s| here(s.rows)).unwrap_or(images);
    }
    let Some(image) = images.iter().find(is) else {
        return fail("not_found", "Ducky doesn't list that image: refresh the Images page.");
    };
    // Podman lists an image once per tag, every entry with all its names: only a row with
    // other names is another listing.
    let names_of = super::inventory::image_names;
    if images.iter().any(|r| r.id == image.id && names_of(r) != names_of(image)) {
        return fail("in_use", format!("{} is shared by several names: remove those first.", image.name));
    }
    let names = super::inventory::image_names(image);
    // Every container as the engine has it now (services and `sandbox_run` image runs alike):
    // a cached listing missed a run started since, and a refused name left the others half gone.
    let services = here(inv.refresh("service").or_else(|| inv.snapshot("service")).map(|s| s.rows).unwrap_or_default());
    let engine_id = super::inventory::image_place(&image.id).0;
    let users: Vec<&str> = services
        .iter()
        .filter(|r| {
            let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            let used = detail["image"].as_str().unwrap_or_default();
            names.iter().any(|name| image_matches(used, name, engine_id))
        })
        .map(|r| r.name.as_str())
        .collect();
    if !users.is_empty() {
        return fail("in_use", format!("In use by {}: remove those first.", users.join(", ")));
    }
    if names.iter().any(|name| is_box_image(name)) && !force {
        return fail("confirm", "This is Ducky's own box image: remove it with force.");
    }
    // The engine refuses to remove by id an image with several names: each name goes, and
    // the last one takes the image with it.
    let jobs: Vec<JobSpec> = if names.len() > 1 { names.iter().map(|name| rmi_job(name)).collect() } else { vec![rmi_job(engine_id)] };
    let done = ready(engine).and_then(|engine| jobs.iter().enumerate().try_for_each(|(i, job)| exec(engine, owner, op, i, job).map(|_| ())));
    if done.is_ok() {
        let id = image.id.clone();
        inv.gone("image", move |r| r.id == id);
    }
    // The Images page reads the engine again now, not a listing marked stale.
    if inv.refresh("image").is_none() {
        inv.invalidate(Some("image"));
    }
    match done {
        Ok(()) => json!({"ok": true, "id": image.id, "name": image.name, "removed": true}),
        // ponytail: the engine's own words stay out of the answer; the tab shows this sentence.
        Err(answer) if answer["code"] == "unknown" => fail(
            "unknown",
            format!("Ducky's Linux VM did not remove {}: something may still use it. Refresh the Images page and try again.", image.name),
        ),
        Err(answer) => answer,
    }
}

/// How long the tab's start waits before it answers "still on its way". The machine's own
/// set-up answers sooner; its firewall and the sandbox image come after it and took over five
/// minutes on a PC without KVM, past the route's limit (`lib.rs`'s `SANDBOX_CALL_LIMIT`).
pub const START_ANSWER: std::time::Duration = std::time::Duration::from_secs(20);
/// Said when the start goes on past [`START_ANSWER`].
pub const STILL_STARTING: &str = "Ducky is still making the sandbox VM ready; the first time takes a few minutes. Try again shortly.";

/// A start on its own thread, and its answer once it has one.
#[derive(Default)]
pub struct Starting {
    answer: Mutex<Option<VmResult<()>>>,
    ended: Condvar,
}

/// The start in flight: a click beside it waits for that one.
pub type StartSlot = Mutex<Option<Arc<Starting>>>;
pub static START: StartSlot = Mutex::new(None);

/// `sandbox_vm_start()`: `ensure` is the VM's `set_up_blocking()`. While a set-up, start, check
/// or stop is still running the code is `setting_up` (wait and ask again), also when `ensure`
/// itself is not back within `wait`: it goes on. `unsupported` is a PC that cannot run the VM
/// as it is, with its fix; anything else is `unknown`.
pub fn vm_start(slot: &StartSlot, _click: &LocalClick, wait: std::time::Duration, ensure: impl FnOnce() -> VmResult<()> + Send + 'static) -> Value {
    let start = {
        let mut slot = locked(slot);
        match slot.as_ref().filter(|start| locked(&start.answer).is_none()) {
            Some(start) => Arc::clone(start),
            None => {
                let start = Arc::new(Starting::default());
                let mine = Arc::clone(&start);
                let spawned = std::thread::Builder::new().name("sandbox-vm-start".into()).spawn(move || {
                    let stopped = || Err(VmError::Refused { reason: "the start stopped unexpectedly".into(), fix: "Start the VM again.".into() });
                    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(ensure)).unwrap_or_else(|_| stopped());
                    *locked(&mine.answer) = Some(out);
                    mine.ended.notify_all();
                });
                if let Err(e) = spawned {
                    return fail("unknown", format!("no thread to start the VM: {e}"));
                }
                *slot = Some(Arc::clone(&start));
                start
            }
        }
    };
    let (answer, _) = start.ended.wait_timeout_while(locked(&start.answer), wait, |answer| answer.is_none()).unwrap_or_else(|p| p.into_inner());
    match answer.clone() {
        None => fail("setting_up", STILL_STARTING),
        Some(Ok(())) => json!({"ok": true}),
        Some(Err(VmError::Refused { reason, fix })) if fix == super::vm::engine::TRY_AGAIN => fail("setting_up", reason),
        Some(Err(refused @ VmError::Refused { .. })) => fail("unsupported", refused.to_string()),
        Some(Err(other)) => fail("unknown", other.to_string()),
    }
}

/// How long the tab's stop waits for the machine before it answers "still stopping" (the
/// tab gives up on a call at 30 s).
pub const STOP_ANSWER: std::time::Duration = std::time::Duration::from_secs(20);
/// Said when the stop goes on past [`STOP_ANSWER`].
pub const STILL_STOPPING: &str = "The sandbox VM is still stopping; the tab shows it asleep once it has.";

/// `sandbox_vm_stop()`: stops the machine (`stop`, on its own thread) and names the rows that
/// were running. Answers within `wait` every time: a stop still going then is `stopping`, a
/// failed one is `ok: false` with its reason, never a silent `ok`.
pub fn vm_stop(inv: &Inventory, _click: &LocalClick, wait: std::time::Duration, stop: impl FnOnce() -> Result<(), String> + Send + 'static) -> Value {
    let running: Vec<String> = chat_rows(inv).into_iter().filter(|r| r["running"] == true).filter_map(|r| r["name"].as_str().map(String::from)).collect();
    let mut still = false;
    let ran = control::vm_stop(running, || {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("sandbox-vm-stop".into())
            .spawn(move || {
                let _ = tx.send(stop());
            })
            .map_err(|e| format!("no thread to stop the VM: {e}"))?;
        rx.recv_timeout(wait).unwrap_or_else(|_| {
            still = true;
            Ok(())
        })
    });
    let answer = match ran {
        Ok(stopped) if still => json!({"ok": true, "stopping": true, "stopped": stopped, "note": STILL_STOPPING}),
        Ok(stopped) => json!({"ok": true, "stopped": stopped}),
        Err(why) => fail("stop_failed", why),
    };
    inv.invalidate(None);
    answer
}

/// Counts one click under `sandbox.images` (S8.3).
pub async fn count(api: &crate::api::Api, kind: &str, answer: &Value) {
    crate::api::usage_events::sandbox_images(api, kind, answer["ok"] == true).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::setup;
    use crate::sandbox::inventory::Row;
    use crate::sandbox::overview::parse_images;
    use crate::sandbox::rows::parse_ps;
    use crate::sandbox::vm::{Capacity, Commands, Health, Installer, JobResult, Recovery, Services, Storage, VmResult};

    const PS: &str = r#"[
      {"Id":"a1","Names":["shop-web-1"],"Image":"node:22","State":"exited","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"web"}},
      {"Id":"a2","Names":["shop-db-1"],"Image":"postgres:16","State":"exited","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"a3","Names":["shop-cache-1"],"Image":"redis:7","State":"exited","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"cache"}},
      {"Id":"b1","Names":["api"],"Image":"localhost/api:1","State":"running","Labels":{"ducky.chat":"chat-a"}},
      {"Id":"c1","Names":["blog-pod-wp"],"Image":"wordpress","State":"running","PodName":"blog-pod","Labels":{"ducky.chat":"chat-a"}},
      {"Id":"d1","Names":["dev-control-plane"],"Image":"kindest/node","State":"running","Labels":{"ducky.chat":"chat-a","io.x-k8s.kind.cluster":"dev"}},
      {"Id":"e1","Names":["ducky-box-chat-a"],"Image":"localhost/ducky-box:3","State":"running","Labels":{"ducky.chat":"chat-a","ducky.box":"1"}}
    ]"#;
    const IMAGES: &str = r#"[
      {"Id":"i1","Names":["localhost/api:1"],"Size":1,"Created":1},
      {"Id":"i2","Names":["localhost/ducky-box:3"],"Size":1,"Created":1},
      {"Id":"i3","Names":["localhost/old:1"],"Size":1,"Created":1},
      {"Id":"i4","Names":["localhost/ducky-box:2"],"Size":1,"Created":1},
      {"Id":"i5","Names":["localhost/twin:a"],"Size":1,"Created":1}
    ]"#;
    /// The same image under another name: one listing merges its rows, so it comes on its own.
    const TWIN: &str = r#"[{"Id":"i5","Names":["localhost/twin:b"],"Size":1,"Created":1}]"#;

    struct Rec {
        jobs: Mutex<Vec<String>>,
        label: String,
        state: EngineState,
    }
    impl Commands for Rec {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.jobs.lock().unwrap().push(format!("{} {}", job.program, job.args.join(" ")));
            let stdout = if job.args[0] == "inspect" { self.label.clone().into_bytes() } else { Vec::new() };
            Ok(JobResult { exit_code: 0, stdout, stderr: Vec::new() })
        }
    }
    impl Health for Rec {
        fn state(&self) -> EngineState {
            self.state.clone()
        }
    }
    impl Storage for Rec {}
    impl Capacity for Rec {}
    impl Services for Rec {}
    impl Recovery for Rec {}
    impl Installer for Rec {}

    fn rec(label: &str) -> Rec {
        Rec { jobs: Mutex::default(), label: label.into(), state: EngineState::Sleeping }
    }

    fn loaded() -> Arc<Inventory> {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let mut rows: Vec<Row> = parse_ps(PS).unwrap();
        rows.extend(parse_images(IMAGES).unwrap());
        rows.extend(parse_images(TWIN).unwrap());
        *probe.rows.lock().unwrap() = rows;
        inv.refresh("service");
        inv.refresh("image");
        inv
    }

    fn click() -> LocalClick {
        LocalClick::from_panel(true).unwrap()
    }

    fn model(kind: &str, name: &str) -> Option<String> {
        (kind == "stack" || kind == "kube").then(|| format!("/models/{name}.yml"))
    }

    fn op() -> OperationKey {
        OperationKey("t".into())
    }

    #[test]
    fn start_brings_a_stopped_stack_back_after_a_restart() {
        let inv = loaded();
        let engine = rec("chat-a");
        let owner = OwnerKey::new("chat-a", "box");
        let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
        let out = start_container(&ctx, &click(), "chat-a", "shop", &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["docker-compose -p shop -f /models/shop.yml start"]);
        assert_eq!(start_container(&ctx, &click(), "chat-a", "dev", &op())["error"], control::CLUSTER_START);
        assert_eq!(start_container(&ctx, &click(), "chat-b", "shop", &op())["code"], "not_found", "another chat's row");
        let none = |_: &str, _: &str| None;
        let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &none };
        assert_eq!(start_container(&ctx, &click(), "chat-a", "shop", &op())["error"], control::NO_MODEL);
        assert_eq!(engine.jobs.lock().unwrap().len(), 1);
    }

    #[test]
    fn start_never_puts_an_old_container_back_on_the_open_network() {
        use crate::sandbox::vm::run_image::tests::{said, Recorder};
        let (inv, owner) = (loaded(), OwnerKey::new("chat-a", "box"));
        for (network, started) in [("pasta\n", false), ("bridge\n", true)] {
            let engine = Recorder::with(EngineState::Ready, move |job| said(0, if job.args[0] == "container" { network } else { "" }));
            let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
            let asked = Mutex::new(Vec::new());
            let out = start_container_with(&ctx, &click(), "chat-a", "api", &op(), &|chat, name| {
                asked.lock().unwrap().push(format!("{chat}/{name}"));
                json!({"ok": false, "error": "Rebuild it once"})
            });
            assert_eq!(engine.argvs().iter().any(|a| a[0] == "start"), started, "{network}");
            assert_eq!((out["ok"] == true, asked.into_inner().unwrap().len()), (started, usize::from(!started)), "{out}");
        }
    }

    #[test]
    fn start_on_a_paused_container_resumes_it() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        *probe.rows.lock().unwrap() = parse_ps(&PS.replace(r#""Image":"localhost/api:1","State":"running""#, r#""Image":"localhost/api:1","State":"paused""#)).unwrap();
        inv.refresh("service");
        let (engine, owner) = (rec("chat-a"), OwnerKey::new("chat-a", "box"));
        let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
        assert_eq!(start_container(&ctx, &click(), "chat-a", "api", &op())["ok"], true);
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman unpause api"]);
    }

    #[test]
    fn remove_checks_ownership_fresh_and_keeps_data() {
        let inv = loaded();
        let owner = OwnerKey::new("chat-a", "box");
        let no_teardown = |_: &str| -> Result<String, String> { panic!("not a cluster") };
        let engine = rec("chat-a");
        let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
        let out = remove_container(&ctx, &click(), "chat-a", "api", &no_teardown, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman inspect --format {{index .Config.Labels \"ducky.chat\"}} api", "podman stop api", "podman rm api"]);

        let inv = loaded();
        let moved = rec("chat-z");
        let ctx = Ctx { inv: &inv, engine: Some(&moved), owner: &owner, model: &model };
        assert_eq!(remove_container(&ctx, &click(), "chat-a", "api", &no_teardown, &op())["code"], "not_found");
        assert_eq!(moved.jobs.lock().unwrap().len(), 1, "only the check ran");

        let inv = loaded();
        let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
        let out = remove_container(&ctx, &click(), "chat-a", "dev", &|name| Ok(format!("cluster {name} and its 1 node")), &op());
        assert_eq!(out["impact"], "cluster dev and its 1 node");
    }

    #[test]
    fn a_deleted_container_or_image_leaves_the_rows_though_the_engines_list_is_late() {
        use crate::sandbox::vm::run_image::tests::{said, Recorder};
        let owner = OwnerKey::new("chat-a", "box");
        let no_teardown = |_: &str| -> Result<String, String> { panic!("not a cluster") };
        for removes in [true, false] {
            let (inv, probe, _) = setup(EngineState::Ready, 0);
            let mut rows = parse_ps(PS).unwrap();
            rows.extend(parse_images(IMAGES).unwrap());
            *probe.rows.lock().unwrap() = rows;
            inv.refresh("service");
            inv.refresh("image");
            let listed = |kind: &str, id: &str| inv.snapshot(kind).unwrap().rows.iter().any(|r| r.id == id);
            let engine = Recorder::with(EngineState::Ready, move |job| match job.args[0].as_str() {
                "inspect" => said(0, "chat-a\n"),
                "rm" | "rmi" if !removes => said(1, ""),
                _ => said(0, ""),
            });
            // Every list from here on fails, as one that takes longer than its limit does.
            *probe.fail.lock().unwrap() = Some("timed out".into());
            let ctx = Ctx { inv: &inv, engine: Some(&engine), owner: &owner, model: &model };
            let out = remove_container(&ctx, &click(), "chat-a", "api", &no_teardown, &op());
            assert_eq!((out["ok"] == true, listed("service", "b1")), (removes, !removes), "a failed delete keeps its row: {out}");
            assert!(listed("service", "a1"), "the others stay");
            inv.refresh("service");
            assert_eq!(chat_rows(&inv).iter().any(|r| r["name"] == "api"), !removes, "also after a list that failed");
            let out = image_remove(&inv, Some(&engine), &owner, &click(), "i3", false, &op());
            assert_eq!((out["ok"] == true, listed("image", "i3")), (removes, !removes), "{out}");
            assert!(listed("image", "i1"));
        }
    }

    #[test]
    fn an_image_pulled_since_the_last_listing_can_be_removed() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        inv.refresh("image");
        assert!(inv.snapshot("image").unwrap().rows.is_empty(), "listed before the run");
        // `sandbox_run(image=...)` pulled it; the cached listing hasn't seen it yet.
        let pulled = r#"[{"Id":"a7","Names":["docker.io/library/alpine:latest"],"Size":8000000,"Labels":{}}]"#;
        *probe.rows.lock().unwrap() = parse_images(pulled).unwrap();
        let engine = rec("chat-a");
        // Asked by the id a run answered (`sha256:` + the hex the engine lists).
        let out = image_remove(&inv, Some(&engine), &OwnerKey::new("chat-a", "box"), &click(), "sha256:a7", false, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman rmi a7"]);
    }

    #[test]
    fn a_build_with_its_record_tag_is_removed_though_podman_lists_it_per_tag() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        // What `podman image ls --format json` answers for a recorded build: one entry per name.
        let both = r#"["localhost/ducky-image-chat-a-1f:latest","localhost/ducky-chat-a/app:export"]"#;
        let listed = format!(r#"[{{"Id":"b9","Names":{both},"Size":1,"Labels":{{}}}},{{"Id":"b9","Names":{both},"Size":1,"Labels":{{}}}}]"#);
        *probe.rows.lock().unwrap() = parse_images(&listed).unwrap();
        inv.refresh("image");
        let engine = rec("chat-a");
        let out = image_remove(&inv, Some(&engine), &OwnerKey::new("chat-a", "box"), &click(), "sha256:b9", false, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman rmi localhost/ducky-image-chat-a-1f:latest", "podman rmi localhost/ducky-chat-a/app:export"]);
    }

    #[test]
    fn an_image_with_two_names_goes_name_by_name() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let pulled = r#"[{"Id":"a7","Names":["docker.io/library/alpine:latest","docker.io/library/alpine@sha256:1f2e"],"Size":1,"Labels":{}}]"#;
        *probe.rows.lock().unwrap() = parse_images(pulled).unwrap();
        inv.refresh("image");
        let engine = rec("chat-a");
        let owner = OwnerKey::new("chat-a", "box");
        let out = image_remove(&inv, Some(&engine), &owner, &click(), "a7", false, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman rmi docker.io/library/alpine:latest", "podman rmi docker.io/library/alpine@sha256:1f2e"]);

        struct Refuses;
        impl Commands for Refuses {
            fn run(&self, _op: &OperationKey, _owner: &OwnerKey, _job: &JobSpec) -> VmResult<JobResult> {
                Ok(JobResult { exit_code: 125, stdout: Vec::new(), stderr: b"Error: unable to delete image by ID with more than one tag".to_vec() })
            }
        }
        impl Health for Refuses {
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
        }
        impl Storage for Refuses {}
        impl Capacity for Refuses {}
        impl Services for Refuses {}
        impl Recovery for Refuses {}
        impl Installer for Refuses {}
        inv.refresh("image");
        let out = image_remove(&inv, Some(&Refuses), &owner, &click(), "a7", false, &op());
        let said = out["error"].as_str().unwrap();
        assert_eq!(out["ok"], false);
        assert!(said.starts_with("Ducky's Linux VM did not remove docker.io/library/alpine:latest") && !said.contains("Error:"), "a plain reason, never the engine's text: {said}");
    }

    #[test]
    fn an_image_run_started_since_the_listing_keeps_the_image_and_is_named() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let pulled = r#"[{"Id":"a7","Names":["docker.io/library/alpine:latest","docker.io/library/alpine@sha256:1f2e"],"Size":1,"Labels":{}}]"#;
        *probe.rows.lock().unwrap() = parse_images(pulled).unwrap();
        inv.refresh("service");
        inv.refresh("image");
        // `sandbox_run(image=…, background=true)` started after both listings.
        probe.rows.lock().unwrap().push(Row {
            id: "c9".into(),
            kind: "service".into(),
            name: "ducky-chat-a-run-3".into(),
            owner_chat: "chat-a".into(),
            state: "running".into(),
            detail: json!({"image": "docker.io/library/alpine@sha256:1f2e"}).to_string(),
        });
        let engine = rec("chat-a");
        let owner = OwnerKey::new("chat-a", "box");
        let out = image_remove(&inv, Some(&engine), &owner, &click(), "a7", false, &op());
        assert_eq!(out["error"], "In use by ducky-chat-a-run-3: remove those first.", "{out}");
        assert!(engine.jobs.lock().unwrap().is_empty(), "a refusal removes no name");

        // The run ended and the engine no longer has the image: both names go, and the
        // Images page is read again, not left stale.
        probe.rows.lock().unwrap().clear();
        let out = image_remove(&inv, Some(&engine), &owner, &click(), "a7", false, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(engine.jobs.lock().unwrap().len(), 2);
        let listed = inv.snapshot("image").unwrap();
        assert!(!listed.stale && listed.rows.is_empty(), "the removed image is gone from a fresh listing");
    }

    #[test]
    fn an_image_in_use_is_not_removed() {
        let inv = loaded();
        let engine = rec("chat-a");
        let owner = OwnerKey::new("chat-a", "box");
        for force in [false, true] {
            let out = image_remove(&inv, Some(&engine), &owner, &click(), "i1", force, &op());
            assert_eq!(out["error"], "In use by api: remove those first.");
            assert_eq!(image_remove(&inv, Some(&engine), &owner, &click(), "i5", force, &op())["code"], "in_use", "shared");
        }
        assert_eq!(image_remove(&inv, Some(&engine), &owner, &click(), "nope", true, &op())["code"], "not_found", "only listed images");
        assert!(engine.jobs.lock().unwrap().is_empty());
        let out = image_remove(&inv, Some(&engine), &owner, &click(), "i3", false, &op());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*engine.jobs.lock().unwrap(), ["podman rmi i3"]);
    }

    #[test]
    fn duckys_own_image_needs_force() {
        let inv = loaded();
        let engine = rec("chat-a");
        let owner = OwnerKey::new("chat-a", "box");
        assert_eq!(image_remove(&inv, Some(&engine), &owner, &click(), "i4", false, &op())["code"], "confirm");
        assert!(engine.jobs.lock().unwrap().is_empty());
        assert_eq!(image_remove(&inv, Some(&engine), &owner, &click(), "i4", true, &op())["ok"], true);
        assert_eq!(image_remove(&inv, Some(&engine), &owner, &click(), "i2", true, &op())["code"], "in_use", "the running box keeps its image");
    }

    #[test]
    fn stopping_the_vm_names_the_running_rows() {
        let inv = loaded();
        let out = vm_stop(&inv, &click(), STOP_ANSWER, || Ok(()));
        assert_eq!(out["stopped"], json!(["api", "blog-pod", "dev"]), "{out}");
        assert!(out.get("stopping").is_none(), "{out}");
    }

    /// The tab's start with a slot of its own.
    fn started(ensure: impl FnOnce() -> VmResult<()> + Send + 'static) -> Value {
        vm_start(&StartSlot::default(), &click(), START_ANSWER, ensure)
    }

    #[test]
    fn a_linux_pc_without_kvm_is_told_its_fix_by_the_start() {
        use crate::sandbox::vm::kvm::{KVM_MISSING, KVM_MISSING_FIX};
        // Linux starts its Lima VM like any OS; a PC that can't is `unsupported` with the fix.
        let no_kvm = started(|| Err(VmError::Refused { reason: KVM_MISSING.into(), fix: KVM_MISSING_FIX.into() }));
        assert_eq!(no_kvm["code"], "unsupported", "{no_kvm}");
        assert!(no_kvm["error"].as_str().unwrap().contains("/dev/kvm") && no_kvm["error"].as_str().unwrap().contains("BIOS/UEFI"), "{no_kvm}");
    }

    #[test]
    fn the_vm_stop_answers_in_time_and_never_hides_a_failure() {
        let inv = loaded();
        let wait = std::time::Duration::from_millis(50);
        let asked = std::time::Instant::now();
        let slow = vm_stop(&inv, &click(), wait, || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            Ok(())
        });
        assert!(asked.elapsed() < std::time::Duration::from_millis(500), "answered at its limit, not the stop's end");
        assert_eq!((slow["ok"].as_bool(), slow["stopping"].as_bool(), slow["note"].as_str()), (Some(true), Some(true), Some(STILL_STOPPING)), "{slow}");
        let failed = vm_stop(&inv, &click(), STOP_ANSWER, || Err("Starting the sandbox VM. Try again shortly.".into()));
        assert_eq!((failed["ok"].as_bool(), failed["code"].as_str()), (Some(false), Some("stop_failed")), "{failed}");
        assert!(failed["error"].as_str().unwrap().contains("Try again"));
    }

    #[test]
    fn starting_the_vm_tells_wait_from_never() {
        use crate::sandbox::vm::engine::{SETTING_UP, TRY_AGAIN};
        // Set-up still running: its own code and the words to wait, never "unsupported".
        let busy = started(|| Err(VmError::Refused { reason: format!("{SETTING_UP} Now: downloading Podman."), fix: TRY_AGAIN.into() }));
        assert_eq!(busy["code"], "setting_up", "{busy}");
        let said = busy["error"].as_str().unwrap();
        assert!(said.starts_with("Setting up the sandbox VM") && said.contains("Try again shortly") && said.contains("downloading Podman"), "{said}");
        // A PC without WSL: unsupported, with its fix.
        let no_wsl = started(|| Err(VmError::Refused { reason: "This PC needs WSL for sandboxes".into(), fix: "Press Turn on WSL".into() }));
        assert_eq!(no_wsl["code"], "unsupported", "{no_wsl}");
        assert!(no_wsl["error"].as_str().unwrap().contains("needs WSL") && no_wsl["error"].as_str().unwrap().contains("Turn on WSL"));
        // Neither of the two: not called unsupported.
        assert_eq!(started(|| Err(VmError::TimedOut { after: std::time::Duration::from_secs(5) }))["code"], "unknown");
        assert_eq!(started(|| Ok(())), json!({"ok": true}));
        // A start that breaks off answers too, instead of leaving every later click waiting.
        let broke = started(|| panic!("a made-up fault"));
        assert!(broke["ok"] == false && broke["error"].as_str().unwrap().contains("stopped unexpectedly"), "{broke}");
    }

    /// A PC without KVM (Dec 25 2026): the machine was up, its image was still being built, and
    /// the tab's start waited past the route's limit: "timed out after 300000 ms".
    #[test]
    fn the_vm_start_answers_in_time_and_a_second_click_waits_for_the_same_start() {
        let slot = StartSlot::default();
        let short = std::time::Duration::from_millis(50);
        let (go_on, held) = std::sync::mpsc::channel::<()>();
        let asked = std::time::Instant::now();
        let slow = vm_start(&slot, &click(), short, move || {
            let _ = held.recv();
            Ok(())
        });
        assert!(asked.elapsed() < std::time::Duration::from_secs(5), "answered at its limit, not the start's end");
        assert_eq!((slow["ok"].as_bool(), slow["code"].as_str(), slow["error"].as_str()), (Some(false), Some("setting_up"), Some(STILL_STARTING)), "{slow}");
        assert!(STILL_STARTING.ends_with(crate::sandbox::vm::engine::TRY_AGAIN));
        // Clicked again meanwhile: no second start beside it, the same answer.
        let again = vm_start(&slot, &click(), short, || panic!("a second start beside the first"));
        assert_eq!(again["code"], "setting_up", "{again}");
        go_on.send(()).unwrap();
        // Whichever start this one meets (the first, or its own once that ended), it is up.
        assert_eq!(vm_start(&slot, &click(), START_ANSWER, || Ok(())), json!({"ok": true}));
        // An ended start is never answered twice: the next click looks for itself.
        let gone = vm_start(&slot, &click(), START_ANSWER, || Err(VmError::Refused { reason: "WSL is off".into(), fix: "Turn it on.".into() }));
        assert_eq!(gone["code"], "unsupported", "{gone}");
        assert!(START_ANSWER < crate::SANDBOX_CALL_LIMIT);
    }

    /// Every answer is `{ok: bool}` plus a non-empty `error` string exactly when not ok.
    #[test]
    fn every_answer_keeps_the_contract() {
        let inv = loaded();
        let owner = OwnerKey::new("chat-a", "box");
        let ok = rec("chat-a");
        let refused = Rec { state: EngineState::Stale, ..rec("chat-a") };
        let teardown = |_: &str| Err("busy".to_string());
        let mut answers = Vec::new();
        for engine in [Some(&ok as &dyn Engine), Some(&refused as &dyn Engine), None] {
            let ctx = Ctx { inv: &inv, engine, owner: &owner, model: &model };
            for name in ["shop", "api", "blog-pod", "dev", "missing"] {
                answers.push(start_container(&ctx, &click(), "chat-a", name, &op()));
                answers.push(remove_container(&ctx, &click(), "chat-a", name, &teardown, &op()));
            }
            for id in ["i1", "i3", "i4", "i5", "x"] {
                answers.push(image_remove(&inv, engine, &owner, &click(), id, false, &op()));
            }
        }
        answers.push(started(|| Ok(())));
        answers.push(vm_stop(&inv, &click(), STOP_ANSWER, || Err("busy".into())));
        assert!(answers.iter().any(|a| a["ok"] == true) && answers.iter().any(|a| a["ok"] == false));
        for a in answers {
            let ok = a["ok"].as_bool().unwrap_or_else(|| panic!("no ok: {a}"));
            assert_eq!(ok, a.get("error").is_none(), "{a}");
            if !ok {
                assert!(!a["error"].as_str().unwrap().is_empty(), "{a}");
            }
        }
    }
}
