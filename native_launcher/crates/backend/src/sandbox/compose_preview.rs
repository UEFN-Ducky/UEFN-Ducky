//! Preview of a Compose project before any service changes (S7.22).
//!
//! The caller asks [`before_compose`] first (it follows `include` and `extends`, so nothing
//! outside the sandbox and no address is ever handed to Compose), resolves the project once
//! with [`compose_args`] (all files in the given order, the env files, the selected profiles)
//! and passes the resolved model with the facts it gathered. The
//! preview checks every service through the S7.4 safe list (stack_check), reads the
//! source files only to name the file and field of a problem, and plans creates,
//! unchanged services, replacements and stops. Nothing runs, pulls or starts here.
//! A clean preview stores a private revision of the checked spec bound to its owner,
//! the file fingerprints, image IDs, current state and a short expiry; `confirm`
//! rechecks that binding and hands back the stored checked spec, never the source.
//! UI and tools both show `result(&preview)`.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::paths::{norm, resolved};
use super::services::{self, Revision};
use super::stack_check::{check_with, files::secret_name, scale, service_keys::drop_dns, Ctx};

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
    /// Env files the person chose beside the project's own `.env`; a later one wins.
    pub env_files: Vec<PathBuf>,
    /// The names (never the values) of the secrets saved in Ducky for this project.
    pub secrets: BTreeSet<String>,
    /// The engine names of the volumes this chat owns: a file may use them as `external`.
    pub own_volumes: Vec<String>,
    /// The project has network rules: its own gate answers names, so a file's `dns` goes.
    pub network_rules: bool,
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
    /// `127.0.0.1:<port> -> <service>:<target>`, `/udp` after it for a udp port. Only ports
    /// this PC reaches; [`Preview::notes`] names the others.
    pub ports: Vec<String>,
    /// What Ducky runs differently from the file, or leaves out, one sentence each.
    pub notes: Vec<String>,
    /// `<service>.<field> from <file>`, for a project of more than one file.
    pub origins: Vec<String>,
    /// The active profiles: the chosen ones, else those the `.env` names.
    pub profiles: Vec<String>,
}

impl Preview {
    /// Files Compose is never asked about: their problems, nothing planned, nothing to apply.
    pub fn refused(owner: &str, project: &str, problems: Vec<Problem>, now: u64) -> Preview {
        Preview {
            id: None, owner: owner.to_string(), project: project.to_string(), expires_at: now, ok: false, problems, pending: Vec::new(), services: Vec::new(),
            outage: Vec::new(), volumes: Vec::new(), ports: Vec::new(), notes: Vec::new(), origins: Vec::new(), profiles: Vec::new(),
        }
    }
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

/// Every file that has a say (included and extended ones, each `.env`), profiles and env,
/// hashed; values never leave the hash.
fn fingerprint(req: &Request, facts: &Facts) -> Result<String, String> {
    let mut problems = Vec::new();
    let scan = scan(req, &facts.env_files, &mut problems);
    if !problems.is_empty() {
        return Err("the compose files changed: preview again".into());
    }
    let mut hash = Sha256::new();
    for (file, body) in &scan.read {
        hash.update(file.to_string_lossy().as_bytes());
        hash.update([0]);
        hash.update(body);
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

/// Variables a file may use, with their values. The values are never shown.
type Env = BTreeMap<String, String>;

struct Source {
    name: String,
    text: String,
    doc: Value,
    known: Env,
    /// Only these services of it count, since others extend them; `None`: the whole file.
    extended: Option<BTreeSet<String>>,
    /// Service -> the file and service it extends.
    extends: BTreeMap<String, (String, String)>,
    /// Where `!override` or `!reset` replaces what earlier files say.
    replaces: BTreeSet<String>,
}

/// A project's files as Compose reads them.
#[derive(Default)]
struct Scan {
    /// In merge order: an included file before the one that includes it.
    sources: Vec<Source>,
    /// Each file read, with its bytes; a `.env` that isn't there is empty.
    read: Vec<(PathBuf, Vec<u8>)>,
    /// What the project's own files may use.
    known: Env,
}

/// Files one project may be made of.
const MAX_FILES: usize = 64;

/// Who names a file: the place a problem with it points at.
struct Asked<'a> {
    file: &'a str,
    service: Option<&'a str>,
    field: String,
}

struct Walk<'a> {
    root: PathBuf,
    scan: Scan,
    seen: BTreeSet<String>,
    whole: BTreeSet<String>,
    extended: BTreeMap<String, BTreeSet<String>>,
    problems: &'a mut Vec<Problem>,
}

impl Walk<'_> {
    fn fail(&mut self, kind: &'static str, asked: Option<&Asked>, name: &str, message: String) {
        let (service, file, field) = match asked {
            Some(a) => (a.service, a.file, Some(a.field.as_str())),
            None => (None, name, None),
        };
        self.problems.push(problem(kind, service, Some(file.to_string()), field, message));
    }

    /// A path written out, of a file on this PC. Compose would fetch an address, and a
    /// variable could hold one.
    fn local(&mut self, text: &str, asked: &Asked) -> bool {
        let address = text.contains("://") || (text.contains('@') && text.contains(':')) || ["oci:", "git@", "github.com/"].iter().any(|p| text.starts_with(p));
        if address {
            self.fail("blocked", Some(asked), "", "a file from an address is not allowed: put it in the project".into());
        } else if text.is_empty() || text.contains('$') {
            self.fail("unsupported", Some(asked), "", "write this path out, without a variable".into());
        } else {
            return true;
        }
        false
    }

    /// The variables of one env file; a missing one is a problem only when it `must` be there.
    fn env_file(&mut self, path: &Path, must: bool, asked: Option<&Asked>) -> Env {
        let real = norm(path);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !real.starts_with(&self.root) {
            self.fail("blocked", asked, &name, "env file outside the sandbox".into());
            return Env::new();
        }
        let body = std::fs::read(&real);
        if must && body.is_err() {
            self.fail("invalid", asked, &name, "cannot read the env file".into());
        }
        let body = body.unwrap_or_default();
        let env = env_pairs(&String::from_utf8_lossy(&body));
        self.scan.read.push((real, body));
        env
    }

