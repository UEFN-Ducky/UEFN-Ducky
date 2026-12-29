//! Saves a sandbox as a template and starts new ones from it.
//!
//! A template is a folder in Ducky's private data (`sandbox-templates/<id>`): `template.json`
//! and the chosen folders under `files/`. A sandbox that runs as a Linux box also has its
//! box's file system, committed in the VM as `ducky-template:<id>`. Volumes, the project's
//! files (every folder that is a git checkout) and secret values are never in it.
//!
//! Saving never starts the sandbox: `podman commit` and the folder copy work on a stopped one
//! and on one that no longer starts, so a template is also the way to get its files back.
//!
//! A saved template never changes. Saving under the same name makes a new one; a sandbox keeps
//! the one it started from ([`image_for`]) until it is cleared.
//!
//! [`export`] writes one file with a hash per entry and one over the whole file. An imported
//! file is foreign: its image only ever runs in the VM, and its rules can only be tighter than
//! the ones in force ([`Rules::tighter`]).
#![allow(clippy::disallowed_methods)] // sync code only: the async callers use `blocking` or a tab job

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::image_archive::{self, disk_free, host_platform, ImageStore, SPACE_MARGIN};
use super::panel::refusal;
use super::vm::contracts::{Commands, JobSpec, OperationKey, OwnerKey};
use super::vm::guest::box_name;
use super::{paths, platform_notice, runtimes, walls};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The VM's name for a template's image, before its id.
pub const REPO: &str = "ducky-template";
/// What a template never holds, as every answer says it.
pub const NOT_IN_IT: &str = "Volumes, the project's files and secret values are not in it.";
/// The sandbox folders a template may take from.
const ROOTS: [&str; 4] = ["home", "work", "downloads", "appdata"];
/// Named in the found list when the box itself could not be looked into.
pub const UNCHECKED: &str = "the box's own files (they could not be checked)";
const MAX_FILES: usize = 200_000;
const MAX_HEADER: u64 = 64 << 20;
const MAGIC: &[u8] = b"DUCKY-TEMPLATE-1\n";
const QUICK: Duration = Duration::from_secs(120);
const SLOW: Duration = Duration::from_secs(1800);

// ── what a template is ──────────────────────────────────────────────────────

/// What a sandbox may reach, loosest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    #[default]
    Open,
    /// Only the names in `allow`.
    Names,
    Nothing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub network: Reach,
    pub allow: BTreeSet<String>,
    pub block: BTreeSet<String>,
}

impl Rules {
    /// `self`, tightened by `wanted`: never reaches more than `self` does.
    pub fn tighter(&self, wanted: &Rules) -> Rules {
        let allow = match (self.network, wanted.network) {
            (Reach::Names, Reach::Names) => self.allow.intersection(&wanted.allow).cloned().collect(),
            (Reach::Names, _) => self.allow.clone(),
            (_, Reach::Names) => wanted.allow.clone(),
            _ => BTreeSet::new(),
        };
        Rules { network: self.network.max(wanted.network), allow, block: self.block.union(&wanted.block).cloned().collect() }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Template {
    pub id: String,
    pub name: String,
    pub note: String,
    /// Unix seconds.
    pub made: u64,
    /// `amd64`, `arm64`.
    pub arch: String,
    /// The PC's system for a template with folders of a walled sandbox (its programs are that
    /// system's); "linux" for a Linux box.
    pub system: String,
    /// The Linux of its box (`vm::image::BOX_OSES`); "" = not a box.
    pub os: String,
    /// The image's id in the VM; "" = no image.
    pub image_id: String,
    pub size_bytes: u64,
    pub runtimes: Vec<String>,
    pub folders: Vec<String>,
    /// Names only, never values.
    pub env_names: Vec<String>,
    pub rules: Rules,
    /// Files that look like keys and were left out, and checkouts.
    pub left_out: Vec<String>,
    /// Why a part is missing ("" = whole).
    pub problem: String,
    pub imported: bool,
    /// A newer one has its name; kept while a sandbox still uses it.
    pub replaced: bool,
}

impl Template {
    pub fn image(&self) -> String {
        format!("{REPO}:{}", self.id)
    }

    /// Ok on a PC it runs on, else the sentence.
    pub fn runs_here(&self) -> Result<(), String> {
        let arch = host_platform().arch;
        if self.arch != arch {
            return Err(format!("The template \"{}\" was made on a PC with another CPU type ({}); this PC is {arch}, so it can't run here.", self.name, self.arch));
        }
        if self.os.is_empty() && self.system != std::env::consts::OS {
            return Err(format!("The template \"{}\" holds programs for {}; this PC runs {}, so it can't be used here.", self.name, self.system, std::env::consts::OS));
        }
        Ok(())
    }
}

/// `chats.json`: the template a sandbox started from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pin {
    pub template: String,
    pub rules: Rules,
}

static LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

fn held() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn bad(error: impl Into<String>) -> Value {
    refusal("invalid", error.into(), None)
}

fn failed(error: impl Into<String>) -> Value {
    refusal("failed", error.into(), None)
}

fn now() -> u64 {
    paths::now() as u64
}

fn valid_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn name_ok(name: &str) -> Result<(), Value> {
    let fine = (1..=40).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || " ._-".contains(c))
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.trim_end() == name;
    if fine { Ok(()) } else { Err(bad("A template's name has 1 to 40 letters, digits, spaces, dots, dashes or underscores, and starts with a letter or digit.")) }
}

