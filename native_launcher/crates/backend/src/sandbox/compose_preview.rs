//! Preview of a Compose project before any service changes (S7.22).
//!
//! The caller resolves the project once with `docker-compose config --format json`
//! (vm::compose::config: files in the given order, the selected profiles, only the
//! chosen env names) and passes the resolved model with the facts it gathered. The
//! preview checks every service through the S7.4 safe list (stack_check), reads the
//! source files only to name the file and field of a problem, and plans creates,
//! unchanged services, replacements and stops. Nothing runs, pulls or starts here.
//! A clean preview stores a private revision of the checked spec bound to its owner,
//! the file fingerprints, image IDs, current state and a short expiry; `confirm`
//! rechecks that binding and hands back the stored checked spec, never the source.
//! UI and tools both show `result(&preview)`.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::paths::norm;
use super::services::{self, Revision};
use super::stack_check::check_compose;

/// How long a preview may be applied.
pub const PREVIEW_SECONDS: u64 = 600;

pub struct Request<'a> {
    pub owner: &'a str,
    /// The sandbox root: every file and bind stays inside it.
    pub root: &'a Path,
    /// Compose files in the order compose merges them.
    pub files: &'a [PathBuf],
    pub profiles: &'a [String],
    /// The interpolation env: only the names the person chose, values from the sandbox.
    pub env: &'a [(String, String)],
    /// The resolved model of exactly these files, profiles and env (`confirm` ignores it).
    pub resolved: &'a Value,
    /// Shared networks this owner joined (S7.7).
    pub joined: &'a [String],
}

#[derive(Default, Clone, Debug)]
pub struct Running {
    /// `service_hash` of the spec it was started from.
    pub hash: String,
    pub image_id: Option<String>,
    pub ports: Vec<u16>,
}

