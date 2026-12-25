//! Turns a stack into Kubernetes files, from its checked copy (never the file again).
//!
//! `app.yaml` holds the claims, config, secrets and deployments, and passes
//! `kube_check::check_kube` before anything is written; `services.yaml` holds the services,
//! a kind that check doesn't know. Both go to a new folder in the chat's sandbox.
//!
//! A secret's value is never written: [`PLACEHOLDER`] stands in its place and the answer names
//! each one. What Compose does and these files can't is named in `left_out`, never dropped
//! in silence.

#![allow(clippy::disallowed_methods)] // sync code only: `tab` and `agent` wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::kube_check::{check_kube, MAX_DOCUMENTS};
use super::panel::refusal;
use super::vm::{paths as vm_paths, stacks, OwnerKey};
use super::walls::environment::secret_name;
use super::{paths, platform_notice, services};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Stands where a secret's value belongs.
pub const PLACEHOLDER: &str = "REPLACE_ME";
/// A claim has to ask for a size; Compose volumes have none.
const CLAIM_SIZE: &str = "1Gi";
/// Kubernetes holds at most 1 MiB in one ConfigMap.
const MAX_CONFIG: u64 = 900 * 1024;
/// With a suffix and the chat's prefix a name still fits Kubernetes' 63 characters.
const NAME_CHARS: usize = 36;

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    run(text("chat_id"), text("project")).await
}

/// An agent's call; `who` says which chat asks.
pub async fn agent(args: Value, who: Value) -> Value {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_string();
    run(text(&who["conv_id"]), text(&args["project"])).await
}