/// The folders with the templates.
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn this_ducky() -> Store {
        Store { dir: crate::app_data_dir().join("sandbox-templates") }
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    /// Every saved template, newest first, the replaced ones too.
    pub fn all(&self) -> Vec<Template> {
        let mut out: Vec<Template> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(valid_id))
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path().join("template.json")).ok()?).ok())
            .collect();
        out.sort_by(|a, b| b.made.cmp(&a.made).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn find(&self, name: &str) -> Option<Template> {
        self.all().into_iter().find(|t| !t.replaced && t.name.eq_ignore_ascii_case(name))
    }

    fn by_id(&self, id: &str) -> Option<Template> {
        self.all().into_iter().find(|t| t.id == id)
    }

    fn read<T: for<'a> Deserialize<'a> + Default>(&self, file: &str) -> T {
        fs::read(self.dir.join(file)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn write<T: Serialize>(&self, file: &Path, value: &T) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
        let part = file.with_extension("json.part");
        fs::create_dir_all(file.parent().unwrap_or(&self.dir))
            .and_then(|()| fs::write(&part, text))
            .and_then(|()| fs::rename(&part, file))
            .map_err(|e| format!("Could not save the template's record: {e}"))
    }

    pub fn pins(&self) -> BTreeMap<String, Pin> {
        self.read("chats.json")
    }

    fn save_pins(&self, pins: &BTreeMap<String, Pin>) -> Result<(), String> {
        self.write(&self.dir.join("chats.json"), pins)
    }

    /// The template new sandboxes of `project` start from.
    pub fn default_for(&self, project: &str) -> Option<String> {
        self.read::<BTreeMap<String, String>>("defaults.json").remove(project)
    }

    fn set_default(&self, project: &str, name: &str) -> Result<(), String> {
        let mut all: BTreeMap<String, String> = self.read("defaults.json");
        if name.is_empty() {
            all.remove(project);
        } else {
            all.insert(project.to_string(), name.to_string());
        }
        self.write(&self.dir.join("defaults.json"), &all)
    }

    /// Chats whose sandbox started from the template `id`.
    pub fn used_by(&self, id: &str) -> Vec<String> {
        self.pins().into_iter().filter(|(_, pin)| pin.template == id).map(|(chat, _)| chat).collect()
    }

    /// Older versions no sandbox uses any more.
    fn drop_unused_versions(&self, engine: Option<&dyn Commands>) {
        for old in self.all().into_iter().filter(|t| t.replaced && self.used_by(&t.id).is_empty()) {
            let _ = self.remove(engine, &old);
        }
    }

    /// The image first: while it can't be removed the record stays, so it is not forgotten.
    fn remove(&self, engine: Option<&dyn Commands>, t: &Template) -> Result<(), String> {
        if !t.image_id.is_empty() {
            let engine = engine.ok_or_else(|| super::vm::NO_ENGINE.to_string())?;
            podman(engine, &["image", "rm", "--ignore", &t.image()], QUICK)?;
        }
        fs::remove_dir_all(self.folder(&t.id)).map_err(|e| format!("Could not delete the template's folder: {e}"))
    }

    /// What the storage page and the cleanup clock keep, for `storage::preview_cleanup`'s
    /// `protect`: every template's image, by its name and its id.
    pub fn protect(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for t in self.all().into_iter().filter(|t| !t.image_id.is_empty()) {
            let why = format!("template \"{}\"", t.name);
            out.insert(t.image(), why.clone());
            out.insert(t.image_id.clone(), why);
        }
        out
    }
}

/// [`Store::protect`] of this Ducky.
pub fn protect() -> BTreeMap<String, String> {
    Store::this_ducky().protect()
}

/// The image `chat`'s box starts from; None = its Linux's own box image.
pub fn image_for(chat: &str) -> Option<String> {
    let store = Store::this_ducky();
    let id = store.pins().remove(chat)?.template;
    store.by_id(&id).filter(|t| !t.image_id.is_empty()).map(|t| format!("localhost/{}", t.image()))
}

/// The rules `chat`'s template tightened; None = it has none.
pub fn rules_for(chat: &str) -> Option<Rules> {
    Store::this_ducky().pins().remove(chat).map(|pin| pin.rules).filter(|rules| *rules != Rules::default())
}

/// A cleared sandbox no longer holds its template.
pub fn forget(chat: &str) {
    let store = Store::this_ducky();
    let _one = held();
    let mut pins = store.pins();
    if pins.remove(chat).is_some() {
        let _ = store.save_pins(&pins);
    }
}

fn podman(engine: &dyn Commands, args: &[&str], timeout: Duration) -> Result<String, String> {
    let op = OperationKey(format!("template:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout };
    let out = engine.run(&op, &OwnerKey::new("ducky", "templates"), &job).map_err(|e| e.to_string())?;
    if out.exit_code == 0 {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let said = String::from_utf8_lossy(&out.stderr).lines().map(str::trim).rfind(|l| !l.is_empty()).map(String::from);
    Err(said.unwrap_or_else(|| format!("podman {} ended with {}", args.first().unwrap_or(&""), out.exit_code)))
}

// ── what looks like a key ───────────────────────────────────────────────────

/// Does the file at `path` (with `/`) look like a key or a tool's saved sign-in? By its name.
pub fn key_name(path: &str) -> bool {
    let path = format!("/{}", path.trim_start_matches('/').to_ascii_lowercase());
    let name = path.rsplit('/').next().unwrap_or_default();
    const NAMES: [&str; 16] = [
        ".npmrc", ".yarnrc.yml", ".netrc", "_netrc", ".git-credentials", ".pypirc", ".env", ".pgpass", "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519",
        ".credentials.json", "application_default_credentials.json", "accesstokens.json", ".vault-token",
    ];
    const ENDS: [&str; 13] = [
        "/.aws/credentials", "/.docker/config.json", "/containers/auth.json", "/gh/hosts.yml", "/github cli/hosts.yml", "/.codex/auth.json", "/.cargo/credentials",
        "/.cargo/credentials.toml", "/.kube/config", "/.azure/msal_token_cache.json", "/gcloud/credentials.db", "/.gem/credentials", "/.terraform.d/credentials.tfrc.json",
    ];
    // Shipped certificate lists are public, and every Linux has them.
    let public = path.starts_with("/etc/ssl/certs/") || path.starts_with("/etc/pki/") || ["/usr/share/", "/node_modules/", "/site-packages/", "/dist-packages/"].iter().any(|dir| path.contains(dir));
    NAMES.contains(&name)
        || (name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".sample"))
        || ENDS.iter().any(|end| path.ends_with(end))
        || (!public && [".pem", ".key", ".p12", ".pfx", ".keystore", ".kdbx"].iter().any(|ext| name.ends_with(ext)))
}

/// By its content: a private key's first line, or the shape of a well-known token.
fn key_text(text: &str) -> bool {
    static SHAPES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        super::policy::small_regex(r"-----BEGIN [A-Z ]*PRIVATE KEY-----|\bgh[pousr]_[A-Za-z0-9]{30}|\bgithub_pat_[A-Za-z0-9_]{30}|\bsk-[A-Za-z0-9_-]{30}|\bAKIA[0-9A-Z]{16}\b|\bxox[bap]-[A-Za-z0-9-]{20}|\bnpm_[A-Za-z0-9]{30}|\bglpat-[A-Za-z0-9_-]{20}")
    });
    SHAPES.is_match(text)
}

fn key_file(rel: &str, file: &Path, bytes: u64) -> bool {
    if key_name(rel) {
        return true;
    }
    // ponytail: only small files outside installed packages are read; those hold test keys by the hundred.
    if bytes == 0 || bytes > 64 * 1024 || rel.contains("/node_modules/") || rel.contains("/site-packages/") {
        return false;
    }
    fs::read(file).is_ok_and(|b| key_text(&String::from_utf8_lossy(&b)))
}

// ── the folders ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
struct Found {
    /// Relative to the sandbox, with `/`.
    rel: String,
    bytes: u64,
    /// A link's target, itself inside its folder.
    link: Option<String>,
}

#[derive(Debug, Default)]
struct Walk {
    files: Vec<Found>,
    keys: Vec<String>,
    checkouts: Vec<String>,
}

/// A path inside one of [`ROOTS`], with `/`, that can't lead out on any system.
fn safe_rel(rel: &str) -> bool {
    let mut parts = rel.split('/');
    parts.next().is_some_and(|root| ROOTS.contains(&root))
        && rel.len() <= 1024
        && !rel.contains(['\\', ':', '\0'])
        && rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Whether a link at `rel` to `target` stays in its sandbox folder. `..` counts only at the
/// start: after a name that is a link itself it would climb from wherever that link leads.
fn link_inside(rel: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains(['\\', ':', '\0']) {
        return false;
    }
    let (mut above, mut named) = (rel.split('/').count() - 1, false);
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if above > 1 && !named => above -= 1,
            ".." => return false,
            _ => named = true,
        }
    }
    true
}

/// A folder on the way to `root/rel` is a link (a junction too): what is written there lands
/// wherever it points.
fn through_a_link(root: &Path, rel: &str) -> bool {
    let mut at = root.to_path_buf();
    let folders = rel.rsplit_once('/').map_or("", |(folders, _)| folders);
    folders.split('/').any(|part| {
        at.push(part);
        fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

fn walk(sandbox: &Path, folder: &str, out: &mut Walk) -> Result<(), String> {
    if !safe_rel(folder) {
        return Err(format!("'{folder}' is not a folder of the sandbox: choose one in {}.", ROOTS.join(", ")));
    }
    // A chosen folder that is itself a link would be read from wherever it points.
    let mut above = sandbox.to_path_buf();
    for part in folder.split('/') {
        above.push(part);
        if fs::symlink_metadata(&above).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("'{folder}' is a link, not a folder of the sandbox."));
        }
    }
    let mut todo = vec![folder.to_string()];
    while let Some(dir) = todo.pop() {
        let full = sandbox.join(&dir);
        // The project's own files: a clone has a `.git` folder, a worktree a `.git` file.
        if full.join(".git").exists() {
            out.checkouts.push(dir);
            continue;
        }
        let Ok(entries) = fs::read_dir(&full) else { continue };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(String::from) else { continue };
            let rel = format!("{dir}/{name}");
            let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
            if !safe_rel(&rel) {
                continue;
            }
            if meta.file_type().is_symlink() {
                let target = fs::read_link(entry.path()).ok().and_then(|t| t.to_str().map(String::from)).unwrap_or_default();
                if link_inside(&rel, &target) {
                    out.files.push(Found { rel, bytes: 0, link: Some(target) });
                }
            } else if meta.is_dir() {
                todo.push(rel);
            } else if meta.is_file() {
                if key_file(&rel, &entry.path(), meta.len()) {
                    out.keys.push(rel);
                } else {
                    out.files.push(Found { rel, bytes: meta.len(), link: None });
                }
            }
            if out.files.len() > MAX_FILES {
                return Err(format!("These folders hold more than {MAX_FILES} files. Choose smaller ones."));
            }
        }
    }
    Ok(())
}

fn walk_all(sandbox: &Path, folders: &[String]) -> Result<Walk, String> {
    let mut out = Walk::default();
    for folder in folders {
        // A folder inside another chosen one is already in it.
        if !folders.iter().any(|other| other != folder && folder.starts_with(&format!("{other}/"))) {
            walk(sandbox, folder, &mut out)?;
        }
    }
    out.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    out.files.dedup_by(|a, b| a.rel == b.rel);
    out.keys.sort();
    out.checkouts.sort();
    Ok(out)
}

