//! What a person chooses about a project's cluster: its Kubernetes version and number of
//! nodes, ports of it opened on this PC, their own kubectl, and changes to one resource.
//!
//! - Every kubectl call goes to the chat's own cluster (`ClusterMachine::run_argv`), with an argv
//!   built here from checked names.
//! - A forward listens on 127.0.0.1 only and ends with its cluster ([`Forwards::sweep`]).
//! - The person's kubectl settings are edited as text: every entry that isn't Ducky's keeps its
//!   bytes, and a copy is saved first ([`add_context`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use super::panel::{refusal, unsupported};
use super::relay::{Opening, Pipe, Relays, Spawner};
use super::vm::{cluster, kind, OwnerKey};
use super::{kube_check, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The tab's calls; `name` is the panel method.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(no) = platform_notice::later_here("cluster_options") {
        return no;
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let (chat, action) = (text("chat_id"), text("action"));
    if chat.is_empty() {
        return refusal("invalid", "A cluster belongs to one chat: say which.".into(), None);
    }
    match name {
        "sandbox_cluster_options" => {
            let given = args.get("options").cloned().unwrap_or(Value::Null);
            let confirmed = given["confirmed"] == true;
            options(&api, &owner_of(&chat, ""), &action, &given, confirmed).await
        }
        "sandbox_cluster_forward" => forward(&chat, &action, &text("target")).await,
        "sandbox_kubeconfig" => kubeconfig(&chat, &action).await,
        _ => unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. `action`: `open`, `close` or `list` a port of
/// its own cluster (`target`), or `set` the version and nodes of a cluster it has not started.
/// The kubeconfig and a cluster that has to be made again are the person's.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(no) = platform_notice::later_here("cluster_options") {
        return no;
    }
    let chat = who["conv_id"].as_str().unwrap_or_default().trim().to_string();
    if chat.is_empty() {
        return refusal("invalid", "This call names no chat, so there is no cluster to use.".into(), None);
    }
    match args["action"].as_str().unwrap_or_default() {
        action @ ("open" | "close" | "list") => forward(&chat, action, args["target"].as_str().unwrap_or_default().trim()).await,
        "set" => {
            let owner = owner_of(&chat, who["project_root"].as_str().unwrap_or_default());
            set(&owner, &args, budget_mb(0.0), false, false).await
        }
        _ => refusal(
            "forbidden",
            "An agent may open, close or list ports of its own cluster and set its version and nodes. The rest, the kubeconfig included, is the person's click in the Sandbox tab.".into(),
            None,
        ),
    }
}

// ── version and nodes ───────────────────────────────────────────────────────

/// (Kubernetes version, node image digest): the images kind 0.33.0's release notes list as
/// built for it. The first is the default. A new `kind::KIND_VERSION` brings its own list.
pub const VERSIONS: [(&str, &str); 4] = [
    ("1.37.0", "a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5"),
    ("1.36.4", "099e049362a1526b2db71494e1947aae99bd16290d7c895f2b7ea312e3cbfaed"),
    ("1.35.8", "07b2536e30b803ed61d1677a79df6115f798ce64c80f9e22f6ed45afd09323c0"),
    ("1.34.11", "44e222ee2132dab25ff87301682f89eb82c7880ea3a1bf543bfe9708fd08d67d"),
];
/// Three were measured in a 4 GB machine (at rest 557, 687 and 817 MB for 1, 2 and 3 nodes, 1.5 to
/// 2.1 GB with file cache); four never were.
pub const MAX_NODES: u32 = 3;
/// What the first node (it runs the control plane) and each further one get: what they rest at,
/// with room for workloads.
const CONTROL_MB: u64 = 2048;
const WORKER_MB: u64 = 1024;

/// How a project's cluster is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The node image, with its version (and its digest once pinned).
    pub image: String,
    pub nodes: u32,
}

/// A saved choice: one of [`VERSIONS`] and 1 to [`MAX_NODES`] nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Choice {
    version: &'static str,
    nodes: u32,
}

impl Default for Choice {
    fn default() -> Self {
        Choice { version: VERSIONS[0].0, nodes: 1 }
    }
}

impl Choice {
    fn config(self) -> Config {
        let digest = VERSIONS.iter().find(|(version, _)| *version == self.version).map_or(VERSIONS[0].1, |(_, digest)| digest);
        Config { image: format!("kindest/node:v{}@sha256:{digest}", self.version), nodes: self.nodes }
    }
}

/// The memory a cluster of `nodes` needs before any workload runs.
pub fn need_mb(nodes: u32) -> u64 {
    CONTROL_MB + WORKER_MB * u64::from(nodes.saturating_sub(1))
}

/// The most nodes a cluster can have within `mb`; 0 when not even one fits.
pub fn nodes_that_fit(mb: u64) -> u32 {
    (1..=MAX_NODES).rev().find(|nodes| need_mb(*nodes) <= mb).unwrap_or(0)
}

/// The clusters' budget: the person's, or automatic (0). Never more than the cluster machine has.
fn budget_mb(memory_gb: f64) -> u64 {
    let machine = u64::from(cluster::MEMORY_MB);
    if memory_gb > 0.0 {
        ((memory_gb * 1024.0) as u64).min(machine)
    } else {
        machine
    }
}

/// `1.36`, `1.36.4` or `v1.36.4` as one of [`VERSIONS`], or the refusal with the list.
fn version_of(asked: &str) -> Result<&'static str, String> {
    let plain = asked.trim().trim_start_matches('v');
    VERSIONS
        .iter()
        .map(|(version, _)| *version)
        .find(|version| *version == plain || version.rsplit_once('.').is_some_and(|(minor, _)| minor == plain))
        .ok_or_else(|| format!("Kubernetes {asked:?} is not one Ducky can start. Choose {}.", VERSIONS.map(|(version, _)| version).join(", ")))
}

/// The choice in `given` (`version`, `nodes`); what it leaves out stays as `now`.
fn chosen(given: &Value, now: Choice) -> Result<Choice, String> {
    let version = match given.get("version").and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
        Some(asked) => version_of(asked)?,
        None => now.version,
    };
    let nodes = match given.get("nodes").filter(|n| !n.is_null()) {
        Some(asked) => asked
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=MAX_NODES).contains(n))
            .ok_or_else(|| format!("A cluster has 1 to {MAX_NODES} nodes, not {asked}."))?,
        None => now.nodes,
    };
    Ok(Choice { version, nodes })
}

/// Ducky's own notes about clusters: `{choices: {<project or chat>: {version, nodes}},
/// contexts: {<cluster>: <the name in the person's kubectl settings>}}`.
fn store_file() -> PathBuf {
    crate::app_data_dir().join("k8s").join("options.json")
}

static STORE: Mutex<()> = Mutex::new(());