async fn run(chat: String, project: String) -> Value {
    if let Some(later) = platform_notice::later_here("compose_kube") {
        return later;
    }
    tokio::task::spawn_blocking(move || {
        let sandbox = match paths::sandbox_dir(&chat, false) {
            Ok(dir) => dir,
            Err(error) => return refusal("invalid", error, None),
        };
        let (name, model) = match checked_model(&chat, &project) {
            Ok(found) => found,
            Err(refused) => return refused,
        };
        write_files(&model, &name, &sandbox, &OwnerKey::new(chat, name.clone()))
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The chat's stack `asked` (its name or its Compose project): the copy that is up, else the
/// one last previewed.
fn checked_model(chat: &str, asked: &str) -> Result<(String, Value), Value> {
    let failed = |error: String| refusal("unavailable", error, None);
    let up = stacks::production().map_err(failed)?;
    let mine = up.mine(chat);
    if let Some(stack) = mine.iter().find(|s| s.name == asked || s.project == asked) {
        let model = up.read_checked(&stack.digest).and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string())).map_err(failed)?;
        return Ok((stack.name.clone(), model));
    }
    // Where the Compose page keeps its previews (`panel::compose_dir`).
    if let Some(preview) = services::list(&stacks::default_root().join("previews"), chat, asked).pop() {
        return Ok((preview.project, preview.checked));
    }
    let names: Vec<&str> = mine.iter().map(|s| s.name.as_str()).collect();
    let fix = if names.is_empty() { "Start or preview a stack first.".to_string() } else { format!("This chat's stacks: {}.", names.join(", ")) };
    Err(refusal("not_found", format!("This chat has no stack '{asked}'; nothing was written."), Some(&fix)))
}

// ---------------------------------------------------------------- the files

/// Converts, checks, then writes: a refusal leaves nothing behind.
fn write_files(model: &Value, stack: &str, sandbox: &Path, owner: &OwnerKey) -> Value {
    let made = convert(model, stack, &|file| config_text(file, sandbox));
    if made.docs.is_empty() {
        return refusal("invalid", format!("The stack {stack} has no services; nothing was written."), None);
    }
    let mut files: Vec<(String, String)> = Vec::new();
    for (n, docs) in made.docs.chunks(MAX_DOCUMENTS).enumerate() {
        let name = if n == 0 { "app.yaml".to_string() } else { format!("app-{}.yaml", n + 1) };
        let text = documents_text(docs);
        if let Err(why) = check_kube(&text, sandbox, owner) {
            return refusal("not_allowed", format!("The Kubernetes files of {stack} don't pass Ducky's own check: {why}. Nothing was written."), None);
        }
        files.push((name, text));
    }
    if !made.services.is_empty() {
        files.push(("services.yaml".into(), documents_text(&made.services)));
    }
    let mut head = format!("# Kubernetes files of the stack {}, made by Ducky.\n", one_line(stack));
    if !made.placeholders.is_empty() {
        head += &format!("# Put your own value where {PLACEHOLDER} stands.\n");
    }
    for line in &made.left_out {
        head += &format!("# Left out: {}\n", one_line(line));
    }
    files[0].1.insert_str(0, &head);

    let folder = match new_folder(sandbox, &clean(stack)) {
        Ok(folder) => folder,
        Err(error) => return refusal("unknown", format!("The folder for the files could not be made: {error}"), None),
    };
    for (name, text) in &files {
        let made = std::fs::OpenOptions::new().write(true).create_new(true).open(sandbox.join("work").join(&folder).join(name));
        if let Err(error) = made.and_then(|mut out| out.write_all(text.as_bytes())) {
            return refusal("unknown", format!("{name} could not be written in work/{folder}: {error}"), None);
        }
    }
    let count = |kind: &str| made.docs.iter().chain(&made.services).filter(|d| d["kind"] == kind).count();
    json!({
        "ok": true,
        "stack": stack,
        "folder": format!("work/{folder}"),
        "files": files.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "counts": {
            "deployments": count("Deployment"), "pods": count("Pod"), "services": count("Service"),
            "claims": count("PersistentVolumeClaim"), "config": count("ConfigMap"), "secrets": count("Secret"),
        },
        "placeholders": made.placeholders,
        "left_out": made.left_out,
    })
}

/// A new `work/kubernetes-<stack>` (with a number when that is there); its name.
fn new_folder(sandbox: &Path, stack: &str) -> Result<String, String> {
    let work = sandbox.join("work");
    // The sandbox's own code can put a link where `work` was.
    if !paths::is_inside(&work, sandbox) {
        return Err("work leads out of the sandbox".into());
    }
    for n in 1..100 {
        let name = if n == 1 { format!("kubernetes-{stack}") } else { format!("kubernetes-{stack}-{n}") };
        match std::fs::create_dir(work.join(&name)) {
            Ok(()) => return Ok(name),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Err(format!("work/kubernetes-{stack} is there 99 times already"))
}

/// The text of a config file the checked copy names the way the Linux machine sees it.
fn config_text(file: &str, sandbox: &Path) -> Option<String> {
    let path = match file.strip_prefix(vm_paths::MACHINE_ROOT) {
        Some(rest) if cfg!(windows) => paths::root().join(rest.trim_start_matches('/')),
        _ => file.into(),
    };
    let meta = path.metadata().ok()?;
    if !paths::is_inside(&path, sandbox) || !meta.is_file() || meta.len() > MAX_CONFIG {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn one_line(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn documents_text(docs: &[Value]) -> String {
    docs.iter().map(|doc| format!("---\n{}", yaml(doc, 0))).collect()
}

/// A non-empty map or list as block YAML. Every string that YAML could read as something else
/// (`on`, `8080`, `a: b`) is quoted: kubectl reads YAML 1.1.
fn yaml(value: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let nested = |v: &Value| v.as_object().is_some_and(|m| !m.is_empty()) || v.as_array().is_some_and(|l| !l.is_empty());
    let mut out = String::new();
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if nested(child) {
                    out += &format!("{pad}{}:\n{}", scalar(key), yaml(child, indent + 2));
                } else {
                    out += &format!("{pad}{}: {}\n", scalar(key), leaf(child));
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if nested(item) {
                    // The item's first line takes the dash in place of its indent.
                    out += &format!("{pad}- {}", &yaml(item, indent + 2)[indent + 2..]);
                } else {
                    out += &format!("{pad}- {}\n", leaf(item));
                }
            }
        }
        other => out += &format!("{pad}{}\n", leaf(other)),
    }
    out
}

fn leaf(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), scalar)
}

fn scalar(text: &str) -> String {
    const WORDS: &[&str] = &["y", "n", "yes", "no", "on", "off", "true", "false", "null"];
    let plain = text.starts_with(|c: char| c.is_ascii_alphabetic())
        && !text.ends_with(':')
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:-".contains(&b))
        && !WORDS.contains(&text.to_ascii_lowercase().as_str());
    // A JSON string is a double-quoted YAML string.
    if plain { text.to_string() } else { Value::from(text).to_string() }
}

// ---------------------------------------------------------------- reading the model

/// `$$` is how a resolved Compose file writes one `$`.
fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.replace("$$", "$"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(l) => l.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::String(_) => vec![value.clone()],
        _ => Vec::new(),
    }
}

/// A command as its words; a plain string is a shell line.
fn words(value: &Value) -> Vec<String> {
    match value {
        Value::String(line) if !line.is_empty() => vec!["/bin/sh".into(), "-c".into(), text(value)],
        Value::Array(items) => items.iter().map(text).collect(),
        _ => Vec::new(),
    }
}

/// (name, value) of `environment`, either form; None = named without a value.
fn environment(service: &Value) -> Vec<(String, Option<String>)> {
    match &service["environment"] {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), (!v.is_null()).then(|| text(v)))).collect(),
        Value::Array(items) => items
            .iter()
            .map(|item| match text(item).split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                None => (text(item), None),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Bytes of `512m`, `1.5g`, `536870912`.
fn bytes(value: &Value) -> Option<u64> {
    let raw = text(value).trim().to_ascii_lowercase();
    let split = raw.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(raw.len());
    let number: f64 = raw[..split].parse().ok()?;
    let unit = match raw[split..].trim().trim_end_matches("ib").trim_end_matches('b') {
        "" => 1u64,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    Some((number * unit as f64) as u64).filter(|n| *n > 0)
}

/// Compose's `m` is a mebibyte; Kubernetes' `m` is a thousandth.
fn memory(value: &Value) -> Option<String> {
    let bytes = bytes(value)?;
    Some(if bytes % (1 << 20) == 0 { format!("{}Mi", bytes >> 20) } else { bytes.to_string() })
}

fn cpu(value: &Value) -> Option<String> {
    let cores: f64 = text(value).trim().parse().ok()?;
    let milli = (cores * 1000.0).round();
    (milli >= 1.0).then(|| format!("{}m", milli as u64))
}

/// Whole seconds of `1m30s` or `500ms`, at least 1.
fn seconds(value: &Value) -> Option<u64> {
    if let Some(nanos) = value.as_u64() {
        return Some(nanos.div_ceil(1_000_000_000).max(1));
    }
    let raw = value.as_str()?;
    let (mut total, mut rest) = (0f64, raw.trim());
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let number: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        total += number
            * match &rest[..unit] {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 1e-3,
                "us" | "µs" => 1e-6,
                "ns" => 1e-9,
                _ => return None,
            };
        rest = &rest[unit..];
    }
    (total > 0.0).then(|| (total.ceil() as u64).max(1))
}

/// `name` as a Kubernetes name: lowercase letters, digits and `-`, a letter first.
fn clean(name: &str) -> String {
    let low: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let low = low.trim_matches('-');
    let low = if low.starts_with(|c: char| c.is_ascii_alphabetic()) { low.to_string() } else { format!("s-{low}") };
    low[..low.len().min(NAME_CHARS)].trim_end_matches('-').to_string()
}

/// [`clean`], with a number when another one of its kind has the name.
fn unique(name: &str, used: &mut BTreeSet<String>) -> String {
    let base = clean(name);
    let free = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") }).find(|n| !used.contains(n)).unwrap_or_default();
    used.insert(free.clone());
    free
}

// ---------------------------------------------------------------- secrets

/// `scheme://user:password@host`: the part that signs in. An address with an `@` that doesn't
/// read as one is a secret as a whole.
fn sign_in(value: &str) -> Option<&str> {
    let (_, rest) = value.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    match authority.rsplit_once('@') {
        Some((who, _)) => Some(who.split_once(':').map_or(who, |(_, password)| password)).filter(|p| !p.is_empty()),
        None => rest.contains('@').then_some(value),
    }
}

/// The secret values of a stack, longest first, so none is left half replaced.
struct Secrets(Vec<String>);

impl Secrets {
    fn of(services: &Map<String, Value>) -> Self {
        let mut found = BTreeSet::new();
        for (name, value) in services.values().flat_map(environment) {
            let Some(value) = value else { continue };
            if let Some(password) = sign_in(&value) {
                found.insert(password.to_string());
            }
            // `AUTH=true` is a setting: hiding every `true` of the stack would hide nothing.
            if secret_name(&name) && !matches!(value.to_ascii_lowercase().as_str(), "" | "true" | "false" | "yes" | "no" | "on" | "off" | "0" | "1") {
                found.insert(value);
            }
        }
        let mut found: Vec<String> = found.into_iter().collect();
        found.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Self(found)
    }

    fn held_in(&self, text: &str) -> bool {
        // A very short one is only seen as a whole: `a` stands in every word.
        self.0.iter().any(|s| if s.len() < 4 { text == s } else { text.contains(s.as_str()) })
    }

    /// `text` with every secret value replaced.
    fn hide(&self, text: &str) -> String {
        if self.0.iter().any(|s| s == text) {
            return PLACEHOLDER.into();
        }
        self.0.iter().filter(|s| s.len() >= 4).fold(text.to_string(), |text, s| text.replace(s.as_str(), PLACEHOLDER))
    }

    /// What a Secret says for a variable: an address keeps its shape, all else is the placeholder.
    fn stand_in(&self, value: &str) -> String {
        let hidden = match sign_in(value) {
            Some(password) if password != value && !value.contains('?') => value.replacen(&format!("{password}@"), &format!("{PLACEHOLDER}@"), 1),
            _ => return PLACEHOLDER.into(),
        };
        self.hide_parts(&hidden)
    }

    fn hide_parts(&self, text: &str) -> String {
        if self.held_in(text) { PLACEHOLDER.into() } else { text.to_string() }
    }
}

// ---------------------------------------------------------------- the conversion

#[derive(Default)]
struct Made {
    /// Claims, config, secrets, deployments and pods, in that order.
    docs: Vec<Value>,
    services: Vec<Value>,
    placeholders: Vec<String>,
    left_out: Vec<String>,
}

/// Service keys the conversion reads, or that mean nothing in a cluster.
const READ: &[&str] = &[
    "image", "build", "command", "entrypoint", "environment", "ports", "expose", "volumes", "tmpfs", "depends_on", "healthcheck",
    "working_dir", "user", "restart", "networks", "labels", "tty", "stdin_open", "stop_grace_period", "hostname", "mem_limit",
    "mem_reservation", "cpus", "platform", "pull_policy", "secrets", "configs", "deploy", "scale", "read_only", "cap_drop",
];

/// The parts every service's conversion needs of the whole stack.
struct Stack<'a> {
    part_of: String,
    names: BTreeMap<&'a str, String>,
    claims: BTreeMap<String, String>,
    /// Top-level config and secret keys -> their names.
    configs: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
    /// Services others wait on until they end.
    jobs: BTreeSet<&'a str>,
    hidden: Secrets,
}