#[cfg(unix)]
fn make_link(target: &str, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}
/// Windows needs a right for links that a person seldom has; npm and pip make none there.
#[cfg(not(unix))]
fn make_link(_: &str, _: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Copy `files` from `from` to `to`; a file already there stays. Returns the bytes copied and
/// how many were already there.
fn copy_files(from: &Path, to: &Path, files: &[Found]) -> Result<(u64, usize), String> {
    let (mut bytes, mut kept) = (0, 0);
    let linked = |f: &Found| format!("A folder on the way to {} is a link, so nothing is written there. Remove the link and try again.", f.rel);
    // Looked at before the first copy, so a refusal leaves nothing half done.
    if let Some(f) = files.iter().find(|f| through_a_link(to, &f.rel)) {
        return Err(linked(f));
    }
    for f in files {
        let dest = to.join(&f.rel);
        // Again: a link copied just now may stand in the way of the next one.
        if through_a_link(to, &f.rel) {
            return Err(linked(f));
        }
        if fs::symlink_metadata(&dest).is_ok() {
            kept += 1;
            continue;
        }
        let put = || -> std::io::Result<u64> {
            fs::create_dir_all(dest.parent().unwrap_or(to))?;
            match &f.link {
                Some(target) => make_link(target, &dest).map(|()| 0),
                None => fs::copy(from.join(&f.rel), &dest),
            }
        };
        bytes += put().map_err(|e| format!("Could not copy {}: {e}", f.rel))?;
    }
    Ok((bytes, kept))
}

// ── save ────────────────────────────────────────────────────────────────────

/// What to save.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub chat: String,
    pub sandbox: PathBuf,
    /// The Linux its box runs; "" = a walled sandbox of this PC.
    pub os: String,
    pub name: String,
    pub note: String,
    pub folders: Vec<String>,
    /// Files of the box that look like a key and that the person said yes to.
    pub accept: Vec<String>,
    pub replace: bool,
    pub runtimes: Vec<String>,
    pub env_names: Vec<String>,
    pub rules: Rules,
}

/// Files the box changed that look like keys. Asks no program inside the box, so a stopped or
/// broken one answers too.
fn keys_in_box(engine: Option<&dyn Commands>, chat: &str) -> Vec<String> {
    let said = engine.ok_or_else(String::new).and_then(|e| podman(e, &["diff", "--format", "json", &box_name(chat)], QUICK));
    let Some(changes) = said.ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return vec![UNCHECKED.into()] };
    let mut out: Vec<String> = ["added", "changed"]
        .iter()
        .flat_map(|kind| changes[*kind].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|path| key_name(path))
        .map(String::from)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What saving would take, before anything is written.
pub fn check(engine: Option<&dyn Commands>, ask: &Ask) -> Result<Value, Value> {
    let seen = walk_all(&ask.sandbox, &ask.folders).map_err(bad)?;
    let in_box = if ask.os.is_empty() { Vec::new() } else { keys_in_box(engine, &ask.chat) };
    Ok(json!({
        "ok": true, "box": !ask.os.is_empty(), "folders": ask.folders,
        "size_bytes": seen.files.iter().map(|f| f.bytes).sum::<u64>(),
        // Left out by themselves; the box's own files need the person's yes (`accept`).
        "keys_left_out": seen.keys, "keys_in_box": in_box, "checkouts_left_out": seen.checkouts,
        "runtimes": ask.runtimes, "env_names": ask.env_names, "not_in_it": NOT_IN_IT,
    }))
}

pub fn save(store: &Store, engine: Option<&dyn Commands>, ask: &Ask) -> Result<Template, Value> {
    name_ok(&ask.name)?;
    let _one = held();
    let before = store.find(&ask.name);
    if before.is_some() && !ask.replace {
        return Err(refusal("conflict", format!("There is already a template \"{}\".", ask.name), Some("Choose another name, or replace it. Sandboxes that started from it stay as they are.")));
    }
    let seen = walk_all(&ask.sandbox, &ask.folders).map_err(bad)?;
    let vm = !ask.os.is_empty();
    if vm {
        let new: Vec<String> = keys_in_box(engine, &ask.chat).into_iter().filter(|k| !ask.accept.contains(k)).collect();
        if !new.is_empty() {
            let mut out = refusal("confirm", "These files in the sandbox look like keys or saved sign-ins, and would be in the template.".into(), Some("Sign out of those tools or delete the files, or say yes to each."));
            out["keys_in_box"] = json!(new);
            return Err(out);
        }
    }
    let bytes: u64 = seen.files.iter().map(|f| f.bytes).sum();
    if disk_free(&store.dir) < bytes.saturating_add(SPACE_MARGIN) {
        return Err(failed(format!("The template needs {} MB, more than this PC has free. Nothing was saved.", bytes >> 20)));
    }
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(12).collect::<String>().to_ascii_lowercase();
    let mut t = Template {
        id: id.clone(),
        name: ask.name.clone(),
        note: ask.note.chars().take(300).collect(),
        made: now(),
        arch: host_platform().arch,
        system: if vm { "linux".into() } else { std::env::consts::OS.into() },
        os: ask.os.clone(),
        runtimes: ask.runtimes.clone(),
        folders: ask.folders.clone(),
        env_names: ask.env_names.clone(),
        rules: ask.rules.clone(),
        left_out: seen.keys.iter().chain(&seen.checkouts).cloned().collect(),
        ..Template::default()
    };
    let part = store.dir.join(format!("{id}.part"));
    let undo = |t: &Template, why: String| {
        let _ = fs::remove_dir_all(&part);
        if let (false, Some(engine)) = (t.image_id.is_empty(), engine) {
            let _ = podman(engine, &["image", "rm", "--ignore", &t.image()], QUICK);
        }
        failed(why)
    };
    let copied = fs::create_dir_all(part.join("files")).map_err(|e| format!("Could not make the template's folder: {e}")).and_then(|()| copy_files(&ask.sandbox, &part.join("files"), &seen.files));
    t.size_bytes = copied.map_err(|why| undo(&t, why))?.0;
    if vm {
        match engine.ok_or_else(|| super::vm::NO_ENGINE.to_string()).and_then(|e| commit(e, &ask.chat, &t)) {
            Ok((image_id, size)) => {
                t.image_id = image_id;
                t.size_bytes += size;
            }
            // The way to get files back: the folders are saved even when the box is lost.
            Err(why) if !seen.files.is_empty() => t.problem = format!("The box itself could not be saved ({why}); the template holds the folders only."),
            Err(why) => return Err(undo(&t, format!("The box could not be saved: {why}. No folder was chosen, so nothing was saved."))),
        }
    }
    let landed = store.write(&part.join("template.json"), &t).and_then(|()| fs::rename(&part, store.folder(&id)).map_err(|e| format!("Could not save the template: {e}")));
    landed.map_err(|why| undo(&t, why))?;
    if let Some(mut old) = before {
        old.replaced = true;
        let _ = store.write(&store.folder(&old.id).join("template.json"), &old);
        store.drop_unused_versions(engine);
    }
    Ok(t)
}

/// The box as an image: `(image id, bytes)`. `commit` leaves mounted folders and volumes out.
fn commit(engine: &dyn Commands, chat: &str, t: &Template) -> Result<(String, u64), String> {
    let image = t.image();
    let label = format!("LABEL ducky.template={}", t.id);
    // `--pause=false`: pausing needs cgroup rights a rootless machine may not have.
    podman(engine, &["commit", "--pause=false", "--change", &label, &box_name(chat), &image], SLOW)?;
    let said = podman(engine, &["image", "inspect", "--format", "{{.Id}} {{.Size}}", &image], QUICK)?;
    let mut words = said.split_whitespace();
    let id = words.next().unwrap_or_default().trim_start_matches("sha256:").to_string();
    if id.is_empty() {
        return Err("Podman named no image".into());
    }
    Ok((id, words.next().and_then(|n| n.parse().ok()).unwrap_or(0)))
}

// ── start from one ──────────────────────────────────────────────────────────