#[allow(clippy::disallowed_methods)] // one small file, as cluster.rs reads its owner records
fn read_store(file: &Path) -> Value {
    std::fs::read_to_string(file).ok().and_then(|text| serde_json::from_str(&text).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn change_store(file: &Path, change: impl FnOnce(&mut Value)) -> Result<(), String> {
    let _held = STORE.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut all = read_store(file);
    change(&mut all);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let part = file.with_extension("json.part");
    std::fs::write(&part, all.to_string()).and_then(|()| std::fs::rename(&part, file)).map_err(|error| format!("The cluster's options could not be saved: {error}"))
}

fn saved(all: &Value, key: &str) -> Option<Choice> {
    let mut row = all["choices"].get(key).filter(|_| !key.is_empty())?.clone();
    // More nodes than an earlier build allowed are the most there are now.
    if row["nodes"].as_u64().is_some_and(|nodes| nodes > u64::from(MAX_NODES)) {
        row["nodes"] = json!(MAX_NODES);
    }
    // A version an update dropped reads as the default, not as an error.
    Some(chosen(&row, Choice::default()).unwrap_or_default())
}

fn choice_in(file: &Path, owner: &OwnerKey) -> Choice {
    let all = read_store(file);
    saved(&all, &owner.chat).or_else(|| saved(&all, &owner.sandbox)).unwrap_or_default()
}

fn save_choice(file: &Path, owner: &OwnerKey, choice: Choice) -> Result<(), String> {
    change_store(file, |all| {
        for key in [&owner.chat, &owner.sandbox] {
            if !key.is_empty() {
                all["choices"][key.as_str()] = json!({"version": choice.version, "nodes": choice.nodes});
            }
        }
    })
}

/// How `owner`'s cluster is made: the chat's own choice, else its project's. A start from the
/// tab knows only the chat, so this is the one a cluster start asks.
pub fn config_for(owner: &OwnerKey) -> Config {
    choice_in(&store_file(), owner).config()
}

/// The chat's cluster: its name, owner and whether it runs. Starts nothing.
async fn own(chat: &str) -> Option<(String, OwnerKey, bool)> {
    let list = tokio::task::spawn_blocking(cluster::list).await.unwrap_or_default();
    list.into_iter().find(|(_, owner, _)| owner.chat == chat)
}

/// The owner key a cluster start of `chat` uses: its cluster's, else (`chat`, `project`).
fn owner_of(chat: &str, project: &str) -> OwnerKey {
    cluster::list().into_iter().map(|(_, owner, _)| owner).find(|owner| owner.chat == chat).unwrap_or_else(|| OwnerKey::new(chat, project))
}

fn no_cluster() -> Value {
    refusal("not_found", "This chat has no running cluster.".into(), Some("Start it on the Kubernetes page first."))
}

fn invalid(why: String) -> Value {
    refusal("invalid", why, None)
}

async fn options(api: &Api, owner: &OwnerKey, action: &str, given: &Value, confirmed: bool) -> Value {
    let target = given["target"].as_str().unwrap_or_default().trim();
    match action {
        "get" | "set" | "start" => {
            let budget = budget_mb(super::settings::load(api).await.map_or(0.0, |saved| saved.clusters.memory_gb));
            if action == "get" {
                return shown(owner, budget).await;
            }
            set(owner, given, budget, confirmed, action == "start").await
        }
        "things" => match things(owner).await {
            Ok(rows) => json!({"ok": true, "things": rows}),
            Err(no) => no,
        },
        "loses" => json!({"ok": true, "loses": loses(&things(owner).await.unwrap_or_default())}),
        "reset" if confirmed => remake(owner, None).await,
        "reset" => needs_yes("A reset deletes this cluster and makes an empty one.", loses(&things(owner).await.unwrap_or_default())),
        "yaml_get" => match resource(target) {
            Ok(at) => {
                let mut out = on_cluster(owner, vec!["kubectl".into(), "get".into(), at.word(), "-n".into(), at.namespace, "-o".into(), "yaml".into()]).await;
                if let Some(text) = out["output"].as_str().map(str::to_string) {
                    out["yaml"] = json!(text);
                }
                out
            }
            Err(why) => invalid(why),
        },
        "yaml_check" | "yaml_apply" => {
            let yaml = given["yaml"].as_str().unwrap_or_default();
            if let Err((why, line)) = check_yaml(yaml, owner) {
                return yaml_refused(why, line);
            }
            if action == "yaml_check" {
                return json!({"ok": true});
            }
            apply(owner, yaml).await
        }
        "scale" => match resource(target).and_then(|at| scale_argv(&at, given["copies"].as_u64())) {
            Ok(argv) => on_cluster(owner, argv).await,
            Err(why) => invalid(why),
        },
        "restart" => match resource(target).and_then(|at| restart_argv(&at)) {
            Ok(argv) => on_cluster(owner, argv).await,
            Err(why) => invalid(why),
        },
        "logs" => match resource(target).and_then(|at| logs_argv(&at)) {
            Ok(argv) => {
                let mut out = on_cluster(owner, argv).await;
                if let Some(text) = out["output"].as_str().map(str::to_string) {
                    out["lines"] = json!(text.lines().collect::<Vec<_>>());
                }
                out
            }
            Err(why) => invalid(why),
        },
        other => invalid(format!("'{other}' is not something the cluster options can do; nothing ran.")),
    }
}

async fn shown(owner: &OwnerKey, budget: u64) -> Value {
    let (asking, running) = (owner.clone(), own(&owner.chat).await);
    let choice = tokio::task::spawn_blocking(move || choice_in(&store_file(), &asking)).await.unwrap_or_default();
    json!({
        "ok": true,
        "version": choice.version,
        "nodes": choice.nodes,
        "versions": VERSIONS.map(|(version, _)| version),
        "max_nodes": MAX_NODES,
        "need_mb": (1..=MAX_NODES).map(need_mb).collect::<Vec<_>>(),
        "budget_mb": budget,
        "cluster": running.as_ref().map(|(name, ..)| name),
        "running": running.as_ref().is_some_and(|(_, _, up)| *up),
    })
}

fn needs_yes(why: &str, loses: Vec<String>) -> Value {
    let mut out = refusal("confirm", why.into(), None);
    out["loses"] = json!(loses);
    out
}

/// Saves the choice in `given`. A cluster that exists has to be made again: refused with what
/// is lost until `confirmed`. `start` starts it afterwards.
async fn set(owner: &OwnerKey, given: &Value, budget: u64, confirmed: bool, start: bool) -> Value {
    let asking = owner.clone();
    let now = tokio::task::spawn_blocking(move || choice_in(&store_file(), &asking)).await.unwrap_or_default();
    let want = match chosen(given, now) {
        Ok(want) => want,
        Err(why) => return invalid(why),
    };
    if let Some(no) = too_big(want.nodes, budget) {
        return no;
    }
    let remakes = want != now && own(&owner.chat).await.is_some();
    if remakes && !confirmed {
        return needs_yes(
            &format!("The cluster has to be made again for Kubernetes {} on {} node(s).", want.version, want.nodes),
            loses(&things(owner).await.unwrap_or_default()),
        );
    }
    if remakes {
        return remake(owner, Some(want)).await;
    }
    if let Err(why) = keep(owner, want).await {
        return refusal("failed", why, None);
    }
    if start {
        return super::tools::tab_kube_action(&owner.chat, "cluster_start", &json!({})).await;
    }
    json!({"ok": true, "version": want.version, "nodes": want.nodes})
}

fn too_big(nodes: u32, budget: u64) -> Option<Value> {
    let need = need_mb(nodes);
    (need > budget).then(|| {
        refusal(
            "invalid",
            format!("{nodes} node(s) need {need} MB; the clusters may use {budget} MB, enough for {}.", nodes_that_fit(budget)),
            Some("Choose fewer nodes, or raise the Clusters budget under Limits."),
        )
    })
}

async fn keep(owner: &OwnerKey, choice: Choice) -> Result<(), String> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || save_choice(&store_file(), &owner, choice)).await.map_err(|error| error.to_string())?
}

/// Removes the cluster with the tab's own checks (kept claims refuse it), then starts it again.
/// The new choice is saved only once the old cluster is gone.
async fn remake(owner: &OwnerKey, choice: Option<Choice>) -> Value {
    if own(&owner.chat).await.is_none() {
        return no_cluster();
    }
    let gone = super::tools::tab_kube_action(&owner.chat, "cluster_remove", &json!({})).await;
    if gone["ok"] != true {
        return gone;
    }
    if let Some(choice) = choice {
        if let Err(why) = keep(owner, choice).await {
            return refusal("failed", format!("The old cluster is gone, but {why}"), None);
        }
    }
    super::tools::tab_kube_action(&owner.chat, "cluster_start", &json!({})).await
}

// ── what runs in the cluster ────────────────────────────────────────────────

const SYSTEM_NAMESPACES: [&str; 2] = ["kube-system", "local-path-storage"];

async fn on_cluster(owner: &OwnerKey, argv: Vec<String>) -> Value {
    if own(&owner.chat).await.is_none() {
        return no_cluster();
    }
    cluster::MACHINE.run_argv(owner, argv).await
}