    /// Reads `real` and every file it includes or extends. `dir` is where its relative paths
    /// start, `service` the one service another file extends. Its name in the sandbox.
    fn visit(&mut self, real: &Path, dir: &Path, known: &Env, service: Option<&str>, asked: Option<&Asked>) -> Option<String> {
        let Some(name) = name_in(&self.root, real) else {
            let shown = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.fail("blocked", asked, &shown, "compose file outside the sandbox".into());
            return None;
        };
        match service {
            Some(service) => {
                self.extended.entry(name.clone()).or_default().insert(service.to_string());
            }
            None => {
                self.whole.insert(name.clone());
            }
        }
        if !self.seen.insert(name.clone()) {
            return Some(name);
        }
        if self.seen.len() > MAX_FILES {
            self.fail("unsupported", asked, &name, format!("a project of more than {MAX_FILES} files is not allowed"));
            return None;
        }
        let Ok(text) = std::fs::read_to_string(real) else {
            self.fail("invalid", asked, &name, "cannot read the compose file".into());
            return None;
        };
        self.scan.read.push((real.to_path_buf(), text.clone().into_bytes()));
        let mut replaces = BTreeSet::new();
        let doc = match serde_norway::from_str::<serde_norway::Value>(&text) {
            Ok(mut yaml) => {
                let _ = yaml.apply_merge(); // a bad `<<` stays as it is; Compose says it
                plain(yaml, "", &mut replaces)
            }
            Err(error) => {
                let error = error.to_string();
                let mut bad = problem("invalid", None, Some(name), None, format!("not valid YAML: {error}"));
                bad.line = error_line(&error);
                self.problems.push(bad);
                return None;
            }
        };
        for (i, entry) in doc.get("include").and_then(Value::as_array).into_iter().flatten().enumerate() {
            self.include(entry, dir, known, &Asked { file: &name, service: None, field: format!("include.{i}") });
        }
        let mut extends = BTreeMap::new();
        // Every service, also of a file only one service is taken from: Compose loads it whole.
        for (service, def) in doc.get("services").and_then(Value::as_object).into_iter().flatten() {
            let Some(from) = def.get("extends").filter(|e| !e.is_null()) else { continue };
            let target = from.as_str().or_else(|| from.get("service")?.as_str()).unwrap_or_default();
            let asked = Asked { file: &name, service: Some(service.as_str()), field: "extends".into() };
            let file = match from.get("file").and_then(Value::as_str) {
                None => Some(name.clone()),
                Some(path) if self.local(path, &asked) => {
                    let path = norm(&dir.join(path));
                    let home = path.parent().unwrap_or(dir).to_path_buf();
                    self.visit(&path, &home, known, Some(target), Some(&asked))
                }
                Some(_) => None,
            };
            if let Some(file) = file {
                extends.insert(service.clone(), (file, target.to_string()));
            }
        }
        self.scan.sources.push(Source { name: name.clone(), text, doc, known: known.clone(), extended: None, extends, replaces });
        Some(name)
    }

    /// One entry of `include`: its files count from their own folder and have their own
    /// `.env`, whose values the project's own win over.
    fn include(&mut self, entry: &Value, dir: &Path, known: &Env, asked: &Asked) {
        let texts = |value: Option<&Value>| -> Vec<String> {
            match value {
                Some(Value::String(one)) => vec![one.clone()],
                Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).map(String::from).collect(),
                _ => Vec::new(),
            }
        };
        let paths = texts(entry.get("path").or(Some(entry)));
        let (envs, home) = (texts(entry.get("env_file")), texts(entry.get("project_directory")));
        if paths.is_empty() {
            return self.fail("invalid", Some(asked), "", "include names no file".into());
        }
        if !paths.iter().chain(&envs).chain(&home).all(|text| self.local(text, asked)) {
            return;
        }
        let files: Vec<PathBuf> = paths.iter().map(|path| norm(&dir.join(path))).collect();
        let home = match home.first() {
            Some(home) => norm(&dir.join(home)),
            None => files[0].parent().unwrap_or(dir).to_path_buf(),
        };
        if !home.starts_with(&self.root) {
            return self.fail("blocked", Some(asked), "", "compose file outside the sandbox".into());
        }
        let mut own = Env::new();
        if envs.is_empty() {
            own = self.env_file(&home.join(".env"), false, Some(asked));
        }
        for file in &envs {
            own.extend(self.env_file(&dir.join(file), true, Some(asked)));
        }
        own.extend(known.clone());
        for file in &files {
            self.visit(file, &home, &own, None, Some(asked));
        }
    }
}

/// `real` as a path in the sandbox, `/` between its parts; None outside it.
fn name_in(root: &Path, real: &Path) -> Option<String> {
    real.strip_prefix(root).ok().map(|p| p.to_string_lossy().replace('\\', "/"))
}

/// The folder the project's relative paths and its `.env` count from: the first file's.
fn project_dir(req: &Request) -> PathBuf {
    req.files.first().and_then(|file| full(req.root, file).parent().map(Path::to_path_buf)).unwrap_or_else(|| norm(req.root))
}

/// Reads the chosen files and all they include or extend, by path only: Compose isn't asked.
fn scan(req: &Request, env_files: &[PathBuf], problems: &mut Vec<Problem>) -> Scan {
    let mut walk = Walk { root: norm(req.root), scan: Scan::default(), seen: BTreeSet::new(), whole: BTreeSet::new(), extended: BTreeMap::new(), problems };
    let dir = project_dir(req);
    let mut known = walk.env_file(&dir.join(".env"), false, None);
    for file in env_files {
        known.extend(walk.env_file(&full(req.root, file), true, None));
    }
    known.extend(req.env.iter().cloned());
    for file in req.files {
        walk.visit(&full(req.root, file), &dir, &known, None, None);
    }
    let Walk { mut scan, whole, mut extended, .. } = walk;
    for source in scan.sources.iter_mut().filter(|source| !whole.contains(&source.name)) {
        source.extended = extended.remove(&source.name);
    }
    scan.known = known;
    scan
}

/// What must be settled before Compose reads these files: every included and extended file
/// is one in the sandbox, none comes from an address. Empty: Compose may run.
pub fn before_compose(req: &Request, env_files: &[PathBuf]) -> Vec<Problem> {
    let mut problems = Vec::new();
    let scan = scan(req, env_files, &mut problems);
    place(&mut problems, &scan.sources);
    problems
}