fn convert(model: &Value, stack: &str, read_config: &dyn Fn(&str) -> Option<String>) -> Made {
    let mut made = Made::default();
    let none = Map::new();
    let services = model["services"].as_object().unwrap_or(&none);
    let (mut service_names, mut claim_names, mut config_names, mut secret_names) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut all = Stack {
        part_of: clean(stack),
        names: services.keys().map(|name| (name.as_str(), unique(name, &mut service_names))).collect(),
        claims: BTreeMap::new(),
        configs: BTreeMap::new(),
        secrets: BTreeMap::new(),
        jobs: services
            .values()
            .filter_map(|s| s["depends_on"].as_object())
            .flatten()
            .filter(|(_, how)| how["condition"] == "service_completed_successfully")
            .map(|(name, _)| name.as_str())
            .collect(),
        hidden: Secrets::of(services),
    };
    for (name, kube) in all.names.iter().filter(|(name, kube)| **name != kube.as_str()) {
        made.left_out.push(format!("{name}: is called {kube} in the files, as Kubernetes allows only lowercase letters, digits and '-'. Others must reach it by that name."));
    }

    // Claims: the named volumes a service mounts.
    let mounts = services.values().flat_map(|s| list(&s["volumes"])).filter(|v| v["type"] == "volume");
    for source in mounts.filter_map(|v| v["source"].as_str().map(String::from)).collect::<BTreeSet<_>>() {
        let name = unique(&source, &mut claim_names);
        made.docs.push(json!({
            "apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": meta(&name, &all.part_of),
            "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": CLAIM_SIZE}}},
        }));
        all.claims.insert(source, name);
    }
    if !all.claims.is_empty() {
        made.left_out.push(format!("the data in the volumes: each claim starts empty and asks for {CLAIM_SIZE}, as Compose names no size."));
    }

    // The configs and secrets the stack defines at its top.
    for (key, def) in model["configs"].as_object().into_iter().flatten() {
        let name = unique(key, &mut config_names);
        let given = def["content"].as_str().map(|c| c.replace("$$", "$")).or_else(|| def["file"].as_str().and_then(read_config));
        let content = given.as_deref().map(|c| all.hidden.hide(c));
        if content.is_none() {
            made.left_out.push(format!("the text of the config {key}: it could not be read. Put it in the ConfigMap {name}."));
        } else if content != given {
            made.placeholders.push(format!("ConfigMap {name}"));
        }
        made.docs.push(json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": meta(&name, &all.part_of), "data": {"content": content.unwrap_or_else(|| PLACEHOLDER.into())}}));
        all.configs.insert(key.clone(), name);
    }
    for (key, _) in model["secrets"].as_object().into_iter().flatten() {
        let name = unique(key, &mut secret_names);
        made.docs.push(json!({"apiVersion": "v1", "kind": "Secret", "metadata": meta(&name, &all.part_of), "type": "Opaque", "stringData": {"content": PLACEHOLDER}}));
        made.placeholders.push(format!("Secret {name}: content"));
        all.secrets.insert(key.clone(), name);
    }

    let mut workloads = Vec::new();
    for (name, service) in services {
        let kube = all.names[name.as_str()].clone();
        let (mut plain, mut secret) = (Map::new(), Map::new());
        for (key, value) in environment(service) {
            let Some(value) = value else {
                made.left_out.push(format!("{name}: the variable {key} has no value in the stack."));
                continue;
            };
            if !key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
                made.left_out.push(format!("{name}: the variable {} has a name Kubernetes doesn't take.", all.hidden.hide(&key)));
            } else if secret_name(&key) || sign_in(&value).is_some() || all.hidden.held_in(&value) {
                secret.insert(key, all.hidden.stand_in(&value).into());
            } else {
                plain.insert(key, value.into());
            }
        }
        let mut container = Container::default();
        if !plain.is_empty() {
            let config = unique(&format!("{kube}-env"), &mut config_names);
            container.env_from = json!([{"configMapRef": {"name": config}}]);
            made.docs.push(json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": meta(&config, &all.part_of), "data": plain}));
        }
        if !secret.is_empty() {
            let own = unique(&format!("{kube}-secret"), &mut secret_names);
            for key in secret.keys() {
                made.placeholders.push(format!("Secret {own}: {key}"));
                container.env.push(json!({"name": key, "valueFrom": {"secretKeyRef": {"name": own, "key": key}}}));
            }
            made.docs.push(json!({"apiVersion": "v1", "kind": "Secret", "metadata": meta(&own, &all.part_of), "type": "Opaque", "stringData": secret}));
        }
        workloads.push(workload(name, service, &all, container, &mut made));
        if !all.jobs.contains(name.as_str()) {
            made.services.push(kube_service(name, service, &kube, &all.part_of, &mut made.left_out));
        }
    }
    made.docs.extend(workloads);
    made
}

