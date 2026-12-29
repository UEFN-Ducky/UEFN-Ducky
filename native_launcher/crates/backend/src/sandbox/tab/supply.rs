//! The tab's Images page: registry logins, image preview, new saved containers; Docker Hub
//! search, scans, contents, signatures and newer base images.

use std::sync::Arc;

use serde_json::{json, Value};

use super::builds::page_job;
use super::Fields;
use crate::api::Api;
use crate::sandbox::panel::{asking_chat, pick, refusal, unsupported};
use crate::sandbox::vm::{Generation, OwnerKey};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_registry_connect",
    "sandbox_registry_revoke",
    "sandbox_image_preview",
    "sandbox_container_create",
    "sandbox_image_search",
    "sandbox_image_scan",
    "sandbox_image_sbom",
    "sandbox_image_signature",
    "sandbox_signature_rules",
    "sandbox_allowed_images",
    "sandbox_base_updates",
];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::{base_update, hub_search, sbom, scan, signatures};
    match name {
        "sandbox_image_search" => hub_search::tab(api, name, args).await,
        "sandbox_image_scan" => scan::tab(api, name, args).await,
        "sandbox_image_sbom" => sbom::tab(api, name, args).await,
        // The rules and the list are the person's: an agent has `signatures::agent`, which only reads.
        "sandbox_image_signature" | "sandbox_signature_rules" | "sandbox_allowed_images" => signatures::tab(api, name, args).await,
        "sandbox_base_updates" => base_update::tab(api, name, args).await,
        // The credential store, the registry and Podman block: off the async threads.
        "sandbox_registry_connect" | "sandbox_registry_revoke" | "sandbox_image_preview" | "sandbox_container_create" => tokio::task::spawn_blocking(move || {
            use crate::sandbox::registry;
            match name {
                "sandbox_image_preview" => preview_answer(registry::shared(), &args),
                "sandbox_container_create" => create_answer(&args),
                _ => registry_answer(registry::shared(), name, &args),
            }
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        _ => unsupported(name),
    }
}

/// `sandbox_registry_connect(req)` / `sandbox_registry_revoke(project, registry)`: the page's
/// `{connection}`. The secret goes to the credential store only: never in an answer or error.
fn registry_answer(reg: &crate::sandbox::registry::Registry, name: &str, args: &Fields) -> Value {
    use crate::sandbox::registry::Secret;
    let (project, registry) = (pick(args, "project"), pick(args, "registry"));
    let connection = if name == "sandbox_registry_connect" {
        reg.connect_login(&project, &registry, &pick(args, "username"), &Secret::new(pick(args, "secret")))
    } else {
        reg.revoke_login(&project, &registry)
    };
    if connection["state"] == "failed" {
        let error = connection["error"].as_str().unwrap_or("The registry login didn't change.").to_string();
        let mut out = refusal("invalid", error, None);
        out["connection"] = connection;
        return out;
    }
    json!({"ok": true, "connection": connection})
}

/// `sandbox_image_preview(ref, project)`: source, platform and digest from the registry's
/// manifest or the VM's store. Pulls nothing.
fn preview_answer(reg: &crate::sandbox::registry::Registry, args: &Fields) -> Value {
    use crate::sandbox::registry::Reference;
    use crate::sandbox::vm::run_image::{unresolved_message, Unresolved};
    use crate::sandbox::vm::OwnerKey;
    let image = pick(args, "ref");
    if image.trim().is_empty() {
        return refusal("invalid", "Name an image, like alpine:3.".into(), None);
    }
    let project = pick(args, "project");
    let chat = Some(asking_chat(args)).filter(|c| !c.is_empty()).unwrap_or_else(|| project.clone());
    let owner = OwnerKey::new(chat.clone(), project);
    // The chat's own build (`app:current`, `ducky-<short>/…`) is its local image, as a run reads
    // it; without this the preview looked it up on Docker Hub.
    let asked = image.clone();
    let image = match crate::sandbox::containers::run_name(&owner, &image, &crate::sandbox::builds::history(&chat)) {
        Ok(full) if full.starts_with("localhost/") => full,
        Ok(_) => image,
        Err(why) => return refusal("invalid", why, None),
    };
    let r = Reference::parse(&image);
    let mut preview = json!({"ref": asked, "image": null, "cached": false, "registry": if r.is_local() { "local_only" } else { "reachable" }, "host_platform": reg.platform, "platform_ok": true, "platform_known": false, "source": r.source(), "platform": reg.platform});
    // The store only (`Registry::peek`): asking the registry pulls the image.
    match reg.peek(&owner, &image) {
        Ok(resolved) => {
            preview["image"] = reg.image_info(&owner, &image).unwrap_or(Value::Null);
            stored_platform(&mut preview, &reg.platform);
            preview["cached"] = resolved.cached.into();
            preview["describe"] = reg.describe(&image, &resolved).into();
            preview["digest"] = resolved.id.into();
        }
        Err(Unresolved::NotCached) => {
            preview["note"] = format!("{image} isn't on this PC yet; running it pulls it, and its platform is checked then.").into();
        }
        Err(why @ Unresolved::NoGrant { .. }) => {
            preview["registry"] = "needs_login".into();
            preview["error"] = unresolved_message(&image, &why).into();
        }
        Err(why) => return refusal("invalid", unresolved_message(&image, &why), None),
    }
    json!({"ok": true, "preview": preview})
}

/// A stored image's own platform is what runs: one that isn't this PC's previews as not
/// runnable here (an arm64 digest read `platform_ok` on an amd64 PC). Nothing stored: the
/// platform is not known until a run pulls it (`platform_known: false`); the preview never
/// pulls, so it does not claim one (the Mac VM had no copy of an arm64 digest and said ok).
fn stored_platform(preview: &mut Value, host: &str) {
    if let Some(platform) = preview["image"]["platform"].as_str().map(String::from) {
        preview["platform_known"] = true.into();
        preview["platform_ok"] = (platform == host).into();
        preview["platform"] = platform.into();
    }
}

/// The page's `ContainerSpec` as a saved container's [`Spec`](crate::sandbox::containers::Spec).
fn container_spec(page: &Value) -> Result<crate::sandbox::containers::Spec, String> {
    use crate::sandbox::containers::{restart_tries, Data, Port, Spec};
    use crate::sandbox::run_options::RunOptions;
    // ponytail: no table maps a page's mount id to a folder (and no page lists approved
    // folders yet), so a spec naming one is refused rather than mounted blind.
    if page["mounts"].as_array().is_some_and(|m| !m.is_empty()) {
        return Err("Approved folders can't be mounted into a new container in this Ducky yet; remove them and try again.".into());
    }
    let host = crate::sandbox::registry::host_platform();
    let platform = page["platform"].as_str().unwrap_or_default();
    if !platform.is_empty() && platform != host {
        return Err(format!("This PC runs {host} images only; {platform} isn't run here."));
    }
    let words = |key: &str| page[key].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>());
    let command = match (words("command"), words("args")) {
        (None, None) => None,
        (command, args) => Some(command.unwrap_or_default().into_iter().chain(args.unwrap_or_default()).collect()),
    };
    let list = |key: &str| page[key].as_array().cloned().unwrap_or_default();
    // What the form sends in another form than its own is refused by name, never left out.
    let wrong = |key: &str| format!("{key}: not in the form the run form sends it");
    let text = |key: &str| match &page[key] {
        Value::Null => Ok(String::new()),
        value => value.as_str().map(|s| s.trim().to_string()).ok_or_else(|| wrong(key)),
    };
    let secrets = match &page["secrets"] {
        Value::Null => Default::default(),
        value => serde_json::from_value(value.clone()).map_err(|_| wrong("secrets"))?,
    };
    let restart = text("restart")?;
    restart_tries(&restart)?;
    // No limit named: an image run's own caps (the containers budget, at most
    // `DEFAULT_MEMORY_MB`), never none: a create with no limits was refused as 0 MB.
    let room = crate::sandbox::resource_control::budgets().containers;
    Ok(Spec {
        name: page["name"].as_str().unwrap_or_default().to_string(),
        image: page["image"].as_str().unwrap_or_default().to_string(),
        command,
        ports: list("ports").iter().map(|p| Port { container: p["guest_port"].as_u64().unwrap_or(0) as u16, host: p["host_port"].as_u64().unwrap_or(0) as u16 }).collect(),
        data: list("volumes").iter().map(|v| Data { name: v["name"].as_str().unwrap_or_default().into(), target: v["guest"].as_str().unwrap_or_default().into() }).collect(),
        env: page["env"].as_object().map(|env| env.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default(),
        memory_mb: page["limits"]["memory_mb"].as_u64().filter(|mb| *mb > 0).unwrap_or_else(|| room.memory_mb.min(crate::sandbox::containers::DEFAULT_MEMORY_MB)),
        cpus: page["limits"]["cpus"].as_f64().filter(|c| *c > 0.0).unwrap_or_else(|| f64::from(room.cpus)),
        workdir: Some(text("workdir")?).filter(|w| !w.is_empty()),
        secrets,
        restart,
        options: RunOptions::from_page(&page["options"])?,
        ..Spec::default()
    })
}

/// `sandbox_container_create(spec, generation)`: through the saved containers on Ducky's VM
/// (`containers::with_live`), answered by `containers::saved_reply`.
fn create_answer(args: &Fields) -> Value {
    use crate::sandbox::{containers, paths};
    let page = args.get("spec").cloned().unwrap_or(Value::Null);
    let chat = Some(asking_chat(args)).filter(|c| !c.is_empty()).or_else(|| page["chat_id"].as_str().map(String::from)).unwrap_or_default();
    if chat.is_empty() {
        return refusal("invalid", "sandbox_container_create needs the chat whose sandbox runs it (chat_id).".into(), None);
    }
    let spec = match container_spec(&page) {
        Ok(spec) => spec,
        Err(error) => return refusal("invalid", error, None),
    };
    let project = Some(page["project"].as_str().unwrap_or_default().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| chat.clone());
    let root = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let owner = crate::sandbox::vm::OwnerKey::new(chat.clone(), project.clone());
    let name = spec.name.clone();
    create_job(crate::sandbox::project_services::operations(), owner, &name, CREATE_WAIT, move || {
        match containers::with_live(&chat, &project, &root, |ctx| containers::saved_reply(&spec.name, containers::create(ctx, &spec))) {
            Ok(out) => out,
            Err(error) => refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")),
        }
    })
}

/// How long the tab's create waits before answering with its job. Its call gives up at 30 s,
/// and a VM wake or an image pull takes minutes (S9.23: the create timed out and left no job).
const CREATE_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// The tab's create as a job in the one journal, so the jobs strip, `sandbox_job` and the agent
/// see it and a failure stays on the job. A refusal within `wait` (a taken port, with its
/// suggestion) comes back as the answer itself, as before.
fn create_job(ops: &'static crate::sandbox::operations::Operations, owner: OwnerKey, name: &str, wait: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    use crate::sandbox::operations::{Action, Request};
    use crate::sandbox::vm::{JobSpec, OperationKey};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    // A new key every click: the work is never replayed after an exit (`spawn_local`).
    let request = Request {
        key: OperationKey(format!("create/tab/{}/{name}/{nanos}", owner.chat)),
        owner: owner.clone(),
        resource: name.into(),
        generation: Generation(0),
        action: Action::Run(JobSpec { program: "container".into(), args: vec!["create".into(), name.into()], cwd: None, env: Vec::new(), timeout: std::time::Duration::from_secs(3600) }),
        heavy: false,
        temps: Vec::new(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let started = ops.spawn_local(request, move || {
        let out = work();
        let failed = (out["ok"] != true).then(|| out["error"].as_str().unwrap_or("The container was not created.").to_string());
        let _ = tx.send(out);
        failed.map_or(Ok(()), Err)
    });
    let job = match started {
        Ok(job) => job,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    if let Ok(out) = rx.recv_timeout(wait) {
        if out["ok"] != true {
            return out;
        }
    }
    let job = ops.status(job.id, &owner).unwrap_or(job);
    let page = page_job(&job, &[]);
    json!({"ok": true, "name": name, "generation": 1, "job": page, "row_id": page["row_id"]})
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::sandbox::operations::JobState;
    use crate::sandbox::panel::tests::{api, body_in, fields};
    use crate::sandbox::panel::{call, call_in, Caller, Reply, Service, Services};

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("supply.rs"), name)
    }

    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        // Nothing here names an image or an action that exists.
        for name in ["sandbox_image_search", "sandbox_image_scan", "sandbox_image_sbom", "sandbox_image_signature", "sandbox_signature_rules", "sandbox_allowed_images", "sandbox_base_updates"] {
            assert!(SERVED.contains(&name), "{name}");
            let args = || fields(&[("action", json!("nope")), ("query", json!("")), ("image", json!(""))]);
            let out = call(api(), name, args(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
            assert_eq!(call(api(), name, args(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
    }

    #[tokio::test]
    async fn an_agent_can_not_change_the_list() {
        for action in ["add", "remove"] {
            let out = crate::sandbox::signatures::agent(json!({"action": action, "pattern": "docker.io/library/*"}), json!({"conv_id": "panel-list-chat"})).await;
            assert_eq!(out["ok"], false, "{action}: {out}");
            assert!(out.get("images").is_none(), "{out}");
        }
    }

    #[tokio::test]
    async fn the_list_is_per_project() {
        // The list belongs to the chat the call names (signatures.rs tests the lists themselves);
        // with none nothing is read or changed.
        let out = call(api(), "sandbox_allowed_images", fields(&[("action", json!("add")), ("pattern", json!("docker.io/library/*"))]), Caller::Local).await;
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(crate::sandbox::panel::find("sandbox_allowed_images").map(|m| m.params), Some(&["action", "pattern=''", "chat_id=''"][..]));
    }

    const CANARY: &str = "canary-t0ken-9e2b";

    /// The credential store in memory; `down` makes every write fail.
    #[derive(Default)]
    struct MemVault {
        keys: std::sync::Mutex<HashMap<String, String>>,
        down: bool,
    }

    impl crate::sandbox::registry::Vault for MemVault {
        fn put(&self, key: &str, value: &crate::sandbox::registry::Secret) -> Result<(), String> {
            if self.down {
                return Err("the credential store is locked".into());
            }
            self.keys.lock().unwrap().insert(key.into(), value.expose().into());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<crate::sandbox::registry::Secret>, String> {
            Ok(self.keys.lock().unwrap().get(key).map(|v| crate::sandbox::registry::Secret::new(v.clone())))
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.keys.lock().unwrap().remove(key);
            Ok(())
        }
    }

    static PULLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// A registry that offers one digest for this PC's platform and counts pulls. A manifest
    /// read counts too: Ducky's real client (`PodmanClient::manifest`) pulls to read one.
    struct Offers;

    impl crate::sandbox::registry::Client for Offers {
        fn manifest(&self, _: &crate::sandbox::registry::Reference, platform: &str, _: Option<&crate::sandbox::registry::Secret>) -> Result<crate::sandbox::registry::Manifest, crate::sandbox::registry::PullError> {
            PULLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::sandbox::registry::Manifest { digest: format!("sha256:{}", "a".repeat(64)), platform: platform.into() })
        }
        fn pull(&self, _: &crate::sandbox::registry::Reference, digest: &str, _: &str, _: Option<&crate::sandbox::registry::Secret>, _: std::time::Duration) -> Result<String, crate::sandbox::registry::PullError> {
            PULLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(digest.into())
        }
        fn cached(&self, _: &crate::sandbox::registry::Reference, _: Option<&str>) -> Option<String> {
            None
        }
    }

    fn test_registry(vault: MemVault) -> crate::sandbox::registry::Registry {
        crate::sandbox::registry::Registry::new(Box::new(Offers), Box::new(vault), Box::new(|o: &crate::sandbox::vm::OwnerKey| Some(o.sandbox.clone())), None)
    }

    fn connect_req(username: &str) -> Fields {
        fields(&[("req", json!({"project": "P", "registry": "ghcr.io", "username": username, "secret": CANARY}))])
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_connect_a_registry() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Images, spy);
        for name in ["sandbox_registry_connect", "sandbox_registry_revoke", "sandbox_container_create"] {
            let out = call_in(&services, api(), name, connect_req("me"), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
            assert!(!out.to_string().contains(CANARY));
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst), "no handler ran for a remote caller");
    }

    #[test]
    fn the_secret_is_in_no_answer_and_no_error() {
        let reg = test_registry(MemVault::default());
        let ok = registry_answer(&reg, "sandbox_registry_connect", &connect_req("me"));
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["connection"]["state"], "connected");
        let bad_name = registry_answer(&reg, "sandbox_registry_connect", &connect_req("me:you"));
        assert_eq!(bad_name["code"], "invalid", "{bad_name}");
        let down = registry_answer(&test_registry(MemVault { down: true, ..Default::default() }), "sandbox_registry_connect", &connect_req("me"));
        assert_eq!(down["ok"], false, "{down}");
        let revoked = registry_answer(&reg, "sandbox_registry_revoke", &fields(&[("project", json!("P")), ("registry", json!("ghcr.io"))]));
        assert_eq!(revoked["connection"]["state"], "revoked", "{revoked}");
        for out in [ok, bad_name, down, revoked] {
            assert!(!out.to_string().contains(CANARY), "the secret leaked: {out}");
        }
    }

    #[test]
    fn a_create_goes_through_the_saved_containers() {
        let body = body_of("create_answer");
        assert!(body.contains("containers::with_live(") && body.contains("containers::create(ctx, &spec)") && body.contains("containers::saved_reply("), "{body}");
        let page = json!({"project": "P", "image": "nginx:1", "name": "web", "command": null, "args": ["-g", "daemon off;"], "ports": [{"host_ip": "127.0.0.1", "host_port": 0, "guest_port": 80}], "volumes": [{"name": "data", "guest": "/data"}], "mounts": [], "env": {"A": "1"}, "limits": {"memory_mb": 256, "cpus": 0.5}, "platform": ""});
        let spec = container_spec(&page).unwrap();
        assert_eq!((spec.name.as_str(), spec.image.as_str(), spec.memory_mb), ("web", "nginx:1", 256));
        assert_eq!(spec.command, Some(vec!["-g".to_string(), "daemon off;".to_string()]));
        assert_eq!((spec.ports[0].container, spec.ports[0].host), (80, 0));
        assert_eq!(spec.data[0].target, "/data");
        // No limits named (or 0): an image run's caps, never a refused 0 MB.
        let room = crate::sandbox::resource_control::budgets().containers;
        for limits in [json!(null), json!({"memory_mb": 0, "cpus": 0})] {
            let bare = container_spec(&json!({"image": "nginx:1", "name": "web", "limits": limits})).unwrap();
            assert_eq!((bare.memory_mb, bare.cpus), (room.memory_mb.min(crate::sandbox::containers::DEFAULT_MEMORY_MB), f64::from(room.cpus)));
            assert!(bare.memory_mb >= 64 && bare.cpus > 0.0);
        }
        let no_chat = create_answer(&fields(&[("spec", page)]));
        assert_eq!(no_chat["code"], "invalid", "a create without its chat starts nothing: {no_chat}");
        assert!(body_of("create_answer").contains("create_job(crate::sandbox::project_services::operations(),"), "the tab's create is a job in the one journal");
    }

    #[test]
    fn the_run_forms_options_reach_the_spec() {
        let page = json!({"image": "nginx:1", "name": "web", "workdir": " /srv ", "restart": "on-failure:3", "secrets": {"DB_PASSWORD": "db"}, "options": {"read_only": true, "user": "1000", "init": true}});
        let spec = container_spec(&page).unwrap();
        assert_eq!((spec.workdir.as_deref(), spec.restart.as_str()), (Some("/srv"), "on-failure:3"));
        assert_eq!(spec.secrets.get("DB_PASSWORD").map(String::as_str), Some("db"), "a reference, never a value");
        assert!(spec.options.read_only && spec.options.init && spec.options.user == "1000");
        // A form without them makes the container it made before.
        let plain = container_spec(&json!({"image": "nginx:1", "name": "web"})).unwrap();
        assert_eq!((plain.workdir, plain.restart.as_str(), plain.secrets.len()), (None, "", 0));
        assert_eq!(json!(plain.options), json!(crate::sandbox::run_options::RunOptions::default()));
    }

    #[test]
    fn a_bad_option_is_refused_by_name() {
        for (bad, named) in [
            (json!({"options": {"privileged": true}}), "privileged"),
            (json!({"options": {"cap_add": ["ALL"]}}), "cap_add"),
            (json!({"options": "--privileged"}), "options"),
            (json!({"restart": "always"}), "always"),
            (json!({"restart": 3}), "restart"),
            (json!({"workdir": ["/srv"]}), "workdir"),
            (json!({"secrets": ["DB_PASSWORD"]}), "secrets"),
        ] {
            let mut page = json!({"image": "nginx:1", "name": "web"});
            page.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
            let why = container_spec(&page).err().unwrap_or_else(|| panic!("{bad} made a container"));
            assert!(why.contains(named), "{bad}: {why}");
        }
    }

    #[test]
    fn the_tabs_create_answers_its_job_at_once_and_a_quick_refusal_as_before() {
        use crate::sandbox::operations::{MemJournal, Operations};
        use std::time::{Duration, Instant};
        let ops: &'static Operations = Box::leak(Box::new(Operations::open(Arc::new(crate::sandbox::vm::FakeEngine::ready()), Arc::new(MemJournal::default()), 1)));
        let owner = OwnerKey::new("chat-a", "P");
        // A wake and a pull take minutes (S9.23: the tab's call timed out at 30 s, no job left):
        // the answer is the running job.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let at = Instant::now();
        let slow = create_job(ops, owner.clone(), "web", Duration::from_millis(50), move || {
            let _ = wait.recv();
            json!({"ok": false, "name": "web", "error": "VM operation not available: run"})
        });
        assert!(at.elapsed() < Duration::from_secs(5));
        assert_eq!((&slow["ok"], &slow["job"]["state"], &slow["job"]["action"]), (&json!(true), &json!("running"), &json!("create")), "{slow}");
        let id = slow["job"]["job_id"].as_u64().unwrap();
        go.send(()).unwrap();
        // Its failure stays on the job the tab polls.
        let began = std::time::Instant::now();
        let failed = loop {
            let now = ops.status(id, &owner).unwrap();
            if now.state != JobState::Running {
                break now;
            }
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "the job still ran after 30 s");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(failed.state, JobState::Failed("VM operation not available: run".into()));
        // A refusal within the wait is the answer itself, its conflict kept for the retry button.
        let conflict = json!({"field": "port", "value": 5432, "suggestion": 5433});
        let taken = create_job(ops, owner.clone(), "db", Duration::from_secs(5), move || json!({"ok": false, "name": "db", "error": "Port 5432 is in use on this PC.", "conflict": conflict}));
        assert_eq!((&taken["ok"], &taken["conflict"]["suggestion"]), (&json!(false), &json!(5433)), "{taken}");
        assert_eq!(ops.list("chat-a").len(), 2, "both are jobs in the one journal");
    }

    #[test]
    fn a_preview_pulls_nothing() {
        let before = PULLS.load(std::sync::atomic::Ordering::SeqCst);
        let out = preview_answer(&test_registry(MemVault::default()), &fields(&[("ref", json!("ghcr.io/team/api:1")), ("project", json!("P"))]));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["preview"]["source"], crate::sandbox::registry::Reference::parse("ghcr.io/team/api:1").source());
        // Not in the store: said so, no digest (reading one from the registry pulls).
        assert_eq!(out["preview"]["cached"], false);
        assert!(out["preview"]["digest"].is_null(), "{out}");
        assert!(out["preview"]["note"].as_str().unwrap().contains("isn't on this PC yet"), "{out}");
        assert_eq!(PULLS.load(std::sync::atomic::Ordering::SeqCst), before, "a preview never pulls");
        assert!(body_of("preview_answer").contains("reg.peek(&owner, &image)") && !body_of("preview_answer").contains("reg.resolve("));
    }

    #[test]
    fn a_stored_image_for_another_platform_previews_as_not_runnable() {
        let mut foreign = json!({"platform": "linux/amd64", "platform_ok": true, "image": {"platform": "linux/arm64"}});
        stored_platform(&mut foreign, "linux/amd64");
        assert_eq!((&foreign["platform"], &foreign["platform_ok"]), (&json!("linux/arm64"), &json!(false)));
        let mut native = json!({"platform": "linux/amd64", "platform_ok": true, "image": {"platform": "linux/amd64"}});
        stored_platform(&mut native, "linux/amd64");
        assert_eq!(native["platform_ok"], true);
        assert_eq!((&foreign["platform_known"], &native["platform_known"]), (&json!(true), &json!(true)), "read from the stored image");
        let mut unknown = json!({"platform": "linux/amd64", "platform_ok": true, "platform_known": false, "image": null});
        stored_platform(&mut unknown, "linux/amd64");
        assert_eq!(unknown["platform_ok"], true, "nothing stored: Run stays offered (the run checks)");
        assert_eq!(unknown["platform_known"], false, "nothing stored: the preview says it does not know the platform");
    }
}
