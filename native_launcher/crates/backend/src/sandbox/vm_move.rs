//! Packs a project into one file and unpacks it on another VM.
//!
//! A `.duckyproject` file is `MAGIC`, the parts one after another, the manifest (JSON), the
//! manifest's sha256, its length and `END`. The manifest says each part's size and sha256, so
//! nothing in the file names a path: a part's place is the sum of the sizes before it.
//!
//! Parts: each named volume (`backup::export_volume`), each image built here
//! (`image_archive::save`) and the project's checked compose copy. Images from a registry go
//! by digest only. Secret values never go in: a variable that holds one becomes
//! `${NAME:?…}` in the compose copy and its name is listed, as are registry logins.
//!
//! The file is written under another name beside its place and renamed when it is whole.
//! An import makes new volumes and image names only, starts nothing, and takes back what it
//! made when any step fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use crate::api::Api;

type Fields = Map<String, Value>;

/// The tab's calls; `name` is the panel method. `project` is `<chat>/<project>` as `list`
/// answers it (a job id for `status` and `cancel`), `target` the file on this PC.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let get = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (action, project, target) = (get("action"), get("project"), get("target"));
    let mut out = tokio::task::spawn_blocking(move || live::call(&action, &project, &target)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    // A chat is shown by its title, never only by its id.
    for (list, id, title) in [("projects", "chat", "chat_title"), ("chats", "id", "title")] {
        for row in out.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten() {
            let chat = row[id].as_str().unwrap_or_default().to_string();
            row[title] = json!(super::chat_title(&api, &chat).await);
        }
    }
    out
}

// ---------------------------------------------------------------- jobs

/// One export or import as the tab follows it.
#[derive(Clone)]
struct Job {
    id: String,
    action: &'static str,
    /// `running`, `done`, `failed` or `cancelled`.
    state: &'static str,
    step: String,
    done: u64,
    total: u64,
    error: String,
    result: Value,
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn to_json(&self) -> Value {
        json!({"id": self.id, "action": self.action, "state": self.state, "step": self.step, "done": self.done,
               "total": self.total, "error": self.error, "result": self.result})
    }
}

static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());
static SEQ: AtomicU64 = AtomicU64::new(0);
/// Ended jobs kept for the tab to read.
const KEEP_JOBS: usize = 20;

fn jobs() -> MutexGuard<'static, Vec<Job>> {
    JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Says how far a job is: what it does now, bytes done and bytes in all.
type Progress<'a> = &'a mut dyn FnMut(&str, u64, u64);

/// Runs `work` on its own thread as the one move of this Ducky.
fn start(action: &'static str, work: impl FnOnce(Progress, &AtomicBool) -> Result<Value, String> + Send + 'static) -> Value {
    let cancel = Arc::new(AtomicBool::new(false));
    let id = format!("move-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let job = Job { id: id.clone(), action, state: "running", step: String::new(), done: 0, total: 0, error: String::new(), result: Value::Null, cancel: cancel.clone() };
    let answer = json!({"ok": true, "job": job.to_json()});
    {
        let mut all = jobs();
        if all.iter().any(|j| j.state == "running") {
            return refusal("busy", "Another project is being exported or imported; nothing was started.".into(), Some("Wait until it is done, or cancel it."));
        }
        let extra = (all.len() + 1).saturating_sub(KEEP_JOBS);
        all.drain(..extra);
        all.push(job);
    }
    std::thread::spawn(move || {
        let begun = std::time::Instant::now();
        let change = |edit: &mut dyn FnMut(&mut Job)| {
            if let Some(job) = jobs().iter_mut().find(|j| j.id == id) {
                edit(job);
            }
        };
        let mut say = |step: &str, done: u64, total: u64| {
            change(&mut |job| {
                job.step = step.to_string();
                (job.done, job.total) = (done, total);
            })
        };
        // A panic must not leave a job that runs for ever and blocks the next one.
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&mut say, &cancel))).unwrap_or_else(|_| Err("The move stopped unexpectedly.".into()));
        change(&mut |job| match &ended {
            Ok(result) => {
                job.state = "done";
                job.done = job.total;
                job.result = result.clone();
            }
            Err(why) => {
                job.state = if cancel.load(Ordering::Relaxed) { "cancelled" } else { "failed" };
                job.error = why.clone();
            }
        });
        if !cancel.load(Ordering::Relaxed) {
            let what = if action == "export" { "Export of a project" } else { "Import of a project" };
            super::notices::long_job("", "move", what, begun.elapsed().as_secs_f64(), ended.as_ref().err().map(String::as_str));
        }
    });
    answer
}

fn job_answer(id: &str, cancel: bool) -> Value {
    match jobs().iter().find(|j| j.id == id) {
        Some(job) => {
            if cancel {
                job.cancel.store(true, Ordering::Relaxed);
            }
            json!({"ok": true, "job": job.to_json()})
        }
        None => refusal("not_found", "That export or import is no longer known; Ducky may have restarted.".into(), None),
    }
}

// ---------------------------------------------------------------- what is in a file

const FORMAT: u32 = 1;
/// The most a compose copy may be.
const COMPOSE_MAX: u64 = 4 << 20;
/// The most parts one file may name.
const PARTS_MAX: usize = 200;

/// `wanted` as a project's name (1-31 of a-z, 0-9 and -), or the first `<wanted>-N` that is free.
fn free_name(wanted: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let clean: String = wanted.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let base: String = clean.trim_matches('-').chars().take(27).collect();
    let base = if base.is_empty() { "project".to_string() } else { base };
    if !taken(&base) {
        return base;
    }
    (2..1000).map(|n| format!("{base}-{n}")).find(|name| !taken(name)).unwrap_or(base)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PartKind {
    Volume,
    Image,
    Compose,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Part {
    kind: PartKind,
    name: String,
    bytes: u64,
    sha256: String,
    /// A volume's own manifest: every entry is compared with it after the restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<super::backup::Manifest>,
}

/// Something the other PC must be given again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Need {
    /// `variable`, `secret` or `registry`.
    kind: String,
    name: String,
}

fn need(kind: &str, name: impl Into<String>) -> Need {
    Need { kind: kind.into(), name: name.into() }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pack {
    format: u32,
    name: String,
    created: u64,
    /// What its images run on (`linux/amd64`).
    platform: String,
    parts: Vec<Part>,
    /// Images the other PC pulls, each by digest.
    public_images: Vec<String>,
    needs: Vec<Need>,
    /// One sentence for each thing that did not go in.
    left_out: Vec<String>,
}

impl Pack {
    fn to_json(&self) -> Value {
        let parts: Vec<Value> = self.parts.iter().map(|p| json!({"kind": p.kind, "name": p.name, "bytes": p.bytes})).collect();
        json!({"name": self.name, "created": self.created, "platform": self.platform, "parts": parts,
               "public_images": self.public_images, "needs": self.needs, "left_out": self.left_out})
    }
}

// ---------------------------------------------------------------- the compose copy without this PC in it

/// A project's compose copy as it can leave this PC.
#[derive(Debug, Default)]
struct Portable {
    model: Value,
    needs: BTreeSet<Need>,
    left_out: Vec<String>,
}

const ATTACHED: &str = "ducky-attach-";

/// Does a variable of this name hold a secret?
fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    // `…_FILE` names a file (a mounted secret), not the secret.
    !n.ends_with("_FILE")
        && (["PASSWORD", "PASSWD", "PASSPHRASE", "SECRET", "TOKEN", "APIKEY", "CREDENTIAL"].iter().any(|w| n.contains(w)) || ["_KEY", "_PASS", "_PWD", "_PW", "_AUTH", "_DSN"].iter().any(|w| n.ends_with(w)))
}

/// Is a value secret whatever its name: an address with a password in it, a known token?
fn secret_value(value: &str) -> bool {
    let login = value.split_once("://").is_some_and(|(_, rest)| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        // A password may itself hold a `/`; then the `@` comes later in the text.
        host.contains('@') || rest.split_once('@').is_some_and(|(user, _)| user.contains(':'))
    });
    let token = ["ghp_", "gho_", "ghs_", "ghu_", "github_pat_", "glpat-", "npm_", "dckr_pat_", "sk-", "sk_live_", "xoxb-", "xoxp-", "AKIA", "-----BEGIN"];
    login || token.iter().any(|t| value.starts_with(t))
}

fn plain_word(value: &str) -> bool {
    value.is_empty() || ["true", "false", "yes", "no", "on", "off", "none", "null"].contains(&value.to_ascii_lowercase().as_str())
}