/// What the caller knows about this PC and the project right now.
#[derive(Default, Clone, Debug)]
pub struct Facts {
    /// Linux machine architecture: `amd64` or `arm64`.
    pub arch: String,
    /// The project's running services.
    pub current: BTreeMap<String, Running>,
    /// The project's named volumes that exist (kept, never removed by a preview).
    pub volumes: BTreeSet<String>,
    /// Image reference -> local image ID.
    pub local_images: BTreeMap<String, String>,
    /// Registry answers: reference -> size in MB, or None when unavailable. None = offline.
    pub remote: Option<BTreeMap<String, Option<u64>>>,
    /// Localhost ports other owners hold, with who holds them.
    pub ports_taken: BTreeMap<u16, String>,
    pub free_disk_mb: u64,
    pub free_memory_mb: u64,
    pub free_cpus: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Problem {
    /// invalid, unsupported, blocked, platform, image, shortfall or port.
    pub kind: &'static str,
    pub service: Option<String>,
    pub file: Option<String>,
    pub field: Option<String>,
    pub message: String,
    /// 1-based line in `file` that holds `field`; None when it can't be found there.
    pub line: Option<usize>,
}

#[derive(Serialize, Debug, Clone)]
pub struct ServicePlan {
    pub name: String,
    /// create, unchanged, replace or stop.
    pub action: &'static str,
    pub mounts: Vec<String>,
    pub networks: Vec<String>,
    pub depends_on: Vec<String>,
    /// The image reference it runs; None for a build without a tag or a stopped service.
    pub image: Option<String>,
    #[serde(skip)]
    pub hash: String,
    #[serde(skip)]
    pub image_id: Option<String>,
}

#[derive(Serialize, Debug, Clone)]
pub struct Preview {
    /// The revision to apply; None when the preview found problems.
    pub id: Option<String>,
    pub owner: String,
    pub project: String,
    pub expires_at: u64,
    pub ok: bool,
    pub problems: Vec<Problem>,
    /// Live checks that could not run (offline).
    pub pending: Vec<String>,
    pub services: Vec<ServicePlan>,
    /// Unchanged services that lose a replaced or stopped dependency while it changes (S7.23).
    pub outage: Vec<String>,
    /// `create <name>` or `retain <name>`.
    pub volumes: Vec<String>,
    /// `127.0.0.1:<port> -> <service>:<target>`.
    pub ports: Vec<String>,
}

/// The one shape the UI and the tools both receive.
pub fn result(preview: &Preview) -> Value {
    serde_json::to_value(preview).unwrap_or(Value::Null)
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The hash `Running::hash` holds: the resolved service plus the image it runs.
pub fn service_hash(service: &Value, image_id: Option<&str>) -> String {
    hex(Sha256::digest(format!("{service}\0{}", image_id.unwrap_or_default()).as_bytes()))
}

fn state_hash(facts: &Facts) -> String {
    let mut text = String::new();
    for (name, run) in &facts.current {
        text.push_str(&format!("{name}\0{}\0{}\n", run.hash, run.image_id.as_deref().unwrap_or_default()));
    }
    hex(Sha256::digest(text.as_bytes()))
}

fn full(root: &Path, file: &Path) -> PathBuf {
    norm(&if file.is_absolute() { file.to_path_buf() } else { root.join(file) })
}

/// Files (with a `.env` beside the first one), profiles and env, hashed; values never leave the hash.
fn fingerprint(req: &Request) -> Result<String, String> {
    let mut hash = Sha256::new();
    let mut files: Vec<PathBuf> = req.files.iter().map(|f| full(req.root, f)).collect();
    if let Some(dir) = files.first().and_then(|f| f.parent()).map(Path::to_path_buf) {
        files.push(dir.join(".env"));
    }
    for (i, file) in files.iter().enumerate() {
        let body = match std::fs::read(file) {
            Ok(body) => body,
            Err(_) if i == req.files.len() => Vec::new(),
            Err(_) => return Err(format!("cannot read {}", file.display())),
        };
        hash.update(file.to_string_lossy().as_bytes());
        hash.update([0]);
        hash.update(&body);
        hash.update([0]);
    }
    hash.update(req.profiles.join("\0").as_bytes());
    let mut env: Vec<_> = req.env.iter().collect();
    env.sort();
    for (name, value) in env {
        hash.update(format!("\0{name}={value}").as_bytes());
    }
    Ok(hex(hash.finalize()))
}

struct Source {
    name: String,
    text: String,
    doc: Value,
}

fn problem(kind: &'static str, service: Option<&str>, file: Option<String>, field: Option<&str>, message: String) -> Problem {
    Problem { kind, service: service.map(str::to_string), file, field: field.map(str::to_string), message, line: None }
}

/// The 1-based line of the deepest key of `path` that the text holds, block-style YAML
/// read by indentation; a number is the n-th `- ` item of a list. None when the first key
/// isn't there. A flow value (`[a, b]`, `{a: 1}`) stops at the key that holds it.
pub fn line_of(text: &str, path: &[&str]) -> Option<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let (mut found, mut from, mut parent, mut after_item) = (None, 0usize, -1i64, false);
    for key in path.iter().filter(|k| !k.is_empty()) {
        let index = key.parse::<usize>().ok();
        let (mut child, mut items, mut hit) = (None, 0usize, None);
        for (i, line) in lines.iter().enumerate().skip(from) {
            let body = line.trim_start();
            if body.is_empty() || body.starts_with('#') {
                continue;
            }
            let indent = (line.len() - body.len()) as i64;
            let item = body == "-" || body.starts_with("- ");
            match index {
                Some(n) => {
                    // A list may sit at its own key's depth.
                    if indent < parent || (indent == parent && !item) {
                        break;
                    }
                    if !item || indent != *child.get_or_insert(indent) {
                        continue;
                    }
                    if items == n {
                        hit = Some((i, indent));
                        break;
                    }
                    items += 1;
                }
                None => {
                    // The next `- ` at the item's own depth is its sibling, not more of it.
                    if item && indent <= parent && !(after_item && i == from) {
                        break;
                    }
                    let content = if item { body[1..].trim_start() } else { body };
                    let depth = indent + (body.len() - content.len()) as i64;
                    if depth <= parent {
                        break;
                    }
                    if depth != *child.get_or_insert(depth) {
                        continue;
                    }
                    if [format!("{key}:"), format!("\"{key}\":"), format!("'{key}':")].iter().any(|k| content.starts_with(k.as_str())) {
                        hit = Some((i, depth));
                        break;
                    }
                }
            }
        }
        let Some((i, depth)) = hit else { break };
        found = Some(i + 1);
        // A list item's own keys may start on its `- ` line.
        (from, parent, after_item) = if index.is_some() { (i, depth, true) } else { (i + 1, depth, false) };
    }
    found
}

/// The line a YAML reader's error names ("... at line 3 column 5").
fn error_line(error: &str) -> Option<usize> {
    error.split("at line ").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Gives each problem that names a file the line of its field there.
fn place(problems: &mut [Problem], sources: &[Source]) {
    for p in problems.iter_mut().filter(|p| p.line.is_none()) {
        let Some(source) = sources.iter().find(|s| Some(&s.name) == p.file.as_ref()) else { continue };
        let field = p.field.as_deref().unwrap_or_default();
        let mut path: Vec<&str> = match p.service.as_deref() {
            Some(service) if !field.starts_with("services.") => vec!["services", service],
            _ => vec![],
        };
        path.extend(field.split('.'));
        p.line = line_of(&source.text, &path);
    }
}

fn read_sources(req: &Request, problems: &mut Vec<Problem>) -> Vec<Source> {
    let root = norm(req.root);
    let mut out = Vec::new();
    for file in req.files {
        let real = full(req.root, file);
        let name = real.strip_prefix(&root).map(|p| p.to_string_lossy().replace('\\', "/"));
        let Ok(name) = name else {
            problems.push(problem("blocked", None, Some(file.to_string_lossy().into_owned()), None, "compose file outside the sandbox".into()));
            continue;
        };
        let text = match std::fs::read_to_string(&real) {
            Ok(text) => text,
            Err(_) => {
                problems.push(problem("invalid", None, Some(name), None, "cannot read the compose file".into()));
                continue;
            }
        };
        match serde_norway::from_str::<Value>(&text) {
            Ok(doc) => out.push(Source { name, text, doc }),
            Err(error) => {
                let error = error.to_string();
                let mut bad = problem("invalid", None, Some(name), None, format!("not valid YAML: {error}"));
                bad.line = error_line(&error);
                problems.push(bad);
            }
        }
    }
    out
}

/// Variables a string interpolates: (name, has a default).
fn refs(text: &str) -> Vec<(String, bool)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'$') => i += 2,
            Some(b'{') => {
                // ponytail: no nested ${a:-${b}}; the inner one is read as part of the default.
                let end = text[i + 2..].find('}').map_or(bytes.len(), |e| i + 2 + e);
                let inner = &text[i + 2..end];
                let cut = inner.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(inner.len());
                let op = &inner[cut..];
                let defaulted = [":-", "-", ":+", "+"].iter().any(|p| op.starts_with(p));
                out.push((inner[..cut].to_string(), defaulted));
                i = end + 1;
            }
            Some(c) if c.is_ascii_alphabetic() || *c == b'_' => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                out.push((text[i + 1..j].to_string(), false));
                i = j;
            }
            _ => i += 1,
        }
    }
    out
}