/// Compose's arguments for exactly this project, run in the first file's folder. Every file
/// is named, so Compose neither searches parent folders nor follows `COMPOSE_FILE`.
pub fn compose_args(req: &Request, project: &str, env_files: &[PathBuf]) -> Vec<String> {
    let real = |file: &Path| resolved(&if file.is_absolute() { file.to_path_buf() } else { req.root.join(file) });
    let dir = req.files.first().and_then(|file| real(file).parent().map(Path::to_path_buf)).unwrap_or_else(|| resolved(req.root));
    let mut args = vec!["-p".to_string(), project.to_string()];
    for file in req.files {
        args.extend(["-f".to_string(), relative(&real(file), &dir)]);
    }
    let own = dir.join(".env");
    for file in own.is_file().then_some(own).into_iter().chain(env_files.iter().map(|file| real(file))) {
        args.extend(["--env-file".to_string(), relative(&file, &dir)]);
    }
    for profile in req.profiles {
        args.extend(["--profile".to_string(), profile.clone()]);
    }
    args.extend(["config", "--format", "json"].map(String::from));
    args
}

/// `path` as seen from `dir`, with `/`.
fn relative(path: &Path, dir: &Path) -> String {
    let (path, dir): (Vec<_>, Vec<_>) = (path.components().collect(), dir.components().collect());
    let same = path.iter().zip(&dir).take_while(|(a, b)| a == b).count();
    let mut parts = vec!["..".to_string(); dir.len() - same];
    parts.extend(path[same..].iter().map(|part| part.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

/// `NAME=value` lines of an env file, as far as a preview needs them.
fn env_pairs(text: &str) -> Env {
    let line = |line: &str| {
        let line = line.trim();
        let (name, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || name.starts_with('#') {
            return None;
        }
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default(),
            Some('#') => "",
            _ => value.split(" #").next().unwrap_or_default().trim_end(),
        };
        Some((name.to_string(), value.to_string()))
    };
    text.trim_start_matches('\u{feff}').lines().filter_map(line).collect()
}

/// The files `COMPOSE_FILE` names.
fn compose_file(env: &Env) -> Vec<String> {
    let list = env.get("COMPOSE_FILE").map(String::as_str).unwrap_or_default();
    let own = env.get("COMPOSE_PATH_SEPARATOR").filter(|s| !s.is_empty());
    let parts: Vec<&str> = match own {
        Some(separator) => list.split(separator.as_str()).collect(),
        // `;` on Windows, `:` elsewhere: a repo's file may come from either.
        None => list.split([';', ':']).collect(),
    };
    parts.into_iter().map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect()
}

/// A YAML value without its tags; `replaces` learns where `!override` and `!reset` stood.
fn plain(value: serde_norway::Value, at: &str, replaces: &mut BTreeSet<String>) -> Value {
    use serde_norway::Value as Yaml;
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(yes) => yes.into(),
        Yaml::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(n), ..) => n.into(),
            (_, Some(n), _) => n.into(),
            (.., n) => n.map_or(Value::Null, Value::from),
        },
        Yaml::String(text) => text.into(),
        Yaml::Sequence(items) => Value::Array(items.into_iter().enumerate().map(|(i, item)| plain(item, &join(at, &i.to_string()), replaces)).collect()),
        Yaml::Mapping(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let key = match plain(key, at, replaces) {
                    Value::String(key) => key,
                    other => other.to_string(),
                };
                let item = plain(item, &join(at, &key), replaces);
                out.insert(key, item);
            }
            Value::Object(out)
        }
        Yaml::Tagged(tagged) => {
            let tag = tagged.tag.to_string();
            let tag = tag.trim_start_matches('!');
            if tag == "reset" || tag == "override" {
                replaces.insert(at.to_string());
            }
            if tag == "reset" { Value::Null } else { plain(tagged.value, at, replaces) }
        }
    }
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

/// The variables a string needs and doesn't get, each way Compose writes them
/// (`$A`, `${A}`, `${A:-b}`, `${A-b}`, `${A:+b}`, `${A:?why}`, one inside another):
/// (name, set but empty).
fn holes(text: &str, known: &Env, out: &mut Vec<(String, bool)>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'$') => i += 2,
            Some(b'{') => {
                let (mut end, mut depth) = (i + 2, 1);
                while end < bytes.len() {
                    match bytes[end] {
                        b'{' if bytes[end - 1] == b'$' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                    end += 1;
                }
                let inner = &text[i + 2..end];
                let cut = inner.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(inner.len());
                let (name, op) = inner.split_at(cut);
                let value = known.get(name);
                let empty = value.is_some_and(String::is_empty);
                if let Some(rest) = op.strip_prefix(":-") {
                    if value.is_none() || empty {
                        holes(rest, known, out);
                    }
                } else if let Some(rest) = op.strip_prefix('-') {
                    if value.is_none() {
                        holes(rest, known, out);
                    }
                } else if let Some(rest) = op.strip_prefix(":+").or_else(|| op.strip_prefix('+')) {
                    if value.is_some() {
                        holes(rest, known, out);
                    }
                } else if value.is_none() || (empty && op.starts_with(":?")) {
                    out.push((name.to_string(), false));
                } else if empty {
                    out.push((name.to_string(), true));
                }
                i = end + 1;
            }
            Some(c) if c.is_ascii_alphabetic() || *c == b'_' => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                match known.get(&text[i + 1..j]) {
                    None => out.push((text[i + 1..j].to_string(), false)),
                    Some(value) if value.is_empty() => out.push((text[i + 1..j].to_string(), true)),
                    Some(_) => {}
                }
                i = j;
            }
            _ => i += 1,
        }
    }
}

/// A variable without a value is a problem; one that is set but empty is a note.
fn missing_values(source: &Source, problems: &mut Vec<Problem>, notes: &mut Vec<String>) {
    fn walk(node: &Value, at: &str, source: &Source, problems: &mut Vec<Problem>, notes: &mut Vec<String>) {
        match node {
            Value::String(text) => {
                let mut found = Vec::new();
                holes(text, &source.known, &mut found);
                for (name, empty) in found {
                    if empty {
                        notes.push(format!("{name} is set but empty ({at} in {})", source.name));
                    } else {
                        let service = at.strip_prefix("services.").and_then(|s| s.split('.').next());
                        problems.push(problem("invalid", service, Some(source.name.clone()), Some(at), format!("missing value for {name}")));
                    }
                }
            }
            Value::Object(map) => map.iter().for_each(|(k, v)| walk(v, &join(at, k), source, problems, notes)),
            Value::Array(items) => items.iter().enumerate().for_each(|(i, v)| walk(v, &join(at, &i.to_string()), source, problems, notes)),
            _ => {}
        }
    }
    match &source.extended {
        None => walk(&source.doc, "", source, problems, notes),
        Some(only) => {
            for service in only {
                if let Some(def) = source.doc.get("services").and_then(|s| s.get(service)) {
                    walk(def, &format!("services.{service}"), source, problems, notes);
                }
            }
        }
    }
}