fn meta(name: &str, part_of: &str) -> Value {
    json!({"name": name, "labels": {"app": name, "app.kubernetes.io/part-of": part_of}})
}

#[derive(Default)]
struct Container {
    env_from: Value,
    env: Vec<Value>,
}

/// Sets `key` unless there is nothing to say.
fn put(map: &mut Value, key: &str, value: Value) {
    if !empty(&value) {
        map[key] = value;
    }
}

/// The Deployment of a service, or a Pod that runs once for one that others wait to end.
fn workload(name: &str, service: &Value, all: &Stack, given: Container, made: &mut Made) -> Value {
    let kube = &all.names[name];
    let left = &mut made.left_out;
    let job = all.jobs.contains(name);

    let image = service["image"].as_str().unwrap_or_default();
    let mut container = json!({"name": kube, "image": if image.is_empty() { PLACEHOLDER } else { image }, "imagePullPolicy": "IfNotPresent"});
    if image.is_empty() || image.starts_with("localhost/") || service["build"].is_object() {
        left.push(format!("{name}: its image was built on this PC. Push it to a registry your cluster reads and name it there."));
    }

    // A secret in the command is read from the container's own variable when it has one.
    let own: Vec<(String, String)> = environment(service).into_iter().filter_map(|(k, v)| Some((k, v?))).filter(|(_, v)| v.len() >= 4 && all.hidden.0.contains(v)).collect();
    let mut hid = false;
    let mut command = |value: &Value| -> Value {
        let shown = words(value).into_iter().map(|mut word| {
            // Marked first and spelled last: the values are looked for in the text as it was given.
            for (n, (_, value)) in own.iter().enumerate() {
                word = word.replace(value.as_str(), &format!("\u{1}{n}\u{2}"));
            }
            hid |= all.hidden.held_in(&word);
            // Kubernetes fills in `$(NAME)` itself; `$$(` keeps a shell's own.
            let word = all.hidden.hide(&word).replace("$(", "$$(");
            own.iter().enumerate().fold(word, |word, (n, (key, _))| word.replace(&format!("\u{1}{n}\u{2}"), &format!("$({key})")))
        });
        shown.collect::<Vec<_>>().into()
    };
    let (entrypoint, args) = (command(&service["entrypoint"]), command(&service["command"]));
    put(&mut container, "command", entrypoint);
    put(&mut container, "args", args);
    if hid {
        left.push(format!("{name}: a secret value in its command; {PLACEHOLDER} stands there."));
    }
    put(&mut container, "workingDir", text(&service["working_dir"]).into());
    put(&mut container, "envFrom", given.env_from);
    put(&mut container, "env", given.env.into());
    put(&mut container, "ports", ports(service).0.into_iter().map(|(port, protocol)| json!({"containerPort": port, "protocol": protocol})).collect::<Vec<_>>().into());
    put(&mut container, "tty", json!(service["tty"] == true));
    put(&mut container, "stdin", json!(service["stdin_open"] == true));
    if service["ports"].as_array().is_some_and(|p| p.iter().any(|p| !empty(&p["published"]))) {
        left.push(format!("{name}: its port on this PC. Reach it with kubectl port-forward or an Ingress."));
    }

    let limits = &service["deploy"]["resources"];
    let first = |own: &Value, deployed: &Value| if empty(own) { deployed.clone() } else { own.clone() };
    let mut resources = json!({});
    for (key, mem, cpus) in [
        ("limits", first(&service["mem_limit"], &limits["limits"]["memory"]), first(&service["cpus"], &limits["limits"]["cpus"])),
        ("requests", first(&service["mem_reservation"], &limits["reservations"]["memory"]), limits["reservations"]["cpus"].clone()),
    ] {
        let mut part = json!({});
        put(&mut part, "memory", json!(memory(&mem)));
        put(&mut part, "cpu", json!(cpu(&cpus)));
        put(&mut resources, key, part);
    }
    if resources["limits"].is_null() {
        left.push(format!("{name}: the stack's checked copy has no memory or CPU limit for it, so the files have none."));
    }
    put(&mut container, "resources", resources);

    let health = &service["healthcheck"];
    let test = match health["test"].as_array().map(|t| t.iter().map(text).collect::<Vec<_>>()) {
        Some(t) if t.first().is_some_and(|w| w == "CMD") => t[1..].to_vec(),
        Some(t) if t.first().is_some_and(|w| w == "CMD-SHELL") => ["/bin/sh".to_string(), "-c".into()].into_iter().chain(t[1..].iter().cloned()).collect(),
        Some(_) => Vec::new(),
        None => words(&health["test"]),
    };
    if job && !test.is_empty() {
        left.push(format!("{name}: its health check, as it runs once and ends."));
    } else if !test.is_empty() && health["disable"] != true {
        if test.iter().any(|w| all.hidden.held_in(w)) {
            left.push(format!("{name}: a secret value in its health check; {PLACEHOLDER} stands there."));
        }
        // Not a livenessProbe: Compose marks an unhealthy container, it doesn't restart it.
        container["readinessProbe"] = json!({
            "exec": {"command": test.iter().map(|w| all.hidden.hide(w)).collect::<Vec<_>>()},
            "periodSeconds": seconds(&health["interval"]).unwrap_or(30),
            "timeoutSeconds": seconds(&health["timeout"]).unwrap_or(30),
            "failureThreshold": health["retries"].as_u64().filter(|n| *n > 0).unwrap_or(3),
        });
    }

    let mut security = json!({});
    if !empty(&service["user"]) {
        let user = text(&service["user"]);
        let ids: Option<Vec<u64>> = user.split(':').map(|id| id.parse().ok()).collect();
        match ids.as_deref() {
            Some([uid]) => security["runAsUser"] = json!(uid),
            Some([uid, gid]) => {
                security["runAsUser"] = json!(uid);
                security["runAsGroup"] = json!(gid);
            }
            _ => left.push(format!("{name}: its user, as Kubernetes takes a number and not a name.")),
        }
    }
    put(&mut security, "readOnlyRootFilesystem", json!(service["read_only"] == true));
    if !empty(&service["cap_drop"]) {
        security["capabilities"] = json!({"drop": list(&service["cap_drop"])});
    }
    put(&mut container, "securityContext", security);

    let (volumes, mounts, claims) = volumes(name, service, all, left);
    put(&mut container, "volumeMounts", mounts.into());

    // Without the links Kubernetes would set DB_PORT=tcp://… for a service called db.
    let mut spec = json!({"enableServiceLinks": false, "automountServiceAccountToken": false});
    if job {
        spec["restartPolicy"] = "OnFailure".into();
    }
    let hostname = text(&service["hostname"]);
    if !hostname.is_empty() {
        if clean(&hostname) == hostname {
            spec["hostname"] = hostname.into();
        } else {
            left.push(format!("{name}: its host name, which Kubernetes doesn't take."));
        }
    }
    if let Some(arch) = text(&service["platform"]).split('/').nth(1) {
        spec["nodeSelector"] = json!({"kubernetes.io/arch": arch});
    }
    put(&mut spec, "terminationGracePeriodSeconds", json!(seconds(&service["stop_grace_period"])));
    spec["containers"] = json!([container]);
    put(&mut spec, "volumes", volumes.into());

    notes(name, service, all, left);

    if job {
        left.push(format!("{name}: others waited until it had ended. It is a Pod that runs once; start it before them."));
        return json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta(kube, &all.part_of), "spec": spec});
    }
    let copies = service["scale"].as_u64().or_else(|| service["deploy"]["replicas"].as_u64()).unwrap_or(1);
    let mut deployment = json!({"replicas": copies, "selector": {"matchLabels": {"app": kube}}});
    if claims {
        // A ReadWriteOnce claim can't be held by the old and the new copy at once.
        deployment["strategy"] = json!({"type": "Recreate"});
    }
    deployment["template"] = json!({"metadata": {"labels": {"app": kube, "app.kubernetes.io/part-of": all.part_of}}, "spec": spec});
    json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": meta(kube, &all.part_of), "spec": deployment})
}