fn missing_values(source: &Source, env: &[(String, String)], problems: &mut Vec<Problem>) {
    fn walk(node: &Value, at: &str, file: &str, env: &[(String, String)], problems: &mut Vec<Problem>) {
        match node {
            Value::String(text) => {
                for (name, defaulted) in refs(text) {
                    if !defaulted && !env.iter().any(|(n, _)| *n == name) {
                        let service = at.strip_prefix("services.").and_then(|s| s.split('.').next());
                        problems.push(problem("invalid", service, Some(file.into()), Some(at), format!("missing value for {name}")));
                    }
                }
            }
            Value::Object(map) => map.iter().for_each(|(k, v)| walk(v, &join(at, k), file, env, problems)),
            Value::Array(items) => items.iter().enumerate().for_each(|(i, v)| walk(v, &join(at, &i.to_string()), file, env, problems)),
            _ => {}
        }
    }
    walk(&source.doc, "", &source.name, env, problems);
}

fn join(at: &str, key: &str) -> String {
    if at.is_empty() { key.to_string() } else { format!("{at}.{key}") }
}

/// The last file (merge order) that sets this field.
fn locate(sources: &[Source], service: Option<&str>, field: &str) -> Option<String> {
    let mut path: Vec<&str> = service.map_or(vec![], |s| vec!["services", s]);
    path.push(field.split('.').next().unwrap_or(field));
    sources.iter().rev().find(|s| path.iter().try_fold(&s.doc, |node, key| node.get(key)).is_some()).map(|s| s.name.clone())
}

/// Turns an S7.4 refusal into a problem. Only key names are echoed: paths and other
/// resolved values stay out of the message.
fn policy_problem(error: &str, service: Option<&str>, sources: &[Source]) -> Problem {
    let (head, tail) = error.split_once(": ").unwrap_or((error, ""));
    let blocked = ["outside the sandbox", "socket, pipe", "network not joined", "reserved label", "custom name", "external volume"];
    let kind = if blocked.iter().any(|b| head.contains(*b)) {
        "blocked"
    } else if head.starts_with("too many") {
        "shortfall"
    } else if head.contains("not allowed") || head.contains("must be long-form") {
        "unsupported"
    } else {
        "invalid"
    };
    let echo = ["compose key not allowed", "reserved label not allowed", "external volume not allowed", "too many services", "too many published ports"];
    let fields = [
        ("restart", "restart"), ("build context", "build.context"), ("dockerfile", "build.dockerfile"), ("build", "build"),
        ("healthcheck", "healthcheck"), ("ports", "ports"), ("too many published", "ports"), ("too many services", "services"),
        ("external volume", "volumes"), ("volume", "volumes"), ("secret", "secrets"), ("config", "configs"), ("network", "networks"),
    ];
    let field = if head == "compose key not allowed" || head == "reserved label not allowed" {
        Some(tail.trim_start_matches(&format!("services.{}.", service.unwrap_or_default())).to_string())
    } else {
        fields.iter().find(|(p, _)| head.starts_with(*p)).map(|(_, f)| f.to_string())
    };
    let file = field.as_deref().and_then(|f| locate(sources, service, f));
    let message = if echo.contains(&head) { error.to_string() } else { head.to_string() };
    Problem { kind, service: service.map(str::to_string), file, field, message, line: None }
}

fn mem_mb(value: &Value) -> u64 {
    let text = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_ascii_lowercase(),
        _ => return 0,
    };
    let text = text.trim_end_matches('b');
    let (num, per_mb) = match text.chars().last() {
        Some('k') => (&text[..text.len() - 1], 1.0 / 1024.0),
        Some('m') => (&text[..text.len() - 1], 1.0),
        Some('g') => (&text[..text.len() - 1], 1024.0),
        _ => (text, 1.0 / 1_048_576.0),
    };
    num.trim().parse::<f64>().map(|n| (n * per_mb).ceil() as u64).unwrap_or(0)
}