/// Workloads, services and claims of the cluster, in one kubectl call.
async fn things(owner: &OwnerKey) -> Result<Vec<Value>, Value> {
    let argv = ["kubectl", "get", "deployments,statefulsets,daemonsets,services,persistentvolumeclaims", "-A", "-o", "json"].map(String::from).to_vec();
    let out = on_cluster(owner, argv).await;
    if out["ok"] != true {
        return Err(out);
    }
    rows_from(out["output"].as_str().unwrap_or_default()).map_err(|why| refusal("failed", why, None))
}

/// `{id: "namespace/Kind/name", kind, namespace, name, copies?, ready?, ports?}` per object;
/// the cluster's own namespaces and its `kubernetes` service are left out.
fn rows_from(text: &str) -> Result<Vec<Value>, String> {
    let list: Value = serde_json::from_str(text).map_err(|error| format!("kubectl's list could not be read: {error}"))?;
    let rows = list["items"].as_array().into_iter().flatten().filter_map(|item| {
        let (kind, name) = (item["kind"].as_str()?, item["metadata"]["name"].as_str()?);
        let namespace = item["metadata"]["namespace"].as_str().unwrap_or("default");
        if SYSTEM_NAMESPACES.contains(&namespace) || (kind, namespace, name) == ("Service", "default", "kubernetes") {
            return None;
        }
        let mut row = json!({"id": format!("{namespace}/{kind}/{name}"), "kind": kind, "namespace": namespace, "name": name});
        if matches!(kind, "Deployment" | "StatefulSet") {
            row["copies"] = json!(item["spec"]["replicas"].as_u64().unwrap_or(1));
            row["ready"] = json!(item["status"]["readyReplicas"].as_u64().unwrap_or(0));
        }
        let ports: Vec<u64> = match kind {
            "Service" => item["spec"]["ports"].as_array().into_iter().flatten().filter(|p| p["protocol"].as_str().unwrap_or("TCP") == "TCP").filter_map(|p| p["port"].as_u64()).collect(),
            _ => item["spec"]["template"]["spec"]["containers"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|c| c["ports"].as_array().cloned().unwrap_or_default())
                .filter_map(|p| p["containerPort"].as_u64())
                .collect(),
        };
        if !ports.is_empty() {
            row["ports"] = json!(ports);
        }
        Some(row)
    });
    Ok(rows.collect())
}

/// What making the cluster again throws away, in plain words.
fn loses(rows: &[Value]) -> Vec<String> {
    let named = |wanted: &dyn Fn(&str) -> bool| -> Vec<String> {
        rows.iter()
            .filter(|row| wanted(row["kind"].as_str().unwrap_or_default()))
            .map(|row| format!("{}/{}", row["namespace"].as_str().unwrap_or_default(), row["name"].as_str().unwrap_or_default()))
            .collect()
    };
    let mut out = Vec::new();
    let (workloads, services, claims) =
        (named(&|k| matches!(k, "Deployment" | "StatefulSet" | "DaemonSet")), named(&|k| k == "Service"), named(&|k| k == "PersistentVolumeClaim"));
    if !workloads.is_empty() {
        out.push(format!("Workloads: {}", workloads.join(", ")));
    }
    if !services.is_empty() {
        out.push(format!("Services: {}", services.join(", ")));
    }
    if !claims.is_empty() {
        out.push(format!("Kept data, which you have to delete yourself first: {}", claims.join(", ")));
    }
    out.push("Everything else in the cluster: Helm releases, secrets, settings and loaded images".into());
    out
}

/// One resource of the cluster: `namespace/Kind/name`, in Kubernetes' own characters.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Resource {
    namespace: String,
    kind: String,
    name: String,
}

impl Resource {
    /// `deployment/web`, as kubectl takes it.
    fn word(&self) -> String {
        format!("{}/{}", self.kind, self.name)
    }
}

fn dns_name(part: &str) -> bool {
    let end = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
    let bytes = part.as_bytes();
    part.len() <= 253 && end(bytes.first()) && end(bytes.last()) && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(b))
}

fn resource(id: &str) -> Result<Resource, String> {
    let parts: Vec<&str> = id.split('/').collect();
    match parts.as_slice() {
        [namespace, kind, name] if dns_name(namespace) && dns_name(name) && !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphabetic()) => {
            Ok(Resource { namespace: (*namespace).into(), kind: kind.to_ascii_lowercase(), name: (*name).into() })
        }
        _ => Err(format!("'{id}' is not a resource id (namespace/Kind/name); nothing ran.")),
    }
}

/// More copies than this on a test cluster is a slip of the hand.
const MAX_COPIES: u64 = 50;

fn scale_argv(at: &Resource, copies: Option<u64>) -> Result<Vec<String>, String> {
    if !matches!(at.kind.as_str(), "deployment" | "statefulset") {
        return Err(format!("A {} has no number of copies to set.", at.kind));
    }
    let copies = copies.filter(|n| *n <= MAX_COPIES).ok_or_else(|| format!("Copies are a number from 0 to {MAX_COPIES}."))?;
    Ok(vec!["kubectl".into(), "scale".into(), at.word(), "-n".into(), at.namespace.clone(), format!("--replicas={copies}")])
}

fn restart_argv(at: &Resource) -> Result<Vec<String>, String> {
    if !matches!(at.kind.as_str(), "deployment" | "statefulset" | "daemonset") {
        return Err(format!("A {} can't be restarted.", at.kind));
    }
    Ok(vec!["kubectl".into(), "rollout".into(), "restart".into(), at.word(), "-n".into(), at.namespace.clone()])
}

fn logs_argv(at: &Resource) -> Result<Vec<String>, String> {
    if !matches!(at.kind.as_str(), "deployment" | "statefulset" | "daemonset") {
        return Err(format!("A {} has no logs.", at.kind));
    }
    Ok(vec!["kubectl".into(), "logs".into(), at.word(), "-n".into(), at.namespace.clone(), "--all-containers".into(), "--tail=500".into()])
}

// ── YAML of a resource ──────────────────────────────────────────────────────

/// Kinds with no pod in them, which `kube_check` (made for `podman kube play`) doesn't know.
const PLAIN_KINDS: [&str; 3] = ["Service", "Ingress", "HorizontalPodAutoscaler"];
/// Kinds whose pods `kube_check` can judge as a Deployment's.
const POD_KINDS: [&str; 5] = ["StatefulSet", "DaemonSet", "ReplicaSet", "Job", "CronJob"];

/// `kube_check`'s verdict on `yaml`, with the line it is about when that can be told. The
/// person's text is what runs; the check reads a copy, since it renames for Podman.
fn check_yaml(yaml: &str, owner: &OwnerKey) -> Result<(), (String, Option<usize>)> {
    let told = |why: String| {
        let line = line_of(yaml, &why);
        (why, line)
    };
    let mut docs = kube_check::documents(yaml).map_err(told)?;
    for doc in &mut docs {
        as_checkable(doc);
    }
    let folder = super::paths::sandbox_dir(&owner.chat, false).map_err(|why| (why, None))?;
    // JSON is YAML; `documents` reads one document per `---`.
    let copy = docs.iter().map(Value::to_string).collect::<Vec<_>>().join("\n---\n");
    kube_check::check_kube(&copy, &folder, owner).map(|_| ()).map_err(told)
}

/// A live object as `kube_check` can read it: what the cluster itself added is left out, and
/// names it would only prefix (and refuse when long) are made plain.
fn as_checkable(doc: &mut Value) {
    let kind = doc["kind"].as_str().unwrap_or_default().to_string();
    if PLAIN_KINDS.contains(&kind.as_str()) {
        *doc = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "x"}});
        return;
    }
    if POD_KINDS.contains(&kind.as_str()) {
        let spec = if kind == "CronJob" { &doc["spec"]["jobTemplate"]["spec"] } else { &doc["spec"] };
        let template = spec["template"].clone();
        *doc = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "x"}, "spec": {"template": template}});
    }
    if let Some(map) = doc.as_object_mut() {
        map.remove("status");
        if let Some(name) = map.get_mut("metadata").and_then(|meta| meta.get_mut("name")) {
            *name = json!("x");
        }
    }
    plain_names(doc);
}