/// A service's (pod volumes, container mounts, does it hold a claim).
fn volumes(name: &str, service: &Value, all: &Stack, left: &mut Vec<String>) -> (Vec<Value>, Vec<Value>, bool) {
    let (mut volumes, mut mounts, mut claims) = (Vec::<Value>::new(), Vec::new(), false);
    let mut add = |mut source: Value, mut mount: Value| {
        let there = volumes.iter().find(|v| source.as_object().is_some_and(|s| s.iter().all(|(k, x)| k != "emptyDir" && v[k] == *x)));
        let volume = there.map(|v| v["name"].clone()).unwrap_or_else(|| format!("vol-{}", volumes.len()).into());
        mount["name"] = volume.clone();
        if there.is_none() {
            source["name"] = volume;
            volumes.push(source);
        }
        mounts.push(mount);
    };
    for item in list(&service["volumes"]) {
        let target = text(&item["target"]);
        let mut mount = json!({"mountPath": target});
        put(&mut mount, "readOnly", json!(item["read_only"] == true));
        match (item["type"].as_str(), item["source"].as_str().and_then(|s| all.claims.get(s))) {
            (Some("volume"), Some(claim)) => {
                claims = true;
                add(json!({"persistentVolumeClaim": {"claimName": claim}}), mount);
            }
            (Some("volume"), None) => {
                left.push(format!("{name}: the unnamed volume at {target} is an empty folder that goes with the pod."));
                add(json!({"emptyDir": {}}), mount);
            }
            (Some("tmpfs"), _) => {
                let mut memory_folder = json!({"medium": "Memory"});
                put(&mut memory_folder, "sizeLimit", json!(memory(&item["tmpfs"]["size"])));
                add(json!({"emptyDir": memory_folder}), mount);
            }
            _ => left.push(format!("{name}: the folder at {target} comes from this sandbox, which a cluster doesn't see. Put its files in the image or in a claim.")),
        }
    }
    for item in list(&service["tmpfs"]) {
        let path = text(&item);
        let path = path.split(':').next().unwrap_or_default();
        add(json!({"emptyDir": {"medium": "Memory"}}), json!({"mountPath": path}));
    }
    for (key, known, folder) in [("configs", &all.configs, "/"), ("secrets", &all.secrets, "/run/secrets/")] {
        for item in list(&service[key]) {
            let source = item.as_str().or_else(|| item["source"].as_str()).unwrap_or_default();
            let Some(kube) = known.get(source) else {
                left.push(format!("{name}: '{source}' of its {key} is not in the stack."));
                continue;
            };
            let target = item["target"].as_str().filter(|t| !t.is_empty()).unwrap_or(source);
            let path = if target.starts_with('/') { target.to_string() } else { format!("{folder}{target}") };
            let from = if key == "configs" { json!({"configMap": {"name": kube}}) } else { json!({"secret": {"secretName": kube}}) };
            add(from, json!({"mountPath": path, "subPath": "content", "readOnly": true}));
        }
    }
    (volumes, mounts, claims)
}