fn port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Plans and checks one project; stores a revision only when nothing is wrong.
pub fn preview(req: &Request, facts: &Facts, dir: &Path, now: u64) -> Preview {
    let mut problems = Vec::new();
    let mut pending = Vec::new();
    let sources = read_sources(req, &mut problems);
    for source in &sources {
        missing_values(source, req.env, &mut problems);
    }
    let model = req.resolved;
    let project = model.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let empty = serde_json::Map::new();
    let services = match model.get("services") {
        Some(Value::Object(map)) if model.is_object() => map,
        _ => {
            problems.push(problem("invalid", None, None, Some("services"), "the resolved project has no services".into()));
            &empty
        }
    };

    // S7.4 safe list: the project's own definitions first, then each service on its own.
    let mut top = model.clone();
    if let Some(map) = top.as_object_mut() {
        map.remove("services");
    }
    match check_compose(&top, req.root, req.joined) {
        Err(error) => problems.push(policy_problem(&error, None, &sources)),
        Ok(_) => {
            for (name, service) in services {
                let mut one = top.clone();
                let mut only = serde_json::Map::new();
                only.insert(name.clone(), service.clone());
                one["services"] = Value::Object(only);
                if let Err(error) = check_compose(&one, req.root, req.joined) {
                    problems.push(policy_problem(&error, Some(name.as_str()), &sources));
                }
            }
        }
    }

    let own_ports: BTreeSet<u16> = facts.current.values().flat_map(|r| r.ports.iter().copied()).collect();
    let mut seen_ports: BTreeMap<u16, String> = BTreeMap::new();
    let (mut ports, mut plans, mut images) = (Vec::new(), Vec::new(), BTreeMap::new());
    let (mut need_mb, mut need_cpus, mut pull_mb) = (0u64, 0f64, 0u64);
    for (name, service) in services {
        let name = name.as_str();
        let at = |field: &str| locate(&sources, Some(name), field);
        if let Some(platform) = service.get("platform").and_then(Value::as_str) {
            let mut parts = platform.split('/');
            let (os, arch) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            if os != "linux" {
                problems.push(problem("unsupported", Some(name), at("platform"), Some("platform"), format!("only Linux containers run here, not {os}")));
            } else if !arch.is_empty() && arch != facts.arch {
                problems.push(problem("platform", Some(name), at("platform"), Some("platform"), format!("{arch} image on a {} machine", facts.arch)));
            }
        }

        let mut depends_on = Vec::new();
        if let Some(Value::Object(deps)) = service.get("depends_on") {
            for (dep, how) in deps {
                depends_on.push(dep.clone());
                let required = how.get("required").and_then(Value::as_bool).unwrap_or(true);
                let condition = how.get("condition").and_then(Value::as_str).unwrap_or("service_started");
                match services.get(dep) {
                    None if required => problems.push(problem("invalid", Some(name), at("depends_on"), Some("depends_on"),
                        format!("depends on {dep}, which is not in the selected profiles"))),
                    Some(target) if condition == "service_healthy"
                        && (target.get("healthcheck").is_none() || target["healthcheck"].get("disable") == Some(&Value::Bool(true))) =>
                        problems.push(problem("invalid", Some(name), at("depends_on"), Some("depends_on"),
                            format!("waits for {dep} to be healthy, but {dep} has no health check"))),
                    _ => {}
                }
            }
        }

        let image = service.get("image").and_then(Value::as_str);
        let built = service.get("build").is_some();
        let mut image_id = None;
        match image {
            None if !built => problems.push(problem("invalid", Some(name), at("image"), Some("image"), "no image and no build".into())),
            Some(image) => {
                if let Some(id) = facts.local_images.get(image) {
                    image_id = Some(id.clone());
                    images.insert(image.to_string(), id.clone());
                } else if !built {
                    if service.get("pull_policy").and_then(Value::as_str) == Some("never") {
                        problems.push(problem("image", Some(name), at("image"), Some("image"), format!("image not on this PC and pull_policy is never: {image}")));
                    } else {
                        match &facts.remote {
                            None => pending.push(format!("image {image} for {name}: not checked (offline)")),
                            Some(remote) => match remote.get(image) {
                                Some(Some(mb)) => pull_mb += mb,
                                _ => problems.push(problem("image", Some(name), at("image"), Some("image"), format!("image unavailable: {image}"))),
                            },
                        }
                    }
                }
            }
            None => {}
        }

        for port in service.get("ports").and_then(Value::as_array).into_iter().flatten() {
            let target = port.get("target").map(|t| t.to_string()).unwrap_or_default();
            let published = match port.get("published") {
                Some(Value::String(s)) => s.parse::<u16>().ok().or(if s.is_empty() { None } else { Some(0) }),
                Some(Value::Number(n)) => n.as_u64().and_then(|n| u16::try_from(n).ok()).or(Some(0)),
                _ => None,
            };
            match published {
                None => ports.push(format!("127.0.0.1:auto -> {name}:{target}")),
                Some(0) => problems.push(problem("invalid", Some(name), at("ports"), Some("ports"), "published port is not a single port number".into())),
                Some(p) => {
                    ports.push(format!("127.0.0.1:{p} -> {name}:{target}"));
                    let clash = if let Some(other) = seen_ports.get(&p) {
                        Some(format!("port {p} is published by {name} and {other}"))
                    } else if let Some(holder) = facts.ports_taken.get(&p) {
                        Some(format!("port {p} is in use by {holder}"))
                    } else if !own_ports.contains(&p) && !port_free(p) {
                        Some(format!("port {p} is in use on this PC"))
                    } else {
                        None
                    };
                    if let Some(message) = clash {
                        problems.push(problem("port", Some(name), at("ports"), Some("ports"), message));
                    }
                    seen_ports.insert(p, name.to_string());
                }
            }
        }

        let mounts = service.get("volumes").and_then(Value::as_array).into_iter().flatten().map(|v| {
            let target = v.get("target").and_then(Value::as_str).unwrap_or_default();
            match v.get("type").and_then(Value::as_str).unwrap_or_default() {
                "volume" => format!("volume {} -> {target}", v.get("source").and_then(Value::as_str).unwrap_or("anonymous")),
                kind => format!("{kind} -> {target}"),
            }
        }).collect();
        let networks = match service.get("networks") {
            Some(Value::Object(nets)) => nets.keys().cloned().collect(),
            _ => vec!["default".to_string()],
        };
        let hash = service_hash(service, image_id.as_deref());
        let action = match facts.current.get(name) {
            None => "create",
            Some(run) if run.hash == hash => "unchanged",
            Some(_) => "replace",
        };
        if action != "unchanged" {
            need_mb += service.get("mem_limit").map(mem_mb).unwrap_or(0);
            need_cpus += service.get("cpus").and_then(|c| c.as_f64().or_else(|| c.as_str()?.parse().ok())).unwrap_or(0.0);
        }
        plans.push(ServicePlan { name: name.to_string(), action, mounts, networks, depends_on, image: image.map(String::from), hash, image_id });
    }
    for name in facts.current.keys().filter(|n| !services.contains_key(*n)) {
        plans.push(ServicePlan { name: name.clone(), action: "stop", mounts: vec![], networks: vec![], depends_on: vec![], image: None, hash: String::new(), image_id: None });
    }

    for (need, free, what) in [(need_mb, facts.free_memory_mb, "memory"), (pull_mb, facts.free_disk_mb, "disk")] {
        if need > free {
            problems.push(problem("shortfall", None, None, None, format!("{what}: {need} MB needed, {free} MB free")));
        }
    }
    if need_cpus > facts.free_cpus {
        problems.push(problem("shortfall", None, None, None, format!("cpus: {need_cpus} needed, {} free", facts.free_cpus)));
    }

    let mut outage: Vec<String> = plans.iter()
        .filter(|p| p.action == "replace" || p.action == "stop")
        .flat_map(|p| services::dependents(model, &p.name))
        .filter(|d| plans.iter().any(|p| p.name == *d && p.action == "unchanged"))
        .collect();
    outage.sort();
    outage.dedup();

    let volumes = model.get("volumes").and_then(Value::as_object).into_iter().flatten()
        .map(|(key, _)| format!("{} {key}", if facts.volumes.contains(key) { "retain" } else { "create" }))
        .collect();

    place(&mut problems, &sources);
    let mut preview = Preview {
        id: None, owner: req.owner.to_string(), project, expires_at: now + PREVIEW_SECONDS, ok: false,
        problems, pending, services: plans, outage, volumes, ports,
    };
    if !preview.problems.is_empty() {
        return preview;
    }
    // The whole project once more: totals (services, ports) only show here.
    let stored = check_compose(model, req.root, req.joined).and_then(|checked| {
        let revision = Revision {
            id: crate::api::uuid4(), owner: req.owner.to_string(), project: preview.project.clone(), created: now,
            expires: preview.expires_at, fingerprint: fingerprint(req)?, images, state: state_hash(facts), checked, applied: None,
        };
        services::save(dir, &revision)?;
        Ok(revision.id)
    });
    match stored {
        Ok(id) => {
            preview.id = Some(id);
            preview.ok = true;
        }
        Err(error) => {
            preview.problems.push(policy_problem(&error, None, &sources));
            place(&mut preview.problems, &sources);
        }
    }
    preview
}