fn plain_names(node: &mut Value) {
    match node {
        Value::Array(items) => {
            // The API token volume Kubernetes adds to every pod.
            items.retain(|item| !item["name"].as_str().is_some_and(|name| name.starts_with("kube-api-access-") && item.get("projected").is_some()));
            items.iter_mut().for_each(plain_names);
        }
        Value::Object(map) => {
            for (field, inner) in [
                ("configMap", "name"),
                ("secret", "secretName"),
                ("persistentVolumeClaim", "claimName"),
                ("configMapRef", "name"),
                ("secretRef", "name"),
                ("configMapKeyRef", "name"),
                ("secretKeyRef", "name"),
            ] {
                if let Some(name) = map.get_mut(field).and_then(|reference| reference.get_mut(inner)) {
                    *name = json!("x");
                }
            }
            map.values_mut().for_each(plain_names);
        }
        _ => {}
    }
}

/// The 1-based line a refusal is about: the YAML reader's own `line N`, else the field path the
/// check names (`Pod#0.spec.hostNetwork`), followed down the text.
fn line_of(yaml: &str, why: &str) -> Option<usize> {
    if let Some((_, rest)) = why.split_once(" line ") {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(line) = digits.parse() {
            return Some(line);
        }
    }
    let path = why.split_whitespace().find(|word| word.contains('#'))?;
    let mut steps = path.trim_end_matches([',', ':', ')']).split('.');
    let document: usize = steps.next()?.split_once('#')?.1.parse().ok()?;
    let lines: Vec<&str> = yaml.lines().collect();
    let has_text = |chunk: &[&str]| chunk.iter().any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
    let (mut at, mut seen, mut start) = (None, 0, 0);
    for end in (0..=lines.len()).filter(|&i| i == lines.len() || lines[i].trim_end() == "---") {
        if has_text(&lines[start..end]) {
            if seen == document {
                at = Some((start, end));
                break;
            }
            seen += 1;
        }
        start = end + 1;
    }
    let (mut from, end) = at?;
    let mut found = None;
    for step in steps.filter(|step| !step.is_empty()) {
        let hit = (from..end).find(|&i| lines[i].trim_start().trim_start_matches("- ").trim_start().strip_prefix(step).is_some_and(|rest| rest.starts_with(':')));
        if let Some(i) = hit {
            (found, from) = (Some(i + 1), i);
        }
    }
    found
}

fn yaml_refused(why: String, line: Option<usize>) -> Value {
    let mut out = invalid(why);
    if let Some(line) = line {
        out["line"] = json!(line);
    }
    out
}

/// `kubectl apply` of checked text, through a file in Ducky's own folder that goes afterwards.
async fn apply(owner: &OwnerKey, yaml: &str) -> Value {
    let folder = crate::app_data_dir().join("k8s").join("apply");
    let file = folder.join(format!("{}.yaml", crate::api::uuid4()));
    if let Err(error) = tokio::fs::create_dir_all(&folder).await.and(tokio::fs::write(&file, yaml).await) {
        return refusal("failed", format!("The YAML could not be handed to kubectl: {error}"), None);
    }
    let out = on_cluster(owner, vec!["kubectl".into(), "apply".into(), "-f".into(), file.to_string_lossy().into_owned()]).await;
    let _ = tokio::fs::remove_file(&file).await;
    out
}

// ── a port of the cluster on this PC ────────────────────────────────────────

pub const MAX_FORWARDS: usize = 16;
/// The relay's idle close, off: a forward lives as long as its cluster runs.
const NEVER_IDLE: Duration = Duration::from_secs(365 * 24 * 3600);
const LOOK: Duration = Duration::from_secs(5);
const FORWARD_START: Duration = Duration::from_secs(30);

/// `namespace/Kind/name:port`: a TCP port of a service, workload or pod.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    at: Resource,
    port: u16,
}

impl Target {
    fn parse(text: &str) -> Result<Self, String> {
        let wrong = || format!("'{text}' is not a port of the cluster (namespace/Kind/name:port, e.g. default/Service/web:80); nothing was opened.");
        let (id, port) = text.rsplit_once(':').ok_or_else(wrong)?;
        let at = resource(id).map_err(|_| wrong())?;
        let port = port.parse::<u16>().ok().filter(|port| *port > 0).ok_or_else(wrong)?;
        if !matches!(at.kind.as_str(), "service" | "deployment" | "statefulset" | "pod") {
            return Err(wrong());
        }
        Ok(Target { at, port })
    }

    fn id(&self) -> String {
        format!("{}/{}/{}:{}", self.at.namespace, self.at.kind, self.at.name, self.port)
    }

    /// kubectl's own forward, on a free port of this PC's loopback.
    fn args(&self, kubeconfig: &Path) -> Vec<String> {
        let kubeconfig = kubeconfig.to_string_lossy();
        ["--kubeconfig", &kubeconfig, "port-forward", "--address", "127.0.0.1", "-n", &self.at.namespace, &self.at.word(), &format!(":{}", self.port)].map(String::from).to_vec()
    }
}

/// The port in kubectl's `Forwarding from 127.0.0.1:52110 -> 8080`; any other address is none.
fn bound_port(line: &str) -> Option<u16> {
    line.trim().strip_prefix("Forwarding from 127.0.0.1:")?.split_whitespace().next()?.parse().ok()
}

/// One `kubectl port-forward`, started again when it ended (it does when its pod is replaced):
/// the relay in front of it keeps the PC's port the same.
struct Kubectl {
    exe: PathBuf,
    args: Vec<String>,
    live: tokio::sync::Mutex<Option<(tokio::process::Child, u16)>>,
}

impl Kubectl {
    async fn port(&self) -> Result<u16, String> {
        let mut live = self.live.lock().await;
        if let Some((child, port)) = live.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return Ok(*port);
            }
        }
        *live = None;
        let mut command = tokio::process::Command::new(&self.exe);
        command.args(&self.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|error| format!("kubectl did not start: {error}"))?;
        let (Some(out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err("kubectl has no output to read".into());
        };
        let mut lines = BufReader::new(out).lines();
        let first = tokio::time::timeout(FORWARD_START, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(port) = bound_port(&line) {
                    return Some(port);
                }
            }
            None
        })
        .await;
        let port = match first {
            Ok(Some(port)) => port,
            Ok(None) => {
                let mut said = String::new();
                let _ = tokio::time::timeout(Duration::from_secs(2), err.read_to_string(&mut said)).await;
                return Err(format!("The port could not be opened: {}", said.trim().chars().take(300).collect::<String>()));
            }
            Err(_) => return Err(format!("The cluster did not open the port within {} s.", FORWARD_START.as_secs())),
        };
        // kubectl writes a line per connection: unread, a full or closed pipe would end it.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        tokio::spawn(async move { tokio::io::copy(&mut err, &mut tokio::io::sink()).await });
        *live = Some((child, port));
        Ok(port)
    }
}

struct KubeSpawner(Arc<Kubectl>);

impl Spawner for KubeSpawner {
    fn open(&self, _port: u16) -> Opening {
        let kubectl = Arc::clone(&self.0);
        Box::pin(async move {
            let port = kubectl.port().await.map_err(std::io::Error::other)?;
            let (read, write) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?.into_split();
            Ok(Pipe { read: Box::new(read), write: Box::new(write), keep: None })
        })
    }
}

/// Every open forward, by (cluster, target).
struct Forwards {
    relays: Arc<Relays>,
    rows: Mutex<BTreeMap<(String, Target), (String, u16)>>,
}