/// A sandbox that starts from the template `name`: its folders are copied in (a file already
/// there stays) and its box starts from the template's image. `set_os` saves the Linux of its
/// box. `mine`: the rules in force. With `again`, a sandbox that already has a box gets a new one.
pub fn start_from(store: &Store, engine: Option<&dyn Commands>, chat: &str, sandbox: &Path, name: &str, mine: &Rules, again: bool, set_os: &dyn Fn(&str) -> Result<(), String>) -> Result<Value, Value> {
    let _one = held();
    let t = store.find(name).ok_or_else(|| {
        let names: Vec<String> = store.all().into_iter().filter(|t| !t.replaced).map(|t| t.name).collect();
        let saved = if names.is_empty() { "No template is saved yet.".to_string() } else { format!("Saved: {}.", names.join(", ")) };
        refusal("not_found", format!("There is no template \"{name}\"."), Some(saved.as_str()))
    })?;
    t.runs_here().map_err(|why| refusal("unsupported", why, None))?;
    if !t.image_id.is_empty() {
        let engine = engine.ok_or_else(|| refusal("disconnected", super::vm::NO_ENGINE.into(), None))?;
        podman(engine, &["image", "exists", &t.image()], QUICK).map_err(|_| failed(format!("The image of \"{}\" is no longer in Ducky's Linux VM. Import the template again, or save a new one.", t.name)))?;
        if !again && podman(engine, &["container", "exists", &box_name(chat)], QUICK).is_ok() {
            return Err(refusal("confirm", "This sandbox already has a box. Starting from a template makes a new one, and what was installed inside is lost.".into(), Some("Use the template in a new chat, or say yes to a new box.")));
        }
        set_os(&t.os).map_err(|why| refusal("unsupported", why, None))?;
    }
    let from = store.folder(&t.id).join("files");
    let mut files = Vec::new();
    list_saved(&from, &mut files).map_err(failed)?;
    let (_, kept) = copy_files(&from, sandbox, &files).map_err(failed)?;
    let rules = mine.tighter(&t.rules);
    let mut pins = store.pins();
    pins.insert(chat.to_string(), Pin { template: t.id.clone(), rules: rules.clone() });
    store.save_pins(&pins).map_err(failed)?;
    store.drop_unused_versions(engine);
    Ok(json!({
        "ok": true, "template": t.name, "id": t.id, "box": !t.image_id.is_empty(), "files": files.len() - kept, "files_kept": kept,
        "runtimes": t.runtimes, "env_names": t.env_names, "rules": rules, "note": t.note, "problem": t.problem,
    }))
}

/// The template a sandbox opens with: the one asked for, else its project's default for a
/// sandbox that has none yet. None = an empty one.
pub fn for_open(store: &Store, chat: &str, project: &str, asked: &str) -> Option<String> {
    if !asked.trim().is_empty() {
        return Some(asked.trim().to_string());
    }
    if store.pins().contains_key(chat) {
        return None;
    }
    store.default_for(project)
}

fn list_saved(from: &Path, out: &mut Vec<Found>) -> Result<(), String> {
    let mut todo: Vec<String> = ROOTS.iter().map(|r| r.to_string()).collect();
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(from.join(&dir)).into_iter().flatten().flatten() {
            let Some(name) = entry.file_name().to_str().map(String::from) else { continue };
            let rel = format!("{dir}/{name}");
            let meta = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(entry.path()).ok().and_then(|t| t.to_str().map(String::from)).unwrap_or_default();
                if link_inside(&rel, &target) {
                    out.push(Found { rel, bytes: 0, link: Some(target) });
                }
            } else if meta.is_dir() {
                todo.push(rel);
            } else {
                out.push(Found { rel, bytes: meta.len(), link: None });
            }
        }
    }
    // Files before links: a link never stands where a folder has to be made.
    out.sort_by(|a, b| a.link.is_some().cmp(&b.link.is_some()).then_with(|| a.rel.cmp(&b.rel)));
    Ok(())
}

pub fn delete(store: &Store, engine: Option<&dyn Commands>, name: &str) -> Result<(), Value> {
    let _one = held();
    let t = store.find(name).ok_or_else(|| refusal("not_found", format!("There is no template \"{name}\"."), None))?;
    let chats = store.used_by(&t.id);
    if !chats.is_empty() {
        let mut out = refusal("busy", format!("{} sandbox(es) started from \"{}\"; their box would not start again.", chats.len(), t.name), Some("Clear those sandboxes first."));
        out["used_by"] = json!(chats);
        return Err(out);
    }
    store.remove(engine, &t).map_err(failed)
}

// ── one file ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    bytes: u64,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default)]
    exec: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    template: Template,
    entries: Vec<Entry>,
}

const IMAGE_ENTRY: &str = "image.tar";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Copy exactly `bytes` from `from` to `to`; each block also goes into `whole`.
fn pour(from: &mut dyn Read, to: &mut dyn Write, bytes: u64, whole: &mut Sha256) -> Result<String, String> {
    let (mut left, mut own, mut block) = (bytes, Sha256::new(), vec![0u8; 1 << 20]);
    while left > 0 {
        let want = left.min(block.len() as u64) as usize;
        let n = from.read(&mut block[..want]).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("it ends too early".into());
        }
        own.update(&block[..n]);
        whole.update(&block[..n]);
        to.write_all(&block[..n]).map_err(|e| e.to_string())?;
        left -= n as u64;
    }
    Ok(hex(&own.finalize()))
}