/// Rechecks a preview right before applying it and returns its stored checked spec.
/// Any change since the preview (files, profiles, env, images, running services) needs a new one.
pub fn confirm(dir: &Path, id: &str, req: &Request, facts: &Facts, now: u64) -> Result<Value, String> {
    let mut revision = services::load(dir, id)?;
    if revision.owner != req.owner {
        return Err("this preview belongs to another owner".into());
    }
    if revision.applied.is_some() {
        return Err("this preview was already applied: preview again".into());
    }
    if now > revision.expires {
        return Err("the preview expired: preview again".into());
    }
    if fingerprint(req)? != revision.fingerprint {
        return Err("the compose files, profiles or env changed: preview again".into());
    }
    if state_hash(facts) != revision.state {
        return Err("the running services changed: preview again".into());
    }
    if let Some((image, _)) = revision.images.iter().find(|(image, id)| facts.local_images.get(*image) != Some(*id)) {
        return Err(format!("image {image} changed: preview again"));
    }
    revision.applied = Some(now);
    services::save(dir, &revision)?;
    Ok(revision.checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Shop {
        root: PathBuf,
        dir: PathBuf,
        files: Vec<PathBuf>,
        resolved: Value,
        env: Vec<(String, String)>,
        port: u16,
    }

    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    /// The shop project in a folder with spaces and Unicode, base plus override.
    fn make(tag: &str) -> Shop {
        let root = std::env::temp_dir().join(format!("ducky-preview-{tag}-{}", crate::api::uuid4()));
        let app = root.join("work").join("my shöp app");
        std::fs::create_dir_all(&app).unwrap();
        let port = free_port();
        std::fs::write(app.join("compose.yaml"), format!(r#"name: shop
services:
  web:
    image: nginx:1
    ports: ["{port}:80"]
    depends_on:
      api: {{condition: service_healthy}}
  api:
    image: shop/api:${{API_TAG:-2}}
    environment:
      DB_PASSWORD: ${{DB_PASSWORD}}
      PRICE: "$$5"
    healthcheck: {{test: ["CMD", "true"]}}
    depends_on: [db]
  db:
    image: postgres:16
    volumes: ["orders:/var/lib/postgresql/data"]
  debug:
    image: nginx:1
    profiles: [debug]
volumes:
  orders: {{}}
"#)).unwrap();
        std::fs::write(app.join("override.yaml"), "services:\n  api:\n    environment:\n      GREETING: \"grüß dich\"\n").unwrap();
        let resolved = json!({
            "name": "shop",
            "services": {
                "web": {"image": "nginx:1", "ports": [{"mode": "ingress", "target": 80, "published": port.to_string(), "protocol": "tcp"}],
                        "depends_on": {"api": {"condition": "service_healthy", "required": true}}, "networks": {"default": null}},
                "api": {"image": "shop/api:2", "environment": {"DB_PASSWORD": "s3cret-value", "PRICE": "$5", "GREETING": "grüß dich"},
                        "healthcheck": {"test": ["CMD", "true"]}, "depends_on": {"db": {"condition": "service_started", "required": true}},
                        "networks": {"default": null}},
                "db": {"image": "postgres:16", "volumes": [{"type": "volume", "source": "orders", "target": "/var/lib/postgresql/data", "volume": {}}],
                       "networks": {"default": null}},
            },
            "networks": {"default": {"name": "shop_default"}},
            "volumes": {"orders": {"name": "shop_orders"}},
        });
        Shop {
            dir: root.join("services"),
            files: vec![app.join("compose.yaml"), app.join("override.yaml")],
            root,
            resolved,
            env: vec![("DB_PASSWORD".into(), "s3cret-value".into())],
            port,
        }
    }

    fn facts() -> Facts {
        Facts {
            arch: "amd64".into(),
            local_images: [("nginx:1", "sha256:n"), ("shop/api:2", "sha256:a"), ("postgres:16", "sha256:p")]
                .into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            remote: Some(BTreeMap::new()),
            free_disk_mb: 10_000,
            free_memory_mb: 4096,
            free_cpus: 4.0,
            ..Facts::default()
        }
    }

    fn run(shop: &Shop, facts: &Facts, owner: &str) -> Preview {
        preview(&request(shop, owner), facts, &shop.dir, 1000)
    }

    fn request<'a>(shop: &'a Shop, owner: &'a str) -> Request<'a> {
        Request { owner, root: &shop.root, files: &shop.files, profiles: &[], env: &shop.env, resolved: &shop.resolved, joined: &[] }
    }

    /// Invalid input leaves nothing behind.
    fn untouched(shop: &Shop, p: &Preview) {
        assert!(!p.ok && p.id.is_none(), "{:?}", p.problems);
        assert!(!shop.dir.exists(), "a failed preview wrote a revision");
    }

    fn action(p: &Preview, name: &str) -> &'static str {
        p.services.iter().find(|s| s.name == name).unwrap().action
    }

    #[test]
    fn a_clean_project_previews_creates_and_never_shows_values() {
        let shop = make("clean");
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert!(p.pending.is_empty());
        for name in ["web", "api", "db"] {
            assert_eq!(action(&p, name), "create");
        }
        assert_eq!(p.volumes, ["create orders"]);
        assert_eq!(p.ports, [format!("127.0.0.1:{} -> web:80", shop.port)]);
        let db = p.services.iter().find(|s| s.name == "db").unwrap();
        assert_eq!(db.mounts, ["volume orders -> /var/lib/postgresql/data"]);
        assert_eq!(p.services.iter().find(|s| s.name == "web").unwrap().depends_on, ["api"]);
        assert_eq!(db.image.as_deref(), Some("postgres:16"), "the plan names the image each service runs");
        let shown = result(&p).to_string();
        assert!(!shown.contains("s3cret-value") && !shown.contains("grüß"), "{shown}");
        assert!(shop.dir.join(format!("{}.json", p.id.as_ref().unwrap())).exists());
    }

    #[test]
    fn the_shop_replaces_api_keeps_web_and_db_and_retains_orders() {
        let shop = make("replace");
        let first = run(&shop, &facts(), "chat-1");
        let mut f = facts();
        for plan in &first.services {
            let hash = if plan.name == "api" { "older".to_string() } else { plan.hash.clone() };
            f.current.insert(plan.name.clone(), Running { hash, image_id: plan.image_id.clone(), ports: vec![] });
        }
        f.current.insert("legacy".into(), Running::default());
        f.volumes.insert("orders".into());
        let p = run(&shop, &f, "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert_eq!(action(&p, "api"), "replace");
        assert_eq!(action(&p, "web"), "unchanged");
        assert_eq!(action(&p, "db"), "unchanged");
        assert_eq!(action(&p, "legacy"), "stop");
        assert_eq!(p.volumes, ["retain orders"]);
        assert_eq!(p.outage, ["web"], "web waits on the replaced api");
        // A new image is a replacement too.
        f.local_images.insert("postgres:16".into(), "sha256:p2".into());
        assert_eq!(action(&run(&shop, &f, "chat-1"), "db"), "replace");
    }

    #[test]
    fn a_port_conflict_names_the_service_and_the_port() {
        let shop = make("port");
        let _held = TcpListener::bind(("127.0.0.1", shop.port)).unwrap();
        let p = run(&shop, &facts(), "chat-1");
        let port = p.problems.iter().find(|x| x.kind == "port").expect("port problem");
        assert_eq!(port.service.as_deref(), Some("web"));
        assert_eq!(port.file.as_deref(), Some("work/my shöp app/compose.yaml"));
        assert_eq!(port.line, Some(5), "the web service's ports line");
        assert!(port.message.contains(&shop.port.to_string()));
        untouched(&shop, &p);

        let shop = make("taken");
        let mut f = facts();
        f.ports_taken.insert(shop.port, "chat-2's blog".into());
        let p = run(&shop, &f, "chat-1");
        assert!(p.problems.iter().any(|x| x.kind == "port" && x.message.contains("chat-2's blog")));
        untouched(&shop, &p);
    }

    #[test]
    fn a_missing_value_is_invalid_with_its_file_and_field() {
        let mut shop = make("missing");
        shop.env.clear();
        let p = run(&shop, &facts(), "chat-1");
        assert_eq!(p.problems, [Problem {
            kind: "invalid", service: Some("api".into()), file: Some("work/my shöp app/compose.yaml".into()),
            field: Some("services.api.environment.DB_PASSWORD".into()), message: "missing value for DB_PASSWORD".into(), line: Some(11),
        }], "defaults (API_TAG) and $$ escapes are fine");
        untouched(&shop, &p);
    }

    #[test]
    fn a_problem_points_at_the_line_of_its_field_and_list_items_count_by_dash() {
        let text = "services:\n  web:\n    ports:\n    - \"80:80\"\n    - target: 443\n      published: 8443\n  api:\n    image: x\n";
        assert_eq!(line_of(text, &["services", "web", "ports", "1", "published"]), Some(6));
        assert_eq!(line_of(text, &["services", "web", "ports", "1", "target"]), Some(5), "a key on its own `- ` line");
        assert_eq!(line_of(text, &["services", "api", "image"]), Some(8), "a key of the same name under web is not api's");
        assert_eq!(line_of(text, &["services", "web", "ports", "0", "target"]), Some(4), "item 0 has no target: its own line, never item 1's");
        assert_eq!(line_of(text, &["services", "db"]), Some(1), "a missing service stops at the deepest key found");
        assert_eq!(line_of(text, &["volumes"]), None);
        assert_eq!(error_line("did not find expected key at line 3 column 5"), Some(3));
        assert_eq!(error_line("unexpected end of stream"), None);

        let shop = make("bad-yaml");
        std::fs::write(&shop.files[1], "services:\n  api:\n  image: [\n").unwrap();
        let p = run(&shop, &facts(), "chat-1");
        let bad = p.problems.iter().find(|x| x.message.starts_with("not valid YAML")).expect("yaml problem");
        assert!(bad.line.is_some_and(|l| l >= 3), "the reader's own line: {bad:?}");
        untouched(&shop, &p);
    }

    #[test]
    fn prohibited_keys_are_unsupported_and_unsafe_binds_blocked_without_their_path() {
        let mut shop = make("blocked");
        std::fs::write(&shop.files[1], "services:\n  api:\n    privileged: true\n").unwrap();
        shop.resolved["services"]["api"]["privileged"] = json!(true);
        let outside = std::env::temp_dir().to_string_lossy().into_owned();
        shop.resolved["services"]["db"]["volumes"] = json!([{"type": "bind", "source": outside, "target": "/x"}]);
        let p = run(&shop, &facts(), "chat-1");
        let api = p.problems.iter().find(|x| x.service.as_deref() == Some("api")).unwrap();
        assert_eq!((api.kind, api.field.as_deref(), api.file.as_deref()), ("unsupported", Some("privileged"), Some("work/my shöp app/override.yaml")));
        assert_eq!(api.line, Some(3), "the override's privileged line");
        let db = p.problems.iter().find(|x| x.service.as_deref() == Some("db")).unwrap();
        assert_eq!((db.kind, db.field.as_deref()), ("blocked", Some("volumes")));
        assert!(!db.message.contains(&outside), "{}", db.message);
        untouched(&shop, &p);

        // A safe bind inside the sandbox passes.
        let mut shop = make("safe-bind");
        let data = shop.root.join("work").join("data");
        std::fs::create_dir_all(&data).unwrap();
        shop.resolved["services"]["db"]["volumes"] = json!([{"type": "bind", "source": data.to_string_lossy(), "target": "/data"}]);
        assert!(run(&shop, &facts(), "chat-1").ok);
    }

    #[test]
    fn a_compose_file_outside_the_sandbox_is_blocked() {
        let mut shop = make("outside");
        let other = std::env::temp_dir().join(format!("ducky-other-{}.yaml", crate::api::uuid4()));
        std::fs::write(&other, "services: {}\n").unwrap();
        shop.files.push(other.clone());
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.problems.iter().any(|x| x.kind == "blocked" && x.message == "compose file outside the sandbox"));
        untouched(&shop, &p);
        let _ = std::fs::remove_file(other);
    }

    #[test]
    fn dependencies_platform_images_and_caps_are_checked() {
        let mut shop = make("deps");
        shop.resolved["services"]["api"].as_object_mut().unwrap().remove("healthcheck");
        shop.resolved["services"]["db"]["platform"] = json!("linux/arm64");
        shop.resolved["services"]["api"]["mem_limit"] = json!("8g");
        let mut f = facts();
        f.local_images.remove("nginx:1");
        let p = run(&shop, &f, "chat-1");
        let kinds: BTreeSet<(&str, Option<&str>)> = p.problems.iter().map(|x| (x.kind, x.service.as_deref())).collect();
        assert!(kinds.contains(&("invalid", Some("web"))), "service_healthy without a health check: {:?}", p.problems);
        assert!(kinds.contains(&("platform", Some("db"))));
        assert!(kinds.contains(&("image", Some("web"))), "not local and the registry says unavailable");
        assert!(p.problems.iter().any(|x| x.kind == "shortfall" && x.message.starts_with("memory: 8192 MB needed")));
        untouched(&shop, &p);
    }

    #[test]
    fn offline_marks_image_checks_pending_and_still_previews() {
        let shop = make("offline");
        let mut f = facts();
        f.local_images.remove("postgres:16");
        f.remote = None;
        let p = run(&shop, &f, "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert_eq!(p.pending, ["image postgres:16 for db: not checked (offline)"]);
    }

    #[test]
    fn applying_rechecks_the_binding_and_returns_the_stored_spec() {
        let shop = make("apply");
        let f = facts();
        let id = run(&shop, &f, "chat-1").id.unwrap();
        assert_eq!(confirm(&shop.dir, &id, &request(&shop, "chat-2"), &f, 1001).unwrap_err(), "this preview belongs to another owner");
        assert!(confirm(&shop.dir, &id, &request(&shop, "chat-1"), &f, 1000 + PREVIEW_SECONDS + 1).unwrap_err().contains("expired"));
        let mut moved = f.clone();
        moved.local_images.insert("nginx:1".into(), "sha256:new".into());
        assert!(confirm(&shop.dir, &id, &request(&shop, "chat-1"), &moved, 1001).unwrap_err().contains("nginx:1 changed"));
        let mut running = f.clone();
        running.current.insert("web".into(), Running::default());
        assert!(confirm(&shop.dir, &id, &request(&shop, "chat-1"), &running, 1001).unwrap_err().contains("running services changed"));

        // The stored checked copy comes back, ports pinned to loopback; the source is not reread.
        let mut req = request(&shop, "chat-1");
        let nothing = Value::Null;
        req.resolved = &nothing;
        let checked = confirm(&shop.dir, &id, &req, &f, 1001).unwrap();
        assert_eq!(checked["services"]["web"]["ports"][0]["host_ip"], "127.0.0.1");
        assert!(confirm(&shop.dir, &id, &req, &f, 1002).unwrap_err().contains("already applied"));

        // A changed file needs a new preview.
        let id = run(&shop, &f, "chat-1").id.unwrap();
        std::fs::write(&shop.files[1], "services:\n  api:\n    environment:\n      GREETING: hi\n").unwrap();
        assert!(confirm(&shop.dir, &id, &request(&shop, "chat-1"), &f, 1001).unwrap_err().contains("changed"));
        // So does other env.
        let id = run(&shop, &f, "chat-1").id.unwrap();
        let mut other = shop.env.clone();
        other[0].1 = "rotated".into();
        let req = Request { env: &other, ..request(&shop, "chat-1") };
        assert!(confirm(&shop.dir, &id, &req, &f, 1001).unwrap_err().contains("env changed"));
    }

    #[test]
    fn interpolation_refs_read_defaults_and_escapes() {
        assert_eq!(refs("a ${X} $Y_1 $$Z ${W:-d} ${V-d} ${U:?need} ü${T}"), [
            ("X".to_string(), false), ("Y_1".to_string(), false), ("W".to_string(), true),
            ("V".to_string(), true), ("U".to_string(), false), ("T".to_string(), false),
        ]);
        assert_eq!(mem_mb(&json!("512m")), 512);
        assert_eq!(mem_mb(&json!("1g")), 1024);
        assert_eq!(mem_mb(&json!(1048576)), 1);
    }
}