fn join(at: &str, key: &str) -> String {
    if at.is_empty() { key.to_string() } else { format!("{at}.{key}") }
}

/// Adds the files that set `service`'s `key`, as far as `source` goes: what it extends first,
/// then its own value. One value, a command, `!override` and `!reset` replace the earlier ones.
fn set_by(sources: &[Source], source: &Source, service: &str, key: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_FILES {
        return;
    }
    if let Some((file, target)) = source.extends.get(service) {
        if let Some(from) = sources.iter().find(|s| s.name == *file) {
            set_by(sources, from, target, key, depth + 1, out);
        }
    }
    let Some(value) = source.doc.get("services").and_then(|s| s.get(service)?.get(key)) else { return };
    let tagged = source.replaces.contains(&format!("services.{service}.{key}"));
    let merges = (value.is_object() || value.is_array()) && !["command", "entrypoint"].contains(&key);
    if tagged || (!merges && !value.is_null()) {
        out.clear();
    }
    if !value.is_null() && !out.contains(&source.name) {
        out.push(source.name.clone());
    }
}

fn setters(sources: &[Source], service: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for source in sources.iter().filter(|s| s.extended.is_none()) {
        set_by(sources, source, service, key, 0, &mut out);
    }
    out
}

/// The last file (merge order) that sets this field.
fn locate(sources: &[Source], service: Option<&str>, field: &str) -> Option<String> {
    let key = field.split('.').next().unwrap_or(field);
    match service {
        Some(service) => setters(sources, service, key).pop(),
        None => sources.iter().rev().find(|s| s.extended.is_none() && s.doc.get(key).is_some()).map(|s| s.name.clone()),
    }
}

/// `web.ports from compose.override.yaml` for each field a service has.
fn origins(sources: &[Source], services: &serde_json::Map<String, Value>, home: &str) -> Vec<String> {
    if sources.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (name, service) in services {
        for (key, _) in service.as_object().into_iter().flatten().filter(|(_, value)| !value.is_null()) {
            let files: Vec<String> = setters(sources, name, key).iter().map(|file| file.strip_prefix(home).unwrap_or(file).to_string()).collect();
            if !files.is_empty() {
                out.push(format!("{name}.{key} from {}", files.join(" and ")));
            }
        }
    }
    out
}

/// A service as the others see it: its networks, nothing of its own to check.
fn neighbour(service: &Value) -> Value {
    let mut out = serde_json::json!({"image": "neighbour"});
    if service.get("network_mode").and_then(Value::as_str).is_some_and(|mode| mode != "bridge") {
        out["network_mode"] = "none".into();
    } else if let Some(nets) = service.get("networks").and_then(Value::as_object) {
        out["networks"] = nets.keys().map(|net| (net.clone(), Value::Null)).collect::<serde_json::Map<_, _>>().into();
    }
    out
}

/// Keys whose refusal names the bad part: a word of a known list, never a value.
const NAMES_ITS_PART: &[&str] = &["cap_add", "security_opt", "shm_size", "ulimits", "pids_limit", "sysctls", "group_add", "dns", "annotations", "logging"];