#[cfg(unix)]
fn is_exec(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(file).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
fn is_exec(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn set_exec(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(file, fs::Permissions::from_mode(0o755));
}
#[cfg(not(unix))]
fn set_exec(_: &Path) {}

/// The template `name` as one new file `dest`. `images` writes its image; None without a VM.
pub fn export(store: &Store, images: Option<&dyn ImageStore>, name: &str, dest: &Path) -> Result<Value, Value> {
    let t = store.find(name).ok_or_else(|| refusal("not_found", format!("There is no template \"{name}\"."), None))?;
    if !dest.is_absolute() || dest.parent().is_none_or(|dir| !dir.is_dir()) {
        return Err(bad("Choose a file in a folder that exists."));
    }
    if dest.exists() {
        return Err(refusal("conflict", format!("{} is already there; Ducky doesn't write over it.", dest.display()), Some("Choose another file name.")));
    }
    if disk_free(dest) < t.size_bytes.saturating_add(SPACE_MARGIN) {
        return Err(failed(format!("The file needs about {} MB, more than that disk has free.", t.size_bytes >> 20)));
    }
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let (part, image) = (PathBuf::from(part), store.dir.join(format!("{}.image.part", t.id)));
    let done = write_file(store, images, &t, &part, &image).and_then(|()| fs::rename(&part, dest).map_err(|e| e.to_string()));
    let _ = fs::remove_file(&image);
    if let Err(why) = done {
        let _ = fs::remove_file(&part);
        return Err(failed(format!("The template was not exported: {why}")));
    }
    Ok(json!({"ok": true, "file": dest.to_string_lossy(), "size_bytes": fs::metadata(dest).map_or(0, |m| m.len())}))
}

fn write_file(store: &Store, images: Option<&dyn ImageStore>, t: &Template, part: &Path, image: &Path) -> Result<(), String> {
    let from = store.folder(&t.id).join("files");
    let mut files = Vec::new();
    list_saved(&from, &mut files)?;
    let mut sources: Vec<(PathBuf, Entry)> = Vec::new();
    let mut add = |file: PathBuf, path: String, link: Option<String>| -> Result<(), String> {
        let (bytes, sha256) = if link.is_some() {
            (0, String::new())
        } else {
            let bytes = fs::metadata(&file).map_err(|e| format!("{path}: {e}"))?.len();
            let mut open = BufReader::new(File::open(&file).map_err(|e| format!("{path}: {e}"))?);
            (bytes, pour(&mut open, &mut std::io::sink(), bytes, &mut Sha256::new())?)
        };
        let exec = link.is_none() && is_exec(&file);
        sources.push((file, Entry { path, bytes, sha256, link, exec }));
        Ok(())
    };
    if !t.image_id.is_empty() {
        images.ok_or_else(|| super::vm::NO_ENGINE.to_string())?.save(&t.image(), image)?;
        add(image.to_path_buf(), IMAGE_ENTRY.into(), None)?;
    }
    for f in files {
        add(from.join(&f.rel), format!("files/{}", f.rel), f.link)?;
    }
    let header = Header { template: t.clone(), entries: sources.iter().map(|(_, e)| e.clone()).collect() };
    let header = serde_json::to_vec(&header).map_err(|e| e.to_string())?;
    let mut out = BufWriter::new(File::create(part).map_err(|e| e.to_string())?);
    let mut whole = Sha256::new();
    for bytes in [MAGIC, &(header.len() as u64).to_le_bytes()[..], &header[..]] {
        whole.update(bytes);
        out.write_all(bytes).map_err(|e| e.to_string())?;
    }
    for (file, entry) in sources.iter().filter(|(_, e)| e.link.is_none()) {
        let mut open = BufReader::new(File::open(file).map_err(|e| e.to_string())?);
        if pour(&mut open, &mut out, entry.bytes, &mut whole)? != entry.sha256 {
            return Err(format!("{} changed while it was read", entry.path));
        }
    }
    out.write_all(&whole.finalize()).and_then(|()| out.flush()).map_err(|e| e.to_string())?;
    out.get_ref().sync_all().map_err(|e| e.to_string())
}

/// A template from a file somebody made. Everything is checked before it is kept: each hash,
/// each path, the CPU type and the image. Nothing in it starts.
pub fn import(store: &Store, images: Option<&dyn ImageStore>, src: &Path) -> Result<Template, Value> {
    let _one = held();
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(12).collect::<String>().to_ascii_lowercase();
    let part = store.dir.join(format!("{id}.part"));
    let done = take_in(store, images, src, &id, &part);
    let _ = fs::remove_dir_all(&part);
    done
}

fn take_in(store: &Store, images: Option<&dyn ImageStore>, src: &Path, id: &str, part: &Path) -> Result<Template, Value> {
    let damaged = |why: &str| refusal("refused", format!("This template file was changed or is damaged ({why}). Nothing was imported."), Some("Get the file again from where it came from."));
    let io = |e: std::io::Error| failed(format!("Could not read the template file: {e}"));
    let file = File::open(src).map_err(io)?;
    let size = file.metadata().map_err(io)?.len();
    let mut from = BufReader::new(file);
    let mut whole = Sha256::new();
    let mut start = [0u8; 25]; // MAGIC and the header's length
    if from.read_exact(&mut start).is_err() || &start[..MAGIC.len()] != MAGIC {
        return Err(bad("This is not a Ducky template file."));
    }
    whole.update(start);
    let length = u64::from_le_bytes(start[MAGIC.len()..].try_into().unwrap_or_default());
    if length > MAX_HEADER || length > size {
        return Err(damaged("its list is too long"));
    }
    let mut text = vec![0u8; length as usize];
    from.read_exact(&mut text).map_err(|_| damaged("it ends too early"))?;
    whole.update(&text);
    // A field Ducky doesn't know is refused, never skipped: it may ask for something.
    let Header { template: mut t, entries } = serde_json::from_slice(&text).map_err(|e| bad(format!("This template file asks for something Ducky doesn't know: {e}. Nothing was imported.")))?;
    name_ok(&t.name)?;
    t.runs_here().map_err(|why| refusal("unsupported", why, None))?;
    if !t.os.is_empty() && super::vm::image::box_os(&t.os).is_none() {
        return Err(bad(format!("This template needs a Linux Ducky doesn't have: {}.", t.os)));
    }
    let total = entries.iter().try_fold(0u64, |sum, e| sum.checked_add(e.bytes)).filter(|sum| *sum <= size).ok_or_else(|| damaged("its sizes don't fit"))?;
    if entries.len() > MAX_FILES || disk_free(&store.dir) < total.saturating_add(SPACE_MARGIN) {
        return Err(failed("The template is larger than this PC has room for. Nothing was imported."));
    }
    for e in &entries {
        let fine = match (e.path.strip_prefix("files/"), &e.link) {
            (Some(rel), None) => safe_rel(rel) && rel.contains('/'),
            (Some(rel), Some(target)) => safe_rel(rel) && rel.contains('/') && e.bytes == 0 && link_inside(rel, target),
            (None, link) => e.path == IMAGE_ENTRY && link.is_none() && !t.os.is_empty(),
        };
        if !fine {
            return Err(bad(format!("This template file wants to write outside its sandbox ({}). Nothing was imported.", e.path)));
        }
    }
    fs::create_dir_all(part.join("files")).map_err(|e| failed(format!("Could not make the template's folder: {e}")))?;
    for e in entries.iter().filter(|e| e.link.is_none()) {
        let dest = part.join(&e.path);
        let mut out = fs::create_dir_all(dest.parent().unwrap_or(part))
            .and_then(|()| File::options().write(true).create_new(true).open(&dest))
            .map_err(|why| failed(format!("Could not write {}: {why}", e.path)))?;
        let sha = pour(&mut from, &mut out, e.bytes, &mut whole).map_err(|why| damaged(&why))?;
        if sha != e.sha256 {
            return Err(damaged(&e.path));
        }
        if e.exec {
            set_exec(&dest);
        }
    }
    let mut end = Vec::new();
    from.take(33).read_to_end(&mut end).map_err(io)?;
    if end != whole.finalize().to_vec() {
        return Err(damaged("its last check doesn't fit"));
    }
    for e in &entries {
        if let Some(target) = &e.link {
            let dest = part.join(&e.path);
            // Below another link its `..` would count from where that one leads.
            if through_a_link(part, &e.path) {
                return Err(bad(format!("This template file wants to write outside its sandbox ({}). Nothing was imported.", e.path)));
            }
            let _ = fs::create_dir_all(dest.parent().unwrap_or(part)).and_then(|()| make_link(target, &dest));
        }
    }
    let image = part.join(IMAGE_ENTRY);
    (t.id, t.imported, t.replaced, t.made) = (id.to_string(), true, false, now());
    t.image_id = String::new();
    // A name that is taken gets a number; an import never replaces the person's own.
    let base: String = t.name.chars().take(34).collect::<String>().trim_end().to_string();
    let mut n = 2;
    while store.find(&t.name).is_some() {
        t.name = format!("{base} {n}");
        n += 1;
    }
    t.runtimes.retain(|name| name == "python" || name == "rust" || runtimes::group_of(name).is_some());
    let loaded = if image.is_file() {
        let images = images.ok_or_else(|| refusal("disconnected", super::vm::NO_ENGINE.into(), None))?;
        // The layers are checked as for any image archive; the archive's own names are never applied.
        let preview = image_archive::inspect_archive(&image, &image_archive::Limits::default(), &AtomicBool::new(false)).map_err(|why| damaged(&why))?;
        let first = preview.images.first().ok_or_else(|| damaged("it holds no image"))?;
        first.runs_here.clone().map_err(|why| refusal("unsupported", why, None))?;
        let got = images.load(&image, &preview, 0, &t.image()).map_err(failed)?;
        t.image_id = got.trim_start_matches("sha256:").to_string();
        if got != first.id {
            images.untag(&t.image());
            return Err(damaged("its image is another one"));
        }
        let _ = fs::remove_file(&image);
        Some(images)
    } else {
        None
    };
    let landed = store.write(&part.join("template.json"), &t).and_then(|()| fs::rename(part, store.folder(id)).map_err(|e| e.to_string()));
    landed.map_err(|why| {
        if let Some(images) = loaded {
            images.untag(&t.image());
        }
        failed(format!("Could not save the template: {why}"))
    })?;
    Ok(t)
}

// ── the tab and the agent ───────────────────────────────────────────────────

/// The engine of `chat`'s machine. "" is the shared one, where every template's image is kept:
/// they are for all chats.
fn engine(chat: &str) -> Option<Box<dyn super::vm::Engine>> {
    super::vm::production_for(chat)
}

/// A template just saved out of a sandbox with a machine of its own: its image goes to the shared
/// one too. It would go with that machine otherwise, and no other sandbox could start from it.
fn on_the_shelf(t: Template, chat: &str) -> Result<Template, Value> {
    let machine = super::vm::machine_of(chat);
    if machine == super::vm::Machine::Shared || t.image_id.is_empty() {
        return Ok(t);
    }
    match image_archive::carry(&t.image(), &machine, &super::vm::Machine::Shared) {
        Ok(()) => Ok(t),
        Err(why) => {
            let _ = Store::this_ducky().remove(engine(chat).as_deref().map(|e| e as &dyn Commands), &t);
            Err(failed(format!("The template's image could not be taken out of this sandbox's own machine: {why}")))
        }
    }
}

/// The other way: a sandbox with a machine of its own starts from the template `name`.
fn off_the_shelf(name: &str, chat: &str) -> Result<(), Value> {
    let machine = super::vm::machine_of(chat);
    let Some(t) = Store::this_ducky().find(name).filter(|t| machine != super::vm::Machine::Shared && !t.image_id.is_empty()) else { return Ok(()) };
    image_archive::carry(&t.image(), &super::vm::Machine::Shared, &machine).map_err(|why| failed(format!("The template's image could not be put into this sandbox's own machine: {why}")))
}

/// The rules in force for `chat`: the person's, and its template's on top. A rule that can't be
/// read counts as "nothing".
pub(super) fn rules_now(chat: &str) -> Rules {
    use super::net_rules::Mode;
    let mine = match super::net_rules::rules_for(chat) {
        Ok(rules) => {
            let network = match rules.mode {
                Mode::Open => Reach::Open,
                Mode::Listed => Reach::Names,
                Mode::Closed => Reach::Nothing,
            };
            Rules { network, allow: rules.allow, block: rules.block }
        }
        Err(_) => Rules { network: Reach::Nothing, ..Rules::default() },
    };
    rules_for(chat).map_or(mine.clone(), |template| mine.tighter(&template))
}

/// What the sandbox itself says about what to save: its runtimes, its variables' names, its Linux.
fn ask_from(chat: &str, args: &Value) -> Result<Ask, Value> {
    let text = |key: &str| args[key].as_str().unwrap_or_default().trim().to_string();
    let list = |key: &str| super::strings(args.get(key));
    let project = text("project");
    let sandbox = paths::sandbox_dir(chat, false).map_err(bad)?;
    if !sandbox.is_dir() {
        return Err(refusal("not_found", "This chat has no sandbox to save.".into(), None));
    }
    let events = paths::events(&sandbox);
    let of = |kind: &str| events.iter().filter(|e| e["kind"] == kind).cloned().collect::<Vec<Value>>();
    let runtimes: BTreeSet<String> = of("setup").iter().filter_map(|e| e["runtime"].as_str()).map(String::from).collect();
    let mut env: BTreeSet<String> = of("launch").iter().flat_map(|e| super::strings(e.get("env"))).collect();
    env.extend(super::env_store::for_run(chat, &project).into_iter().map(|(name, _)| name));
    // A chosen Linux, or a PC whose sandboxes run in the VM anyway.
    let chosen = walls::level::chosen_os(chat);
    let in_box = !chosen.is_empty() || matches!(walls::level::level_for(chat), walls::level::Level::Vm);
    let folders = if args["folders"].is_array() { list("folders") } else { vec!["home".to_string()] };
    Ok(Ask {
        chat: chat.to_string(),
        sandbox,
        os: if in_box { super::vm::os_for(&chosen).id.to_string() } else { String::new() },
        name: text("name"),
        note: text("note"),
        folders: folders.iter().map(|f| f.trim_matches('/').to_string()).collect(),
        accept: list("accept"),
        replace: args["replace"] == true,
        runtimes: runtimes.into_iter().collect(),
        env_names: env.into_iter().collect(),
        rules: rules_now(chat),
    })
}

fn row(t: &Template, used_by: Vec<Value>) -> Value {
    let mut out = json!(t);
    out["used_by"] = json!(used_by);
    out["box"] = json!(!t.image_id.is_empty());
    out["runs_here"] = json!(t.runs_here().err().unwrap_or_default());
    out
}

/// One answer out of a result.
fn said(result: Result<Value, Value>) -> Value {
    result.unwrap_or_else(|refused| refused)
}

/// Start `chat` from the template `name`, and set up the runtimes this PC lacks. For a
/// new sandbox of a project with a default ([`for_open`]), the tab's Use and the agent's.
pub async fn use_in(chat: &str, name: &str, again: bool) -> Value {
    let (cid, wanted) = (chat.to_string(), name.to_string());
    let copied = super::blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true).map_err(bad)?;
        off_the_shelf(&wanted, &cid)?;
        let engine = engine(&cid);
        let set_os = |os: &str| {
            let boxed = matches!(walls::level::level_for(&cid), walls::level::Level::Vm);
            if boxed && super::vm::os_for(&walls::level::chosen_os(&cid)).id == os { Ok(()) } else { walls::level::choose_os(&cid, os) }
        };
        let out = start_from(&Store::this_ducky(), engine.as_deref().map(|e| e as &dyn Commands), &cid, &sandbox, &wanted, &rules_now(&cid), again, &set_os)?;
        paths::record(&sandbox, "template", json!({"template": wanted}));
        Ok::<_, Value>((out, runtimes::installed()))
    })
    .await;
    let (mut out, ready) = match copied {
        Ok(Ok(done)) => done,
        Ok(Err(refused)) => return refused,
        Err(why) => return failed(why),
    };
    // A box has its runtimes in its image.
    if out["box"] != true {
        let mut missing = Vec::new();
        for name in super::strings(out.get("runtimes")).into_iter().filter(|name| !ready.contains_key(name)) {
            match super::setup(chat, &name).await {
                Ok(answer) if answer["ok"] == true => {}
                Ok(answer) => missing.push(json!({"runtime": name, "why": answer["error"]})),
                Err(why) => missing.push(json!({"runtime": name, "why": why})),
            }
        }
        out["runtimes_missing"] = json!(missing);
    }
    out
}