/// What a service says that the files can't.
fn notes(name: &str, service: &Value, all: &Stack, left: &mut Vec<String>) {
    let waits: Vec<&str> = match &service["depends_on"] {
        Value::Object(deps) => deps.keys().map(String::as_str).filter(|d| !all.jobs.contains(d)).collect(),
        Value::Array(deps) => deps.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !waits.is_empty() {
        left.push(format!("{name}: waiting for {} before it starts. Kubernetes starts all at once, so it must try again until they answer.", waits.join(", ")));
    }
    if !all.jobs.contains(name) && service["restart"] == "no" {
        left.push(format!("{name}: restart no. A Deployment always starts a container again."));
    }
    if let Some(networks) = service["networks"].as_object() {
        if networks.keys().any(|n| n != "default") {
            left.push(format!("{name}: its own networks. In a cluster every pod reaches every other until a NetworkPolicy says no."));
        }
        let aliases: Vec<String> = networks.values().flat_map(|n| list(&n["aliases"])).map(|a| text(&a)).filter(|a| a != name).collect();
        if !aliases.is_empty() {
            left.push(format!("{name}: its other names {}.", aliases.join(", ")));
        }
    }
    let labels: Vec<String> = match &service["labels"] {
        Value::Object(map) => map.keys().cloned().collect(),
        other => list(other).iter().map(|l| text(l).split('=').next().unwrap_or_default().to_string()).collect(),
    };
    if labels.iter().any(|l| !l.starts_with("ducky.")) {
        left.push(format!("{name}: its labels."));
    }
    for part in service["deploy"].as_object().into_iter().flatten().filter(|(k, v)| !["resources", "replicas"].contains(&k.as_str()) && !empty(v)).map(|(k, _)| k) {
        left.push(format!("{name}: deploy.{part} has no match in the files."));
    }
    for (key, _) in service.as_object().into_iter().flatten().filter(|(k, v)| !READ.contains(&k.as_str()) && !empty(v)) {
        left.push(format!("{name}: {key} has no match in the files."));
    }
}

/// The ports a service listens on, as far as the stack says, and the `expose` lines that
/// aren't ports.
fn ports(service: &Value) -> (BTreeSet<(u16, &'static str)>, Vec<String>) {
    let (mut found, mut unread) = (BTreeSet::new(), Vec::new());
    let kind = |p: &str| match p {
        "udp" => "UDP",
        "sctp" => "SCTP",
        _ => "TCP",
    };
    for port in list(&service["ports"]) {
        if let Ok(target) = text(&port["target"]).parse() {
            found.insert((target, kind(port["protocol"].as_str().unwrap_or_default())));
        }
    }
    for item in service["expose"].as_array().into_iter().flatten().map(text) {
        let (range, protocol) = item.split_once('/').unwrap_or((item.as_str(), "tcp"));
        let (from, to) = range.split_once('-').unwrap_or((range, range));
        match (from.parse::<u16>(), to.parse::<u16>()) {
            (Ok(from), Ok(to)) if from <= to && to - from < 20 => found.extend((from..=to).map(|p| (p, kind(protocol)))),
            _ => unread.push(item.clone()),
        }
    }
    (found, unread)
}

/// The name others reach the service by. Compose lets them use any port, so one whose ports
/// the stack doesn't say gets a service without its own address, which leads to the pod itself.
fn kube_service(name: &str, service: &Value, kube: &str, part_of: &str, left: &mut Vec<String>) -> Value {
    let (ports, unread) = ports(service);
    for item in unread {
        left.push(format!("{name}: expose {item}."));
    }
    let mut spec = json!({"selector": {"app": kube}});
    if ports.is_empty() {
        spec["clusterIP"] = "None".into();
    } else {
        let ports: Vec<Value> = ports.into_iter().map(|(port, protocol)| json!({"name": format!("{}-{port}", protocol.to_lowercase()), "port": port, "targetPort": port, "protocol": protocol})).collect();
        spec["ports"] = ports.into();
    }
    json!({"apiVersion": "v1", "kind": "Service", "metadata": meta(kube, part_of), "spec": spec})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{kube_check, stack_check};
    use std::path::PathBuf;

    fn sandbox() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-compose-kube-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work").join("data")).unwrap();
        root
    }

    fn owner() -> OwnerKey {
        OwnerKey::new("0123ABCDEF-chat", "shop")
    }

    fn no_file(_: &str) -> Option<String> {
        None
    }

    /// The shop as the checked copy has it.
    fn shop(root: &Path) -> Value {
        let model = json!({
            "name": "shop",
            "services": {
                "web": {"image": "nginx:1.27", "ports": [{"mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp"}],
                        "depends_on": {"api": {"condition": "service_healthy", "required": true}}, "networks": {"default": null}},
                "api": {"image": "localhost/ducky-0123/api", "command": ["serve", "--key", "hunter2-$$(key"],
                        "environment": {"MODE": "on", "API_KEY": "hunter2-$$(key", "DATABASE_URL": "postgres://app:s3cret-pw@db:5432/app"},
                        "healthcheck": {"test": ["CMD-SHELL", "curl -f localhost:3000 || exit 1"], "interval": "1m30s", "timeout": "500ms", "retries": 5},
                        "volumes": [{"type": "bind", "source": root.join("work").join("data").to_string_lossy(), "target": "/data"}],
                        "mem_limit": "536870912", "cpus": 0.5, "networks": {"default": {"aliases": ["backend"]}}},
                "db": {"image": "postgres:17", "environment": {"POSTGRES_USER": "app", "POSTGRES_PASSWORD": "s3cret-pw"},
                       "healthcheck": {"test": ["CMD", "psql", "postgres://app:s3cret-pw@localhost/app"]},
                       "volumes": [{"type": "volume", "source": "orders", "target": "/var/lib/postgresql/data", "volume": {}}],
                       "restart": "no", "init": true},
            },
            "volumes": {"orders": {"name": "shop_orders"}},
            "networks": {"default": {"name": "shop_default"}},
        });
        stack_check::check_compose(&model, root, &[]).unwrap()
    }

    fn all_text(root: &Path, out: &Value) -> String {
        let folder = root.join(out["folder"].as_str().unwrap_or_else(|| panic!("{out}")));
        out["files"].as_array().unwrap().iter().map(|f| std::fs::read_to_string(folder.join(f.as_str().unwrap())).unwrap()).collect()
    }

    fn find<'a>(docs: &'a [Value], kind: &str, name: &str) -> &'a Value {
        docs.iter().find(|d| d["kind"] == kind && d["metadata"]["name"] == name).unwrap_or_else(|| panic!("no {kind} {name}"))
    }

    #[test]
    fn the_result_passes_our_own_check() {
        let root = sandbox();
        let out = write_files(&shop(&root), "shop", &root, &owner());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["folder"], "work/kubernetes-shop");
        assert_eq!(out["files"], json!(["app.yaml", "services.yaml"]));
        assert_eq!((&out["counts"]["deployments"], &out["counts"]["services"], &out["counts"]["claims"]), (&json!(3), &json!(3), &json!(1)));
        let app = std::fs::read_to_string(root.join("work/kubernetes-shop/app.yaml")).unwrap();
        check_kube(&app, &root, &owner()).unwrap();
        // What was written reads back as what was made.
        assert_eq!(kube_check::documents(&app).unwrap(), convert(&shop(&root), "shop", &no_file).docs);
        // A second time: a new folder, the first stays.
        assert_eq!(write_files(&shop(&root), "shop", &root, &owner())["folder"], "work/kubernetes-shop-2");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_secret_value_is_never_written() {
        let root = sandbox();
        let out = write_files(&shop(&root), "shop", &root, &owner());
        let text = all_text(&root, &out);
        for secret in ["hunter2", "s3cret"] {
            assert!(!text.contains(secret) && !out.to_string().contains(secret), "{secret}: {text}");
        }
        let docs = convert(&shop(&root), "shop", &no_file).docs;
        let api = find(&docs, "Secret", "api-secret");
        assert_eq!(api["stringData"]["API_KEY"], PLACEHOLDER);
        assert_eq!(api["stringData"]["DATABASE_URL"], format!("postgres://app:{PLACEHOLDER}@db:5432/app"));
        assert_eq!(find(&docs, "ConfigMap", "api-env")["data"], json!({"MODE": "on"}));
        let container = &find(&docs, "Deployment", "api")["spec"]["template"]["spec"]["containers"][0];
        assert_eq!(container["args"], json!(["serve", "--key", "$(API_KEY)"]), "read from the container's own variable");
        assert_eq!(container["env"][0]["valueFrom"]["secretKeyRef"]["name"], "api-secret");
        let named = out["placeholders"].to_string();
        for place in ["Secret api-secret: API_KEY", "Secret api-secret: DATABASE_URL", "Secret db-secret: POSTGRES_PASSWORD"] {
            assert!(named.contains(place), "{named}");
        }
        assert!(out["left_out"].to_string().contains("db: a secret value in its health check"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn secret_files_and_configs_are_mounted_by_name() {
        let model = json!({
            "services": {"web": {"image": "nginx", "environment": {"TOKEN": "abcd-token"},
                "secrets": [{"source": "cert", "target": "tls.key"}], "configs": [{"source": "site", "target": "/etc/site.conf"}]}},
            "secrets": {"cert": {"file": "/x/cert"}}, "configs": {"site": {"file": "/x/site"}, "gone": {"file": "/x/gone"}},
        });
        let made = convert(&model, "s", &|file| (file == "/x/site").then(|| "listen 80; # abcd-token".to_string()));
        assert_eq!(find(&made.docs, "Secret", "cert")["stringData"], json!({"content": PLACEHOLDER}));
        assert_eq!(find(&made.docs, "ConfigMap", "site")["data"]["content"], format!("listen 80; # {PLACEHOLDER}"));
        assert!(made.left_out.iter().any(|l| l.contains("the config gone")));
        let spec = &find(&made.docs, "Deployment", "web")["spec"]["template"]["spec"];
        let mounts: Vec<&str> = spec["containers"][0]["volumeMounts"].as_array().unwrap().iter().map(|m| m["mountPath"].as_str().unwrap()).collect();
        assert_eq!(mounts, ["/etc/site.conf", "/run/secrets/tls.key"]);
        assert_eq!(spec["volumes"][1]["secret"]["secretName"], "cert");
    }

    #[test]
    fn what_was_left_out_is_named() {
        let root = sandbox();
        let out = write_files(&shop(&root), "shop", &root, &owner());
        let left = out["left_out"].to_string();
        for part in [
            "web: waiting for api", "web: its port on this PC", "web: the stack's checked copy has no memory or CPU limit", "api: its image was built on this PC",
            "api: the folder at /data", "api: its other names backend", "db: restart no", "db: init has no match", "the data in the volumes",
        ] {
            assert!(left.contains(part), "{part}: {left}");
        }
        assert!(all_text(&root, &out).contains("# Left out: api: the folder at /data"), "the files say it too");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn health_checks_and_limits_are_carried_over() {
        let root = sandbox();
        let docs = convert(&shop(&root), "shop", &no_file).docs;
        let api = &find(&docs, "Deployment", "api")["spec"]["template"]["spec"]["containers"][0];
        assert_eq!(api["resources"]["limits"], json!({"memory": "512Mi", "cpu": "500m"}));
        assert_eq!(
            api["readinessProbe"],
            json!({"exec": {"command": ["/bin/sh", "-c", "curl -f localhost:3000 || exit 1"]}, "periodSeconds": 90, "timeoutSeconds": 1, "failureThreshold": 5})
        );
        assert_eq!(find(&docs, "Deployment", "db")["spec"]["strategy"]["type"], "Recreate");
        for (given, want) in [("512m", Some("512Mi")), ("1.5g", Some("1536Mi")), ("1000b", Some("1000")), ("2GiB", Some("2048Mi")), ("lots", None)] {
            assert_eq!(memory(&json!(given)).as_deref(), want, "{given}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_service_without_known_ports_is_still_reached_by_name() {
        let root = sandbox();
        let services = convert(&shop(&root), "shop", &no_file).services;
        assert_eq!(find(&services, "Service", "web")["spec"]["ports"][0], json!({"name": "tcp-80", "port": 80, "targetPort": 80, "protocol": "TCP"}));
        let db = &find(&services, "Service", "db")["spec"];
        assert_eq!((&db["clusterIP"], &db["ports"]), (&json!("None"), &Value::Null));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_job_others_wait_for_is_a_pod_that_runs_once() {
        let model = json!({"services": {
            "app": {"image": "a", "depends_on": {"migrate": {"condition": "service_completed_successfully"}}},
            "migrate": {"image": "a", "command": ["sh", "-c", "echo $$(date)"], "restart": "no"},
        }});
        let made = convert(&model, "s", &no_file);
        let pod = find(&made.docs, "Pod", "migrate");
        assert_eq!(pod["spec"]["restartPolicy"], "OnFailure");
        assert_eq!(pod["spec"]["containers"][0]["args"][2], "echo $$(date)", "the shell's own, not Kubernetes'");
        assert_eq!(made.services.len(), 1);
    }

    #[test]
    fn twelve_full_services_are_split_into_files_that_pass() {
        let root = sandbox();
        let services: Map<String, Value> = (0..12)
            .map(|n| (format!("app_{n}"), json!({"image": "a", "environment": {"A": "1", "TOKEN": "abcdef"}, "volumes": [{"type": "volume", "source": format!("v{n}"), "target": "/d"}]})))
            .collect();
        let out = write_files(&json!({"services": services}), "big", &root, &owner());
        assert_eq!(out["files"], json!(["app.yaml", "app-2.yaml", "app-3.yaml", "services.yaml"]), "{out}");
        assert!(out["left_out"].to_string().contains("app_0: is called app-0"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_and_words_stay_what_they_are() {
        assert_eq!(clean("My_App.1"), "my-app-1");
        assert_eq!(clean("9lives"), "s-9lives");
        let mut used = BTreeSet::new();
        assert_eq!([unique("a_b", &mut used), unique("a.b", &mut used)], ["a-b", "a-b-2"]);
        for word in ["on", "Yes", "8080", "a: b", "", "- x", "null", "é", "two\nlines", "1e3", "#x"] {
            assert!(scalar(word).starts_with('"'), "{word}");
        }
        assert_eq!(scalar("nginx:1.27"), "nginx:1.27");
        let doc = json!({"a": [{"b": [1, {"c": "x y"}], "d": {}}, ["z"]], "e": null});
        assert_eq!(kube_check::documents(&yaml(&doc, 0)).unwrap(), [doc]);
    }

    #[test]
    fn a_stack_without_services_writes_nothing() {
        let root = sandbox();
        assert_eq!(write_files(&json!({"services": {}}), "none", &root, &owner())["code"], "invalid");
        assert!(!root.join("work/kubernetes-none").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