/// A name compose can read back in `${…}`.
fn variable(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Compose refuses to start with this message until the variable has a value again.
fn placeholder(var: &str) -> String {
    format!("${{{var}:?type its value again}}")
}

/// The secret values found, each with the variable that stands for it.
#[derive(Default)]
struct Hidden(Vec<(String, String)>);

impl Hidden {
    /// The variable for `value`: `name`, or `<service>_<name>` when `name` stands for another value.
    fn var(&mut self, service: &str, name: &str, value: &str) -> String {
        let mut var = variable(name);
        let mut n = 1;
        while self.0.iter().any(|(v, taken)| *taken == var && v != value) {
            var = if n == 1 { variable(&format!("{service}_{name}")) } else { variable(&format!("{service}_{name}_{n}")) };
            n += 1;
        }
        if !self.0.iter().any(|(v, taken)| *taken == var && v == value) {
            self.0.push((value.to_string(), var.clone()));
        }
        var
    }

    /// `text` with every secret value in it replaced, in one pass (a placeholder is never
    /// searched again). `common` holds the project's own names: a "password" that is also the
    /// image's name hides nothing, and replacing it would break the file.
    fn swap(&self, text: &str, common: &str) -> String {
        let mut known: Vec<&(String, String)> = self.0.iter().filter(|(v, _)| v.len() >= 4 && !common.contains(&v.to_lowercase())).collect();
        known.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
        let (mut out, mut rest) = (String::new(), text);
        while let Some(c) = rest.chars().next() {
            match known.iter().find(|(v, _)| rest.starts_with(v.as_str())) {
                Some((v, var)) => {
                    out.push_str(&placeholder(var));
                    rest = &rest[v.len()..];
                }
                None => {
                    out.push(c);
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
        out
    }

    fn walk(&self, value: &mut Value, common: &str) {
        match value {
            Value::String(text) => *text = self.swap(text, common),
            Value::Array(items) => items.iter_mut().for_each(|v| self.walk(v, common)),
            Value::Object(map) => map.values_mut().for_each(|v| self.walk(v, common)),
            _ => {}
        }
    }
}

/// `path` (as the Linux machine sees it) relative to the sandbox folder, which it sees as one of `roots`.
fn in_sandbox(path: &str, roots: &[String]) -> Option<String> {
    let rel = roots.iter().find_map(|root| path.strip_prefix(root.trim_end_matches('/'))?.strip_prefix('/'))?;
    (!rel.is_empty() && !rel.split('/').any(|part| part == "..")).then(|| rel.to_string())
}

/// The checked compose copy as a plain compose file for another PC: Ducky's own names,
/// labels and shared networks go, folders become relative to `work/<project>/`, and every
/// secret value becomes a variable. `saved` are the project's saved variables.
fn portable(mut model: Value, roots: &[String], saved: &[(String, String)]) -> Portable {
    let mut out = Portable::default();
    let mut hidden = Hidden::default();
    // Ducky's own list of the files it writes for a start here (`stacks`).
    if let Some(top) = model.as_object_mut() {
        top.remove("x-ducky-files");
    }
    for (name, value) in saved {
        out.needs.insert(need("variable", variable(name)));
        if (secret_name(name) || secret_value(value)) && !plain_word(value) {
            // Compose writes `$` as `$$` in its resolved copy: both spellings are the one variable.
            hidden.0.push((value.clone(), variable(name)));
            hidden.0.push((value.replace('$', "$$"), variable(name)));
        }
    }
    if let Some(top) = model.as_object_mut() {
        top.remove("name");
    }

    let mut attached = false;
    if let Some(volumes) = model.get_mut("volumes").and_then(Value::as_object_mut) {
        let before = volumes.len();
        volumes.retain(|key, _| !key.starts_with(ATTACHED));
        attached = volumes.len() != before;
        volumes.values_mut().for_each(|def| *def = json!({}));
    }
    if attached {
        out.left_out.push("Volumes of other projects that were attached to this one: move those projects too, then attach them again.".into());
    }

    let mut shared = Vec::new();
    if let Some(networks) = model.get_mut("networks").and_then(Value::as_object_mut) {
        networks.retain(|key, def| {
            let external = def.get("external").is_some_and(|e| *e != false);
            if external {
                shared.push(key.clone());
            }
            !external
        });
        for def in networks.values_mut().filter_map(Value::as_object_mut) {
            def.remove("name");
        }
    }
    if !shared.is_empty() {
        out.left_out.push("Networks shared with other projects: join them again on the other PC.".into());
    }

    for (top, kind) in [("secrets", "secret"), ("configs", "config")] {
        for (key, def) in model.get_mut(top).and_then(Value::as_object_mut).into_iter().flatten() {
            let Some(def) = def.as_object_mut() else { continue };
            def.remove("name");
            if kind == "secret" {
                out.needs.insert(need("secret", key.clone()));
            }
            let file = def.get("file").and_then(Value::as_str).map(|f| in_sandbox(f, roots).unwrap_or_else(|| format!("work/{key}")));
            if let Some(rel) = file {
                def.insert("file".into(), json!(format!("../../{rel}")));
                out.left_out.push(format!("The file of the {kind} {key}: put it at {rel} in the chat's sandbox."));
            }
        }
    }

    // The project's own names, which are no secret even when a password has the same text.
    let mut common = String::new();
    for top in ["services", "volumes", "networks"] {
        for (name, def) in model.get(top).and_then(Value::as_object).into_iter().flatten() {
            common.push_str(&format!("{name}\n{}\n", def["image"].as_str().unwrap_or_default()).to_lowercase());
        }
    }

    // Find every secret first, so one service's password is also hidden in another's command.
    let mut places: Vec<(String, String, String)> = Vec::new();
    for (service, def) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        // `["A=b"]` as `{"A": "b"}`, so there is one form to look at.
        if let Some(list) = def.get("environment").and_then(Value::as_array) {
            let map: Map<String, Value> = list.iter().filter_map(Value::as_str).map(|item| item.split_once('=').map_or((item.to_string(), Value::Null), |(k, v)| (k.to_string(), json!(v)))).collect();
            def["environment"] = Value::Object(map);
        }
        for (name, value) in def.get("environment").and_then(Value::as_object).into_iter().flatten() {
            let text = match value {
                Value::Null | Value::Bool(_) => continue,
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            // As in `swap`: a password that is also one of the project's own names hides nothing elsewhere.
            let known = || !common.contains(&text.to_lowercase()) && hidden.0.iter().any(|(v, _)| *v == text);
            if (secret_name(name) && !plain_word(&text)) || secret_value(&text) || known() {
                let var = hidden.var(service, name, &text);
                out.needs.insert(need("variable", var.clone()));
                places.push((service.clone(), name.clone(), var));
            }
        }
    }

    for (service, def) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        let Some(def) = def.as_object_mut() else { continue };
        // Its image goes along (or is pulled by digest): nothing is built on the other side.
        def.remove("build");
        def.remove("pull_policy");
        if let Some(labels) = def.get_mut("labels").and_then(Value::as_object_mut) {
            labels.retain(|key, _| !key.starts_with("ducky."));
        }
        if let Some(networks) = def.get_mut("networks").and_then(Value::as_object_mut) {
            networks.retain(|key, _| !shared.contains(key));
        }
        if let Some(mounts) = def.get_mut("volumes").and_then(Value::as_array_mut) {
            mounts.retain_mut(|mount| {
                let source = mount["source"].as_str().unwrap_or_default().to_string();
                if source.starts_with(ATTACHED) {
                    return false;
                }
                if mount["type"] != "bind" {
                    return true;
                }
                match in_sandbox(&source, roots) {
                    Some(rel) => {
                        mount["source"] = json!(format!("../../{rel}"));
                        out.left_out.push(format!("The folder {rel} that {service} uses: copy it into the chat's sandbox yourself."));
                        true
                    }
                    None => {
                        out.left_out.push(format!("A folder outside the sandbox that {service} used at {}: it was taken out.", mount["target"].as_str().unwrap_or_default()));
                        false
                    }
                }
            });
        }
        for key in ["command", "entrypoint", "healthcheck", "labels", "environment"] {
            if let Some(value) = def.get_mut(key) {
                hidden.walk(value, &common);
            }
        }
    }
    for (service, name, var) in places {
        model["services"][service.as_str()]["environment"][name.as_str()] = json!(placeholder(&var));
    }
    out.left_out.dedup();
    out.model = model;
    out
}

// ---------------------------------------------------------------- the file

/// Reading and writing the file, and what goes in and comes out. Blocking: only [`live`]
/// (inside `spawn_blocking` or a job's own thread) calls it.
#[allow(clippy::disallowed_methods)]
mod file {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom, Write};

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::sandbox::backup::{self, Consistency, Source, VolumeIo};
    use crate::sandbox::image_archive::{self, ImageStore};
    use crate::sandbox::paths;
    use crate::sandbox::vm::OwnerKey;
    use crate::sandbox::volumes::{engine_name, Kind, VolumeKey, Volumes};

    pub(super) const MAGIC: &[u8; 16] = b"DUCKYPROJECT\0\0\0\x01";
    pub(super) const END: &[u8; 8] = b"DUCKYEND";
    /// Manifest hash, manifest length, `END`.
    const TAIL: u64 = 32 + 8 + 8;
    const MANIFEST_MAX: u64 = 512 << 20;
    /// Kept free on every disk that is written to.
    const MARGIN: u64 = 64 << 20;
    /// The owner every packed volume names: a chat id of this PC means nothing on another.
    const MOVED: &str = "moved";
    pub(super) const CANCELLED: &str = "Cancelled; nothing was kept.";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn room(need: u64, free: u64, place: &str) -> Result<(), String> {
        if free < need.saturating_add(MARGIN) {
            return Err(format!("Not enough free space on {place}: {} MB more is needed.", (need.saturating_add(MARGIN) - free).div_ceil(1 << 20)));
        }
        Ok(())
    }

    /// Copies `from` to its end, hashing; `on` hears the bytes so far.
    fn copy(from: &mut dyn Read, to: &mut dyn Write, cancel: &AtomicBool, on: &mut dyn FnMut(u64)) -> Result<(u64, String), String> {
        let (mut hash, mut bytes, mut buf) = (Sha256::new(), 0u64, vec![0u8; 256 * 1024]);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let n = match from.read(&mut buf) {
                Ok(0) => return Ok((bytes, hex(&hash.finalize()))),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Could not read the file: {e}")),
            };
            to.write_all(&buf[..n]).map_err(|e| format!("Could not write the file: {e}"))?;
            hash.update(&buf[..n]);
            bytes += n as u64;
            on(bytes);
        }
    }

    /// Removes a file of ours unless it was renamed to its place.
    struct Unfinished(PathBuf);

    impl Drop for Unfinished {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    /// A folder of ours for parts on their way, gone at the end.
    struct Staging(PathBuf);

    impl Staging {
        fn new(root: &Path) -> Result<Self, String> {
            let dir = root.join(format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir_all(&dir).map_err(|e| format!("Could not make the staging folder: {e}"))?;
            Ok(Self(dir))
        }
    }

    impl Drop for Staging {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Where an export may be written: the file the person picked, with the right ending.
    pub(super) fn destination(target: &str, sandboxes: &Path) -> Result<PathBuf, String> {
        let mut dest = PathBuf::from(target);
        if !dest.is_absolute() || dest.file_name().is_none() {
            return Err("Pick the file to write the project to.".into());
        }
        if dest.extension().is_none_or(|e| !e.eq_ignore_ascii_case("duckyproject")) {
            let mut name = dest.file_name().unwrap_or_default().to_os_string();
            name.push(".duckyproject");
            dest.set_file_name(name);
        }
        if !dest.parent().is_some_and(Path::is_dir) {
            return Err("The folder for that file doesn't exist.".into());
        }
        if paths::is_inside(&dest, sandboxes) {
            return Err("Pick a folder outside Ducky's sandboxes: a cleared sandbox would take the file with it.".into());
        }
        if dest.exists() {
            return Err(format!("{} already exists; pick another name.", dest.display()));
        }
        Ok(dest)
    }

    /// Everything one export puts in.
    #[derive(Debug, Default)]
    pub(super) struct Plan {
        pub chat: String,
        pub name: String,
        /// Volume name, engine volume, measured size.
        pub volumes: Vec<(String, String, Option<u64>)>,
        /// The name the compose copy uses, the name in the VM, size.
        pub images: Vec<(String, String, Option<u64>)>,
        pub public_images: Vec<String>,
        pub compose: Option<String>,
        pub needs: Vec<Need>,
        pub left_out: Vec<String>,
    }

    impl Plan {
        pub fn to_json(&self) -> Value {
            let sized = |kind: PartKind, list: &[(String, String, Option<u64>)]| list.iter().map(|(name, _, size)| json!({"kind": kind, "name": name, "bytes": size})).collect::<Vec<_>>();
            let mut parts = sized(PartKind::Volume, &self.volumes);
            parts.extend(sized(PartKind::Image, &self.images));
            parts.extend(self.compose.iter().map(|text| json!({"kind": PartKind::Compose, "name": "compose.yaml", "bytes": text.len()})));
            json!({"name": self.name, "parts": parts, "public_images": self.public_images, "needs": self.needs, "left_out": self.left_out})
        }
    }

    /// What this PC gives an export or import, so tests can hand in their own.
    pub(super) struct Place<'a> {
        pub io: &'a dyn VolumeIo,
        pub images: &'a dyn ImageStore,
        pub staging: &'a Path,
        pub free: &'a dyn Fn(&Path) -> u64,
        pub now: u64,
    }

    /// Writes `plan` to `dest`: whole, or not at all.
    pub(super) fn pack(place: &Place, plan: &Plan, dest: &Path, say: Progress, cancel: &AtomicBool) -> Result<Pack, String> {
        let staging = Staging::new(place.staging)?;
        let mut name = dest.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}-{}.partial", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let unfinished = Unfinished(dest.with_file_name(name));
        let mut out = OpenOptions::new().write(true).create_new(true).open(&unfinished.0).map_err(|e| format!("Could not write to that folder: {e}"))?;
        out.write_all(MAGIC).map_err(|e| format!("Could not write the file: {e}"))?;

        let total: u64 = plan.volumes.iter().chain(&plan.images).filter_map(|(_, _, size)| *size).sum::<u64>() + plan.compose.as_ref().map_or(0, |t| t.len() as u64);
        let mut done = 0u64;
        let mut parts: Vec<Part> = Vec::new();
        // One staged part at a time: it is added to the file and its staged copy goes.
        let mut add = |kind: PartKind, name: &str, from: &Path, backup: Option<backup::Manifest>, done: &mut u64| -> Result<(), String> {
            let size = fs::metadata(from).map_err(|e| e.to_string())?.len();
            room(size, (place.free)(dest), "the chosen drive")?;
            let mut src = File::open(from).map_err(|e| e.to_string())?;
            let (bytes, sha256) = copy(&mut src, &mut out, cancel, &mut |_| {})?;
            if backup.as_ref().is_some_and(|b| b.sha256 != sha256) {
                return Err(format!("The copy of {name} changed while it was packed."));
            }
            drop(src);
            let _ = fs::remove_file(from);
            *done += bytes;
            parts.push(Part { kind, name: name.into(), bytes, sha256, backup });
            Ok(())
        };

        for (i, (name, engine, size)) in plan.volumes.iter().enumerate() {
            let step = format!("Volume {name}");
            say(&step, done, total.max(done));
            let source = Source { chat: MOVED.into(), project: MOVED.into(), name: name.clone(), engine: engine.clone() };
            let free = (place.free)(&staging.0);
            let check = backup::preflight(place.io, &source, size.unwrap_or(0), free, &staging.0, &[], Consistency::WritersStopped)?;
            if !check.writers.is_empty() {
                return Err(format!("Stop the project first: {} still uses the volume {name}.", check.writers.join(", ")));
            }
            let id = format!("volume-{i}");
            let made = backup::export_volume(place.io, &check, &id, place.now, &backup::Limits::default(), &mut |n| say(&step, done + n, total.max(done + n)), cancel)?;
            let mut manifest = made.manifest;
            // The engine's name for it holds this PC's chat id.
            manifest.source.engine = "packed".into();
            let _ = fs::remove_file(&made.manifest_path);
            add(PartKind::Volume, name, &made.archive, Some(manifest), &mut done)?;
        }

        let owner = OwnerKey::new(plan.chat.as_str(), plan.name.as_str());
        for (i, (name, full, _)) in plan.images.iter().enumerate() {
            say(&format!("Image {name}"), done, total.max(done));
            let at = staging.0.join(format!("image-{i}.tar"));
            let ask = image_archive::Export { owner: &owner, name: full, dest: &at, private_grant: false, allow_private: false };
            image_archive::save(place.images, &ask, &staging.0, (place.free)(&staging.0), &image_archive::Limits::default(), cancel)?;
            add(PartKind::Image, name, &at, None, &mut done)?;
        }

        if let Some(text) = &plan.compose {
            say("Compose file", done, total.max(done));
            let at = staging.0.join("compose.json");
            fs::write(&at, text).map_err(|e| format!("Could not write the compose copy: {e}"))?;
            add(PartKind::Compose, "compose.yaml", &at, None, &mut done)?;
        }

        let pack = Pack {
            format: FORMAT,
            name: plan.name.clone(),
            created: place.now,
            platform: image_archive::host_platform().to_string(),
            parts,
            public_images: plan.public_images.clone(),
            needs: plan.needs.clone(),
            left_out: plan.left_out.clone(),
        };
        let text = serde_json::to_vec(&pack).map_err(|e| e.to_string())?;
        let tail = [&Sha256::digest(&text)[..], &(text.len() as u64).to_le_bytes()[..], &END[..]].concat();
        out.write_all(&text).and_then(|()| out.write_all(&tail)).and_then(|()| out.sync_all()).map_err(|e| format!("Could not write the file: {e}"))?;
        drop(out);
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if dest.exists() {
            return Err(format!("{} was made meanwhile; pick another name.", dest.display()));
        }
        fs::rename(&unfinished.0, dest).map_err(|e| format!("Could not write {}: {e}", dest.display()))?;
        Ok(pack)
    }

    /// The manifest of the file at `path`, checked against its own hash and the file's length.
    pub(super) fn open(path: &Path) -> Result<Pack, String> {
        let damaged = || "This project file is damaged or was changed; export it again.".to_string();
        let mut file = File::open(path).map_err(|e| format!("Could not open the file: {e}"))?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut magic = [0u8; 16];
        if file.read_exact(&mut magic).is_err() || magic[..12] != MAGIC[..12] {
            return Err("This is not a project file that Ducky exported.".into());
        }
        if magic != *MAGIC {
            return Err("A newer Ducky made this file; update Ducky to import it.".into());
        }
        let short = || "The file is cut short: it was not copied completely.".to_string();
        if len < 16 + TAIL {
            return Err(short());
        }
        let mut tail = [0u8; TAIL as usize];
        file.seek(SeekFrom::Start(len - TAIL)).and_then(|_| file.read_exact(&mut tail)).map_err(|e| e.to_string())?;
        if tail[40..] != END[..] {
            return Err(short());
        }
        let mut size = [0u8; 8];
        size.copy_from_slice(&tail[32..40]);
        let size = u64::from_le_bytes(size);
        if size > MANIFEST_MAX || size > len - 16 - TAIL {
            return Err(damaged());
        }
        let mut text = vec![0u8; size as usize];
        file.seek(SeekFrom::Start(len - TAIL - size)).and_then(|_| file.read_exact(&mut text)).map_err(|e| e.to_string())?;
        if Sha256::digest(&text)[..] != tail[..32] {
            return Err(damaged());
        }
        let pack: Pack = serde_json::from_slice(&text).map_err(|_| damaged())?;
        if pack.format != FORMAT {
            return Err("A newer Ducky made this file; update Ducky to import it.".into());
        }
        let sum = pack.parts.iter().try_fold(0u64, |n, p| n.checked_add(p.bytes));
        let mut names = BTreeSet::new();
        let twice = pack.parts.iter().any(|p| !names.insert((p.kind as u8, p.name.clone())));
        let compose = pack.parts.iter().filter(|p| p.kind == PartKind::Compose);
        if sum != Some(len - 16 - TAIL - size) || pack.parts.len() > PARTS_MAX || twice || compose.clone().count() > 1 || compose.clone().any(|p| p.bytes > COMPOSE_MAX) {
            return Err(damaged());
        }
        Ok(pack)
    }

    /// Reads every part once and compares it with the manifest, before anything is made.
    /// Answers the compose copy.
    fn verify(path: &Path, pack: &Pack, say: &mut dyn FnMut(&str, u64, u64), cancel: &AtomicBool) -> Result<Option<Value>, String> {
        let mut source = File::open(path).map_err(|e| format!("Could not open the file: {e}"))?;
        source.seek(SeekFrom::Start(MAGIC.len() as u64)).map_err(|e| format!("Could not read the file: {e}"))?;
        let total: u64 = pack.parts.iter().map(|p| p.bytes).sum();
        let (mut before, mut model) = (0u64, None);
        for part in &pack.parts {
            let mut from = (&mut source).take(part.bytes);
            let mut on = |n: u64| say("Checking the file", before + n, total);
            // `open` holds the compose copy to COMPOSE_MAX, so it fits in memory.
            let mut text = Vec::new();
            let (bytes, sha256) = if part.kind == PartKind::Compose { copy(&mut from, &mut text, cancel, &mut on)? } else { copy(&mut from, &mut io::sink(), cancel, &mut on)? };
            if bytes != part.bytes || sha256 != part.sha256 {
                return Err(format!("{} doesn't match its recorded sha256: the file is damaged or was changed. Nothing was imported.", part.name));
            }
            if part.kind == PartKind::Compose {
                model = Some(serde_json::from_slice(&text).map_err(|_| "The compose file in it can't be read.")?);
            }
            before += part.bytes;
        }
        Ok(model)
    }

    /// The compose copy held to the rules of a new compose file, as it will stand in `folder`:
    /// the file may come from someone else. Compose reads a relative path from the file's own
    /// folder, the check from the sandbox, so the check gets full paths.
    fn compose_ok(model: &Value, root: &Path, folder: &Path) -> Result<(), String> {
        let mut asked = model.clone();
        let full = |value: &mut Value| {
            if let Some(path) = value.as_str().filter(|p| !Path::new(p).is_absolute()) {
                *value = json!(folder.join(path).to_string_lossy());
            }
        };
        for service in asked.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
            if service.get("build").is_some() {
                return Err("The compose file in it builds an image, which an exported one never does, so it is refused.".into());
            }
            for mount in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten().filter(|m| m["type"] == "bind") {
                if let Some(source) = mount.get_mut("source") {
                    full(source);
                }
            }
        }
        for top in ["secrets", "configs"] {
            for def in asked.get_mut(top).and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
                if let Some(file) = def.get_mut("file") {
                    full(file);
                }
            }
        }
        crate::sandbox::stack_check::check_compose(&asked, root, &[]).map(drop).map_err(|why| format!("The compose file in it is not allowed here: {why}"))
    }

    /// What an import made so far; taken back unless the import ends well.
    struct Made<'a> {
        place: &'a Place<'a>,
        volumes: &'a Volumes,
        engines: Vec<String>,
        images: Vec<String>,
        file: Option<PathBuf>,
    }

    impl Made<'_> {
        /// Takes everything back; what could not go is named after `why`.
        fn undo(self, why: String) -> String {
            let mut stayed = Vec::new();
            for engine in &self.engines {
                if let Err(e) = self.place.io.remove(engine) {
                    stayed.push(format!("{engine} ({e})"));
                }
            }
            // A volume that could not go keeps its record, so the Volumes page can delete it.
            let gone: Vec<String> = self.engines.iter().filter(|e| !stayed.iter().any(|s| s.starts_with(e.as_str()))).cloned().collect();
            let _ = self.volumes.forget(&gone);
            for image in &self.images {
                self.place.images.untag(image);
            }
            if let Some(file) = &self.file {
                let _ = fs::remove_file(file);
            }
            if stayed.is_empty() { why } else { format!("{why} These volumes could not be removed again: {}.", stayed.join(", ")) }
        }
    }

    /// What an import made: the answer, and (image name, id) of each image for the build history.
    #[derive(Debug)]
    pub(super) struct Unpacked {
        pub result: Value,
        pub images: Vec<(String, String)>,
    }

    /// Brings the file at `path` in as the project `name` of `chat`, whose sandbox is `root`.
    /// New volumes, new image names and one new compose file; nothing is started.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unpack(place: &Place, volumes: &Volumes, chat: &str, name: &str, root: &Path, path: &Path, say: Progress, cancel: &AtomicBool) -> Result<Unpacked, String> {
        let pack = open(path)?;
        let here = image_archive::host_platform().to_string();
        if pack.platform != here && pack.parts.iter().any(|p| p.kind == PartKind::Image) {
            return Err(format!("Its images are built for {}; this PC runs {here}. Build the project again on this PC instead.", pack.platform));
        }
        let word = |s: &str| !s.is_empty() && s.len() <= 63 && !s.starts_with(['-', '_']) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if pack.parts.iter().any(|p| p.kind == PartKind::Volume && (!word(&p.name) || p.backup.is_none())) {
            return Err("This project file names a volume in a way Ducky never writes, so it is refused.".into());
        }
        if volumes.list(chat).iter().any(|v| v.key.project == name) {
            return Err(format!("This chat already has saved data for a project named {name}; choose another name."));
        }
        let folder = root.join("work").join(name);
        let compose_at = folder.join("compose.yaml");
        if pack.parts.iter().any(|p| p.kind == PartKind::Compose) && compose_at.exists() {
            return Err(format!("work/{name}/compose.yaml is already there; choose another name."));
        }
        if let Some(model) = verify(path, &pack, &mut *say, cancel)? {
            compose_ok(&model, root, &folder)?;
        }

        let staging = Staging::new(place.staging)?;
        let mut made = Made { place, volumes, engines: Vec::new(), images: Vec::new(), file: None };
        match bring_in(place, volumes, (chat, name), root, &compose_at, path, &pack, &staging.0, &mut made, say, cancel) {
            Ok(out) => Ok(out),
            Err(why) => Err(made.undo(why)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bring_in(place: &Place, volumes: &Volumes, (chat, name): (&str, &str), root: &Path, compose_at: &Path, path: &Path, pack: &Pack, staging: &Path, made: &mut Made, say: Progress, cancel: &AtomicBool) -> Result<Unpacked, String> {
        let owner = OwnerKey::new(chat, name);
        let total: u64 = pack.parts.iter().map(|p| p.bytes).sum();
        let mut source = File::open(path).map_err(|e| format!("Could not open the file: {e}"))?;
        let mut at = MAGIC.len() as u64;
        let mut renamed: BTreeMap<String, String> = BTreeMap::new();
        let mut images = Vec::new();
        let mut declared = Map::new();
        let mut compose = None;
        for (i, part) in pack.parts.iter().enumerate() {
            let step = match part.kind {
                PartKind::Volume => format!("Volume {}", part.name),
                PartKind::Image => format!("Image {}", part.name),
                PartKind::Compose => "Compose file".to_string(),
            };
            let before = at - MAGIC.len() as u64;
            say(&step, before, total);
            room(part.bytes, (place.free)(staging), "this PC")?;
            source.seek(SeekFrom::Start(at)).map_err(|e| format!("Could not read the file: {e}"))?;
            at += part.bytes;
            let file = staging.join(format!("part-{i}.tar"));
            {
                let mut to = File::create(&file).map_err(|e| format!("Could not write the staging folder: {e}"))?;
                let (bytes, sha256) = copy(&mut (&mut source).take(part.bytes), &mut to, cancel, &mut |n| say(&step, before + n, total))?;
                if bytes != part.bytes || sha256 != part.sha256 {
                    return Err(format!("{step} doesn't match its recorded sha256: the file is damaged or was changed."));
                }
            }
            match part.kind {
                PartKind::Volume => {
                    let mut manifest = part.backup.clone().ok_or("A volume in the file has no manifest.")?;
                    // Only what Ducky checks itself: the file can't point the restore anywhere else.
                    manifest.source = Source { chat: MOVED.into(), project: MOVED.into(), name: part.name.clone(), engine: "packed".into() };
                    manifest.archive = format!("part-{i}.tar");
                    (manifest.archive_bytes, manifest.sha256) = (part.bytes, part.sha256.clone());
                    let manifest_at = staging.join(format!("part-{i}.manifest.json"));
                    fs::write(&manifest_at, serde_json::to_vec(&manifest).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    let engine = engine_name(&VolumeKey { chat: chat.into(), project: name.into(), name: part.name.clone() });
                    backup::restore_copy(place.io, &manifest_at, MOVED, MOVED, &engine, &backup::Limits::default(), cancel)?;
                    made.engines.push(engine);
                    declared.insert(part.name.clone(), Value::Null);
                }
                PartKind::Image => {
                    let staged = image_archive::stage(&file, staging, (place.free)(staging), &image_archive::Limits::default(), cancel)?;
                    let got = image_archive::load_staged(place.images, &owner, staged, 0, cancel)?;
                    made.images.push(got.name.clone());
                    renamed.insert(part.name.clone(), format!("localhost/{}", got.name));
                    images.push((got.name, got.id));
                }
                PartKind::Compose => {
                    let text = fs::read(&file).map_err(|e| e.to_string())?;
                    let model: Value = serde_json::from_slice(&text).map_err(|_| "The compose file in it can't be read.")?;
                    compose = Some(model);
                }
            }
            let _ = fs::remove_file(&file);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if !declared.is_empty() {
            volumes.declare(chat, name, Kind::Volume, &Value::Object(declared.clone()), place.now)?;
        }
        if let Some(model) = &mut compose {
            for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
                if let Some(new) = service.get("image").and_then(Value::as_str).and_then(|image| renamed.get(image)) {
                    service["image"] = json!(new);
                }
            }
            let folder = compose_at.parent().unwrap_or(root);
            // The sandbox's own programs can put a link there; the file is written inside or not at all.
            if !paths::is_inside(folder, root) {
                return Err(format!("work/{name} leads out of the chat's sandbox, so nothing was written there."));
            }
            fs::create_dir_all(folder).map_err(|e| format!("Could not make work/{name}: {e}"))?;
            let mut to = OpenOptions::new().write(true).create_new(true).open(compose_at).map_err(|e| format!("Could not write work/{name}/compose.yaml: {e}"))?;
            made.file = Some(compose_at.to_path_buf());
            // JSON is YAML too, and compose reads it as such.
            let text = serde_json::to_string_pretty(model).map_err(|e| e.to_string())?;
            to.write_all(text.as_bytes()).and_then(|()| to.sync_all()).map_err(|e| format!("Could not write work/{name}/compose.yaml: {e}"))?;
        }
        let result = json!({
            "chat": chat, "name": name, "compose": compose.is_some().then(|| format!("work/{name}/compose.yaml")),
            "volumes": declared.keys().collect::<Vec<_>>(), "images": images.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            "public_images": pack.public_images, "needs": pack.needs, "left_out": pack.left_out,
        });
        Ok(Unpacked { result, images })
    }
}

// ---------------------------------------------------------------- this PC

/// Which image a compose copy names, and what the other PC needs for it.
trait Lookup {
    /// The name in the VM when the chat built or imported it; None: it comes from a registry.
    fn own(&self, image: &str) -> Result<Option<String>, String>;
    /// `registry/repository@sha256:…` for an image from a registry.
    fn pinned(&self, image: &str) -> Result<String, String>;
    /// The registry, when this project is signed in to it.
    fn login(&self, image: &str) -> Option<String>;
    fn size(&self, full: &str) -> Option<u64>;
}

/// What an export of `chat`'s project `name` holds. `model` is its checked compose copy.
fn plan(chat: &str, name: &str, volumes: Vec<(String, String, Option<u64>)>, model: Option<Value>, look: &dyn Lookup, roots: &[String], saved: &[(String, String)]) -> Result<file::Plan, String> {
    let mut out = file::Plan { chat: chat.into(), name: name.into(), volumes, ..file::Plan::default() };
    let Some(model) = model else {
        if out.volumes.is_empty() {
            return Err(format!("There is no project named {name} in this chat, and no saved data of one."));
        }
        out.left_out.push("The compose file: the project was taken down. Start it and stop it again to have it in the file.".into());
        return Ok(out);
    };
    let Portable { mut model, mut needs, left_out } = portable(model, roots, saved);
    let mut public = BTreeSet::new();
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
        let Some(image) = service.get("image").and_then(Value::as_str).map(String::from) else { continue };
        if let Some(full) = look.own(&image)? {
            if !out.images.iter().any(|(used, _, _)| *used == image) {
                let size = look.size(&full);
                out.images.push((image, full, size));
            }
            continue;
        }
        let pin = look.pinned(&image)?;
        needs.extend(look.login(&image).map(|registry| need("registry", registry)));
        service["image"] = json!(pin);
        public.insert(pin);
    }
    out.public_images = public.into_iter().collect();
    out.needs = needs.into_iter().collect();
    out.left_out = left_out;
    let text = serde_json::to_string_pretty(&model).map_err(|e| e.to_string())?;
    if text.len() as u64 > COMPOSE_MAX {
        return Err("The project's compose file is too big to export.".into());
    }
    out.compose = Some(text);
    Ok(out)
}

/// The calls over this PC's engine, volumes and stacks. Blocking.
mod live {
    use super::*;
    use crate::sandbox::image_archive::{self, PodmanStore};
    use crate::sandbox::registry::{self, Reference};
    use crate::sandbox::vm::run_image::unresolved_message;
    use crate::sandbox::vm::{machine_of, paths::machine_path, stacks, OwnerKey};
    use crate::sandbox::{builds, containers, env_store, panel, paths};

    struct Here {
        owner: OwnerKey,
        history: builds::History,
    }

    impl Lookup for Here {
        fn own(&self, image: &str) -> Result<Option<String>, String> {
            let bare = image.strip_prefix("localhost/").unwrap_or(image);
            // Older than the build history keeps, or imported: still the chat's by its name.
            if bare.starts_with(&crate::sandbox::vm::build::image_name(&self.owner, "")) {
                return Ok(Some(format!("localhost/{bare}")));
            }
            let full = containers::run_name(&self.owner, image, &self.history)?;
            Ok(full.starts_with("localhost/").then_some(full))
        }

        fn pinned(&self, image: &str) -> Result<String, String> {
            let r = Reference::parse(image);
            let digest = match r.digest.clone() {
                Some(digest) => digest,
                None => {
                    registry::shared()
                        .peek(&self.owner, image)
                        .map_err(|why| format!("{} Start the project once, so Ducky knows which exact image it uses.", unresolved_message(image, &why)))?
                        .id
                }
            };
            Ok(format!("{}@{digest}", r.scope()))
        }

        fn login(&self, image: &str) -> Option<String> {
            let r = Reference::parse(image);
            // A login is kept for the project, or for the chat when the tab saved it there.
            let chat = OwnerKey::new(self.owner.chat.as_str(), self.owner.chat.as_str());
            let kept = [&self.owner, &chat].into_iter().any(|owner| registry::shared().has_grant(owner, &r.scope()));
            kept.then_some(r.registry)
        }

        fn size(&self, full: &str) -> Option<u64> {
            registry::shared().image_info(&self.owner, full)?["size"].as_u64()
        }
    }

    /// Every (chat, project) with saved data or a stack that is up.
    fn projects() -> Result<BTreeSet<(String, String)>, String> {
        let volumes = containers::live_volumes()?;
        let stacks = stacks::production()?;
        let mut out = BTreeSet::new();
        for chat in volumes.chats() {
            out.extend(volumes.list(&chat).into_iter().filter(|v| volumes.link(&v.engine).is_none()).map(|v| (chat.clone(), v.key.project)));
        }
        for (_, chat) in stacks.owners() {
            out.extend(stacks.mine(&chat).into_iter().map(|s| (chat.clone(), s.name)));
        }
        Ok(out)
    }

    /// `<chat>/<project>`, or the project's name alone when only one chat has it.
    fn find(project: &str) -> Result<(String, String), String> {
        let all = projects()?;
        let hits: Vec<_> = all.into_iter().filter(|(chat, name)| project == name || project.split_once('/') == Some((chat.as_str(), name.as_str()))).collect();
        match hits.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err("That project is not in the Sandbox tab any more.".into()),
            _ => Err(format!("More than one chat has a project named {project}; pick it in the list.")),
        }
    }

    fn plan_of(project: &str) -> Result<file::Plan, String> {
        let (chat, name) = find(project)?;
        let store = containers::live_volumes()?;
        let volumes = store.list(&chat).into_iter().filter(|v| v.key.project == name && store.link(&v.engine).is_none()).map(|v| (v.key.name, v.engine, v.size)).collect();
        let stacks = stacks::production()?;
        let model = match stacks.get(&chat, &name) {
            Some(stack) => Some(serde_json::from_str(&stacks.read_checked(&stack.digest)?).map_err(|e| format!("The project's compose copy can't be read: {e}"))?),
            None => None,
        };
        // A checked copy names a folder by its real path; both spellings of the sandbox are tried.
        let dir = paths::sandbox_dir(&chat, false)?;
        let roots: Vec<String> = [paths::norm(&dir), dir].iter().filter_map(|d| machine_path(&d.to_string_lossy())).collect();
        let look = Here { owner: OwnerKey::new(chat.as_str(), name.as_str()), history: builds::history(&chat) };
        let mut out = plan(&chat, &name, volumes, model, &look, &roots, &env_store::for_run(&chat, &name))?;
        // The secrets saved for this project: the other PC needs each one again.
        let saved = crate::sandbox::vm::build::secrets::Saved::this_ducky().names()?;
        for secret in stacks::secrets_of(&saved, &stacks::project_name(&chat, &name)) {
            let secret = need("secret", secret);
            if !out.needs.contains(&secret) {
                out.needs.push(secret);
            }
        }
        Ok(out)
    }

    fn now() -> u64 {
        paths::now() as u64
    }

    fn staging() -> PathBuf {
        crate::app_data_dir().join("sandbox-move-staging")
    }

    fn no_engine() -> Value {
        refusal("disconnected", "Ducky's Linux VM is not running.".into(), Some("Start it in the Sandbox tab, then try again."))
    }

    fn list() -> Result<Value, String> {
        let projects: Vec<Value> = projects()?.into_iter().map(|(chat, name)| json!({"id": format!("{chat}/{name}"), "chat": chat, "name": name})).collect();
        // A chat needs a sandbox to hold the compose file.
        let chats: BTreeSet<String> = paths::list_sandboxes().iter().filter_map(|row| row["conv_id"].as_str().map(String::from)).collect();
        // A move still going: a dialog opened again follows it.
        let job = jobs().iter().find(|j| j.state == "running").map(Job::to_json);
        Ok(json!({"ok": true, "projects": projects, "chats": chats.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(), "job": job}))
    }

    fn export(project: &str, target: &str) -> Result<Value, String> {
        let dest = file::destination(target, &paths::root())?;
        let plan = plan_of(project)?;
        let machine = machine_of(&plan.chat);
        let Some(io) = panel::podman_io(&machine) else { return Ok(no_engine()) };
        Ok(start("export", move |say, cancel| {
            let images = PodmanStore::of(&machine, cancel);
            let place = file::Place { io: &io, images: &images, staging: &staging(), free: &image_archive::disk_free, now: now() };
            let pack = file::pack(&place, &plan, &dest, say, cancel)?;
            let mut out = pack.to_json();
            out["path"] = json!(dest.to_string_lossy());
            Ok(out)
        }))
    }

    fn import(project: &str, target: &str) -> Result<Value, String> {
        let (chat, name) = project.split_once('/').ok_or("Choose the chat the project goes to.")?;
        let (chat, name) = (paths::valid_conv(chat)?, name.to_string());
        if !stacks::stack_name_ok(&name) {
            return Err("A project's name is 1-31 lowercase letters, digits or -, starting with a letter or digit.".into());
        }
        if stacks::production()?.get(&chat, &name).is_some() {
            return Err(format!("This chat already runs a project named {name}; choose another name."));
        }
        // Read before the job starts, so a wrong file is refused at once.
        let path = PathBuf::from(target);
        file::open(&path)?;
        let machine = machine_of(&chat);
        let Some(io) = panel::podman_io(&machine) else { return Ok(no_engine()) };
        let volumes = containers::live_volumes()?;
        let root = paths::sandbox_dir(&chat, true)?;
        Ok(start("import", move |say, cancel| {
            let images = PodmanStore::of(&machine, cancel);
            let place = file::Place { io: &io, images: &images, staging: &staging(), free: &image_archive::disk_free, now: now() };
            let mut out = file::unpack(&place, volumes, &chat, &name, &root, &path, say, cancel)?;
            if let Err(why) = record_images(&chat, &out.images) {
                out.result["note"] = json!(format!("The images came in, but Ducky could not note them as this chat's own ({why}); build them again if the project refuses them."));
            }
            Ok(out.result)
        }))
    }

    /// A chat runs only images its build history knows (`containers::run_name`): the imported
    /// ones are noted there as builds that succeeded.
    fn record_images(chat: &str, images: &[(String, String)]) -> Result<(), String> {
        if images.is_empty() {
            return Ok(());
        }
        builds::update(chat, |history| {
            for (name, id) in images {
                history.last_id += 1;
                history.records.push(builds::Record {
                    id: history.last_id,
                    chat: chat.into(),
                    context: "imported".into(),
                    target: name.clone(),
                    platform: registry::host_platform(),
                    started: paths::now(),
                    result: "succeeded".into(),
                    image_id: Some(id.clone()),
                    ..builds::Record::default()
                });
            }
        })
    }

    /// What a file holds, and with a chat (`project`) the name it can have there.
    fn inspect(chat: &str, target: &str) -> Result<Value, String> {
        let pack = file::open(Path::new(target))?;
        let mut out = json!({"ok": true, "project": pack.to_json()});
        if !chat.is_empty() {
            let chat = paths::valid_conv(chat)?;
            let volumes = containers::live_volumes()?.list(&chat);
            let stacks = stacks::production()?.mine(&chat);
            let work = paths::sandbox_dir(&chat, false)?.join("work");
            let taken = |name: &str| volumes.iter().any(|v| v.key.project == name) || stacks.iter().any(|s| s.name == name) || work.join(name).join("compose.yaml").exists();
            out["suggested"] = json!(free_name(&pack.name, &taken));
        }
        Ok(out)
    }

    pub(super) fn call(action: &str, project: &str, target: &str) -> Value {
        let answer = match action {
            "list" => list(),
            "preview" => plan_of(project).map(|plan| json!({"ok": true, "project": plan.to_json()})),
            "export" => export(project, target),
            "inspect" => inspect(project, target),
            "import" => import(project, target),
            "status" => Ok(job_answer(project, false)),
            "cancel" => Ok(job_answer(project, true)),
            other => Err(format!("sandbox_project_move has no action '{other}': use list, preview, export, inspect, import, status or cancel.")),
        };
        answer.unwrap_or_else(|why| refusal("invalid", why, None))
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::file::{destination, open, pack, unpack, Place, Plan, END, MAGIC};
    use super::*;
    use crate::sandbox::backup::VolumeIo;
    use crate::sandbox::image_archive::{host_platform, ImageStore, Preview};
    use crate::sandbox::volumes::{engine_name, VolumeKey, Volumes};
    use sha2::{Digest, Sha256};
    use std::cell::{Cell, RefCell};
    use std::io::{Read, Write};

    const CANARY: &str = "hunter2-canary-value";

    // --- a small world: volumes, images, folders ---------------------------------------

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("ducky-move-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
        fn names(&self) -> Vec<String> {
            let mut out: Vec<String> = std::fs::read_dir(&self.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            out.sort();
            out
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data) in files {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[100..108].copy_from_slice(b"0000644\0");
            h[108..116].copy_from_slice(b"0000000\0");
            h[116..124].copy_from_slice(b"0000000\0");
            h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            h[136..148].copy_from_slice(b"00000000000\0");
            h[156] = b'0';
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            h[148..156].copy_from_slice(b"        ");
            let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend(h);
            out.extend(*data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    /// `docker save` of a one-layer image for this PC, and its id.
    fn image() -> (Vec<u8>, String) {
        let layer = tar(&[("app/run.sh", b"echo hi\n")]);
        let config = serde_json::to_vec(&json!({"architecture": host_platform().arch, "os": "linux", "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", hex(&layer))]}})).unwrap();
        let id = hex(&config);
        let config_name = format!("{id}.json");
        let manifest = serde_json::to_vec(&json!([{"Config": config_name, "RepoTags": ["localhost/ducky-chat-1/web:1"], "Layers": ["l0/layer.tar"]}])).unwrap();
        (tar(&[("manifest.json", &manifest), (&config_name, &config), ("l0/layer.tar", &layer)]), format!("sha256:{id}"))
    }

    #[derive(Default)]
    struct World {
        volumes: RefCell<BTreeMap<String, Vec<u8>>>,
        images: RefCell<BTreeMap<String, Vec<u8>>>,
        writer: Cell<bool>,
        image_fails: Cell<bool>,
    }

    impl VolumeIo for World {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(if self.writer.get() { vec!["shop-db-1".into()] } else { Vec::new() })
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.volumes.borrow().contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
            let data = self.volumes.borrow().get(engine).cloned().ok_or("no such volume")?;
            out.write_all(&data).map_err(|e| e.to_string())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            self.volumes.borrow_mut().insert(engine.into(), Vec::new());
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String> {
            let mut data = Vec::new();
            input.read_to_end(&mut data).map_err(|e| e.to_string())?;
            self.volumes.borrow_mut().insert(engine.into(), data);
            Ok(())
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.volumes.borrow_mut().remove(engine);
            Ok(())
        }
    }

    impl ImageStore for World {
        fn free_bytes(&self) -> u64 {
            1 << 40
        }
        fn tag_exists(&self, name: &str) -> bool {
            self.images.borrow().contains_key(name.strip_prefix("localhost/").unwrap_or(name))
        }
        fn load(&self, archive: &Path, preview: &Preview, which: usize, name: &str) -> Result<String, String> {
            if self.image_fails.get() {
                return Err("the engine refused the image".into());
            }
            self.images.borrow_mut().insert(name.into(), std::fs::read(archive).unwrap());
            Ok(preview.images[which].id.clone())
        }
        fn untag(&self, name: &str) {
            self.images.borrow_mut().remove(name);
        }
        fn save(&self, name: &str, to: &Path) -> Result<(), String> {
            if self.image_fails.get() {
                return Err("the engine stopped".into());
            }
            std::fs::write(to, &self.images.borrow()[name.strip_prefix("localhost/").unwrap_or(name)]).map_err(|e| e.to_string())
        }
    }

    struct Look;

    impl Lookup for Look {
        fn own(&self, image: &str) -> Result<Option<String>, String> {
            Ok(image.contains("ducky-chat-1/").then(|| image.to_string()))
        }
        fn pinned(&self, image: &str) -> Result<String, String> {
            Ok(format!("{}@sha256:{}", image.split(':').next().unwrap(), "a".repeat(64)))
        }
        fn login(&self, image: &str) -> Option<String> {
            image.starts_with("ghcr.io/").then(|| "ghcr.io".into())
        }
        fn size(&self, _: &str) -> Option<u64> {
            Some(4096)
        }
    }

    const ROOT: &str = "/ducky/data/chat-1";

    /// The shop's checked copy as `stacks` keeps it.
    fn shop() -> Value {
        json!({
            "name": "ducky-ab12-shop",
            "services": {
                "web": {
                    "image": "localhost/ducky-chat-1/web:1", "pull_policy": "never", "labels": {"ducky.chat": "chat-1", "tier": "front"},
                    "environment": {"DATABASE_URL": format!("postgres://app:{CANARY}@db/shop"), "MODE": "live", "USE_TOKEN": "true"},
                    "command": ["serve", format!("--db-password={CANARY}")],
                    "networks": {"default": null, "ducky-net-team": null},
                    "volumes": [{"type": "bind", "source": format!("{ROOT}/work/html"), "target": "/html"}, {"type": "volume", "source": "ducky-attach-0123", "target": "/other"}],
                },
                "db": {
                    "image": "docker.io/library/postgres:16", "environment": {"POSTGRES_PASSWORD": CANARY, "POSTGRES_USER": "postgres"},
                    "volumes": [{"type": "volume", "source": "db", "target": "/var/lib/postgresql/data"}],
                },
                "queue": {"image": "ghcr.io/me/queue:2", "environment": {"QUEUE_KEY": "ghp_canarycanarycanary"}},
            },
            "volumes": {"db": {"external": true, "name": "ducky-vol-chat-1.shop.db"}, "ducky-attach-0123": {"external": true, "name": "ducky-vol-chat-1.blog.db"}},
            "networks": {"default": {"name": "ducky-ab12-shop_default", "ipam": {}}, "ducky-net-team": {"external": true, "name": "ducky-net-team"}},
            "secrets": {"tls": {"name": "ducky-ab12-shop_tls", "file": format!("{ROOT}/work/tls.pem")}},
        })
    }

    fn engine(chat: &str, project: &str) -> String {
        engine_name(&VolumeKey { chat: chat.into(), project: project.into(), name: "db".into() })
    }

    fn world() -> World {
        let world = World::default();
        world.volumes.borrow_mut().insert(engine("chat-1", "shop"), tar(&[("orders.db", b"order 42: two lamps")]));
        world.images.borrow_mut().insert("ducky-chat-1/web:1".into(), image().0);
        world
    }

    fn shop_plan() -> Plan {
        let saved = [("STRIPE_SECRET".to_string(), "sk_live_canary".to_string())];
        plan("chat-1", "shop", vec![("db".into(), engine("chat-1", "shop"), Some(2048))], Some(shop()), &Look, &[ROOT.into()], &saved).unwrap()
    }

    fn free(_: &Path) -> u64 {
        1 << 40
    }

    fn go() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn export(world: &World, dir: &Dir, dest: &Path) -> Result<Pack, String> {
        let place = Place { io: world, images: world, staging: &dir.0.join("staging"), free: &free, now: 7 };
        pack(&place, &shop_plan(), dest, &mut |_, _, _| {}, &go())
    }

    fn import(world: &World, volumes: &Volumes, dir: &Dir, from: &Path) -> Result<file::Unpacked, String> {
        let place = Place { io: world, images: world, staging: &dir.0.join("staging"), free: &free, now: 8 };
        unpack(&place, volumes, "chat-2", "store", &dir.0.join("box"), from, &mut |_, _, _| {}, &go())
    }

    fn staged_nothing(dir: &Dir) {
        let left = std::fs::read_dir(dir.0.join("staging")).map_or(0, |d| d.count());
        assert_eq!(left, 0, "staged parts are gone");
    }

    // --- export ------------------------------------------------------------------------

    #[test]
    fn no_secret_value_is_packed() {
        let (world, dir) = (world(), Dir::new("secret"));
        let dest = dir.0.join("shop.duckyproject");
        let made = export(&world, &dir, &dest).unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        for secret in [CANARY, "ghp_canary", "sk_live_canary"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{secret} is in the file");
        }
        let named: Vec<(&str, &str)> = made.needs.iter().map(|n| (n.kind.as_str(), n.name.as_str())).collect();
        assert_eq!(named, [("registry", "ghcr.io"), ("secret", "tls"), ("variable", "DATABASE_URL"), ("variable", "POSTGRES_PASSWORD"), ("variable", "QUEUE_KEY"), ("variable", "STRIPE_SECRET")]);
        // The compose copy asks for each again, and only for those.
        let text = shop_plan().compose.unwrap();
        let model: Value = serde_json::from_str(&text).unwrap();
        assert!(model["services"]["db"]["environment"]["POSTGRES_PASSWORD"].as_str().unwrap().starts_with("${POSTGRES_PASSWORD:?"));
        assert_eq!(model["services"]["db"]["environment"]["POSTGRES_USER"], "postgres");
        assert_eq!(model["services"]["web"]["environment"]["USE_TOKEN"], "true");
        assert!(model["services"]["web"]["command"][1].as_str().unwrap().starts_with("--db-password=${"), "{text}");
    }

    #[test]
    fn a_password_that_is_also_a_plain_name_is_hidden_only_where_it_is_the_password() {
        let model = json!({"services": {"db": {"image": "docker.io/library/postgres:16", "environment": {"POSTGRES_PASSWORD": "postgres", "POSTGRES_USER": "postgres"}}}});
        let out = portable(model, &[], &[]);
        let env = &out.model["services"]["db"]["environment"];
        assert!(env["POSTGRES_PASSWORD"].as_str().unwrap().starts_with("${"));
        assert_eq!(env["POSTGRES_USER"], "postgres");
        assert_eq!(out.model["services"]["db"]["image"], "docker.io/library/postgres:16");
    }

    #[test]
    fn two_services_with_different_passwords_get_their_own_variable() {
        let model = json!({"services": {"a": {"environment": {"DB_PASSWORD": "first-one"}}, "b": {"environment": ["DB_PASSWORD=second-one"]}}});
        let out = portable(model, &[], &[]);
        let var = |s: &str| out.model["services"][s]["environment"]["DB_PASSWORD"].as_str().unwrap().split(':').next().unwrap().to_string();
        assert_eq!((var("a").as_str(), var("b").as_str()), ("${DB_PASSWORD", "${b_DB_PASSWORD"));
        assert_eq!(out.needs.len(), 2);
    }

    #[test]
    fn the_compose_copy_names_nothing_of_this_pc() {
        let made = shop_plan();
        let text = made.compose.unwrap();
        for mine in ["ducky.chat", "ducky-vol-", "ducky-net-", "ducky-attach-", "ducky-ab12", ROOT, "pull_policy"] {
            assert!(!text.contains(mine), "{mine}: {text}");
        }
        let model: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(model["volumes"], json!({"db": {}}));
        assert_eq!(model["services"]["web"]["labels"], json!({"tier": "front"}));
        assert_eq!(model["services"]["web"]["volumes"][0]["source"], "../../work/html");
        assert_eq!(model["secrets"]["tls"]["file"], "../../work/tls.pem");
        // Registry images by digest only; the chat's own goes along as a part.
        assert_eq!(model["services"]["db"]["image"], format!("docker.io/library/postgres@sha256:{}", "a".repeat(64)));
        assert_eq!(made.public_images.len(), 2);
        assert_eq!(made.images.len(), 1);
        assert!(made.left_out.iter().any(|l| l.contains("work/html")), "{:?}", made.left_out);
    }

    #[test]
    fn a_failed_pack_leaves_no_file() {
        let (world, dir) = (world(), Dir::new("fail"));
        let dest = dir.0.join("shop.duckyproject");
        world.image_fails.set(true);
        let why = export(&world, &dir, &dest).unwrap_err();
        assert!(why.contains("the engine stopped"), "{why}");
        assert_eq!(dir.names(), ["staging"], "no file, whole or partial");
        staged_nothing(&dir);

        // A running project is refused in words, and a cancel keeps nothing either.
        world.image_fails.set(false);
        world.writer.set(true);
        assert!(export(&world, &dir, &dest).unwrap_err().starts_with("Stop the project first: shop-db-1"));
        world.writer.set(false);
        let place = Place { io: &world, images: &world, staging: &dir.0.join("staging"), free: &free, now: 7 };
        assert!(pack(&place, &shop_plan(), &dest, &mut |_, _, _| {}, &AtomicBool::new(true)).is_err());
        assert_eq!(dir.names(), ["staging"]);
        staged_nothing(&dir);
    }

    #[test]
    fn a_full_drive_stops_the_export() {
        let (world, dir) = (world(), Dir::new("full"));
        let dest = dir.0.join("shop.duckyproject");
        let small = |path: &Path| if path.starts_with(dir.0.join("staging")) { 1 << 40 } else { 1 << 20 };
        let place = Place { io: &world, images: &world, staging: &dir.0.join("staging"), free: &small, now: 7 };
        let why = pack(&place, &shop_plan(), &dest, &mut |_, _, _| {}, &go()).unwrap_err();
        assert!(why.contains("Not enough free space on the chosen drive"), "{why}");
        assert_eq!(dir.names(), ["staging"]);
    }

    #[test]
    fn an_export_never_replaces_a_file_or_lands_in_a_sandbox() {
        let dir = Dir::new("dest");
        let boxes = dir.0.join("sandboxes");
        std::fs::create_dir_all(&boxes).unwrap();
        let at = |name: &str| dir.0.join(name).to_string_lossy().into_owned();
        assert_eq!(destination(&at("shop"), &boxes).unwrap(), dir.0.join("shop.duckyproject"));
        assert_eq!(destination(&at("shop.v2"), &boxes).unwrap(), dir.0.join("shop.v2.duckyproject"));
        std::fs::write(dir.0.join("shop.duckyproject"), b"mine").unwrap();
        assert!(destination(&at("shop"), &boxes).unwrap_err().contains("already exists"));
        assert!(destination(&at("sandboxes/shop"), &boxes).unwrap_err().contains("outside Ducky's sandboxes"));
        assert!(destination(&at("gone/shop"), &boxes).unwrap_err().contains("doesn't exist"));
        assert!(destination("shop.duckyproject", &boxes).is_err());
    }

    #[test]
    fn a_project_with_neither_data_nor_a_stack_is_refused() {
        assert!(plan("chat-1", "gone", Vec::new(), None, &Look, &[], &[]).unwrap_err().contains("no project named gone"));
        let only_data = plan("chat-1", "shop", vec![("db".into(), "e".into(), None)], None, &Look, &[], &[]).unwrap();
        assert!(only_data.compose.is_none() && only_data.left_out[0].starts_with("The compose file"));
    }

    // --- import ------------------------------------------------------------------------

    #[test]
    fn a_project_comes_in_under_new_names_and_nothing_starts() {
        let (here, dir) = (world(), Dir::new("trip"));
        let dest = dir.0.join("shop.duckyproject");
        export(&here, &dir, &dest).unwrap();
        assert_eq!(open(&dest).unwrap().parts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["db", "localhost/ducky-chat-1/web:1", "compose.yaml"]);

        let (there, volumes) = (World::default(), Volumes::in_memory());
        let got = import(&there, &volumes, &dir, &dest).unwrap();
        assert_eq!(there.volumes.borrow()[&engine("chat-2", "store")], here.volumes.borrow()[&engine("chat-1", "shop")], "order 42 came across");
        assert!(volumes.access("chat-2", "store", "db").is_ok(), "the project's stack will mount it");
        assert_eq!(got.images, [("ducky-chat-2/web:1".to_string(), image().1)]);
        assert_eq!(got.result["compose"], "work/store/compose.yaml");
        let model: Value = serde_json::from_slice(&std::fs::read(dir.0.join("box/work/store/compose.yaml")).unwrap()).unwrap();
        assert_eq!(model["services"]["web"]["image"], "localhost/ducky-chat-2/web:1");
        assert_eq!(got.result["needs"].as_array().unwrap().len(), 6);
        staged_nothing(&dir);

        // The same name again is refused, and the first import stays.
        assert!(import(&there, &volumes, &dir, &dest).unwrap_err().contains("already has saved data"));
        assert_eq!(there.volumes.borrow().len(), 1);
    }

    /// A file as a stranger could write it: every hash right, the content not.
    fn forged(dir: &Dir, parts: &[(PartKind, &str, Vec<u8>)]) -> PathBuf {
        let (mut bytes, mut listed) = (MAGIC.to_vec(), Vec::new());
        for (kind, name, data) in parts {
            bytes.extend(data);
            let source = crate::sandbox::backup::Source { chat: "moved".into(), project: "moved".into(), name: name.to_string(), engine: "packed".into() };
            let backup = (*kind == PartKind::Volume).then(|| crate::sandbox::backup::Manifest {
                format: crate::sandbox::backup::FORMAT_VERSION, source, created: 1, archive: "../../out.tar".into(), archive_bytes: data.len() as u64, sha256: hex(data), entries: Vec::new(), protected: false, scheduled: false,
            });
            listed.push(Part { kind: *kind, name: name.to_string(), bytes: data.len() as u64, sha256: hex(data), backup });
        }
        let pack = Pack { format: FORMAT, name: "shop".into(), created: 1, platform: host_platform().to_string(), parts: listed, public_images: Vec::new(), needs: Vec::new(), left_out: Vec::new() };
        let text = serde_json::to_vec(&pack).unwrap();
        bytes.extend(&text);
        bytes.extend(&Sha256::digest(&text)[..]);
        bytes.extend((text.len() as u64).to_le_bytes());
        bytes.extend(END);
        let at = dir.0.join("forged.duckyproject");
        std::fs::write(&at, bytes).unwrap();
        at
    }

    #[test]
    fn a_path_out_of_the_archive_is_refused() {
        let dir = Dir::new("forged");
        let compose = |service: Value| serde_json::to_vec(&json!({"services": {"web": service}})).unwrap();
        let image = "docker.io/library/nginx@sha256:aa";
        let cases: Vec<(PartKind, &str, Vec<u8>)> = vec![
            (PartKind::Volume, "db", tar(&[("../../evil.sh", b"x")])),
            (PartKind::Volume, "../db", tar(&[("a", b"x")])),
            (PartKind::Compose, "compose.yaml", compose(json!({"image": image, "volumes": [{"type": "bind", "source": "../../../../outside", "target": "/x"}]}))),
            (PartKind::Compose, "compose.yaml", compose(json!({"image": image, "privileged": true}))),
            (PartKind::Compose, "compose.yaml", compose(json!({"image": image, "build": {"context": "/"}}))),
        ];
        for case in cases {
            let what = format!("{:?} {}", case.0, case.1);
            let file = forged(&dir, &[case]);
            let (there, volumes) = (World::default(), Volumes::in_memory());
            assert!(import(&there, &volumes, &dir, &file).is_err(), "{what} came in");
            assert!(there.volumes.borrow().is_empty() && volumes.list("chat-2").is_empty(), "{what}");
            assert!(!dir.0.join("box/work/store/compose.yaml").exists(), "{what}");
            staged_nothing(&dir);
        }
        // The same helper with nothing wrong comes in, so the refusals above are the content's.
        let good = forged(&dir, &[(PartKind::Compose, "compose.yaml", compose(json!({"image": image, "volumes": [{"type": "bind", "source": "../../work/html", "target": "/x"}]})))]);
        import(&World::default(), &Volumes::in_memory(), &dir, &good).unwrap();
    }

    #[test]
    fn a_taken_name_gets_the_next_free_one() {
        let taken = |name: &str| ["shop", "shop-2"].contains(&name);
        assert_eq!(free_name("shop", &taken), "shop-3");
        assert_eq!(free_name("My_Shop", &taken), "my-shop");
        assert_eq!(free_name("__", &taken), "project");
        assert!(crate::sandbox::vm::stacks::stack_name_ok(&free_name(&"x".repeat(60), &|name: &str| name.len() < 29)));
    }

    #[test]
    fn a_failed_import_leaves_nothing() {
        let (here, dir) = (world(), Dir::new("undo"));
        let dest = dir.0.join("shop.duckyproject");
        export(&here, &dir, &dest).unwrap();
        let (there, volumes) = (World::default(), Volumes::in_memory());
        there.image_fails.set(true);
        assert!(import(&there, &volumes, &dir, &dest).unwrap_err().contains("the engine refused the image"));
        assert!(there.volumes.borrow().is_empty() && there.images.borrow().is_empty());
        assert!(volumes.list("chat-2").is_empty());
        assert!(!dir.0.join("box/work/store/compose.yaml").exists());
        staged_nothing(&dir);
    }

    #[test]
    fn a_wrong_cut_or_changed_file_says_so() {
        let (world, dir) = (world(), Dir::new("bad"));
        let dest = dir.0.join("shop.duckyproject");
        export(&world, &dir, &dest).unwrap();
        let good = std::fs::read(&dest).unwrap();
        let bad = dir.0.join("bad.duckyproject");
        let says = |bytes: &[u8]| {
            std::fs::write(&bad, bytes).unwrap();
            open(&bad).map(drop).unwrap_err()
        };
        assert!(says(b"PK\x03\x04 a zip file, not ours").contains("not a project file"));
        assert!(says(&good[..good.len() / 2]).contains("cut short"));
        assert!(says(&MAGIC[..]).contains("cut short"));
        let mut newer = good.clone();
        newer[15] = 9;
        assert!(says(&newer).contains("newer Ducky"));
        let mut manifest = good.clone();
        let at = good.len() - 60;
        manifest[at] ^= 1;
        assert!(says(&manifest).contains("damaged"));
        assert!(good.ends_with(END));
    }

    #[test]
    fn a_changed_part_is_refused() {
        let (world, dir) = (world(), Dir::new("changed"));
        let dest = dir.0.join("shop.duckyproject");
        export(&world, &dir, &dest).unwrap();
        let mut part = std::fs::read(&dest).unwrap();
        part[MAGIC.len() + 600] ^= 1;
        let bad = dir.0.join("bad.duckyproject");
        std::fs::write(&bad, &part).unwrap();
        let (there, volumes) = (World::default(), Volumes::in_memory());
        assert!(import(&there, &volumes, &dir, &bad).unwrap_err().contains("recorded sha256"));
        assert!(there.volumes.borrow().is_empty());
    }
}