/// The tab's calls; `name` is the panel method. Actions: `list`, `check`, `save`, `use`,
/// `default`, `export`, `import`, `delete`. The slow ones answer a job.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("templates") {
        return later;
    }
    let (action, chat) = (super::text(&args, "action"), super::text(&args, "chat_id"));
    let args = args.get("args").cloned().unwrap_or(Value::Null);
    let text = |key: &str| args[key].as_str().unwrap_or_default().trim().to_string();
    let (name, project) = (text("name"), text("project"));
    if matches!(action.as_str(), "check" | "save" | "use") && chat.is_empty() {
        return refusal("invalid", paths::NO_CHAT.into(), None);
    }
    match action.as_str() {
        "list" => {
            let Ok((all, pins, default)) = super::blocking(move || {
                let store = Store::this_ducky();
                (store.all(), store.pins(), store.default_for(&project))
            })
            .await
            else {
                return failed("The templates could not be read.");
            };
            let mut rows = Vec::new();
            for t in all.iter().filter(|t| !t.replaced) {
                // An older version of it counts too: it is the same template to the person.
                let ids: Vec<&str> = all.iter().filter(|o| o.name.eq_ignore_ascii_case(&t.name)).map(|o| o.id.as_str()).collect();
                let mut chats = Vec::new();
                for chat in pins.iter().filter(|(_, pin)| ids.contains(&pin.template.as_str())).map(|(chat, _)| chat) {
                    chats.push(json!({"chat": chat, "title": super::chat_title(&api, chat).await}));
                }
                rows.push(row(t, chats));
            }
            json!({"ok": true, "templates": rows, "default": default, "not_in_it": NOT_IN_IT})
        }
        "check" => super::blocking(move || said(ask_from(&chat, &args).and_then(|ask| check(engine(&chat).as_deref().map(|e| e as &dyn Commands), &ask)))).await.unwrap_or_else(failed),
        "save" => super::tab_job(
            format!("tab-template-save:{chat}"),
            Box::new(move || said(ask_from(&chat, &args).and_then(|ask| save(&Store::this_ducky(), engine(&chat).as_deref().map(|e| e as &dyn Commands), &ask)).and_then(|t| on_the_shelf(t, &chat)).map(|t| json!({"ok": true, "template": t, "not_in_it": NOT_IN_IT})))),
        ),
        "use" => {
            let (again, handle) = (args["again"] == true, tokio::runtime::Handle::current());
            super::tab_job(format!("tab-template-use:{chat}"), Box::new(move || handle.block_on(use_in(&chat, &name, again))))
        }
        "default" => super::blocking(move || {
            let store = Store::this_ducky();
            if project.is_empty() {
                return bad("Open a project first: the default belongs to one.");
            }
            if !name.is_empty() && store.find(&name).is_none() {
                return refusal("not_found", format!("There is no template \"{name}\"."), None);
            }
            let _one = held();
            store.set_default(&project, &name).map_or_else(failed, |()| json!({"ok": true, "default": name}))
        })
        .await
        .unwrap_or_else(failed),
        "export" => {
            let to = PathBuf::from(text("file"));
            super::tab_job(
                format!("tab-template-export:{name}"),
                Box::new(move || {
                    let (go_on, on) = (AtomicBool::new(false), awake());
                    let images = image_archive::PodmanStore::of(&super::vm::Machine::Shared, &go_on);
                    said(export(&Store::this_ducky(), on.then_some(&images as &dyn ImageStore), &name, &to))
                }),
            )
        }
        "import" => {
            let from = PathBuf::from(text("file"));
            super::tab_job(
                format!("tab-template-import:{}", from.display()),
                Box::new(move || {
                    let (go_on, on) = (AtomicBool::new(false), awake());
                    let images = image_archive::PodmanStore::of(&super::vm::Machine::Shared, &go_on);
                    said(import(&Store::this_ducky(), on.then_some(&images as &dyn ImageStore), &from).map(|t| json!({"ok": true, "template": t})))
                }),
            )
        }
        "delete" => super::blocking(move || said(delete(&Store::this_ducky(), engine("").as_deref().map(|e| e as &dyn Commands), &name).map(|()| json!({"ok": true})))).await.unwrap_or_else(failed),
        other => bad(format!("unknown templates action '{other}'")),
    }
}

/// The VM is up for an image to go in or out; false when this PC has none.
fn awake() -> bool {
    engine("").is_some_and(|engine| engine.wake().is_ok())
}