static FORWARDS: LazyLock<Forwards> = LazyLock::new(Forwards::new);
static WATCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Forwards {
    fn new() -> Self {
        Forwards { relays: Relays::new(NEVER_IDLE), rows: Mutex::default() }
    }

    fn rows(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, Target), (String, u16)>> {
        self.rows.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// The relay keys by (name, port): the target is in the name, so two services on port 80
    /// get a forward each.
    fn relay_key(cluster: &str, target: &Target) -> String {
        format!("{cluster}/{}", target.id())
    }

    fn known(&self, cluster: &str, target: &Target) -> Option<u16> {
        self.rows().get(&(cluster.to_string(), target.clone())).map(|(_, local)| *local)
    }

    async fn open(&self, chat: &str, cluster: &str, target: &Target, spawner: Arc<dyn Spawner>) -> Result<u16, String> {
        if self.known(cluster, target).is_none() && self.rows().keys().filter(|(name, _)| name == cluster).count() >= MAX_FORWARDS {
            return Err(format!("This cluster already has {MAX_FORWARDS} ports open: close one first."));
        }
        let local = self.relays.open(&Self::relay_key(cluster, target), target.port, &[i64::from(target.port)], spawner).await?;
        self.rows().insert((cluster.to_string(), target.clone()), (chat.to_string(), local));
        Ok(local)
    }

    fn close(&self, cluster: &str, target: &Target) -> bool {
        self.relays.close(&Self::relay_key(cluster, target));
        self.rows().remove(&(cluster.to_string(), target.clone())).is_some()
    }

    /// Closes every forward whose cluster `runs` says is not running; how many it closed.
    fn sweep(&self, runs: impl Fn(&str) -> bool) -> usize {
        let ended: Vec<(String, Target)> = self.rows().keys().filter(|(cluster, _)| !runs(cluster)).cloned().collect();
        ended.iter().filter(|(cluster, target)| self.close(cluster, target)).count()
    }

    fn list(&self, chat: &str) -> Vec<Value> {
        self.rows()
            .iter()
            .filter(|(_, (owner, _))| owner == chat)
            .map(|((cluster, target), (_, local))| {
                json!({"cluster": cluster, "target": target.id(), "name": target.at.name, "port": target.port, "local": local, "url": format!("http://127.0.0.1:{local}")})
            })
            .collect()
    }
}

/// The open ports of `chat`'s cluster, for the lists that show a chat's other ports.
pub fn ports_of(chat: &str) -> Vec<Value> {
    FORWARDS.list(chat)
}

/// `cluster` was stopped or removed: its ports close now instead of at the next look.
pub fn cluster_ended(cluster: &str) -> usize {
    FORWARDS.sweep(|name| name != cluster)
}

/// `cluster` was deleted for good: its ports close and its context leaves the person's kubectl
/// settings. Reads and writes files: call it in spawn_blocking.
pub fn cluster_removed(cluster: &str) -> Result<(), String> {
    cluster_ended(cluster);
    let context = read_store(&store_file())["contexts"][cluster].as_str().map(String::from);
    match context {
        Some(context) => forget_context(cluster, &context),
        None => Ok(()),
    }
}

/// While forwards are open, look whether their clusters still run.
fn watch() {
    use std::sync::atomic::Ordering;
    if WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(LOOK).await;
            if let Ok(list) = tokio::task::spawn_blocking(cluster::list).await {
                FORWARDS.sweep(|name| list.iter().any(|(listed, _, up)| *up && listed == name));
            }
            let rows = FORWARDS.rows();
            if rows.is_empty() {
                // Under the rows' lock: an open that adds one after this starts a new watch.
                WATCHED.store(false, Ordering::SeqCst);
                return;
            }
        }
    });
}

async fn forward(chat: &str, action: &str, target: &str) -> Value {
    if action == "list" {
        return json!({"ok": true, "ports": ports_of(chat)});
    }
    let target = match Target::parse(target) {
        Ok(target) => target,
        Err(why) => return invalid(why),
    };
    let Some((name, _, running)) = own(chat).await else { return no_cluster() };
    match action {
        "close" => {
            FORWARDS.close(&name, &target);
            json!({"ok": true, "ports": ports_of(chat)})
        }
        "open" if !running => no_cluster(),
        "open" => {
            if FORWARDS.known(&name, &target).is_none() {
                let kubectl = match kind::ensure_tools().await {
                    Ok(tools) => tools.kubectl,
                    Err(why) => return refusal("failed", why, None),
                };
                let args = target.args(&cluster::MACHINE.kubeconfig(&name));
                let kubectl = Arc::new(Kubectl { exe: kubectl, args, live: tokio::sync::Mutex::new(None) });
                // Started before the port is handed out: a service that isn't there says so now.
                if let Err(why) = kubectl.port().await {
                    return refusal("failed", why, None);
                }
                if let Err(why) = FORWARDS.open(chat, &name, &target, Arc::new(KubeSpawner(kubectl))).await {
                    return refusal("failed", why, None);
                }
                watch();
            }
            let local = FORWARDS.known(&name, &target).unwrap_or_default();
            // `pc_port`: the same word `sandbox_publish` has for it.
            json!({"ok": true, "target": target.id(), "local": local, "pc_port": local, "url": format!("http://127.0.0.1:{local}"), "ports": ports_of(chat)})
        }
        other => invalid(format!("'{other}' is not open, close or list.")),
    }
}

// ── the person's own kubectl ────────────────────────────────────────────────

const SECTIONS: [&str; 3] = ["clusters", "contexts", "users"];
const ANY_PROGRAM: &str = "Any program of yours can now use this cluster.";

/// The person's kubectl settings: the first file of KUBECONFIG, else `~/.kube/config`.
fn person_file() -> Option<PathBuf> {
    if let Some(first) = std::env::var_os("KUBECONFIG").and_then(|list| std::env::split_paths(&list).find(|path| !path.as_os_str().is_empty())) {
        return Some(first);
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".kube").join("config"))
}

async fn kubeconfig(chat: &str, action: &str) -> Value {
    let Some((name, owner, _)) = own(chat).await else { return no_cluster() };
    let ours = cluster::MACHINE.kubeconfig(&name);
    let action = action.to_string();
    let done = tokio::task::spawn_blocking(move || {
        let context = read_store(&store_file())["contexts"][name.as_str()].as_str().map(String::from);
        match action.as_str() {
            "status" => Ok(json!({"ok": true, "context": context})),
            "copy" => read_text(&ours).map(|text| json!({"ok": true, "kubeconfig": text, "note": "Whoever has this text can use the cluster."})),
            "add" => {
                let file = person_file().ok_or("Your home folder is not known here.")?;
                let context = add_context(&file, &read_text(&ours)?, &name, &owner.sandbox, context.as_deref())?;
                change_store(&store_file(), |all| all["contexts"][name.as_str()] = json!(context))?;
                Ok(json!({"ok": true, "context": context, "file": file.to_string_lossy(), "note": ANY_PROGRAM}))
            }
            "remove" => {
                if let Some(context) = context {
                    forget_context(&name, &context)?;
                }
                Ok(json!({"ok": true, "context": null}))
            }
            other => Err(format!("'{other}' is not status, copy, add or remove.")),
        }
    })
    .await;
    match done {
        Ok(Ok(out)) => out,
        Ok(Err(why)) => refusal("failed", why, None),
        Err(error) => refusal("failed", error.to_string(), None),
    }
}