/// Turns an S7.4 refusal into a problem. Only key names are echoed: paths and other
/// resolved values stay out of the message.
fn policy_problem(error: &str, service: Option<&str>, sources: &[Source]) -> Problem {
    let (head, tail) = error.split_once(": ").unwrap_or((error, ""));
    let blocked = ["outside the sandbox", "socket, pipe", "network not joined", "reserved label", "custom name", "external volume", "external secret", "external config"];
    let kind = if blocked.iter().any(|b| head.contains(*b)) {
        "blocked"
    } else if head.starts_with("too many") {
        "shortfall"
    } else if head.contains("not allowed") || head.contains("must be long-form") {
        "unsupported"
    } else {
        "invalid"
    };
    let own_key = head.strip_suffix(" not allowed").filter(|key| NAMES_ITS_PART.contains(key));
    let echo = [
        "compose key not allowed", "reserved label not allowed", "external volume not allowed", "too many services", "too many published ports",
        "external secret not allowed", "external config not allowed", "secret not defined", "config not defined", "config text not allowed",
        "link outside the stack not allowed", "link without a common network not allowed", "port protocol not allowed",
    ];
    let fields = [
        ("external secret", "secrets"), ("external config", "configs"), ("link", "links"), ("port protocol", "ports"), ("restart", "restart"), ("build context", "build.context"), ("dockerfile", "build.dockerfile"), ("build", "build"),
        ("healthcheck", "healthcheck"), ("ports", "ports"), ("too many published", "ports"), ("too many services", "services"),
        ("external volume", "volumes"), ("volume", "volumes"), ("secret", "secrets"), ("config", "configs"), ("network", "networks"),
    ];
    let field = if head == "compose key not allowed" || head == "reserved label not allowed" {
        // The key alone: what to do instead may follow it in brackets.
        let key = tail.split(" (").next().unwrap_or(tail);
        Some(key.trim_start_matches(&format!("services.{}.", service.unwrap_or_default())).to_string())
    } else if let Some(key) = own_key {
        Some(key.to_string())
    } else {
        fields.iter().find(|(p, _)| head.starts_with(*p)).map(|(_, f)| f.to_string())
    };
    let file = field.as_deref().and_then(|f| locate(sources, service, f));
    let mut message = if own_key.is_some() || echo.contains(&head) { error.to_string() } else { head.to_string() };
    if head == "compose key not allowed" && [".ipam.", "ipv4_address", "ipv6_address", "link_local_ips"].iter().any(|key| tail.contains(key)) {
        message.push_str(". Ducky's networks get their addresses from the engine: take it out and use the service's name");
    }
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

fn port_free(port: u16, udp: bool) -> bool {
    if udp { UdpSocket::bind(("127.0.0.1", port)).is_ok() } else { TcpListener::bind(("127.0.0.1", port)).is_ok() }
}

/// Whether a published udp port answers at 127.0.0.1 (tried 2026-12-24): never on Windows,
/// where WSL forwards tcp only; on Linux from 1024 on. `None`: any free port.
fn udp_reaches_pc(windows: bool, port: Option<u16>) -> bool {
    !windows && !port.is_some_and(|port| port < 1024)
}

/// Plans and checks one project; stores a revision only when nothing is wrong.
pub fn preview(req: &Request, facts: &Facts, dir: &Path, now: u64) -> Preview {
    let mut problems = Vec::new();
    let mut pending = Vec::new();
    let mut notes = Vec::new();
    let scan = scan(req, &facts.env_files, &mut problems);
    let sources = scan.sources;
    for source in &sources {
        missing_values(source, &mut problems, &mut notes);
    }
    let root = norm(req.root);
    let chosen: Vec<String> = req.files.iter().filter_map(|file| name_in(&root, &full(req.root, file))).collect();
    let home = chosen.first().and_then(|file| file.rsplit_once('/')).map(|(dir, _)| format!("{dir}/")).unwrap_or_default();
    let folder = project_dir(req);
    let unread: Vec<String> = compose_file(&scan.known).into_iter().filter(|file| !name_in(&root, &norm(&folder.join(file))).is_some_and(|name| chosen.contains(&name))).collect();
    if !unread.is_empty() {
        notes.push(format!("COMPOSE_FILE in .env also names {}: not read. Choose it to use it.", unread.join(", ")));
    }
    let mut profiles = req.profiles.to_vec();
    if profiles.is_empty() {
        let named = scan.known.get("COMPOSE_PROFILES").map(String::as_str).unwrap_or_default();
        profiles = named.split(',').map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect();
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

    // S7.4 safe list: the project's own definitions first, then each service on its own. The
    // others stand beside it by name: a link or `network_mode: service:db` needs them.
    let ctx = Ctx { root: req.root, joined: req.joined, volumes: &facts.own_volumes };
    let mut frame = model.clone();
    if frame.is_object() {
        frame["services"] = services.iter().map(|(name, service)| (name.clone(), neighbour(service))).collect::<serde_json::Map<_, _>>().into();
    }
    // Each service as it will run: its limits and its number of copies stand there.
    let mut sized: BTreeMap<&str, Value> = BTreeMap::new();
    match check_with(&frame, &ctx) {
        Err(error) => problems.push(policy_problem(&error, None, &sources)),
        Ok(_) => {
            for (name, service) in services {
                let mut one = frame.clone();
                one["services"][name] = service.clone();
                match check_with(&one, &ctx) {
                    Err(error) => problems.push(policy_problem(&error, Some(name.as_str()), &sources)),
                    Ok((mut checked, _)) => {
                        sized.insert(name, checked["services"][name].take());
                    }
                }
            }
        }
    }
    for top in ["secrets", "configs"] {
        for (key, def) in model.get(top).and_then(Value::as_object).into_iter().flatten() {
            let Some(name) = def.get("environment").and_then(Value::as_str).map(secret_name) else { continue };
            if !facts.secrets.contains(name) {
                problems.push(problem("invalid", None, locate(&sources, None, top), Some(&format!("{top}.{key}.environment")),
                    format!("save a secret named {name} in Ducky first: a variable of this PC is never used")));
            }
        }
    }

    let own_ports: BTreeSet<u16> = facts.current.values().flat_map(|r| r.ports.iter().copied()).collect();
    // The same number as tcp and as udp is two ports.
    let mut seen_ports: BTreeMap<(u16, bool), String> = BTreeMap::new();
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
            let udp = port.get("protocol").and_then(Value::as_str) == Some("udp");
            let kind = if udp { "/udp" } else { "" };
            let reaches = !udp || udp_reaches_pc(cfg!(windows), published);
            if !reaches && published != Some(0) {
                notes.push(format!("{name}: port {target}/udp works between services, not from this PC"));
            }
            match published {
                None if reaches => ports.push(format!("127.0.0.1:auto -> {name}:{target}{kind}")),
                None => {}
                Some(0) => problems.push(problem("invalid", Some(name), at("ports"), Some("ports"), "published port is not a single port number".into())),
                Some(p) => {
                    if reaches {
                        ports.push(format!("127.0.0.1:{p} -> {name}:{target}{kind}"));
                    }
                    let clash = if let Some(other) = seen_ports.get(&(p, udp)) {
                        Some(format!("port {p}{kind} is published by {name} and {other}"))
                    } else if let Some(holder) = facts.ports_taken.get(&p).filter(|_| !udp) {
                        Some(format!("port {p} is in use by {holder}"))
                    } else if reaches && !own_ports.contains(&p) && !port_free(p, udp) {
                        Some(format!("port {p}{kind} is in use on this PC"))
                    } else {
                        None
                    };
                    if let Some(message) = clash {
                        problems.push(problem("port", Some(name), at("ports"), Some("ports"), message));
                    }
                    seen_ports.insert((p, udp), name.to_string());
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
        let networks = match (service.get("networks"), service.get("network_mode").and_then(Value::as_str)) {
            (Some(Value::Object(nets)), _) => nets.keys().cloned().collect(),
            (_, Some(mode)) if mode != "bridge" => vec![mode.to_string()],
            _ => vec!["default".to_string()],
        };
        let hash = service_hash(service, image_id.as_deref());
        let action = match facts.current.get(name) {
            None => "create",
            Some(run) if run.hash == hash => "unchanged",
            Some(_) => "replace",
        };
        if action != "unchanged" {
            let runs = sized.get(name).unwrap_or(service);
            let copies = scale::copies(runs);
            need_mb += runs.get("mem_limit").map(mem_mb).unwrap_or(0) * copies;
            need_cpus += runs.get("cpus").and_then(|c| c.as_f64().or_else(|| c.as_str()?.parse().ok())).unwrap_or(0.0) * copies as f64;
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
        problems, pending, services: plans, outage, volumes, ports, notes, origins: origins(&sources, services, &home), profiles,
    };
    if !preview.problems.is_empty() {
        return preview;
    }
    // The whole project once more: totals (services, ports) only show here.
    let stored = check_with(model, &ctx).and_then(|(mut checked, mut said)| {
        if facts.network_rules {
            said.extend(drop_dns(&mut checked));
        }
        let revision = Revision {
            id: crate::api::uuid4(), owner: req.owner.to_string(), project: preview.project.clone(), created: now,
            expires: preview.expires_at, fingerprint: fingerprint(req, facts)?, images, state: state_hash(facts), checked, applied: None,
        };
        services::save(dir, &revision)?;
        Ok((revision.id, said))
    });
    match stored {
        Ok((id, said)) => {
            preview.notes.extend(said);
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
    if fingerprint(req, facts)? != revision.fingerprint {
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
    fn copies_count_for_the_memory_and_the_cores_a_project_needs() {
        let mut shop = make("copies");
        shop.resolved["services"]["api"]["scale"] = json!(3);
        shop.resolved["services"]["api"]["mem_limit"] = json!("512m");
        shop.resolved["services"]["api"]["cpus"] = json!(0.5);
        let tight = Facts { free_memory_mb: 1024, free_cpus: 1.0, ..facts() };
        let p = run(&shop, &tight, "chat-1");
        let short: Vec<&str> = p.problems.iter().filter(|x| x.kind == "shortfall").map(|x| x.message.as_str()).collect();
        assert_eq!(short, ["memory: 1536 MB needed, 1024 MB free", "cpus: 1.5 needed, 1 free"]);
        assert!(run(&shop, &facts(), "chat-1").ok);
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

    /// The shop with these texts as its files, first one first, and `resolved` as given.
    fn shop_of(tag: &str, files: &[(&str, &str)], resolved: Value) -> Shop {
        let mut shop = make(tag);
        let app = shop.files[0].parent().unwrap().to_path_buf();
        shop.files = files.iter().map(|(name, _)| app.join(name)).collect();
        for (name, text) in files {
            put(&app, name, text);
        }
        shop.resolved = resolved;
        shop.env.clear();
        shop
    }

    fn put(app: &Path, name: &str, text: &str) {
        let path = app.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn app(shop: &Shop) -> PathBuf {
        shop.files[0].parent().unwrap().to_path_buf()
    }

    fn one_web(extra: Value) -> Value {
        let mut web = json!({"image": "nginx:1", "networks": {"default": null}});
        for (key, value) in extra.as_object().unwrap() {
            web[key] = value.clone();
        }
        json!({"name": "shop", "services": {"web": web}, "networks": {"default": {"name": "shop_default", "ipam": {}}}})
    }

    const PLAIN: &str = "services:\n  web:\n    image: nginx:1\n";

    #[test]
    fn the_preview_says_what_runs_differently() {
        let mut model = one_web(json!({"restart": "always", "container_name": "my-web", "dns": ["1.1.1.1"]}));
        model["networks"]["default"]["name"] = json!("my-app-net");
        let shop = shop_of("notes", &[("compose.yaml", PLAIN)], model);
        let mut f = facts();
        let p = run(&shop, &f, "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        for part in ["web: restart always runs as 10 tries on failure", "web: container_name", "Name my-app-net not used: Ducky calls it shop_default"] {
            assert!(p.notes.iter().any(|n| n.starts_with(part)), "{part}: {:?}", p.notes);
        }
        assert!(!p.notes.iter().any(|n| n.contains("dns")));
        assert!(result(&p)["notes"].is_array());
        f.network_rules = true;
        let p = run(&shop, &f, "chat-1");
        assert!(p.notes.iter().any(|n| n.starts_with("web: dns not used")), "{:?}", p.notes);
        let stored = confirm(&shop.dir, &p.id.unwrap(), &request(&shop, "chat-1"), &f, 1001).unwrap();
        assert!(stored["services"]["web"].get("dns").is_none());
        assert_eq!(stored["services"]["web"]["restart"], "on-failure:10");
    }

    #[test]
    fn a_refused_key_names_its_part_and_neighbours_count() {
        let shop = shop_of("part", &[("compose.yaml", "services:\n  web:\n    image: nginx:1\n    cap_add: [NET_ADMIN]\n")], one_web(json!({"cap_add": ["NET_ADMIN"]})));
        let p = run(&shop, &facts(), "chat-1");
        let bad = &p.problems[0];
        assert_eq!((bad.kind, bad.field.as_deref(), bad.line), ("unsupported", Some("cap_add"), Some(4)));
        assert!(bad.message.starts_with("cap_add not allowed: NET_ADMIN"), "{}", bad.message);
        // What to do instead stands in the message, never in the field.
        let shop = shop_of("instead", &[("compose.yaml", "services:\n  web:\n    image: nginx:1\n    umask: 0027\n")], one_web(json!({"umask": 23})));
        let p = run(&shop, &facts(), "chat-1");
        let bad = &p.problems[0];
        assert_eq!((bad.kind, bad.field.as_deref(), bad.line), ("unsupported", Some("umask"), Some(4)));
        assert!(bad.message.contains("set it in the command"), "{}", bad.message);
        // A link and `service:` name another service of the same project.
        let mut model = one_web(json!({"links": ["db:database"]}));
        model["services"]["db"] = json!({"image": "postgres:16", "networks": {"default": null}});
        model["services"]["side"] = json!({"image": "nginx:1", "network_mode": "service:db"});
        let shop = shop_of("neighbours", &[("compose.yaml", PLAIN)], model);
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert_eq!(p.services.iter().find(|s| s.name == "side").unwrap().networks, ["service:db"]);
    }

    fn published(port: u16, protocol: &str) -> Value {
        json!({"mode": "ingress", "target": 53, "published": port.to_string(), "protocol": protocol})
    }

    #[test]
    fn udp_and_tcp_on_one_number_are_two_ports() {
        let port = free_port();
        let shop = shop_of("udp-tcp", &[("compose.yaml", PLAIN)], one_web(json!({"ports": [published(port, "udp"), published(port, "tcp")]})));
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert!(p.ports.contains(&format!("127.0.0.1:{port} -> web:53")), "{:?}", p.ports);
        assert_eq!(p.ports.contains(&format!("127.0.0.1:{port} -> web:53/udp")), !cfg!(windows), "{:?}", p.ports);
        // Twice the same one is a clash.
        let shop = shop_of("udp-twice", &[("compose.yaml", PLAIN)], one_web(json!({"ports": [published(port, "udp"), published(port, "udp")]})));
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.problems.iter().any(|x| x.kind == "port" && x.message.contains(&format!("{port}/udp"))), "{:?}", p.problems);
    }

    #[test]
    fn the_preview_names_an_unreachable_udp_port() {
        assert!(!udp_reaches_pc(true, Some(5353)) && !udp_reaches_pc(true, None));
        assert!(!udp_reaches_pc(false, Some(53)) && udp_reaches_pc(false, Some(5353)) && udp_reaches_pc(false, None));
        // 53 is out of reach on each system, and the service starts all the same.
        let shop = shop_of("udp-53", &[("compose.yaml", PLAIN)], one_web(json!({"ports": [published(53, "udp")]})));
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert!(p.notes.contains(&"web: port 53/udp works between services, not from this PC".to_string()), "{:?}", p.notes);
        assert!(p.ports.is_empty(), "{:?}", p.ports);
    }

    #[test]
    fn a_secret_that_is_not_saved_is_asked_for_by_name() {
        let mut model = one_web(json!({"secrets": [{"source": "tok", "target": "/run/secrets/tok"}]}));
        model["secrets"] = json!({"tok": {"name": "shop_tok", "environment": "MY_TOKEN"}});
        let text = "services:\n  web:\n    image: nginx:1\n    secrets: [tok]\nsecrets:\n  tok:\n    environment: MY_TOKEN\n";
        let shop = shop_of("secret", &[("compose.yaml", text)], model);
        let p = run(&shop, &facts(), "chat-1");
        assert_eq!(p.problems.len(), 1, "{:?}", p.problems);
        assert!(p.problems[0].message.contains("MY_TOKEN"));
        assert_eq!(p.problems[0].line, Some(7));
        untouched(&shop, &p);
        let f = Facts { secrets: ["MY_TOKEN".to_string()].into(), ..facts() };
        assert!(run(&shop, &f, "chat-1").ok);
    }

    #[test]
    fn the_override_wins_in_the_preview() {
        let base = "services:\n  web:\n    image: nginx:1\n    command: [a]\n    ports: [\"8080:80\"]\n    environment: {A: x}\n";
        let over = "services:\n  web:\n    command: !reset null\n    ports: !override [\"0:80\"]\n    environment: {B: y}\n";
        // As Compose merged the two: the base's port is gone.
        let model = one_web(json!({"command": null, "environment": {"A": "x", "B": "y"}, "ports": [{"mode": "ingress", "target": 80, "protocol": "tcp"}]}));
        let shop = shop_of("override", &[("compose.yaml", base), ("compose.override.yaml", over)], model);
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert_eq!(p.ports, ["127.0.0.1:auto -> web:80"]);
        for origin in ["web.ports from compose.override.yaml", "web.image from compose.yaml", "web.environment from compose.yaml and compose.override.yaml"] {
            assert!(p.origins.iter().any(|o| o == origin), "{origin}: {:?}", p.origins);
        }
        assert!(!p.origins.iter().any(|o| o.starts_with("web.command")), "reset: {:?}", p.origins);

        // Compose gets every file by name, in order, and the env files.
        put(&app(&shop), ".env", "A=1\n");
        put(&app(&shop), "env/more.env", "B=2\n");
        let profiles = ["debug".to_string()];
        let req = Request { profiles: &profiles, ..request(&shop, "chat-1") };
        assert_eq!(compose_args(&req, "shop", &[app(&shop).join("env/more.env")]), [
            "-p", "shop", "-f", "compose.yaml", "-f", "compose.override.yaml", "--env-file", ".env", "--env-file", "env/more.env", "--profile", "debug",
            "config", "--format", "json",
        ]);
    }

    #[test]
    fn a_changed_included_file_or_env_file_needs_a_new_preview() {
        let shop = shop_of("inc-print", &[("compose.yaml", "include: [sub/more.yaml]\nservices:\n  web:\n    image: nginx:1\n")], one_web(json!({})));
        put(&app(&shop), "sub/more.yaml", "services: {}\n");
        for (name, text) in [("sub/more.yaml", "services: {}\n# more\n"), ("sub/.env", "X=1\n"), (".env", "Y=1\n")] {
            let p = run(&shop, &facts(), "chat-1");
            let id = p.id.unwrap_or_else(|| panic!("{:?}", p.problems));
            put(&app(&shop), name, text);
            assert!(confirm(&shop.dir, &id, &request(&shop, "chat-1"), &facts(), 1001).unwrap_err().contains("changed"), "{name}");
        }
    }

    /// `before_compose`'s one problem for these files: (kind, field, file).
    fn stopped(shop: &Shop) -> (String, String, String) {
        let all = before_compose(&request(shop, "chat-1"), &[]);
        assert_eq!(all.len(), 1, "{all:?}");
        assert!(!run(shop, &facts(), "chat-1").ok, "the preview refuses it as well");
        (all[0].kind.into(), all[0].field.clone().unwrap_or_default(), all[0].file.clone().unwrap_or_default())
    }

    #[test]
    fn an_include_outside_is_refused() {
        let outside = std::env::temp_dir().join(format!("ducky-other-{}.yaml", crate::api::uuid4()));
        std::fs::write(&outside, "services: {}\n").unwrap();
        let absolute = outside.to_string_lossy().replace('\\', "/");
        for entry in [format!("'{absolute}'"), "../../../elsewhere.yaml".to_string(), format!("{{path: ok.yaml, env_file: '{absolute}'}}"), "{path: ok.yaml, project_directory: ../../..}".to_string()] {
            let shop = shop_of("inc-out", &[("compose.yaml", format!("include:\n  - {entry}\nservices:\n  web:\n    image: nginx:1\n").as_str())], one_web(json!({})));
            put(&app(&shop), "ok.yaml", "services: {}\n");
            let (kind, field, file) = stopped(&shop);
            assert_eq!((kind.as_str(), field.as_str()), ("blocked", "include.0"), "{entry}");
            assert!(file.ends_with("compose.yaml"));
        }
        let _ = std::fs::remove_file(outside);
    }

    #[test]
    fn an_include_inside_an_include_is_checked() {
        let shop = shop_of("inc-deep", &[("compose.yaml", "include: [a/one.yaml]\nservices:\n  web:\n    image: nginx:1\n")], one_web(json!({})));
        // Its paths count from its own folder: `two.yaml` is `a/two.yaml`.
        put(&app(&shop), "a/one.yaml", "include: [two.yaml]\n");
        put(&app(&shop), "a/two.yaml", "include: [one.yaml]\n");
        assert!(before_compose(&request(&shop, "chat-1"), &[]).is_empty(), "a circle ends");
        put(&app(&shop), "a/two.yaml", "include: [../../../../x.yaml]\n");
        let (kind, field, file) = stopped(&shop);
        assert_eq!((kind.as_str(), field.as_str()), ("blocked", "include.0"));
        assert!(file.ends_with("a/two.yaml"), "{file}");
    }

    #[test]
    fn an_extends_outside_is_refused() {
        let text = |file: &str| format!("services:\n  web:\n    image: nginx:1\n    extends: {{file: '{file}', service: thing}}\n");
        let shop = shop_of("ext-out", &[("compose.yaml", text("../../../x.yaml").as_str())], one_web(json!({})));
        assert_eq!(stopped(&shop).1, "extends");
        // Through a file that is fine itself, in a service nobody asked for.
        let shop = shop_of("ext-deep", &[("compose.yaml", text("common.yaml").as_str())], one_web(json!({"read_only": true})));
        put(&app(&shop), "common.yaml", "services:\n  thing:\n    read_only: true\n  other:\n    image: $NOT_NEEDED\n    extends: {file: 'https://example.org/x.git', service: y}\n");
        let (kind, _, file) = stopped(&shop);
        assert!(kind == "blocked" && file.ends_with("common.yaml"), "{kind} {file}");
        put(&app(&shop), "common.yaml", "services:\n  thing:\n    read_only: true\n  other:\n    image: $NOT_NEEDED\n");
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert!(p.origins.contains(&"web.read_only from common.yaml".to_string()), "{:?}", p.origins);
    }

    #[test]
    fn a_remote_include_is_refused_before_compose_runs() {
        for address in ["oci://docker.io/x/y:latest", "https://github.com/x/y.git", "git@github.com:x/y.git", "github.com/x/y", "ssh://git@host/x.git", "${WHERE}"] {
            let shop = shop_of("inc-remote", &[("compose.yaml", format!("include:\n  - path: '{address}'\nservices:\n  web:\n    image: nginx:1\n").as_str())], one_web(json!({})));
            put(&app(&shop), ".env", "WHERE=oci://docker.io/x/y\n");
            let all = before_compose(&request(&shop, "chat-1"), &[]);
            assert_eq!(all.len(), 1, "{address}: {all:?}");
            assert!(!all[0].message.contains("docker.io") && !all[0].message.contains("github"), "an address can hold a token");
        }
    }

    #[test]
    fn compose_file_in_env_is_shown_not_loaded_unseen() {
        let shop = shop_of("compose-file", &[("compose.yaml", PLAIN)], one_web(json!({})));
        put(&app(&shop), ".env", "COMPOSE_FILE=compose.yaml:prod.yaml\nCOMPOSE_PROFILES=a, b\n");
        put(&app(&shop), "prod.yaml", "services:\n  web:\n    privileged: true\n");
        let p = run(&shop, &facts(), "chat-1");
        assert!(p.ok, "{:?}", p.problems);
        assert!(p.notes.iter().any(|n| n.starts_with("COMPOSE_FILE in .env also names prod.yaml")), "{:?}", p.notes);
        assert_eq!(p.profiles, ["a", "b"]);
        assert!(!compose_args(&request(&shop, "chat-1"), "shop", &[]).iter().any(|arg| arg.contains("prod")));
    }

    #[test]
    fn an_unset_variable_is_named() {
        let text = "include: [sub/more.yaml]\nservices:\n  web:\n    image: nginx:${TAG}\n    hostname: ${NAME:-${OTHER}}\n    user: ${EMPTY}\n";
        let shop = shop_of("unset", &[("compose.yaml", text)], one_web(json!({})));
        put(&app(&shop), ".env", "TAG=s3cret-tag\nEMPTY=\n");
        put(&app(&shop), "sub/more.yaml", "services:\n  extra:\n    image: nginx:$TAG\n    user: ${ONLY_HERE}\n");
        put(&app(&shop), "sub/.env", "ONLY_HERE=1\n");
        let p = run(&shop, &facts(), "chat-1");
        assert_eq!(p.problems.iter().map(|x| x.message.as_str()).collect::<Vec<_>>(), ["missing value for OTHER"], "an included file has its own .env");
        assert_eq!(p.problems[0].line, Some(5));
        assert!(p.notes.iter().any(|n| n.starts_with("EMPTY is set but empty")), "{:?}", p.notes);
        assert!(!result(&p).to_string().contains("s3cret-tag"));
        // A second env file the person chose counts too.
        put(&app(&shop), "local.env", "OTHER=web\n");
        let f = Facts { env_files: vec![app(&shop).join("local.env")], ..facts() };
        assert!(run(&shop, &f, "chat-1").ok);
        let f = Facts { env_files: vec![app(&shop).join("gone.env")], ..facts() };
        assert!(run(&shop, &f, "chat-1").problems.iter().any(|x| x.message == "cannot read the env file"));
    }

    #[test]
    fn variables_read_defaults_escapes_and_each_other() {
        let known: Env = [("SET".to_string(), "1".to_string()), ("NONE".to_string(), String::new())].into();
        let of = |text: &str| {
            let mut out = Vec::new();
            holes(text, &known, &mut out);
            out.into_iter().map(|(name, empty)| if empty { format!("{name} empty") } else { name }).collect::<Vec<_>>()
        };
        assert_eq!(of("a ${X} $Y_1 $$Z ${W:-d} ${V-d} ${U:?need} ü${T}"), ["X", "Y_1", "U", "T"]);
        assert_eq!(of("${SET} $SET ${SET:-${A}} ${B:-${C}} ${B:+${D}} ${SET:+${E}}"), ["C", "E"]);
        assert_eq!(of("$NONE ${NONE} ${NONE:-${F}} ${NONE-${G}} ${NONE:?need}"), ["NONE empty", "NONE empty", "F", "NONE"]);
        assert_eq!(of("${OPEN ${SET"), ["OPEN"], "no closing brace");
        let env = env_pairs("\u{feff}# c\nA=1 # one\nexport B = 'x # y'\nC=\"q\"\n#D=2\nE=\nword\n");
        let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(pairs, [("A", "1"), ("B", "x # y"), ("C", "q"), ("E", "")]);
    }

    #[test]
    fn sizes_are_read_in_megabytes() {
        assert_eq!(mem_mb(&json!("512m")), 512);
        assert_eq!(mem_mb(&json!("1g")), 1024);
        assert_eq!(mem_mb(&json!(1048576)), 1);
    }
}