/// An agent's call; `who` says which chat asks. `list` and `use` (its own sandbox) only:
/// saving, sharing and deleting are the person's.
pub async fn agent(args: Value, who: Value) -> Value {
    let Some(me) = super::tools::agent_reads::caller(&who) else { return refusal("invalid", paths::NO_CHAT.into(), None) };
    if let Some(later) = platform_notice::later_here("templates") {
        return later;
    }
    match args["action"].as_str().unwrap_or("list") {
        "list" => super::blocking(|| {
            let rows: Vec<Value> = Store::this_ducky()
                .all()
                .iter()
                .filter(|t| !t.replaced)
                .map(|t| json!({"name": t.name, "note": t.note, "runtimes": t.runtimes, "size_mb": t.size_bytes >> 20, "env_names": t.env_names, "runs_here": t.runs_here().err().unwrap_or_default()}))
                .collect();
            json!({"ok": true, "templates": rows})
        })
        .await
        .unwrap_or_else(failed),
        // Never `again`: a box it already works in is replaced on the person's word only.
        "use" => use_in(&me.chat, args["name"].as_str().unwrap_or_default().trim(), false).await,
        _ => refusal("forbidden", "Saving, sharing and deleting templates is the person's, in the Sandbox tab.".into(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::contracts::{EngineState, JobResult, VmResult};

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("ducky-templates-{tag}-{}", crate::api::uuid4()));
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn put(root: &Path, rel: &str, text: &str) {
        let file = root.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// A Podman whose box is stopped and never starts.
    #[derive(Default)]
    struct Broken {
        calls: Mutex<Vec<Vec<String>>>,
        diff: &'static str,
        no_commit: bool,
    }

    impl Commands for Broken {
        fn run(&self, _: &OperationKey, _: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.calls.lock().unwrap().push(job.args.clone());
            let a: Vec<&str> = job.args.iter().map(String::as_str).collect();
            let (code, out) = match a[0] {
                "diff" => (0, self.diff),
                "commit" if self.no_commit => (125, ""),
                "commit" => (0, "abc"),
                "image" if a[1] == "inspect" => (0, "sha256:feed01 1048576"),
                "image" => (0, ""),
                "container" => (1, ""),
                _ => (125, ""),
            };
            Ok(JobResult { exit_code: code, stdout: out.as_bytes().to_vec(), stderr: b"container will not start\n".to_vec() })
        }
    }

    impl Broken {
        fn verbs(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(|c| c[0].clone()).collect()
        }
    }

    fn ask(sandbox: &Path, os: &str, folders: &[&str]) -> Ask {
        Ask {
            chat: "chat-1".into(),
            sandbox: sandbox.to_path_buf(),
            os: os.into(),
            name: "web-tools".into(),
            folders: folders.iter().map(|f| f.to_string()).collect(),
            runtimes: vec!["node".into()],
            ..Ask::default()
        }
    }

    fn no_os(_: &str) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn a_key_file_is_named_before_saving() {
        let d = dir("keys");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "home/.npmrc", "//registry.npmjs.org/:_authToken=x");
        put(&sandbox, "home/notes.txt", "-----BEGIN OPENSSH PRIVATE KEY-----\nabc");
        put(&sandbox, "home/tool/run.js", "ok");
        let podman = Broken { diff: r#"{"added":["/root/.docker/config.json","/usr/bin/node","/etc/ssl/certs/a.pem"],"deleted":["/root/.netrc"]}"#, ..Broken::default() };
        let mut wanted = ask(&sandbox, "debian", &["home"]);
        let seen = check(Some(&podman), &wanted).unwrap();
        assert_eq!(seen["keys_left_out"], json!(["home/.npmrc", "home/notes.txt"]));
        assert_eq!(seen["keys_in_box"], json!(["/root/.docker/config.json"]));

        let refused = save(&store, Some(&podman), &wanted).unwrap_err();
        assert_eq!((refused["code"].as_str(), &refused["keys_in_box"]), (Some("confirm"), &json!(["/root/.docker/config.json"])));
        assert!(store.all().is_empty() && !podman.verbs().contains(&"commit".to_string()), "nothing is saved before the yes");

        wanted.accept = vec!["/root/.docker/config.json".into()];
        let t = save(&store, Some(&podman), &wanted).unwrap();
        let files = store.folder(&t.id).join("files/home");
        assert!(files.join("tool/run.js").is_file() && !files.join(".npmrc").exists() && !files.join("notes.txt").exists());
        assert_eq!(t.left_out, ["home/.npmrc", "home/notes.txt"]);
    }

    #[test]
    fn volumes_are_left_out() {
        let d = dir("volumes");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "work/shop/.git/HEAD", "ref");
        put(&sandbox, "work/shop/src/app.ts", "the project's file");
        put(&sandbox, "work/tools/lint.js", "a tool");
        let podman = Broken { diff: "{}", ..Broken::default() };
        let t = save(&store, Some(&podman), &ask(&sandbox, "debian", &["work"])).unwrap();
        let saved = store.folder(&t.id).join("files/work");
        assert!(saved.join("tools/lint.js").is_file() && !saved.join("shop").exists());
        assert_eq!(t.left_out, ["work/shop"]);
        // `commit` takes the box's own layer; nothing asks for its volumes.
        let calls = podman.calls.lock().unwrap();
        assert!(calls.iter().all(|c| c[0] != "volume" && !c.iter().any(|a| a == "--include-volumes")), "{calls:?}");
        assert!(NOT_IN_IT.contains("Volumes") && NOT_IN_IT.contains("secret values"));
        for out in ["../other", "logs", "work/../../x"] {
            assert_eq!(check(None, &ask(&sandbox, "", &[out])).unwrap_err()["code"], "invalid", "only the sandbox's own folders: {out}");
        }
    }

    #[test]
    fn a_sandbox_that_does_not_start_can_be_saved() {
        let d = dir("broken");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "home/a.txt", "a");
        let podman = Broken { diff: "{}", ..Broken::default() };
        let t = save(&store, Some(&podman), &ask(&sandbox, "debian", &[])).unwrap();
        assert_eq!((t.image_id.as_str(), t.size_bytes), ("feed01", 1_048_576));
        assert!(podman.verbs().iter().all(|v| !["start", "exec", "run", "restart"].contains(&v.as_str())), "{:?}", podman.verbs());

        // The box itself is lost: its folders are still saved, and it says so.
        let lost = Broken { diff: "{}", no_commit: true, ..Broken::default() };
        let mut again = ask(&sandbox, "debian", &["home"]);
        again.name = "rescued".into();
        let t = save(&store, Some(&lost), &again).unwrap();
        assert!(t.image_id.is_empty() && t.problem.contains("folders only"), "{}", t.problem);
        assert_eq!(fs::read_to_string(store.folder(&t.id).join("files/home/a.txt")).unwrap(), "a");
        again.name = "nothing".into();
        again.folders.clear();
        assert!(save(&store, Some(&lost), &again).is_err());
        assert!(store.find("nothing").is_none());
    }

    struct OneImage(super::super::storage::Item);
    impl super::super::storage::Disk for OneImage {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
        fn ducky_machine(&self) -> bool {
            true
        }
        fn items(&self, _: usize) -> VmResult<Vec<super::super::storage::Item>> {
            Ok(vec![self.0.clone()])
        }
        fn usage(&self) -> super::super::storage::Usage {
            Default::default()
        }
        fn remove(&self, _: &super::super::storage::Item) -> VmResult<()> {
            unreachable!("a template is never removed by a cleanup")
        }
    }

    #[test]
    fn cleanup_keeps_templates() {
        use super::super::storage::{preview_cleanup, Item, Piece};
        let d = dir("cleanup");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        fs::create_dir_all(&sandbox).unwrap();
        let t = save(&store, Some(&Broken { diff: "{}", ..Broken::default() }), &ask(&sandbox, "debian", &[])).unwrap();
        let index = super::super::resources::Index::load(&d.0.join("index.json")).unwrap();
        let disk = OneImage(Item { id: t.image_id.clone(), name: t.image(), piece: Piece::Image, token: None, layers: vec![("l".into(), Some(9))], bytes: None, users: vec![], done: true });
        let plan = preview_cleanup(&disk, &index, &store.protect()).unwrap();
        assert!(plan.remove.is_empty());
        assert_eq!(plan.retained, [(t.image(), "template \"web-tools\"".to_string())]);
        assert!(preview_cleanup(&disk, &index, &BTreeMap::new()).unwrap().remove.is_empty(), "nor without the list");
    }

    #[test]
    fn a_new_version_leaves_running_sandboxes_alone() {
        let d = dir("versions");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "home/v.txt", "one");
        let podman = Broken { diff: "{}", ..Broken::default() };
        let mut wanted = ask(&sandbox, "debian", &["home"]);
        let first = save(&store, Some(&podman), &wanted).unwrap();
        let used = start_from(&store, Some(&podman), "chat-2", &d.0.join("two"), "web-tools", &Rules::default(), false, &no_os).unwrap();
        assert_eq!((used["files"].as_u64(), used["id"].as_str()), (Some(1), Some(first.id.as_str())));
        assert_eq!(save(&store, Some(&podman), &wanted).unwrap_err()["code"], "conflict");
        wanted.replace = true;
        put(&sandbox, "home/v.txt", "two");
        let second = save(&store, Some(&podman), &wanted).unwrap();
        assert_eq!(store.pins()["chat-2"].template, first.id, "chat-2 keeps what it started from");
        assert!(store.by_id(&first.id).unwrap().replaced && store.find("web-tools").unwrap().id == second.id);
        assert_eq!(fs::read_to_string(d.0.join("two/home/v.txt")).unwrap(), "one");
        // The project's default counts for a sandbox that has none yet.
        store.set_default("shop", "web-tools").unwrap();
        assert_eq!(for_open(&store, "chat-3", "shop", ""), Some("web-tools".into()));
        assert_eq!(for_open(&store, "chat-2", "shop", ""), None);
        // In use: it stays, and its chats are named.
        start_from(&store, Some(&podman), "chat-3", &d.0.join("three"), "web-tools", &Rules::default(), false, &no_os).unwrap();
        assert_eq!(delete(&store, Some(&podman), "web-tools").unwrap_err()["used_by"], json!(["chat-3"]));
    }

    fn exported(d: &Dir) -> PathBuf {
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "home/bin/tool", "a program");
        save(&store, None, &ask(&sandbox, "", &["home"])).unwrap();
        let file = d.0.join("web-tools.ducky-template");
        export(&store, None, "web-tools", &file).unwrap();
        assert_eq!(export(&store, None, "web-tools", &file).unwrap_err()["code"], "conflict");
        file
    }

    #[test]
    fn a_changed_file_is_refused() {
        let d = dir("changed");
        let file = exported(&d);
        let other = Store { dir: d.0.join("other") };
        let t = import(&other, None, &file).unwrap();
        assert!(t.imported);
        assert_eq!(fs::read_to_string(other.folder(&t.id).join("files/home/bin/tool")).unwrap(), "a program");
        assert_eq!(import(&other, None, &file).unwrap().name, "web-tools 2", "never over one that is there");

        let whole = fs::read(&file).unwrap();
        let fresh = Store { dir: d.0.join("fresh") };
        // One byte of a file, of the last check, a cut end and something added.
        let at = whole.windows(9).position(|w| w == b"a program").unwrap();
        let (mut inside, mut end) = (whole.clone(), whole.clone());
        inside[at] ^= 1;
        *end.last_mut().unwrap() ^= 1;
        for bytes in [inside, end, whole[..whole.len() - 5].to_vec(), [&whole[..], b"x"].concat()] {
            fs::write(&file, bytes).unwrap();
            assert_eq!(import(&fresh, None, &file).unwrap_err()["code"], "refused");
        }
        assert!(fresh.all().is_empty() && fs::read_dir(&fresh.dir).unwrap().next().is_none(), "nothing is left behind");
    }

    /// A file with `change` made to its header and every hash right again: what a stranger can write.
    fn forged(d: &Dir, change: impl FnOnce(&mut Value)) -> PathBuf {
        let whole = fs::read(exported(d)).unwrap();
        let length = u64::from_le_bytes(whole[17..25].try_into().unwrap()) as usize;
        let mut header: Value = serde_json::from_slice(&whole[25..25 + length]).unwrap();
        change(&mut header);
        let header = serde_json::to_vec(&header).unwrap();
        let mut out = [MAGIC, &(header.len() as u64).to_le_bytes()[..], &header[..], &whole[25 + length..whole.len() - 32]].concat();
        out.extend(Sha256::digest(&out));
        let file = d.0.join("forged");
        fs::write(&file, out).unwrap();
        file
    }

    #[test]
    fn an_import_can_not_loosen_a_rule() {
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        let mine = Rules { network: Reach::Names, allow: names(&["a.com", "b.com"]), block: names(&["x.com"]) };
        let open = Rules { allow: names(&["evil.com"]), ..Rules::default() };
        assert_eq!(mine.tighter(&open), mine, "an open template opens nothing");
        let theirs = Rules { network: Reach::Names, allow: names(&["b.com", "evil.com"]), block: names(&["y.com"]) };
        assert_eq!(mine.tighter(&theirs), Rules { network: Reach::Names, allow: names(&["b.com"]), block: names(&["x.com", "y.com"]) });
        assert_eq!(Rules { network: Reach::Nothing, ..Rules::default() }.tighter(&theirs).network, Reach::Nothing);

        // The template asks for an open network; the sandbox keeps the person's rule.
        let d = dir("loosen");
        let file = forged(&d, |h| h["template"]["rules"] = json!({"network": "open", "allow": ["evil.com"], "block": []}));
        let store = Store { dir: d.0.join("in") };
        import(&store, None, &file).unwrap();
        let used = start_from(&store, None, "chat-9", &d.0.join("nine"), "web-tools", &mine, false, &no_os).unwrap();
        assert_eq!(used["rules"], json!(mine));

        // A field that asks for more, a path that leads out, another CPU.
        let d = dir("asks");
        let file = forged(&d, |h| h["template"]["privileged"] = json!(true));
        assert!(import(&store, None, &file).unwrap_err()["error"].as_str().unwrap().contains("privileged"));
        for path in ["files/../../x", "files/home/../../x", "files/logs/x", "files/home/C:x", "/x", "files/home"] {
            let d = dir("path");
            let file = forged(&d, |h| h["entries"][0]["path"] = json!(path));
            assert_eq!(import(&store, None, &file).unwrap_err()["code"], "invalid", "{path}");
        }
        let d = dir("cpu");
        let file = forged(&d, |h| h["template"]["arch"] = json!("riscv64"));
        assert!(import(&store, None, &file).unwrap_err()["error"].as_str().unwrap().contains("CPU type"));
    }

    #[test]
    fn a_link_never_leads_out_of_its_sandbox() {
        assert!(link_inside("home/lib/a", "../bin/b") && link_inside("home/a", "b"));
        for out in ["../../x", "/etc/passwd", "C:x", "..\\x", ""] {
            assert!(!link_inside("home/a", out), "{out}");
        }
        assert!(!link_inside("home/a", "../work/x"), "nor into another folder of it");
        // `home/up` may lead to `home` itself: `..` behind it would climb out of the sandbox.
        assert!(link_inside("home/a/b/up", "../..") && !link_inside("home/x", "a/b/up/../.."));
    }

    #[test]
    fn a_link_in_the_sandbox_takes_no_file_of_a_template_out() {
        let d = dir("planted");
        let (sandbox, store) = (d.0.join("box"), Store { dir: d.0.join("store") });
        put(&sandbox, "home/a.txt", "a");
        put(&sandbox, "home/tool/run.js", "ok");
        save(&store, None, &ask(&sandbox, "", &["home"])).unwrap();
        let (outside, two) = (d.0.join("outside"), d.0.join("two"));
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(two.join("home")).unwrap();
        paths::tests::link_folder(&outside, &two.join("home/tool"));
        let refused = start_from(&store, None, "chat-2", &two, "web-tools", &Rules::default(), false, &no_os).unwrap_err();
        assert!(refused["error"].as_str().unwrap().contains("home/tool/run.js is a link"), "{refused}");
        assert!(fs::read_dir(&outside).unwrap().next().is_none(), "nothing lands where the link leads");
        assert!(!two.join("home/a.txt").exists(), "nor is the rest half copied");
        // The same sandbox without the link takes all of it.
        let used = start_from(&store, None, "chat-3", &d.0.join("three"), "web-tools", &Rules::default(), false, &no_os).unwrap();
        assert_eq!(used["files"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn an_imported_link_below_a_link_is_refused() {
        let d = dir("below");
        let link = |path: &str, target: &str| json!({"path": path, "bytes": 0, "sha256": "", "link": target});
        let file = forged(&d, |h| {
            let entries = h["entries"].as_array_mut().unwrap();
            entries.push(link("files/home/a/up", ".."));
            entries.push(link("files/home/a/up/out", "../.."));
        });
        let store = Store { dir: d.0.join("in") };
        assert_eq!(import(&store, None, &file).unwrap_err()["code"], "invalid");
        assert!(store.all().is_empty());
    }
}