/// `cluster`'s `context` out of the person's file, then out of Ducky's notes.
fn forget_context(cluster: &str, context: &str) -> Result<(), String> {
    if let Some(file) = person_file() {
        remove_context(&file, context)?;
    }
    change_store(&store_file(), |all| {
        if let Some(all) = all["contexts"].as_object_mut() {
            all.remove(cluster);
        }
    })
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn read_text(file: &Path) -> Result<String, String> {
    std::fs::read_to_string(file).map_err(|error| format!("{} could not be read: {error}", file.display()))
}

/// Saves `text` as the person's settings; the file as it was goes to `<name>.ducky-backup`
/// first. Written in place: the file may be a link, and it keeps its rights.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn replace_settings(file: &Path, text: &str) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("{} could not be changed: {error}", file.display());
    if file.exists() {
        let mut copy = file.file_name().unwrap_or_default().to_os_string();
        copy.push(".ducky-backup");
        std::fs::copy(file, file.with_file_name(copy)).map_err(failed)?;
        return std::fs::write(file, text).map_err(failed);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    std::io::Write::write_all(&mut open.open(file).map_err(failed)?, text.as_bytes()).map_err(failed)
}

/// Puts Ducky's `kubeconfig` into the person's `file` as one named context and answers its
/// name. `had` is the name this cluster got before; the current context stays.
fn add_context(file: &Path, kubeconfig: &str, cluster: &str, project: &str, had: Option<&str>) -> Result<String, String> {
    let before = if file.exists() { read_text(file)? } else { "apiVersion: v1\nkind: Config\nclusters: []\ncontexts: []\nusers: []\n".into() };
    let bare = match had {
        Some(name) => without(&before, name)?,
        None => before,
    };
    let name = had.map(String::from).unwrap_or_else(|| free_name(&bare, cluster, project));
    let after = with(&bare, kubeconfig, &name)?;
    replace_settings(file, &after)?;
    Ok(name)
}

fn remove_context(file: &Path, name: &str) -> Result<(), String> {
    if !file.exists() {
        return Ok(());
    }
    let before = read_text(file)?;
    let after = without(&before, name)?;
    if after == before {
        return Ok(());
    }
    replace_settings(file, &after)
}

/// `ducky-<project folder>`; with the cluster's own hash when the person has that name already.
fn free_name(text: &str, cluster: &str, project: &str) -> String {
    let folder = project.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or("cluster");
    let slug: String = folder.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(40).collect();
    let slug = slug.trim_matches('-');
    let name = format!("ducky-{}", if slug.is_empty() { "cluster" } else { slug });
    let all = parsed(text).unwrap_or(Value::Null);
    let taken = SECTIONS.iter().any(|key| all[*key].as_array().into_iter().flatten().any(|entry| entry["name"] == name.as_str()));
    if taken {
        format!("{name}-{}", cluster.rsplit('-').next().unwrap_or("2"))
    } else {
        name
    }
}

fn parsed(text: &str) -> Result<Value, String> {
    serde_norway::from_str(text).map_err(|error| format!("Your kubectl settings can't be read, so Ducky left them alone: {error}"))
}

/// The lines `[key line, end)` of a top-level list, lines keeping their endings.
fn section(lines: &[&str], key: &str) -> Option<(usize, usize)> {
    let top = |line: &str| line.starts_with(|c: char| !c.is_whitespace() && c != '-' && c != '#');
    let start = lines.iter().position(|line| line.strip_prefix(key).is_some_and(|rest| rest.starts_with(':')))?;
    let end = lines[start + 1..].iter().position(|line| top(line) || line.trim_end() == "---").map_or(lines.len(), |n| start + 1 + n);
    Some((start, end))
}

const FLOW_STYLE: &str = "Your kubectl settings are written in a way Ducky can't add to without rewriting them, so it left them alone. Use Copy kubeconfig instead.";

/// What follows `key:` on its own line: Ok(true) for an empty list written there.
fn empty_list(line: &str, key: &str) -> Result<bool, String> {
    match line[key.len() + 1..].split('#').next().unwrap_or_default().trim() {
        "" => Ok(false),
        "[]" | "null" | "~" => Ok(true),
        _ => Err(FLOW_STYLE.into()),
    }
}

/// The list's items as line ranges, and their indent; comments after an item aren't its own.
fn items(lines: &[&str], start: usize, end: usize) -> (Vec<(usize, usize)>, usize) {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let dash = |line: &str| line.trim_start().starts_with("- ") || line.trim() == "-";
    let Some(first) = (start + 1..end).find(|&i| dash(lines[i])) else { return (Vec::new(), 0) };
    let depth = indent(lines[first]);
    let starts: Vec<usize> = (first..end).filter(|&i| dash(lines[i]) && indent(lines[i]) == depth).collect();
    let ranges = starts.iter().enumerate().map(|(n, &from)| {
        let mut to = starts.get(n + 1).copied().unwrap_or(end);
        while to > from + 1 && (lines[to - 1].trim().is_empty() || lines[to - 1].trim_start().starts_with('#')) {
            to -= 1;
        }
        (from, to)
    });
    (ranges.collect(), depth)
}

/// `text` with the three entries of `kubeconfig` added as `name`, nothing else changed.
fn with(text: &str, kubeconfig: &str, name: &str) -> Result<String, String> {
    let before = parsed(text)?;
    let ours: Value = serde_norway::from_str(kubeconfig).map_err(|error| format!("The cluster's own settings can't be read: {error}"))?;
    let (cluster, user) = (&ours["clusters"][0]["cluster"], &ours["users"][0]["user"]);
    if !cluster.is_object() || !user.is_object() {
        return Err("The cluster's own settings have no cluster and user in them.".into());
    }
    let entries = [
        ("clusters", json!([{"name": name, "cluster": cluster}])),
        ("contexts", json!([{"name": name, "context": {"cluster": name, "user": name}}])),
        ("users", json!([{"name": name, "user": user}])),
    ];
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = text.to_string();
    for (key, entry) in entries {
        let entry = serde_norway::to_string(&entry).map_err(|error| error.to_string())?;
        let lines: Vec<&str> = out.split_inclusive('\n').collect();
        let (head, depth, tail) = match section(&lines, key) {
            Some((start, end)) => {
                let empty = empty_list(lines[start], key)?;
                let (found, depth) = items(&lines, start, end);
                let at = found.last().map_or(start + 1, |(_, to)| *to);
                let head = if empty { format!("{}{key}:{eol}", lines[..start].concat()) } else { lines[..at].concat() };
                (head, depth, lines[at..].concat())
            }
            None => (format!("{out}{}{key}:{eol}", if out.is_empty() || out.ends_with('\n') { "" } else { eol }), 0, String::new()),
        };
        let gap = if head.ends_with('\n') { "" } else { eol };
        let entry: String = entry.lines().map(|line| format!("{}{line}{eol}", " ".repeat(depth))).collect();
        out = format!("{head}{gap}{entry}{tail}");
    }
    same_but(&before, &parsed(&out)?, name, true)?;
    Ok(out)
}

/// `text` without the entries called `name`, nothing else changed. A current context that was
/// ours is emptied: it would name nothing.
fn without(text: &str, name: &str) -> Result<String, String> {
    let before = parsed(text)?;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = text.to_string();
    for key in SECTIONS {
        let lines: Vec<&str> = out.split_inclusive('\n').collect();
        let Some((start, end)) = section(&lines, key) else { continue };
        let entries = || before[key].as_array().into_iter().flatten();
        if !entries().any(|entry| entry["name"] == name) {
            continue;
        }
        empty_list(lines[start], key)?;
        let (found, _) = items(&lines, start, end);
        if found.len() != entries().count() {
            return Err(FLOW_STYLE.into());
        }
        let gone: Vec<(usize, usize)> = found.iter().zip(entries()).filter(|(_, entry)| entry["name"] == name).map(|(range, _)| *range).collect();
        let mut kept: Vec<String> = lines.iter().enumerate().filter(|(i, _)| !gone.iter().any(|(from, to)| (*from..*to).contains(i))).map(|(_, line)| line.to_string()).collect();
        if gone.len() == found.len() {
            kept[start] = format!("{key}: []{eol}");
        }
        out = kept.concat();
    }
    if before["current-context"] == name {
        out = out.split_inclusive('\n').map(|line| if line.starts_with("current-context:") { format!("current-context: \"\"{eol}") } else { line.to_string() }).collect();
    }
    same_but(&before, &parsed(&out)?, name, false)?;
    Ok(out)
}

/// The last look before the person's file is written: read as data, only `name` may differ.
fn same_but(before: &Value, after: &Value, name: &str, there: bool) -> Result<(), String> {
    let others = |all: &Value, key: &str| -> Vec<Value> { all[key].as_array().into_iter().flatten().filter(|entry| entry["name"] != name).cloned().collect() };
    let rest = |all: &Value| -> Map<String, Value> {
        let mut map = all.as_object().cloned().unwrap_or_default();
        map.retain(|key, value| !SECTIONS.contains(&key.as_str()) && !(key == "current-context" && (value == name || value == "")));
        map
    };
    let ours = |key: &str| after[key].as_array().into_iter().flatten().filter(|entry| entry["name"] == name).count();
    let right = SECTIONS.iter().all(|key| others(before, key) == others(after, key) && ours(key) == usize::from(there));
    if right && rest(before) == rest(after) {
        Ok(())
    } else {
        Err(FLOW_STYLE.into())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::sandbox::relay::tests::straight;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-cluster-options-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ── version and nodes ──

    #[test]
    fn each_version_has_a_digest() {
        for (version, digest) in VERSIONS {
            assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{version}");
            assert_eq!(Choice { version, nodes: 1 }.config().image, format!("kindest/node:v{version}@sha256:{digest}"));
        }
        let digests: std::collections::HashSet<_> = VERSIONS.iter().map(|(_, digest)| digest).collect();
        assert_eq!(digests.len(), VERSIONS.len());
        assert!(Choice::default().config().image.starts_with(kind::NODE_IMAGE), "the default is still kind's own");
        assert_eq!(kind::KIND_VERSION, "0.33.0", "a new kind brings new node images: take VERSIONS from its release notes");
    }

    #[test]
    fn an_unknown_version_is_refused_with_the_list() {
        for good in ["1.36", "1.36.4", "v1.36.4"] {
            assert_eq!(version_of(good).unwrap(), "1.36.4");
        }
        for bad in ["1.20", "1.36.9", "latest", "1", ""] {
            let why = version_of(bad).unwrap_err();
            assert!(VERSIONS.iter().all(|(version, _)| why.contains(version)), "{why}");
        }
        for nodes in [json!(0), json!(5), json!("2"), json!(-1)] {
            assert!(chosen(&json!({"nodes": nodes}), Choice::default()).is_err(), "{nodes}");
        }
    }

    #[test]
    fn four_nodes_are_refused_with_the_limit() {
        assert_eq!(chosen(&json!({"nodes": 3}), Choice::default()).unwrap().nodes, 3);
        assert_eq!(chosen(&json!({"nodes": 4}), Choice::default()).unwrap_err(), "A cluster has 1 to 3 nodes, not 4.");
        // Saved by an earlier build that allowed it: the most there are, its version kept.
        let all = json!({"choices": {"C:/shop": {"version": "1.36.4", "nodes": 4}}});
        assert_eq!(saved(&all, "C:/shop"), Some(Choice { version: "1.36.4", nodes: 3 }));
    }

    #[test]
    fn a_choice_is_kept_per_project_and_the_chats_own_wins() {
        let file = scratch().join("options.json");
        let (a, b) = (OwnerKey::new("chat-a", "C:/shop"), OwnerKey::new("chat-b", "C:/shop"));
        assert_eq!(choice_in(&file, &a), Choice::default());
        let two = Choice { version: "1.36.4", nodes: 2 };
        save_choice(&file, &a, two).unwrap();
        assert_eq!(choice_in(&file, &b), two, "the same project");
        assert_eq!(choice_in(&file, &OwnerKey::new("chat-a", "")), two, "the tab knows only the chat");
        assert_eq!(choice_in(&file, &OwnerKey::new("chat-c", "")), Choice::default(), "no project is not a shared one");
        let one = Choice { version: "1.35.8", nodes: 1 };
        save_choice(&file, &OwnerKey::new("chat-b", ""), one).unwrap();
        assert_eq!((choice_in(&file, &b), choice_in(&file, &a)), (one, two));
        std::fs::write(&file, r#"{"choices":{"C:/shop":{"version":"1.12.0","nodes":2}}}"#).unwrap();
        assert_eq!(choice_in(&file, &a), Choice::default(), "a dropped version reads as the default");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn more_nodes_than_the_budget_are_refused() {
        assert_eq!((need_mb(1), need_mb(3)), (2048, 4096));
        assert_eq!([1024, 2048, 4000, 4096, 64 * 1024].map(nodes_that_fit), [0, 1, 2, 3, 3]);
        assert!(too_big(3, budget_mb(0.0)).is_none());
        let error = too_big(3, budget_mb(2.0)).unwrap()["error"].as_str().unwrap().to_string();
        assert!(error.contains("4096 MB") && error.contains("enough for 1"), "{error}");
        assert!(too_big(4, budget_mb(64.0)).is_some(), "a budget past the machine's memory adds none");
    }

    // ── the cluster's things ──

    #[test]
    fn a_remake_names_what_is_lost() {
        let list = json!({"items": [
            {"kind": "Deployment", "metadata": {"name": "web", "namespace": "default"}, "spec": {"replicas": 2, "template": {"spec": {"containers": [{"ports": [{"containerPort": 8080}]}]}}}, "status": {"readyReplicas": 1}},
            {"kind": "Service", "metadata": {"name": "web", "namespace": "default"}, "spec": {"ports": [{"port": 80, "protocol": "TCP"}, {"port": 53, "protocol": "UDP"}]}},
            {"kind": "Service", "metadata": {"name": "kubernetes", "namespace": "default"}, "spec": {"ports": [{"port": 443}]}},
            {"kind": "Deployment", "metadata": {"name": "coredns", "namespace": "kube-system"}},
            {"kind": "PersistentVolumeClaim", "metadata": {"name": "db", "namespace": "shop"}},
        ]});
        let rows = rows_from(&list.to_string()).unwrap();
        assert_eq!(rows.iter().map(|row| row["id"].as_str().unwrap()).collect::<Vec<_>>(), ["default/Deployment/web", "default/Service/web", "shop/PersistentVolumeClaim/db"]);
        assert_eq!((&rows[0]["copies"], &rows[0]["ready"], &rows[0]["ports"], &rows[1]["ports"]), (&json!(2), &json!(1), &json!([8080]), &json!([80])));
        let said = loses(&rows).join("\n");
        assert!(said.contains("Workloads: default/web") && said.contains("delete yourself first: shop/db") && said.contains("loaded images"), "{said}");
        assert_eq!(loses(&[]).len(), 1, "an unread cluster still says that all of it goes");
        assert!(rows_from("no json").is_err());
    }

    #[test]
    fn scale_and_restart_take_checked_names_only() {
        let web = resource("default/Deployment/web").unwrap();
        assert_eq!(scale_argv(&web, Some(3)).unwrap(), ["kubectl", "scale", "deployment/web", "-n", "default", "--replicas=3"]);
        assert_eq!(restart_argv(&web).unwrap(), ["kubectl", "rollout", "restart", "deployment/web", "-n", "default"]);
        assert_eq!(logs_argv(&web).unwrap(), ["kubectl", "logs", "deployment/web", "-n", "default", "--all-containers", "--tail=500"]);
        assert!(scale_argv(&web, Some(51)).is_err() && scale_argv(&web, None).is_err());
        assert!(scale_argv(&resource("default/Service/web").unwrap(), Some(1)).is_err());
        for bad in ["", "web", "default/web", "default/Deployment/--all", "default/Deployment/web x", "-n/Deployment/web", "a/b/c/d", "default/deploy ment/web"] {
            assert!(resource(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_refused_yaml_names_its_line() {
        let yaml = "apiVersion: v1\nkind: Service\nmetadata:\n  name: web\n---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  template:\n    spec:\n      hostNetwork: true\n      containers: []\n";
        assert_eq!(line_of(yaml, "hostNetwork is not allowed: Deployment#1.spec.template.spec.hostNetwork"), Some(13));
        assert_eq!(line_of(yaml, "not a Kubernetes file: mapping values are not allowed at line 4 column 3"), Some(4));
        assert_eq!(line_of(yaml, "the file has no Kubernetes documents"), None);
        assert_eq!(yaml_refused("no".into(), Some(3))["line"], 3);
    }

    #[test]
    fn a_live_object_is_checked_without_what_the_cluster_added() {
        let mut pod = json!({"kind": "Pod", "metadata": {"name": "a.long.name"}, "status": {"hostIP": "10.0.0.1"}, "spec": {
            "volumes": [{"name": "kube-api-access-x1", "projected": {}}, {"name": "c", "configMap": {"name": "kube-root-ca.crt"}}],
            "hostNetwork": true}});
        as_checkable(&mut pod);
        assert_eq!(pod, json!({"kind": "Pod", "metadata": {"name": "x"}, "spec": {"volumes": [{"name": "c", "configMap": {"name": "x"}}], "hostNetwork": true}}));
        let mut cron = json!({"kind": "CronJob", "spec": {"jobTemplate": {"spec": {"template": {"spec": {"hostPID": true}}}}}});
        as_checkable(&mut cron);
        assert_eq!((&cron["kind"], &cron["spec"]["template"]["spec"]["hostPID"]), (&json!("Deployment"), &json!(true)));
        let mut role = json!({"kind": "ClusterRole", "metadata": {"name": "r"}});
        as_checkable(&mut role);
        assert_eq!(role["kind"], "ClusterRole", "a kind nobody checked stays for kube_check to refuse");
    }

    // ── ports ──

    #[tokio::test]
    async fn the_forward_ends_with_the_cluster() {
        let forwards = Forwards::new();
        let (web, api) = (Target::parse("default/Service/web:80").unwrap(), Target::parse("default/Service/api:80").unwrap());
        let first = forwards.open("chat", "ducky-a", &web, straight()).await.unwrap();
        let second = forwards.open("chat", "ducky-a", &api, straight()).await.unwrap();
        let other = forwards.open("other", "ducky-b", &web, straight()).await.unwrap();
        assert!(first != second && second != other, "two services on port 80 get a port each");
        assert_eq!(forwards.open("chat", "ducky-a", &web, straight()).await.unwrap(), first, "asking again answers the same port");
        assert_eq!((forwards.list("chat").len(), forwards.list("other").len(), forwards.list("stranger").len()), (2, 1, 0));
        assert_eq!(forwards.sweep(|cluster| cluster == "ducky-b"), 2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", first)).await.is_err());
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", other)).await.is_ok(), "another cluster's port stays");
        assert!(forwards.list("chat").is_empty());
    }

    #[test]
    fn only_loopback_is_used() {
        let target = Target::parse("shop/Service/web:80").unwrap();
        let args = target.args(Path::new("K"));
        assert_eq!(args, ["--kubeconfig", "K", "port-forward", "--address", "127.0.0.1", "-n", "shop", "service/web", ":80"]);
        assert_eq!(bound_port("Forwarding from 127.0.0.1:52110 -> 8080"), Some(52110));
        for not_ours in ["Forwarding from 0.0.0.0:52110 -> 8080", "Forwarding from [::1]:52110 -> 8080", "Handling connection for 52110"] {
            assert_eq!(bound_port(not_ours), None, "{not_ours}");
        }
        for bad in ["web", "shop/Service/web", "shop/Service/web:0", "shop/Service/web:99999", "shop/Secret/web:80", "shop/Service/--address:80"] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
    }

    // ── the person's kubectl ──

    const OURS: &str = "apiVersion: v1\nkind: Config\nclusters:\n- cluster:\n    certificate-authority-data: QUJD\n    server: https://127.0.0.1:41234\n  name: kind-ducky-a-1a2b3c4d\ncontexts:\n- context:\n    cluster: kind-ducky-a-1a2b3c4d\n    user: kind-ducky-a-1a2b3c4d\n  name: kind-ducky-a-1a2b3c4d\ncurrent-context: kind-ducky-a-1a2b3c4d\nusers:\n- name: kind-ducky-a-1a2b3c4d\n  user:\n    client-certificate-data: REVG\n    client-key-data: R0hJ\n";
    const THEIRS: &str = "# my clusters\napiVersion: v1\nclusters:\n  - name: \"work\"   # the big one\n    cluster: {server: 'https://10.1.2.3:6443'}\n  - cluster:\n      server: https://127.0.0.1:6443\n    name: docker-desktop\n\n# contexts below\ncontexts:\n- context:\n    cluster: work\n    user: me\n  name: work\ncurrent-context: work\nkind: Config\npreferences: {}\nusers:\n- name: me\n  user:\n    token: abc\n";

    #[test]
    fn foreign_contexts_are_untouched() {
        for theirs in [THEIRS.to_string(), THEIRS.replace('\n', "\r\n")] {
            let dir = scratch();
            let file = dir.join("config");
            std::fs::write(&file, &theirs).unwrap();
            let name = add_context(&file, OURS, "ducky-a-1a2b3c4d", r"C:\work\Shop", None).unwrap();
            assert_eq!(name, "ducky-shop");
            let after = std::fs::read_to_string(&file).unwrap();
            let mut left = after.lines();
            assert!(theirs.lines().all(|line| left.any(|kept| kept == line)), "every line of theirs, in order:\n{after}");
            let all = parsed(&after).unwrap();
            assert_eq!(all["current-context"], "work");
            assert_eq!(all["clusters"][2], json!({"name": "ducky-shop", "cluster": {"certificate-authority-data": "QUJD", "server": "https://127.0.0.1:41234"}}));
            assert_eq!(all["contexts"][1], json!({"name": "ducky-shop", "context": {"cluster": "ducky-shop", "user": "ducky-shop"}}));
            assert_eq!(all["users"][1]["user"]["client-key-data"], "R0hJ");
            assert_eq!(std::fs::read_to_string(dir.join("config.ducky-backup")).unwrap(), theirs, "a copy was saved first");
            let _ = std::fs::remove_dir_all(dir);
        }
        let flow = "{\"apiVersion\": \"v1\", \"clusters\": [{\"name\": \"a\", \"cluster\": {}}], \"contexts\": [], \"users\": []}";
        assert!(with(flow, OURS, "ducky-shop").is_err(), "a file Ducky would have to rewrite is left alone");
    }

    #[test]
    fn remove_takes_the_context_out() {
        let dir = scratch();
        let file = dir.join("config");
        std::fs::write(&file, THEIRS).unwrap();
        let name = add_context(&file, OURS, "ducky-a-1a2b3c4d", "/home/me/shop", None).unwrap();
        // Added again after its port changed: one entry, the new address.
        add_context(&file, &OURS.replace("41234", "45678"), "ducky-a-1a2b3c4d", "/home/me/shop", Some(&name)).unwrap();
        let twice = std::fs::read_to_string(&file).unwrap();
        assert!(twice.contains("45678") && !twice.contains("41234"));
        remove_context(&file, &name).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), THEIRS, "back to the last byte");
        // A name of the person's own is never taken over.
        assert_eq!(free_name(&THEIRS.replace("docker-desktop", "ducky-shop"), "ducky-a-1a2b3c4d", "/home/me/shop"), "ducky-shop-1a2b3c4d");
        // No file yet: made, then left without our entries; a current context of ours is emptied.
        let fresh = dir.join("new").join("config");
        let name = add_context(&fresh, OURS, "ducky-a-1a2b3c4d", "", None).unwrap();
        let used = format!("{}current-context: {name}\n", std::fs::read_to_string(&fresh).unwrap());
        std::fs::write(&fresh, used).unwrap();
        remove_context(&fresh, &name).unwrap();
        let left = parsed(&std::fs::read_to_string(&fresh).unwrap()).unwrap();
        assert_eq!((&left["clusters"], &left["users"], &left["current-context"]), (&json!([]), &json!([]), &json!("")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_agent_can_not_ask() {
        for action in ["copy", "add", "remove", "status", "reset", "yaml_apply", ""] {
            let out = agent(json!({"action": action, "chat_id": "another"}), json!({"conv_id": "chat-without-a-cluster"})).await;
            if platform_notice::on_this_pc::refused("cluster_options", &out) {
                return;
            }
            assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("forbidden")), "{action}: {out}");
        }
        let other = agent(json!({"action": "open", "target": "default/Service/web:80", "chat_id": "another"}), json!({"conv_id": "chat-without-a-cluster"})).await;
        assert_eq!(other["code"], "not_found", "an agent reaches its own cluster only: {other}");
        assert_eq!(agent(json!({"action": "list"}), json!({})).await["code"], "invalid");
    }
}
