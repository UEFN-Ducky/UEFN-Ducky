//! Downloads local AI models and runs them in a walled container.
//!
//! A model is one `.gguf` file from Hugging Face, kept in the volume [`VOLUME`] under its
//! SHA-256 and hashed again before each start. llama.cpp's server reads it (an untrusted file)
//! in a container with no network at all: Ducky asks it through `podman exec`, so nothing has to
//! be published. Programs talk to Ducky's own address instead ([`app`]): 127.0.0.1, always
//! with a key. A project the person linked reaches the same address as `ducky-models` through a
//! small container on a closed network of its own ([`ensure_door`]); its connections come to Ducky
//! over `podman exec` too, so no container needs a way to this PC.
//!
//! An Ollama that already runs on this PC is a second source behind the same address and key.
//! Ducky never installs, starts or stops it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use axum::Router;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::panel::refusal;
use super::terms::{self, Terms};
use super::vm::caps::{limit_flags, CapsLevel};
use super::vm::run_image::{ensure_ready, unresolved_message, Resolver};
use super::vm::{Engine, EngineState, JobResult, JobSpec, OperationKey, OwnerKey};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The volume every model file is kept in.
pub const VOLUME: &str = "ducky-models";
/// The name and port a linked project's containers reach Ducky's address by.
pub const DOOR_HOST: &str = "ducky-models";
const PORT: u16 = 8080;
/// llama.cpp's server, build b13681, by each platform's own manifest digest.
const IMAGE: &str = if cfg!(target_arch = "aarch64") {
    "ghcr.io/ggml-org/llama.cpp@sha256:42b3f7beb5e9357fa0c753997f7e5f3a201a67e30846b10ed126f2c5598773e3"
} else {
    "ghcr.io/ggml-org/llama.cpp@sha256:3a87932df524f11b75b1dcb737d5bed67b60ce36f5cef641e3b22e9ede5da6e0"
};
/// The same build for an NVIDIA GPU.
const GPU_IMAGE: &str = if cfg!(target_arch = "aarch64") {
    "ghcr.io/ggml-org/llama.cpp@sha256:5195e463d4358b899a26f82b3554cae97ea0c95ff9cb026fd48b20acc2a3db11"
} else {
    "ghcr.io/ggml-org/llama.cpp@sha256:546e763c59946cd17f226e99fcc672fca59b89bf28ea05455985bf2d8d4fb4eb"
};
/// The project name the GPU card allows for local models (they belong to no chat).
pub const GPU_PROJECT: &str = "ducky-models";
/// The longest context a model starts with unless the person picks another.
const START_CONTEXT: u64 = 8192;
/// The server's own memory beside the file and its context.
const SERVER_MB: u64 = 512;
/// Kept free in the VM's disk after a download.
const SPARE_BYTES: u64 = 1 << 30;
const PIDS: u32 = 512;
/// A model nobody asked for this long is stopped.
pub const IDLE: Duration = Duration::from_secs(10 * 60);
const SWEEP_EVERY: Duration = Duration::from_secs(15);
const STEP: Duration = Duration::from_secs(60);
const HASH_LIMIT: Duration = Duration::from_secs(30 * 60);
const PULL_LIMIT: Duration = super::builds::BASE_PULL_TIMEOUT;
/// Between looks at a running download or a starting model.
const LOOK: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(2) };
/// Looks at a starting model before it counts as failed (about five minutes).
const START_LOOKS: u32 = 150;
/// Tries of a download that keeps being cut.
const TRIES: u32 = 5;
const MAX_BODY: usize = 32 * 1024 * 1024;
const OLLAMA: &str = "http://127.0.0.1:11434";
/// How a model of the person's Ollama is named behind Ducky's address.
const OLLAMA_PREFIX: &str = "ollama/";
const ASKS: [&str; 3] = ["/v1/chat/completions", "/v1/completions", "/v1/embeddings"];

// ---------------------------------------------------------------- what is kept

/// The sizes in a model file that decide its context's memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shape {
    pub context: u64,
    layers: u64,
    width: u64,
    heads: u64,
    kv_heads: u64,
}

/// One downloaded, checked model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub repo: String,
    pub file: String,
    revision: String,
    pub sha256: String,
    pub bytes: u64,
    pub license: String,
    pub shape: Shape,
    /// The person's choice; 0 = the start value.
    context: u64,
}

/// A project the person let use the local models. Its key is its own, so taking the link back
/// ends that key alone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    pub chat: String,
    pub project: String,
    key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    key: String,
    port: u16,
    /// By `<repo>/<file>`, the name programs ask for.
    models: BTreeMap<String, Model>,
    links: Vec<Link>,
}

/// A running model.
struct Live {
    needs_mb: u64,
    /// The last time a request ended (or the start).
    last: Instant,
    /// Requests being answered now: never idle.
    busy: usize,
}

struct Download {
    model: Model,
    done: u64,
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct Inner {
    saved: Saved,
    live: BTreeMap<String, Live>,
    downloads: BTreeMap<String, Download>,
    starting: BTreeSet<String>,
    /// The last failure of a model, until it is tried again.
    failed: BTreeMap<String, String>,
    doors: HashMap<String, tokio::task::AbortHandle>,
}

/// The models of this PC and everything that answers for them.
pub struct Desk {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
    upstream: Box<dyn Upstream>,
    ollama: String,
}

impl Desk {
    fn new(path: Option<PathBuf>, saved: Saved, upstream: Box<dyn Upstream>, ollama: &str) -> Arc<Self> {
        let saved = Saved { key: if saved.key.is_empty() { new_key() } else { saved.key }, ..saved };
        Arc::new(Self { path, inner: Mutex::new(Inner { saved, ..Inner::default() }), upstream, ollama: ollama.into() })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Change what is kept and write it down. The file holds the key, so it is the account's own
    /// app data and never an agent's to read.
    #[allow(clippy::disallowed_methods)] // one small file
    fn save<T>(&self, change: impl FnOnce(&mut Saved) -> T) -> Result<T, String> {
        let mut inner = self.lock();
        let out = change(&mut inner.saved);
        if let Some(path) = &self.path {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            let part = path.with_extension("json.part");
            let text = serde_json::to_vec_pretty(&inner.saved).map_err(|e| e.to_string())?;
            std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path)).map_err(|e| format!("Could not save the list of models: {e}"))?;
        }
        Ok(out)
    }

    /// The model `name` means: its whole name, or its file with or without `.gguf`.
    fn find(&self, name: &str) -> Option<(String, Model)> {
        let inner = self.lock();
        if let Some(model) = inner.saved.models.get(name) {
            return Some((name.to_string(), model.clone()));
        }
        let mut hits = inner.saved.models.iter().filter(|(_, m)| m.file == name || m.file.strip_suffix(".gguf") == Some(name));
        match (hits.next(), hits.next()) {
            (Some((id, model)), None) => Some((id.clone(), model.clone())),
            _ => None,
        }
    }

    fn known(&self, name: &str) -> Result<(String, Model), Value> {
        if name.starts_with(OLLAMA_PREFIX) {
            return Err(refusal("invalid", format!("{name} belongs to your Ollama: Ducky uses it and never starts, stops or removes it."), Some("Manage it in Ollama.")));
        }
        self.find(name).ok_or_else(|| refusal("not_found", format!("No downloaded model '{name}'."), Some("Download it on the Models page of the Sandbox tab.")))
    }
}

/// This Ducky's models. A damaged file is kept aside, never overwritten.
#[allow(clippy::disallowed_methods)] // one small file, once
fn shared() -> &'static Arc<Desk> {
    static SHARED: LazyLock<Arc<Desk>> = LazyLock::new(|| {
        let path = crate::app_data_dir().join("sandbox").join("models.json");
        let saved = std::fs::read(&path).ok().map_or_else(Saved::default, |bytes| {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let _ = std::fs::rename(&path, path.with_extension("json.damaged"));
                Saved::default()
            })
        });
        Desk::new(Some(path), saved, Box::new(Exec), OLLAMA)
    });
    &SHARED
}

/// 256 random-looking bits from two version 4 UUIDs (the OS random source).
fn new_key() -> String {
    format!("dk-{}{}", crate::api::uuid4(), crate::api::uuid4()).replace('-', "").replacen("dk", "dk-", 1)
}

/// Compared by hash, so the time says nothing about how much of a guess was right.
fn same_key(given: &str, key: &str) -> bool {
    !key.is_empty() && Sha256::digest(given.as_bytes()) == Sha256::digest(key.as_bytes())
}

// ---------------------------------------------------------------- memory

fn gb(mb: u64) -> String {
    let text = format!("{:.1}", mb as f64 / 1024.0);
    text.strip_suffix(".0").map_or(text.clone(), String::from)
}

/// The bytes one token of context takes: keys and values, two bytes each, per layer. A file
/// that doesn't say gets a share of its size, which is above what common models need.
fn token_bytes(shape: &Shape, bytes: u64) -> u64 {
    if shape.layers == 0 || shape.width == 0 || shape.heads == 0 {
        return bytes / 16384;
    }
    let kv_heads = if shape.kv_heads == 0 { shape.heads } else { shape.kv_heads };
    // Saturating: the numbers come from the file.
    4u64.saturating_mul(shape.layers).saturating_mul(shape.width / shape.heads).saturating_mul(kv_heads)
}

/// The memory a model needs with this context, in MB.
pub fn needs_mb(bytes: u64, shape: &Shape, context: u64) -> u64 {
    let mb = 1024 * 1024;
    bytes.div_ceil(mb).saturating_add(token_bytes(shape, bytes).saturating_mul(context).div_ceil(mb)).saturating_add(SERVER_MB)
}

/// The context a model starts with: the person's choice, else what the file names, at most 8,192.
fn context_of(model: &Model) -> u64 {
    match (model.context, model.shape.context) {
        (0, 0) => START_CONTEXT / 2,
        (0, named) => named.min(START_CONTEXT),
        (chosen, _) => chosen,
    }
}

/// `used_mb` is what the other running models hold.
fn fits(needs: u64, budget_mb: u64, used_mb: u64) -> Result<(), String> {
    if needs.saturating_add(used_mb) <= budget_mb {
        return Ok(());
    }
    let others = if used_mb > 0 { format!(", and running models hold {} GB of it", gb(used_mb)) } else { String::new() };
    Err(format!("Needs {} GB; the budget is {} GB{others}", gb(needs), gb(budget_mb)))
}

/// Reads the numbers from the start of a GGUF file. The bytes are untrusted: every length is
/// checked against what is there, and a cut or odd file gives what was read so far. None: this
/// is no GGUF file.
fn read_shape(head: &[u8]) -> Option<Shape> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: u64) -> Option<&'a [u8]> {
            let n = usize::try_from(n).ok().filter(|n| *n <= self.0.len())?;
            let (out, rest) = self.0.split_at(n);
            self.0 = rest;
            Some(out)
        }
        fn number(&mut self, n: u64) -> Option<u64> {
            Some(self.take(n)?.iter().rev().fold(0u64, |sum, byte| (sum << 8) | u64::from(*byte)))
        }
        fn text(&mut self) -> Option<&'a [u8]> {
            let n = self.number(8)?;
            self.take(n)
        }
    }
    fn width(kind: u64) -> Option<u64> {
        match kind {
            0 | 1 | 7 => Some(1),
            2 | 3 => Some(2),
            4..=6 => Some(4),
            10..=12 => Some(8),
            _ => None,
        }
    }
    fn entries(r: &mut Reader, count: u64, numbers: &mut HashMap<String, u64>, arch: &mut String) -> Option<()> {
        for _ in 0..count {
            let key = String::from_utf8_lossy(r.text()?).into_owned();
            match r.number(4)? {
                8 => {
                    let text = r.text()?;
                    if key == "general.architecture" {
                        *arch = String::from_utf8_lossy(text).into_owned();
                    }
                }
                9 => {
                    let (kind, len) = (r.number(4)?, r.number(8)?);
                    if kind == 8 {
                        for _ in 0..len {
                            r.text()?;
                        }
                    } else {
                        r.take(len.checked_mul(width(kind)?)?)?;
                    }
                }
                kind => {
                    let value = r.number(width(kind)?)?;
                    if matches!(kind, 4 | 5 | 10 | 11) {
                        numbers.insert(key, value);
                    }
                }
            }
        }
        Some(())
    }
    let mut r = Reader(head);
    if r.take(4)? != b"GGUF" {
        return None;
    }
    let (_version, _tensors, count) = (r.number(4)?, r.number(8)?, r.number(8)?);
    let (mut numbers, mut arch) = (HashMap::new(), String::new());
    let _ = entries(&mut r, count, &mut numbers, &mut arch);
    let get = |name: &str| numbers.get(&format!("{arch}.{name}")).copied().unwrap_or(0);
    Some(Shape {
        context: get("context_length"),
        layers: get("block_count"),
        width: get("embedding_length"),
        heads: get("attention.head_count"),
        kv_heads: get("attention.head_count_kv"),
    })
}

// ---------------------------------------------------------------- Hugging Face

/// `owner/name`, as Hugging Face writes it.
fn repo_ok(repo: &str) -> Result<(), String> {
    let part = |p: &str| p.len() <= 96 && p.starts_with(|c: char| c.is_ascii_alphanumeric()) && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) && !p.contains("..");
    match repo.split_once('/') {
        Some((owner, name)) if part(owner) && part(name) => Ok(()),
        _ => Err(format!("Not a Hugging Face repository: {repo:?}. Write it as owner/name.")),
    }
}

/// Only GGUF: other formats can run code when they are loaded.
fn file_ok(file: &str) -> Result<(), String> {
    if !file.ends_with(".gguf") {
        return Err(format!("{file} is not a .gguf file. Ducky takes only GGUF: other formats can run code when they are loaded."));
    }
    let plain = file.len() <= 200 && file.starts_with(|c: char| c.is_ascii_alphanumeric()) && file.chars().all(|c| c.is_ascii_alphanumeric() || "._-+/".contains(c));
    if !plain || file.contains("..") || file.contains("//") {
        return Err(format!("Not a file name Ducky can download: {file:?}"));
    }
    if file.contains("-of-") {
        return Err(format!("{file} is one part of a split model. Pick a file that holds the whole model."));
    }
    Ok(())
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A repository's models as its Hugging Face record lists them: each with size, license and hash.
fn parse_repo(repo: &str, record: &Value) -> Result<Vec<Model>, String> {
    if record["gated"].as_bool() != Some(false) && !record["gated"].is_null() {
        return Err(format!("{repo} asks for a Hugging Face account that accepted its terms. Ducky downloads open models only."));
    }
    let revision = record["sha"].as_str().filter(|sha| hex(sha, 40)).ok_or_else(|| format!("Hugging Face gave no revision for {repo}."))?;
    let tag = || record["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).find_map(|t| t.strip_prefix("license:"));
    let license = record["cardData"]["license"].as_str().or_else(tag).unwrap_or("not stated");
    let context = record["gguf"]["context_length"].as_u64().unwrap_or(0);
    let models: Vec<Model> = record["siblings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let file = f["rfilename"].as_str().filter(|file| file_ok(file).is_ok())?;
            // A file without a hash can't be checked, so it isn't offered.
            let sha256 = f["lfs"]["sha256"].as_str().filter(|sha| hex(sha, 64))?;
            Some(Model {
                repo: repo.into(),
                file: file.into(),
                revision: revision.into(),
                sha256: sha256.into(),
                bytes: f["lfs"]["size"].as_u64().or_else(|| f["size"].as_u64()).filter(|n| *n > 0)?,
                license: license.into(),
                shape: Shape { context, ..Shape::default() },
                context: 0,
            })
        })
        .collect();
    if models.is_empty() {
        return Err(format!("{repo} has no single .gguf file with a hash. Look for a repository whose name ends in GGUF."));
    }
    Ok(models)
}

/// Asks Hugging Face what `repo` holds. Every hop is checked by `fetch::download`.
async fn look_up(repo: &str) -> Result<Vec<Model>, String> {
    repo_ok(repo)?;
    let file = std::env::temp_dir().join(format!("ducky-model-{}.json", crate::api::uuid4()));
    let url = format!("https://huggingface.co/api/models/{repo}?blobs=true");
    let got = super::fetch::download(&url, &file, 16 * 1024 * 1024, "", 60.0).await;
    let text = tokio::fs::read(&file).await;
    let _ = tokio::fs::remove_file(&file).await;
    match got {
        Ok(_) => {}
        Err(why) if why == "http 401" || why == "http 404" => return Err(format!("Hugging Face has no open repository {repo}.")),
        Err(why) => return Err(format!("Hugging Face didn't answer: {why}")),
    }
    let record: Value = serde_json::from_slice(&text.map_err(|e| e.to_string())?).map_err(|_| "Hugging Face's answer could not be read.".to_string())?;
    parse_repo(repo, &record)
}

// ---------------------------------------------------------------- jobs in the VM

fn owner() -> OwnerKey {
    OwnerKey::new("ducky", "models")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn podman(engine: &dyn Engine, args: Vec<String>, timeout: Duration) -> Result<JobResult, String> {
    let job = JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout };
    engine.run(&OperationKey(format!("models-{}", crate::api::uuid4())), &owner(), &job).map_err(|e| e.to_string())
}

fn said(out: &JobResult) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// [`podman`], where any exit but 0 is the error Podman wrote.
fn must(engine: &dyn Engine, args: Vec<String>, timeout: Duration) -> Result<JobResult, String> {
    let out = podman(engine, args, timeout)?;
    if out.exit_code == 0 {
        return Ok(out);
    }
    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if why.is_empty() { format!("the step ended with {}", out.exit_code) } else { why })
}

/// What every container here gets: no rights, no new ones, a read-only image.
fn walls() -> Vec<String> {
    strings(&["--pull=never", "--cap-drop=all", "--security-opt", "no-new-privileges", "--read-only"])
}

/// A short shell step beside the model files, with no network.
fn beside_files(engine: &dyn Engine, writes: bool, script: &str, timeout: Duration) -> Result<JobResult, String> {
    let mut args = strings(&["run", "--rm", "--network", "none"]);
    args.extend(walls());
    args.extend(["-v".into(), format!("{VOLUME}:/models{}", if writes { "" } else { ":ro" })]);
    args.extend(strings(&["--entrypoint", "sh", IMAGE, "-c", script]));
    must(engine, args, timeout)
}

fn remove_container(engine: &dyn Engine, name: &str) {
    let _ = podman(engine, strings(&["rm", "-f", "-t", "5", name]), STEP);
}

fn ensure_image(engine: &dyn Engine, resolver: &dyn Resolver, image: &str) -> Result<(), String> {
    // Held over the pull: it is no job of the engine, and the idle stop may come in between.
    let _held = engine.hold();
    engine.wake().map_err(|e| e.to_string())?;
    let resolved = resolver.resolve(&owner(), image).map_err(|why| unresolved_message(image, &why))?;
    if !resolved.cached {
        resolver.pull(&owner(), image, &resolved, PULL_LIMIT).map_err(|why| unresolved_message(image, &why))?;
    }
    Ok(())
}

// ---------------------------------------------------------------- the download

/// The detached download. curl goes on where the last try stopped (`-C -`), over HTTPS only.
fn fetch_args(container: &str, model: &Model) -> Vec<String> {
    let run = format!("{}={}", super::vm::engine::RUN_LABEL, super::vm::engine::run_id());
    let mut args = strings(&["run", "-d", "--name", container, "--label", &run]);
    args.extend(walls());
    args.extend(["-v".into(), format!("{VOLUME}:/models")]);
    args.extend(strings(&["--entrypoint", "curl", IMAGE, "-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-redirs", "5"]));
    args.extend(strings(&["--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "-C", "-"]));
    args.extend(["-o".into(), format!("/models/{}.part", model.sha256)]);
    args.push(format!("https://huggingface.co/{}/resolve/{}/{}", model.repo, model.revision, model.file));
    args
}

/// The bytes a download has so far.
fn part_bytes(engine: &dyn Engine, sha: &str) -> Result<u64, String> {
    let out = beside_files(engine, false, &format!("wc -c < /models/{sha}.part 2>/dev/null || echo 0"), STEP)?;
    Ok(said(&out).parse().unwrap_or(0))
}

fn delete_files(engine: &dyn Engine, sha: &str) -> Result<(), String> {
    beside_files(engine, true, &format!("rm -f /models/{sha}.part /models/{sha}.gguf"), STEP).map(drop)
}

/// The file's SHA-256 as read now.
fn hash_of(engine: &dyn Engine, file: &str) -> Result<String, String> {
    let out = beside_files(engine, false, &format!("sha256sum /models/{file}"), HASH_LIMIT)?;
    Ok(said(&out).split_whitespace().next().unwrap_or_default().to_string())
}

/// Downloads `model` into the volume and checks it: the whole file under its hash, or an error.
/// A cut download keeps its part, so the next one goes on from there.
#[allow(clippy::disallowed_methods)] // sync: on a blocking thread
fn pull(engine: &dyn Engine, resolver: &dyn Resolver, model: &Model, stop: &AtomicBool, progress: &dyn Fn(u64)) -> Result<Model, String> {
    file_ok(&model.file)?;
    repo_ok(&model.repo)?;
    if !hex(&model.sha256, 64) || !hex(&model.revision, 40) {
        return Err(format!("{} has no hash to check it by.", model.file));
    }
    ensure_image(engine, resolver, IMAGE)?;
    if podman(engine, strings(&["volume", "exists", VOLUME]), STEP)?.exit_code != 0 {
        must(engine, strings(&["volume", "create", "--label", "ducky.models=1", VOLUME]), STEP)?;
    }
    let sha = model.sha256.as_str();
    let mut have = part_bytes(engine, sha)?;
    if have > model.bytes {
        delete_files(engine, sha)?;
        have = 0;
    }
    let free: u64 = said(&beside_files(engine, false, "df -B1 --output=avail /models | tail -n 1", STEP)?).parse().map_err(|_| "The free space in Ducky's Linux VM could not be read.".to_string())?;
    let wanted = (model.bytes - have).saturating_add(SPARE_BYTES);
    if free < wanted {
        let mb = |bytes: u64| gb(bytes / (1024 * 1024));
        return Err(format!("{} needs {} GB of disk; Ducky's Linux VM has {} GB free.", model.file, mb(wanted), mb(free)));
    }
    let container = format!("ducky-model-get-{}", &sha[..12]);
    let mut tries = 0;
    while have < model.bytes {
        remove_container(engine, &container);
        must(engine, fetch_args(&container, model), STEP)?;
        let code = loop {
            if stop.load(Ordering::Relaxed) {
                remove_container(engine, &container);
                return Err("Stopped by you. Download it again to go on from here.".into());
            }
            let out = must(engine, strings(&["container", "inspect", "--format", "{{.State.Status}} {{.State.ExitCode}}", &container]), STEP)?;
            let state = said(&out);
            let now = part_bytes(engine, sha)?;
            progress(now);
            // More than the size it said: not the file that was asked for.
            if now > model.bytes {
                remove_container(engine, &container);
                break 0;
            }
            match state.split_once(' ') {
                Some(("exited" | "stopped" | "dead", code)) => break code.parse::<i32>().unwrap_or(-1),
                _ => std::thread::sleep(LOOK),
            }
        };
        remove_container(engine, &container);
        let now = part_bytes(engine, sha)?;
        // A try that got further doesn't count against the limit.
        tries = if now > have { 1 } else { tries + 1 };
        have = now;
        if have < model.bytes && (code == 0 || tries >= TRIES) {
            return Err(format!("The download of {} was cut at {} of {} GB (curl {code}). Download it again to go on from there.", model.file, gb(have >> 20), gb(model.bytes >> 20)));
        }
    }
    if have != model.bytes || hash_of(engine, &format!("{sha}.part"))? != sha {
        delete_files(engine, sha)?;
        return Err(format!("{} is not the file Hugging Face listed (its hash differs), so Ducky deleted it.", model.file));
    }
    let head = beside_files(engine, false, &format!("head -c 1048576 /models/{sha}.part"), STEP)?;
    let Some(shape) = read_shape(&head.stdout) else {
        delete_files(engine, sha)?;
        return Err(format!("{} is not a GGUF file inside, so Ducky deleted it.", model.file));
    };
    beside_files(engine, true, &format!("mv /models/{sha}.part /models/{sha}.gguf"), STEP)?;
    let shape = if shape.context == 0 { Shape { context: model.shape.context, ..shape } } else { shape };
    Ok(Model { shape, ..model.clone() })
}

/// Starts the download on its own thread; the list shows how far it is.
fn begin_download(desk: &Arc<Desk>, model: Model) -> Result<(), Value> {
    let id = format!("{}/{}", model.repo, model.file);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut inner = desk.lock();
        if inner.saved.models.contains_key(&id) {
            return Err(refusal("invalid", format!("{} is already downloaded.", model.file), None));
        }
        if inner.downloads.contains_key(&id) {
            return Err(refusal("busy", format!("{} is already downloading.", model.file), None));
        }
        inner.failed.remove(&id);
        inner.downloads.insert(id.clone(), Download { model: model.clone(), done: 0, stop: Arc::clone(&stop) });
    }
    let desk = Arc::clone(desk);
    tokio::task::spawn_blocking(move || {
        let progress = |done: u64| {
            if let Some(d) = desk.lock().downloads.get_mut(&id) {
                d.done = done;
            }
        };
        let engine = super::vm::production();
        let got = ensure_ready(engine.as_deref()).and_then(|engine| {
            let _held = engine.hold();
            pull(engine, super::registry::shared(), &model, &stop, &progress)
        });
        let kept = got.and_then(|model| desk.save(|saved| saved.models.insert(id.clone(), model)));
        let mut inner = desk.lock();
        inner.downloads.remove(&id);
        if let Err(why) = kept {
            inner.failed.insert(id, why);
        }
    });
    Ok(())
}

// ---------------------------------------------------------------- running a model

fn container_of(model: &Model) -> String {
    format!("ducky-model-{}", model.sha256.get(..12).unwrap_or("none"))
}

/// What a start is given.
struct Room {
    cpus: u32,
    level: CapsLevel,
    /// The flags of a GPU the person allowed for local models; empty = the CPU.
    gpu: Vec<String>,
    /// The person agreed to NVIDIA's terms ([`terms::NVIDIA`]): their image may be downloaded.
    agreed: bool,
}

/// The server's container: no network of any kind, the models read only.
fn run_args(id: &str, model: &Model, context: u64, room: &Room) -> Vec<String> {
    let run = format!("{}={}", super::vm::engine::RUN_LABEL, super::vm::engine::run_id());
    let mut args = strings(&["run", "-d", "--name", &container_of(model), "--label", &run, "--label", &format!("ducky.model={id}"), "--restart=no", "--network", "none"]);
    args.extend(walls());
    args.extend(limit_flags(room.level, needs_mb(model.bytes, &model.shape, context), f64::from(room.cpus), PIDS));
    args.extend(room.gpu.iter().cloned());
    args.extend(["-v".into(), format!("{VOLUME}:/models:ro")]);
    let image = if room.gpu.is_empty() { IMAGE } else { GPU_IMAGE };
    args.push(image.into());
    args.extend(["-m".into(), format!("/models/{}.gguf", model.sha256)]);
    args.extend(strings(&["--host", "127.0.0.1", "--port", &PORT.to_string(), "-c", &context.to_string(), "--parallel", "1", "--threads", &room.cpus.to_string()]));
    if !room.gpu.is_empty() {
        args.extend(strings(&["-ngl", "99"]));
    }
    args
}

/// The context asked for (None = as before), checked against the file's own limit.
fn chosen_context(model: &Model, asked: Option<u64>) -> Result<u64, String> {
    let Some(asked) = asked else { return Ok(context_of(model)) };
    let most = if model.shape.context == 0 { 1 << 20 } else { model.shape.context };
    if (512..=most).contains(&asked) {
        Ok(asked)
    } else {
        Err(format!("The context of {} goes from 512 to {most} tokens.", model.file))
    }
}

/// Takes the model's place in the budget, or says what it needs. False: it runs or starts already.
fn reserve(desk: &Desk, id: &str, needs: u64, budget_mb: u64) -> Result<bool, Value> {
    let mut inner = desk.lock();
    if inner.live.contains_key(id) || inner.starting.contains(id) {
        return Ok(false);
    }
    let starting: u64 = inner.starting.iter().filter_map(|s| inner.saved.models.get(s)).map(|m| needs_mb(m.bytes, &m.shape, context_of(m))).sum();
    let used = inner.live.values().map(|l| l.needs_mb).sum::<u64>() + starting;
    fits(needs, budget_mb, used).map_err(|why| refusal("over_budget", why, Some("Choose a shorter context or a smaller file, stop another model, or raise the containers budget under Limits.")))?;
    inner.failed.remove(id);
    inner.starting.insert(id.to_string());
    Ok(true)
}

/// Starts a model whose place is taken ([`reserve`]) and waits until it answers.
#[allow(clippy::disallowed_methods)] // sync: on a blocking thread
fn bring_up(engine: &dyn Engine, resolver: &dyn Resolver, id: &str, model: &Model, context: u64, room: &Room) -> Result<(), String> {
    ensure_image(engine, resolver, IMAGE)?;
    if !room.gpu.is_empty() {
        if !room.agreed && !resolver.in_store(&owner(), GPU_IMAGE) {
            return Err(terms::NVIDIA.why());
        }
        ensure_image(engine, resolver, GPU_IMAGE)?;
    }
    if hash_of(engine, &format!("{}.gguf", model.sha256))? != model.sha256 {
        return Err(format!("{} changed since its download, so it was not started. Remove it and download it again.", model.file));
    }
    let container = container_of(model);
    remove_container(engine, &container);
    must(engine, run_args(id, model, context, room), STEP)?;
    for _ in 0..START_LOOKS {
        let health = podman(engine, strings(&["exec", &container, "curl", "-sf", "-m", "5", &format!("http://127.0.0.1:{PORT}/health")]), STEP)?;
        if health.exit_code == 0 {
            return Ok(());
        }
        let state = said(&podman(engine, strings(&["container", "inspect", "--format", "{{.State.Status}} {{.State.OOMKilled}}", &container]), STEP)?);
        if !state.starts_with("running") && !state.starts_with("created") && !state.starts_with("initialized") {
            let log = podman(engine, strings(&["logs", "--tail", "5", &container]), STEP)?;
            remove_container(engine, &container);
            if state.ends_with("true") {
                return Err(format!("{} ran out of memory while loading. Choose a shorter context.", model.file));
            }
            let text = format!("{}{}", String::from_utf8_lossy(&log.stdout), String::from_utf8_lossy(&log.stderr));
            return Err(format!("{} did not start: {}", model.file, text.trim()));
        }
        std::thread::sleep(LOOK);
    }
    remove_container(engine, &container);
    Err(format!("{} did not answer within five minutes.", model.file))
}

/// [`bring_up`], then the model counts as running, or its failure is kept for the list.
fn start_reserved(desk: &Desk, engine: Result<&dyn Engine, String>, resolver: &dyn Resolver, id: &str, model: &Model, context: u64, room: &Room) -> Result<(), String> {
    let done = engine.and_then(|engine| bring_up(engine, resolver, id, model, context, room));
    let mut inner = desk.lock();
    inner.starting.remove(id);
    match &done {
        Ok(()) => {
            inner.live.insert(id.to_string(), Live { needs_mb: needs_mb(model.bytes, &model.shape, context), last: Instant::now(), busy: 0 });
        }
        Err(why) => {
            inner.failed.insert(id.to_string(), why.clone());
        }
    }
    done
}

fn stop_model(desk: &Desk, engine: &dyn Engine, id: &str, model: &Model) {
    desk.lock().live.remove(id);
    remove_container(engine, &container_of(model));
}

/// Stops each model nobody asked for [`IDLE`] long. One being asked now is never idle.
fn stop_idle(desk: &Desk, engine: &dyn Engine, now: Instant) -> Vec<String> {
    let idle: Vec<(String, Model)> = {
        let inner = desk.lock();
        let due = inner.live.iter().filter(|(_, l)| l.busy == 0 && now.saturating_duration_since(l.last) >= IDLE);
        due.filter_map(|(id, _)| inner.saved.models.get(id).map(|m| (id.clone(), m.clone()))).collect()
    };
    for (id, model) in &idle {
        stop_model(desk, engine, id, model);
    }
    idle.into_iter().map(|(id, _)| id).collect()
}

/// The running containers, asked without waking or keeping the VM up.
fn listed(engine: &dyn Engine) -> Option<Vec<Value>> {
    let out = podman(engine, strings(&["ps", "--format", "json"]), STEP).ok().filter(|out| out.exit_code == 0)?;
    serde_json::from_slice(&out.stdout).ok()
}

fn container_name(row: &Value) -> &str {
    row["Names"].get(0).and_then(Value::as_str).unwrap_or_default()
}

/// The list follows the engine: a model that ended by itself is gone, one an earlier run of
/// Ducky left is taken over (and its idle time starts now).
fn follow(desk: &Desk, rows: &[Value]) {
    let mut inner = desk.lock();
    let up: BTreeSet<String> = rows.iter().filter_map(|r| r["Labels"]["ducky.model"].as_str()).map(String::from).collect();
    let gone: Vec<String> = inner.live.keys().filter(|id| !up.contains(*id)).cloned().collect();
    for id in gone {
        inner.live.remove(&id);
        inner.failed.insert(id, "It stopped by itself. Start it again, with a shorter context if it keeps stopping.".into());
    }
    for id in up {
        if inner.live.contains_key(&id) || inner.starting.contains(&id) {
            continue;
        }
        if let Some(needs_mb) = inner.saved.models.get(&id).map(|m| needs_mb(m.bytes, &m.shape, context_of(m))) {
            inner.live.insert(id, Live { needs_mb, last: Instant::now(), busy: 0 });
        }
    }
}

// ---------------------------------------------------------------- the address

type Chunks = Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>>;

/// A model server's answer, its body as it comes.
pub struct Answer {
    status: u16,
    content_type: String,
    body: Chunks,
}

type Asked = Pin<Box<dyn Future<Output = Result<Answer, String>> + Send>>;

/// One POST to the server in a model's container.
pub trait Upstream: Send + Sync {
    fn ask(&self, container: &str, path: &'static str, body: Vec<u8>) -> Asked;
}

/// The real way in: curl inside the container, the body over stdin.
struct Exec;

fn ask_args(container: &str, path: &str) -> Vec<String> {
    let url = format!("http://127.0.0.1:{PORT}{path}");
    strings(&["exec", "-i", container, "curl", "-sS", "-N", "-i", "-m", "3600", "-H", "Content-Type: application/json", "-H", "Expect:", "--data-binary", "@-", &url])
}

/// The status and content type of an HTTP answer's head.
fn parse_head(head: &str) -> (u16, String) {
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(502);
    let kind = lines.filter_map(|l| l.split_once(':')).find(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    (status, kind.map_or_else(|| "application/json".into(), |(_, value)| value.trim().to_string()))
}

async fn piped(args: Vec<String>) -> Result<(tokio::process::Child, tokio::process::ChildStdin, tokio::process::ChildStdout), String> {
    let podman = tokio::task::spawn_blocking(|| super::vm::box_podman("")).await.map_err(|e| e.to_string())??;
    let mut command = tokio::process::Command::from(podman.command(&args));
    command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    match (child.stdin.take(), child.stdout.take()) {
        (Some(input), Some(output)) => Ok((child, input, output)),
        _ => Err("the engine's client has no pipes".into()),
    }
}

impl Upstream for Exec {
    fn ask(&self, container: &str, path: &'static str, body: Vec<u8>) -> Asked {
        let args = ask_args(container, path);
        Box::pin(async move {
            let (child, mut input, mut output) = piped(args).await?;
            input.write_all(&body).await.map_err(|e| e.to_string())?;
            input.shutdown().await.map_err(|e| e.to_string())?;
            drop(input);
            let mut seen = Vec::new();
            let mut buf = vec![0u8; 16 * 1024];
            let end = loop {
                if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                let n = output.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n == 0 || seen.len() > 64 * 1024 {
                    return Err("The model gave no answer.".into());
                }
                seen.extend_from_slice(&buf[..n]);
            };
            let (status, content_type) = parse_head(&String::from_utf8_lossy(&seen[..end]));
            let rest = seen.split_off(end + 4);
            // The child lives as long as the body is read; dropping the answer ends it.
            let body = futures_util::stream::unfold((rest, output, child), |(rest, mut output, child)| async move {
                if !rest.is_empty() {
                    return Some((Ok(rest), (Vec::new(), output, child)));
                }
                let mut buf = vec![0u8; 16 * 1024];
                match output.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok(buf), (Vec::new(), output, child)))
                    }
                    Err(e) => Some((Err(e), (Vec::new(), output, child))),
                }
            });
            Ok(Answer { status, content_type, body: Box::pin(body) })
        })
    }
}

/// Where a request came in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// This PC's own address.
    Pc,
    /// The door of a linked project.
    Project { chat: String, project: String },
}

/// The key must be the one of the door it came through: the PC's key opens no project's door,
/// and a project's key ends with its link.
fn may_enter(saved: &Saved, entry: &Entry, given: &str) -> bool {
    match entry {
        Entry::Pc => same_key(given, &saved.key),
        Entry::Project { chat, project } => saved.links.iter().any(|l| l.chat == *chat && l.project == *project && same_key(given, &l.key)),
    }
}

/// An error as OpenAI's API writes it, so client libraries show its sentence.
fn api_error(status: StatusCode, message: &str) -> Response {
    json_answer(status, &json!({"error": {"message": message, "type": "ducky", "code": status.as_u16()}}))
}

fn json_answer(status: StatusCode, body: &Value) -> Response {
    let mut out = Response::new(Body::from(body.to_string()));
    *out.status_mut() = status;
    out.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    out
}

fn streamed(answer: Answer) -> Response {
    let mut out = Response::new(Body::from_stream(answer.body));
    *out.status_mut() = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY);
    if let Ok(kind) = header::HeaderValue::from_str(&answer.content_type) {
        out.headers_mut().insert(header::CONTENT_TYPE, kind);
    }
    out
}

/// A request being answered: the model isn't idle until it is dropped.
struct Busy {
    desk: Arc<Desk>,
    id: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(live) = self.desk.lock().live.get_mut(&self.id) {
            live.busy = live.busy.saturating_sub(1);
            live.last = Instant::now();
        }
    }
}

fn begin(desk: &Arc<Desk>, id: &str) -> Option<Busy> {
    desk.lock().live.get_mut(id)?.busy += 1;
    Some(Busy { desk: Arc::clone(desk), id: id.to_string() })
}

/// Asks the local model `id`, which must be running.
async fn ask_local(desk: &Arc<Desk>, id: &str, model: &Model, path: &'static str, body: Vec<u8>) -> Result<Answer, (StatusCode, String)> {
    let Some(busy) = begin(desk, id) else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, format!("{id} is not running (a model stops after 10 idle minutes). Start it on the Models page of Ducky's Sandbox tab.")));
    };
    let answer = desk.upstream.ask(&container_of(model), path, body).await.map_err(|why| (StatusCode::BAD_GATEWAY, why))?;
    let held = futures_util::stream::unfold((answer.body, busy), |(mut body, busy)| async move { body.next().await.map(|chunk| (chunk, (body, busy))) });
    Ok(Answer { body: Box::pin(held), ..answer })
}

fn plain_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(1)).build().map_err(|e| e.to_string())
}

/// The models of an Ollama that runs on this PC; None: none runs. Only asks.
async fn ollama_models(base: &str) -> Option<Vec<String>> {
    let reply = plain_client().ok()?.get(format!("{base}/api/tags")).timeout(Duration::from_secs(2)).send().await.ok()?;
    let list: Value = serde_json::from_str(&reply.text().await.ok()?).ok()?;
    Some(list["models"].as_array()?.iter().filter_map(|m| m["name"].as_str()).map(|name| format!("{OLLAMA_PREFIX}{name}")).collect())
}

async fn ask_ollama(base: &str, path: &str, body: Vec<u8>) -> Result<Answer, (StatusCode, String)> {
    let gone = |why: String| (StatusCode::BAD_GATEWAY, format!("Your Ollama didn't answer ({why}). Ducky never starts it: start it yourself."));
    let client = plain_client().map_err(gone)?;
    let sent = client.post(format!("{base}{path}")).header("Content-Type", "application/json").body(body).send().await;
    let reply = sent.map_err(|e| gone(e.without_url().to_string()))?;
    let status = reply.status().as_u16();
    let content_type = reply.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string();
    let body = futures_util::stream::unfold(Some(reply), |reply| async move {
        let mut reply = reply?;
        match reply.chunk().await {
            Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), Some(reply))),
            Ok(None) => None,
            Err(e) => Some((Err(std::io::Error::other(e.without_url())), None)),
        }
    });
    Ok(Answer { status, content_type, body: Box::pin(body) })
}

/// One request at Ducky's address: the key first, then the models, or a question to one.
async fn gate(State((desk, entry)): State<(Arc<Desk>, Entry)>, request: Request) -> Response {
    let given = request.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or_default().trim().to_string();
    if !may_enter(&desk.lock().saved, &entry, &given) {
        return api_error(StatusCode::UNAUTHORIZED, "This address needs its key: send it as 'Authorization: Bearer <key>'. It stands on the Models page of Ducky's Sandbox tab.");
    }
    if request.method() == Method::GET && request.uri().path() == "/v1/models" {
        let mut ids: Vec<String> = desk.lock().saved.models.keys().cloned().collect();
        ids.extend(ollama_models(&desk.ollama).await.unwrap_or_default());
        let data: Vec<Value> = ids.iter().map(|id| json!({"id": id, "object": "model", "owned_by": if id.starts_with(OLLAMA_PREFIX) { "ollama" } else { "ducky" }})).collect();
        return json_answer(StatusCode::OK, &json!({"object": "list", "data": data}));
    }
    // Only these paths go through: the servers' own management never does.
    let Some(path) = ASKS.into_iter().find(|p| *p == request.uri().path()) else {
        return api_error(StatusCode::NOT_FOUND, "Ducky's models answer GET /v1/models and POST /v1/chat/completions, /v1/completions and /v1/embeddings.");
    };
    if request.method() != Method::POST {
        return api_error(StatusCode::METHOD_NOT_ALLOWED, "Send this as POST.");
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_BODY).await else {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "The request is over 32 MB.");
    };
    let Ok(mut asked) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "The request is not JSON.");
    };
    let name = asked["model"].as_str().unwrap_or_default().to_string();
    let answer = if let Some(own) = name.strip_prefix(OLLAMA_PREFIX) {
        asked["model"] = json!(own);
        ask_ollama(&desk.ollama, path, asked.to_string().into_bytes()).await
    } else {
        match desk.find(&name) {
            Some((id, model)) => ask_local(&desk, &id, &model, path, body.to_vec()).await,
            None => Err((StatusCode::NOT_FOUND, format!("No model '{name}' here: GET /v1/models lists them."))),
        }
    };
    match answer {
        Ok(answer) => streamed(answer),
        Err((status, why)) => api_error(status, &why),
    }
}

/// Ducky's address as `entry` sees it.
fn app(desk: Arc<Desk>, entry: Entry) -> Router {
    Router::new().fallback(gate).with_state((desk, entry))
}

/// Opens the address on this PC once, on the port it had before when that is free, and starts
/// the idle watch. Answers the port.
async fn open_address(desk: &'static Arc<Desk>) -> Result<u16, String> {
    static OPEN: tokio::sync::Mutex<Option<u16>> = tokio::sync::Mutex::const_new(None);
    let mut open = OPEN.lock().await;
    if let Some(port) = *open {
        return Ok(port);
    }
    let before = desk.lock().saved.port;
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", before)).await {
        Ok(listener) => listener,
        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| format!("No local port for the models' address: {e}"))?,
    };
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    if port != before {
        desk.save(|saved| saved.port = port)?;
    }
    tokio::spawn(async move {
        let _ = axum::serve(listener, app(Arc::clone(desk), Entry::Pc)).await;
    });
    tokio::spawn(async move {
        loop {
            sweep(desk).await;
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
    *open = Some(port);
    Ok(port)
}

/// At Ducky's start: a PC with models or links gets its address back, so programs that use it
/// go on working. A PC without any opens nothing.
pub async fn resume() {
    let desk = shared();
    let used = {
        let inner = desk.lock();
        !inner.saved.models.is_empty() || !inner.saved.links.is_empty()
    };
    if used {
        if let Err(why) = open_address(desk).await {
            eprintln!("[sandbox] models: {why}");
        }
    }
}

// ---------------------------------------------------------------- linked projects

/// Hands each connection to the door's port on to a waiting `podman exec` ([`WAITER`]), which
/// carries it to Ducky. A waiter whose Ducky is gone is skipped. The image has Perl's core
/// modules and no other tool that listens.
const DOOR: &str = r#"use strict; use IO::Socket::INET; use IO::Socket::UNIX; use IO::Select;
$SIG{CHLD} = 'IGNORE'; $SIG{PIPE} = 'IGNORE';
my $u = IO::Socket::UNIX->new(Local => '/tmp/door', Listen => 16) or die 'door';
my $t = IO::Socket::INET->new(LocalPort => 8080, Listen => 64, ReuseAddr => 1) or die 'port';
while (1) {
  my $w = $u->accept or next;
  my $c = $t->accept or next;
  while (IO::Select->new($w)->can_read(0)) { close $w; do { $w = $u->accept } until $w; }
  my $p = fork;
  if ($p) { close $w; close $c; next }
  close $u; close $t; syswrite $w, '+';
  my %to = (fileno($w) => $c, fileno($c) => $w); my $s = IO::Select->new($w, $c);
  while (my @r = $s->can_read) { for my $f (@r) {
    my $n = sysread $f, my $d, 65536; exit unless $n;
    my $o = $to{fileno $f}; my $at = 0;
    while ($at < $n) { my $k = syswrite $o, $d, $n - $at, $at; exit unless $k; $at += $k }
  } }
  exit;
}"#;

/// Waits at the door for one connection: a `+` when it is there, then its bytes both ways.
const WAITER: &str = r#"use strict; use IO::Socket::UNIX; use IO::Select;
my $w = IO::Socket::UNIX->new(Peer => '/tmp/door') or exit 1;
my $s = IO::Select->new($w, \*STDIN);
while (my @r = $s->can_read) { for my $f (@r) {
  my $n = sysread $f, my $d, 65536; exit unless $n;
  my $o = fileno($f) == fileno($w) ? \*STDOUT : $w; my $at = 0;
  while ($at < $n) { my $k = syswrite $o, $d, $n - $at, $at; exit unless $k; $at += $k }
} }"#;

/// The name of a link's door container and of its network.
fn door_name(link: &Link) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{}\n{}", link.chat, link.project)));
    format!("ducky-models-{}", &digest[..12])
}

/// Does this running container belong to the linked project? By its labels only, and always of
/// the same chat. A stack's engine name ends with the name its file gave it.
fn member(row: &Value, link: &Link) -> bool {
    let label = |name: &str| row["Labels"][name].as_str().unwrap_or_default();
    // `ducky-7d4f8670-shop` is `shop`; `ducky-7d4f8670-my-shop` is not.
    let plain = |p: &str| p.strip_prefix("ducky-").and_then(|rest| rest.split_once('-')).is_some_and(|(chat, name)| hex(chat, 8) && name == link.project);
    let project = [label("com.docker.compose.project"), label("ducky.project")].into_iter().any(|p| p == link.project || plain(p));
    !link.chat.is_empty() && !link.project.is_empty() && label("ducky.chat") == link.chat && project
}

/// The linked project's running containers sit on a closed network with the door and nothing
/// else. True while the door is up; with none of its containers running there is no door.
fn ensure_door(engine: &dyn Engine, resolver: &dyn Resolver, link: &Link, rows: &[Value]) -> Result<bool, String> {
    let name = door_name(link);
    let members: Vec<&Value> = rows.iter().filter(|r| member(r, link)).collect();
    let up = rows.iter().any(|r| container_name(r) == name);
    if members.is_empty() {
        if up {
            remove_container(engine, &name);
        }
        return Ok(false);
    }
    if podman(engine, strings(&["network", "exists", &name]), STEP)?.exit_code != 0 {
        must(engine, strings(&["network", "create", "--internal", &name]), STEP)?;
    }
    if !up {
        ensure_image(engine, resolver, IMAGE)?;
        remove_container(engine, &name);
        // The label of no run of Ducky: the door alone never keeps the VM up.
        let label = format!("{}=door", super::vm::engine::RUN_LABEL);
        let mut args = strings(&["run", "-d", "--name", &name, "--label", &label, "--restart=no", "--network", &name, "--network-alias", DOOR_HOST]);
        args.extend(walls());
        args.extend(limit_flags(super::vm::caps_level(&super::vm::Machine::Shared), 128, 1.0, 128));
        args.extend(strings(&["--entrypoint", "perl", IMAGE, "-e", DOOR]));
        must(engine, args, STEP)?;
    }
    for row in members {
        let on = row["Networks"].as_array().into_iter().flatten().any(|n| n == name.as_str());
        if !on {
            must(engine, strings(&["network", "connect", &name, container_name(row)]), STEP)?;
        }
    }
    Ok(true)
}

fn close_door(engine: &dyn Engine, link: &Link) {
    let name = door_name(link);
    // `-f` takes the project's containers off the network; they go on running.
    let _ = podman(engine, strings(&["network", "rm", "-f", "-t", "5", &name]), STEP);
    remove_container(engine, &name);
}

/// One connection that came through a door.
pub struct DoorIo {
    output: tokio::process::ChildStdout,
    input: tokio::process::ChildStdin,
    _child: tokio::process::Child,
}

impl AsyncRead for DoorIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.output).poll_read(cx, buf)
    }
}

impl AsyncWrite for DoorIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.input).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.input).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.input).poll_shutdown(cx)
    }
}

struct Door(String);

impl Door {
    async fn next(&self) -> Result<DoorIo, String> {
        let (child, input, mut output) = piped(strings(&["exec", "-i", &self.0, "perl", "-e", WAITER])).await?;
        let mut first = [0u8; 1];
        output.read_exact(&mut first).await.map_err(|e| e.to_string())?;
        Ok(DoorIo { output, input, _child: child })
    }
}

impl axum::serve::Listener for Door {
    type Io = DoorIo;
    type Addr = ();

    async fn accept(&mut self) -> (DoorIo, ()) {
        loop {
            match self.next().await {
                Ok(io) => return (io, ()),
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The blocking half of a sweep: idle models stop, the list follows the engine, and each link's
/// door stands or goes. Answers the links whose door is up. A VM that isn't up stays as it is.
fn look_after(desk: &Desk, engine: Option<&dyn Engine>, resolver: &dyn Resolver, now: Instant) -> Vec<Link> {
    let Some(engine) = engine.filter(|e| e.state() == EngineState::Ready) else {
        let mut inner = desk.lock();
        if inner.starting.is_empty() {
            inner.live.clear();
        }
        return Vec::new();
    };
    let links = desk.lock().saved.links.clone();
    if links.is_empty() && desk.lock().saved.models.is_empty() {
        return Vec::new();
    }
    let Some(rows) = listed(engine) else { return Vec::new() };
    follow(desk, &rows);
    stop_idle(desk, engine, now);
    let up = |link: &Link| match ensure_door(engine, resolver, link, &rows) {
        Ok(up) => up,
        Err(why) => {
            eprintln!("[sandbox] models: the door of a linked project: {why}");
            false
        }
    };
    links.into_iter().filter(|link| up(link)).collect()
}

async fn sweep(desk: &'static Arc<Desk>) {
    let looked = tokio::task::spawn_blocking(move || {
        let engine = super::vm::production();
        look_after(desk, engine.as_deref(), super::registry::shared(), Instant::now())
    });
    let Ok(up) = looked.await else { return };
    let wanted: BTreeMap<String, Link> = up.into_iter().map(|link| (door_name(&link), link)).collect();
    let mut inner = desk.lock();
    inner.doors.retain(|name, task| {
        let keep = wanted.contains_key(name) && !task.is_finished();
        if !keep {
            task.abort();
        }
        keep
    });
    for (name, link) in wanted {
        if inner.doors.contains_key(&name) {
            continue;
        }
        let served = app(Arc::clone(desk), Entry::Project { chat: link.chat, project: link.project });
        let door = Door(name.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(door, served).await;
        });
        inner.doors.insert(name, task.abort_handle());
    }
}

/// What a linked project's service is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linked {
    pub url: String,
    pub key: String,
}

fn linked_in(desk: &Desk, chat: &str, project: &str) -> Option<Linked> {
    let inner = desk.lock();
    let link = inner.saved.links.iter().find(|l| l.chat == chat && l.project == project)?;
    Some(Linked { url: format!("http://{DOOR_HOST}:{PORT}/v1"), key: link.key.clone() })
}

fn link_in(desk: &Desk, chat: &str, project: &str) -> Result<Linked, String> {
    if chat.trim().is_empty() || project.trim().is_empty() {
        return Err("A link names one chat and one project.".into());
    }
    if linked_in(desk, chat, project).is_none() {
        desk.save(|saved| saved.links.push(Link { chat: chat.into(), project: project.into(), key: new_key() }))?;
    }
    linked_in(desk, chat, project).ok_or_else(|| "The link was not saved.".into())
}

/// Links a project. Only on the person's word: their click, or a preview they confirmed.
pub fn link(chat: &str, project: &str) -> Result<Linked, String> {
    link_in(shared(), chat, project)
}

/// The downloaded model `name` means and its size in MB, for a stack that names one.
pub fn downloaded(name: &str) -> Option<(String, u64)> {
    shared().find(name).map(|(id, model)| (id, model.bytes >> 20))
}

// ---------------------------------------------------------------- the calls

/// The containers budget: memory in MB, and cores.
async fn budget(api: &Api) -> Result<(u64, u32), String> {
    let row = super::settings::load(api).await?.containers;
    let got = super::vm::budget::budget(row, crate::proc::memory().0 / (1024 * 1024), super::vm::budget::pc_threads()).budget;
    Ok((got.memory_mb, got.cpus))
}

fn done(mut out: Value) -> Value {
    out["ok"] = json!(true);
    out["generation"] = json!(0);
    out
}

/// A file's plain name for a card: no folder, no `.gguf`.
fn card_name(file: &str) -> &str {
    let name = file.rsplit('/').next().unwrap_or(file);
    name.strip_suffix(".gguf").unwrap_or(name)
}

/// One row per model (`SandboxModel` in panel.ts): downloading, stopped, starting, running or
/// failed, then the Ollama's.
fn rows(desk: &Desk, memory: &HashMap<String, u64>, ollama: &[String], now: Instant) -> Vec<Value> {
    let inner = desk.lock();
    let row = |id: &str, model: &Model, state: &str| {
        let context = context_of(model);
        json!({
            "id": id, "name": card_name(&model.file), "repo": model.repo, "file": model.file, "license": model.license, "state": state, "source": "ducky",
            "size_bytes": model.bytes, "context": context, "max_context": model.shape.context,
            "needs_mb": needs_mb(model.bytes, &model.shape, context), "error": inner.failed.get(id),
        })
    };
    let mut out = Vec::new();
    for (id, d) in &inner.downloads {
        let mut one = row(id, &d.model, "downloading");
        one["done_bytes"] = json!(d.done);
        out.push(one);
    }
    for (id, model) in &inner.saved.models {
        let state = if inner.starting.contains(id) {
            "starting"
        } else if inner.live.contains_key(id) {
            "running"
        } else {
            "stopped"
        };
        let mut one = row(id, model, state);
        if let Some(live) = inner.live.get(id) {
            one["memory_mb"] = json!(memory.get(id));
            let left = if live.busy > 0 { IDLE } else { IDLE.saturating_sub(now.saturating_duration_since(live.last)) };
            one["stops_in_s"] = json!(left.as_secs());
        }
        out.push(one);
    }
    for (id, why) in inner.failed.iter().filter(|(id, _)| !inner.saved.models.contains_key(*id) && !inner.downloads.contains_key(*id)) {
        out.push(json!({"id": id, "name": card_name(id), "size_bytes": 0, "license": "", "state": "failed", "source": "ducky", "error": why}));
    }
    out.extend(ollama.iter().map(|id| json!({"id": id, "name": id.strip_prefix(OLLAMA_PREFIX), "size_bytes": 0, "license": "", "state": "running", "source": "ollama"})));
    out
}

/// The memory each running model holds now, read without waking the VM.
fn memory_now(desk: &Desk) -> HashMap<String, u64> {
    let live: Vec<(String, String)> = {
        let inner = desk.lock();
        inner.live.keys().filter_map(|id| inner.saved.models.get(id).map(|m| (id.clone(), container_of(m)))).collect()
    };
    live.into_iter()
        .filter_map(|(id, container)| {
            let out = super::vm::podman_quiet_output(&super::vm::Machine::Shared, &strings(&["exec", &container, "cat", "/sys/fs/cgroup/memory.current"])).ok()?;
            Some((id, String::from_utf8_lossy(&out).trim().parse::<u64>().ok()? >> 20))
        })
        .collect()
}

async fn list(desk: &'static Arc<Desk>) -> Vec<Value> {
    let ollama = ollama_models(&desk.ollama).await.unwrap_or_default();
    let memory = tokio::task::spawn_blocking(move || memory_now(desk)).await.unwrap_or_default();
    rows(desk, &memory, &ollama, Instant::now())
}

/// NVIDIA's terms, when a start on the GPU would download their libraries and nobody on this PC
/// agreed yet. A VM that is not up can't say whether they are there: then it asks.
async fn gpu_terms() -> Option<&'static Terms> {
    let due = tokio::task::spawn_blocking(|| {
        let on = super::gpu::flags("", GPU_PROJECT).is_ok_and(|flags| !flags.is_empty());
        (on && !terms::NVIDIA.agreed_in(&terms::file()) && !super::registry::shared().in_store(&owner(), GPU_IMAGE)).then_some(&terms::NVIDIA)
    });
    due.await.ok().flatten()
}

/// Starts a model. `wait`: answer when it runs, else at once with the list telling the rest.
async fn start(desk: &'static Arc<Desk>, api: &Api, name: &str, context: Option<u64>, wait: bool) -> Value {
    let (id, model) = match desk.known(name) {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let context = match chosen_context(&model, context) {
        Ok(context) => context,
        Err(why) => return refusal("invalid", why, None),
    };
    let (budget_mb, cpus) = match budget(api).await {
        Ok(found) => found,
        Err(why) => return refusal("disconnected", why, None),
    };
    if let Some(terms) = gpu_terms().await {
        return terms.refusal();
    }
    let needs = needs_mb(model.bytes, &model.shape, context);
    match reserve(desk, &id, needs, budget_mb) {
        Err(refused) => return refused,
        Ok(false) => return done(json!({"id": id, "state": "running", "note": "It runs or starts already; stop it first to change its context."})),
        Ok(true) => {}
    }
    let _ = desk.save(|saved| saved.models.get_mut(&id).map(|m| m.context = context));
    if let Err(why) = open_address(desk).await {
        desk.lock().starting.remove(&id);
        return refusal("invalid", why, None);
    }
    let named = id.clone();
    let work = tokio::task::spawn_blocking(move || {
        let engine = super::vm::production();
        let gpu = super::gpu::flags("", GPU_PROJECT).unwrap_or_default();
        // Decided after the wake it does itself, so the memory cap is a real flag.
        // The models are no chat's: one set for all, in the shared machine.
        let level = super::vm::caps_for_run("");
        let room = Room { cpus, level, gpu, agreed: terms::NVIDIA.agreed_in(&terms::file()) };
        start_reserved(desk, ensure_ready(engine.as_deref()), super::registry::shared(), &named, &model, context, &room)
    });
    if !wait {
        return done(json!({"id": id, "state": "starting", "needs_mb": needs}));
    }
    match work.await {
        Ok(Ok(())) => done(json!({"id": id, "state": "running", "needs_mb": needs})),
        Ok(Err(why)) => refusal("invalid", why, None),
        Err(e) => {
            desk.lock().starting.remove(&id);
            refusal("invalid", e.to_string(), None)
        }
    }
}

/// Stops a model, and with `remove` deletes its file too.
async fn stop(desk: &'static Arc<Desk>, name: &str, remove: bool) -> Value {
    let (id, model) = match desk.known(name) {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    if desk.lock().starting.contains(&id) {
        return refusal("busy", format!("{} is still starting.", model.file), Some("Try again when it runs."));
    }
    let named = id.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let engine = super::vm::production();
        // Nothing runs in a VM that isn't up, so a plain stop never wakes it.
        if !remove && !engine.as_ref().is_some_and(|e| e.state() == EngineState::Ready) {
            desk.lock().live.remove(&named);
            return Ok(());
        }
        let engine = ensure_ready(engine.as_deref())?;
        stop_model(desk, engine, &named, &model);
        if remove {
            delete_files(engine, &model.sha256)?;
            desk.save(|saved| saved.models.remove(&named))?;
            desk.lock().failed.remove(&named);
        }
        Ok(())
    });
    match work.await.map_err(|e| e.to_string()).and_then(|r| r) {
        Ok(()) => done(json!({"id": id, "state": if remove { "removed" } else { "stopped" }})),
        Err(why) => refusal("invalid", why, None),
    }
}

/// One line to a model and its answer, for the page's 'Try it'.
async fn try_it(desk: &Arc<Desk>, name: &str, text: &str) -> Value {
    if text.trim().is_empty() {
        return refusal("invalid", "Write a line to send.".into(), None);
    }
    let mut asked = json!({"model": name, "max_tokens": 256, "messages": [{"role": "user", "content": text}]});
    let path = ASKS[0];
    let answer = if let Some(own) = name.strip_prefix(OLLAMA_PREFIX) {
        asked["model"] = json!(own);
        ask_ollama(&desk.ollama, path, asked.to_string().into_bytes()).await
    } else {
        match desk.known(name) {
            Ok((id, model)) => ask_local(desk, &id, &model, path, asked.to_string().into_bytes()).await,
            Err(refused) => return refused,
        }
    };
    let mut answer = match answer {
        Ok(answer) => answer,
        Err((_, why)) => return refusal("invalid", why, None),
    };
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = answer.body.next().await {
        body.extend_from_slice(&chunk);
        if body.len() > 1 << 20 {
            break;
        }
    }
    let said: Value = serde_json::from_slice(&body).unwrap_or_default();
    match said["choices"][0]["message"]["content"].as_str() {
        Some(text) => done(json!({"id": name, "text": text})),
        None => refusal("invalid", said["error"]["message"].as_str().unwrap_or("The model's answer could not be read.").to_string(), None),
    }
}

/// Finds one file in a repository and starts its download.
async fn download(desk: &Arc<Desk>, repo: &str, file: &str) -> Value {
    if let Err(why) = file_ok(file) {
        return refusal("invalid", why, None);
    }
    let found = match look_up(repo).await {
        Ok(models) => models.into_iter().find(|m| m.file == file),
        Err(why) => return refusal("invalid", why, None),
    };
    let Some(model) = found else { return refusal("not_found", format!("{repo} has no file {file} that Ducky can check."), None) };
    match begin_download(desk, model) {
        Ok(()) => done(json!({"id": format!("{repo}/{file}"), "state": "downloading"})),
        Err(refused) => refused,
    }
}

/// The tab's calls; `name` is the panel method. `action` is list, look, download, cancel, start,
/// stop, remove, try, link, unlink or agree (the person's yes to the terms a start was refused
/// with), with its fields in `args`.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("models") {
        return later;
    }
    let desk = shared();
    let given = args.get("args").cloned().unwrap_or_default();
    let field = |key: &str| given[key].as_str().map(str::trim).unwrap_or_default().to_string();
    let (id, repo) = (field("id"), field("repo"));
    match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "list" => {
            let port = match open_address(desk).await {
                Ok(port) => port,
                Err(why) => return refusal("disconnected", why, None),
            };
            let (budget_mb, _) = match budget(&api).await {
                Ok(found) => found,
                Err(why) => return refusal("disconnected", why, None),
            };
            let models = list(desk).await;
            let inner = desk.lock();
            let links: Vec<Value> = inner.saved.links.iter().map(|l| json!({"chat_id": l.chat, "project": l.project})).collect();
            done(json!({"models": models, "address": format!("http://127.0.0.1:{port}/v1"), "key": inner.saved.key, "budget_mb": budget_mb, "links": links}))
        }
        "look" => {
            let (budget_mb, _) = match budget(&api).await {
                Ok(found) => found,
                Err(why) => return refusal("disconnected", why, None),
            };
            match look_up(&repo).await {
                Ok(models) => {
                    let files: Vec<Value> = models
                        .iter()
                        .map(|m| {
                            let needs = needs_mb(m.bytes, &m.shape, context_of(m));
                            json!({"file": m.file, "size_mb": m.bytes >> 20, "sha256": m.sha256, "needs_mb": needs, "why_not": fits(needs, budget_mb, 0).err()})
                        })
                        .collect();
                    done(json!({"repo": repo, "license": models[0].license, "files": files, "budget_mb": budget_mb}))
                }
                Err(why) => refusal("invalid", why, None),
            }
        }
        "download" => download(desk, &repo, &field("file")).await,
        "cancel" => match desk.lock().downloads.get(&id) {
            Some(d) => {
                d.stop.store(true, Ordering::Relaxed);
                done(json!({"id": id}))
            }
            None => refusal("not_found", "That download has ended.".into(), None),
        },
        "start" => start(desk, &api, &id, given["context"].as_u64(), false).await,
        "agree" => terms::NVIDIA.agree_tab().await,
        "stop" => stop(desk, &id, false).await,
        "remove" => stop(desk, &id, true).await,
        "try" => try_it(desk, &id, &field("text")).await,
        "link" => {
            if let Err(why) = open_address(desk).await {
                return refusal("disconnected", why, None);
            }
            match link(&field("chat_id"), &field("project")) {
                Ok(made) => done(json!({"address": made.url, "key": made.key})),
                Err(why) => refusal("invalid", why, None),
            }
        }
        "unlink" => {
            let gone = Link { chat: field("chat_id"), project: field("project"), key: String::new() };
            // The key ends here; the door's container and network go after it.
            if let Err(why) = desk.save(|saved| saved.links.retain(|l| l.chat != gone.chat || l.project != gone.project)) {
                return refusal("invalid", why, None);
            }
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(engine) = super::vm::production().filter(|e| e.state() == EngineState::Ready) {
                    close_door(engine.as_ref(), &gone);
                }
            })
            .await;
            done(json!({}))
        }
        other => refusal("invalid", format!("{name} has no action '{other}'."), None),
    }
}

/// `repo` and `file` of a model an agent names as `owner/name/file.gguf`.
fn split_name(name: &str) -> Option<(String, String)> {
    let mut parts = name.splitn(3, '/');
    let (owner, repo, file) = (parts.next()?, parts.next()?, parts.next()?);
    Some((format!("{owner}/{repo}"), file.to_string()))
}

/// An agent's call; `who` says which chat asks. It lists, starts and stops downloaded models; a
/// download asks the person first, and so does the first start that needs NVIDIA's libraries.
/// It sees the address and key of its own chat's links only.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = super::platform_notice::later_here("models") {
        return later;
    }
    let chat = who["conv_id"].as_str().map(str::trim).unwrap_or_default();
    if chat.is_empty() {
        return refusal("forbidden", "Local models are used from a chat.".into(), None);
    }
    let Some(api) = crate::bridge::island_host::app() else {
        return refusal("disconnected", "Ducky's window didn't answer. Is Ducky open?".into(), None);
    };
    let desk = shared();
    let model = args["model"].as_str().map(str::trim).unwrap_or_default();
    match args["action"].as_str().unwrap_or_default() {
        "list" => {
            let models = list(desk).await;
            let links: Vec<Value> = own_links(desk, chat);
            done(json!({"models": models, "linked_projects": links}))
        }
        "start" => {
            if let (Ok((id, _)), Some(terms)) = (desk.known(model), gpu_terms().await) {
                if let Err(why) = super::tools::ask_terms(api, chat, terms, &format!("Start the local AI model {id} on the GPU")).await {
                    return refusal("needs_person", why, None);
                }
            }
            start(desk, api, model, None, true).await
        }
        "stop" => stop(desk, model, false).await,
        "download" => {
            let Some((repo, file)) = split_name(model) else {
                return refusal("invalid", "Name the model as owner/repository/file.gguf.".into(), None);
            };
            if let Err(why) = file_ok(&file) {
                return refusal("invalid", why, None);
            }
            let found = match look_up(&repo).await {
                Ok(models) => models.into_iter().find(|m| m.file == file),
                Err(why) => return refusal("invalid", why, None),
            };
            let Some(found) = found else { return refusal("not_found", format!("{repo} has no file {file} that Ducky can check."), None) };
            let detail = format!("{repo}/{file}\n{} GB, license: {}", gb(found.bytes >> 20), found.license);
            let answer = super::tools::ask_to_run(api, chat, "Download a local AI model", &detail).await;
            if !matches!(answer.as_str(), "once" | "sandbox") {
                return refusal("forbidden", answer, None);
            }
            match begin_download(desk, found) {
                Ok(()) => done(json!({"id": format!("{repo}/{file}"), "state": "downloading", "note": "action=list shows how far it is."})),
                Err(refused) => refused,
            }
        }
        other => refusal("invalid", format!("No action '{other}': list, start, stop or download."), None),
    }
}

fn own_links(desk: &Desk, chat: &str) -> Vec<Value> {
    let projects: Vec<String> = desk.lock().saved.links.iter().filter(|l| l.chat == chat).map(|l| l.project.clone()).collect();
    projects.iter().filter_map(|p| linked_in(desk, chat, p).map(|l| json!({"project": p, "url": l.url, "key": l.key}))).collect()
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::tests::{said as says, Recorder, Registry};
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicU64};

    const SHA: &str = "74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db";
    const ID: &str = "Qwen/Tiny-GGUF/tiny-q4.gguf";

    fn model() -> Model {
        Model {
            repo: "Qwen/Tiny-GGUF".into(),
            file: "tiny-q4.gguf".into(),
            revision: "9217f5db79a29953eb74d5343926648285ec7e67".into(),
            sha256: SHA.into(),
            bytes: 1000,
            license: "apache-2.0".into(),
            shape: Shape { context: 32768, layers: 32, width: 4096, heads: 32, kv_heads: 8 },
            context: 0,
        }
    }

    /// The head of a GGUF file with these numbers.
    fn gguf(numbers: &[(&str, u32)]) -> Vec<u8> {
        let text = |s: &str| [&(s.len() as u64).to_le_bytes()[..], s.as_bytes()].concat();
        let mut out = b"GGUF".to_vec();
        out.extend(3u32.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend((numbers.len() as u64 + 2).to_le_bytes());
        out.extend(text("general.architecture"));
        out.extend(8u32.to_le_bytes());
        out.extend(text("llama"));
        // An array of strings before the numbers is stepped over.
        out.extend(text("general.tags"));
        out.extend(9u32.to_le_bytes());
        out.extend(8u32.to_le_bytes());
        out.extend(2u64.to_le_bytes());
        out.extend(text("a"));
        out.extend(text("bc"));
        for (key, value) in numbers {
            out.extend(text(&format!("llama.{key}")));
            out.extend(4u32.to_le_bytes());
            out.extend(value.to_le_bytes());
        }
        out
    }

    /// A VM whose download gets `steps` more bytes per try, and whose file hashes to `sha`.
    fn vm(steps: &'static [u64], sha: &'static str) -> Recorder {
        let (have, tries) = (AtomicU64::new(0), AtomicU32::new(0));
        Recorder::with(EngineState::Ready, move |job| {
            let line = job.args.join(" ");
            if line.contains("--entrypoint curl") {
                let at = tries.fetch_add(1, Ordering::SeqCst) as usize;
                have.fetch_add(steps.get(at).copied().unwrap_or(0), Ordering::SeqCst);
                return says(0, "id");
            }
            if line.starts_with("container inspect") {
                return says(0, if have.load(Ordering::SeqCst) < 1000 { "exited 18\n" } else { "exited 0\n" });
            }
            if line.contains("wc -c") {
                return says(0, &format!("{}\n", have.load(Ordering::SeqCst)));
            }
            if line.contains("df -B1") {
                return says(0, "50000000000\n");
            }
            if line.contains("sha256sum") {
                return says(0, &format!("{sha}  /models/x\n"));
            }
            if line.contains("head -c") {
                return Ok(JobResult { exit_code: 0, stdout: gguf(&[("context_length", 4096), ("block_count", 2)]), stderr: Vec::new() });
            }
            says(0, "")
        })
    }

    fn lines(engine: &Recorder) -> Vec<String> {
        engine.argvs().iter().map(|a| a.join(" ")).collect()
    }

    fn pulled(engine: &Recorder, model: &Model) -> Result<Model, String> {
        pull(engine, &Registry::public(), model, &AtomicBool::new(false), &|_| {})
    }

    #[test]
    fn another_format_is_refused() {
        let engine = vm(&[1000], SHA);
        for file in ["model.safetensors", "pytorch_model.bin", "model.gguf.pkl", "model.GGUF.pt"] {
            let why = pulled(&engine, &Model { file: file.into(), ..model() }).unwrap_err();
            assert!(why.contains("only GGUF"), "{why}");
        }
        for file in ["../x.gguf", "-x.gguf", "a b.gguf", "a;b.gguf", "m-00001-of-00003.gguf"] {
            assert!(file_ok(file).is_err(), "{file}");
        }
        assert!(engine.jobs().is_empty(), "nothing ran");
        assert!(file_ok("q4/tiny-q4_k_m.gguf").is_ok());
        assert!(repo_ok("Qwen/Tiny-GGUF").is_ok() && repo_ok("Qwen").is_err() && repo_ok("a/../b").is_err() && repo_ok("a/b?x").is_err());
    }

    #[test]
    fn a_wrong_hash_is_deleted() {
        let engine = vm(&[1000], "00");
        let why = pulled(&engine, &model()).unwrap_err();
        assert!(why.contains("hash differs"), "{why}");
        let ran = lines(&engine);
        assert!(ran.last().unwrap().contains(&format!("rm -f /models/{SHA}.part /models/{SHA}.gguf")), "{ran:?}");
        assert!(!ran.iter().any(|l| l.contains("mv ")), "never kept: {ran:?}");
    }

    #[test]
    fn a_cut_download_resumes() {
        let engine = vm(&[400, 600], SHA);
        let got = pulled(&engine, &model()).unwrap();
        assert_eq!(got.shape.context, 4096, "read from the file itself");
        let ran = lines(&engine);
        let tries: Vec<&String> = ran.iter().filter(|l| l.contains("--entrypoint curl")).collect();
        assert_eq!(tries.len(), 2);
        assert!(tries.iter().all(|l| l.contains(" -C - ") && l.contains("--proto =https")), "{tries:?}");
        assert!(!ran.iter().any(|l| l.contains("rm -f /models")), "the first part is kept: {ran:?}");
        assert!(ran.last().unwrap().contains(&format!("mv /models/{SHA}.part /models/{SHA}.gguf")));
        // One that never gets further gives up, and keeps its part.
        let stuck = vm(&[400], SHA);
        assert!(pulled(&stuck, &model()).unwrap_err().contains("go on from there"));
        assert!(!lines(&stuck).iter().any(|l| l.contains("rm -f /models")));
    }

    #[test]
    fn a_full_disk_stops_before_the_download() {
        let engine = Recorder::with(EngineState::Ready, |job| says(0, if job.args.join(" ").contains("df -B1") { "1000\n" } else { "0\n" }));
        assert!(pulled(&engine, &model()).unwrap_err().contains("GB free"));
        assert!(!lines(&engine).iter().any(|l| l.contains("--entrypoint curl")));
    }

    #[test]
    fn a_repository_gives_size_license_and_hash_first() {
        let record = json!({
            "sha": "9217f5db79a29953eb74d5343926648285ec7e67", "gated": false, "tags": ["license:mit"], "gguf": {"context_length": 8192},
            "siblings": [
                {"rfilename": "README.md", "size": 10},
                {"rfilename": "model.safetensors", "size": 10, "lfs": {"sha256": SHA, "size": 10}},
                {"rfilename": "no-hash.gguf", "size": 10},
                {"rfilename": "tiny-q4.gguf", "size": 10, "lfs": {"sha256": SHA, "size": 491400032u64}},
            ],
        });
        let found = parse_repo("Qwen/Tiny-GGUF", &record).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].bytes, found[0].license.as_str(), found[0].sha256.as_str(), found[0].shape.context), (491400032, "mit", SHA, 8192));
        let mut gated = record.clone();
        gated["gated"] = json!("manual");
        assert!(parse_repo("Qwen/Tiny-GGUF", &gated).unwrap_err().contains("open models only"));
    }

    #[test]
    fn a_damaged_file_head_never_breaks_the_reader() {
        let whole = gguf(&[("block_count", 32), ("embedding_length", 4096), ("attention.head_count", 32), ("attention.head_count_kv", 8), ("context_length", 131072)]);
        assert_eq!(read_shape(&whole), Some(Shape { context: 131072, layers: 32, width: 4096, heads: 32, kv_heads: 8 }));
        for cut in 0..whole.len() {
            let _ = read_shape(&whole[..cut]);
        }
        let mut huge = whole.clone();
        huge[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(read_shape(&huge), Some(Shape::default()));
        assert_eq!(read_shape(b"PK\x03\x04 a zip"), None);
    }

    fn room() -> Room {
        Room { cpus: 4, level: CapsLevel::Total, gpu: Vec::new(), agreed: false }
    }

    #[test]
    fn nvidias_image_waits_for_the_persons_yes() {
        let gpu = |agreed: bool| Room { gpu: strings(&["--device", "nvidia.com/gpu=all"]), agreed, ..room() };
        let start = |registry: &Registry, room: &Room| {
            let engine = vm(&[], SHA);
            let done = bring_up(&engine, registry, ID, &model(), 8192, room);
            (done, lines(&engine).iter().any(|line| line.contains(GPU_IMAGE)))
        };
        let registry = Registry::public();
        let (done, ran) = start(&registry, &gpu(false));
        let why = done.unwrap_err();
        assert!(why.contains("has not agreed") && why.contains("only an adult may accept") && why.contains(terms::NVIDIA.url), "{why}");
        assert!(!ran);
        assert_eq!(*registry.pulls.lock().unwrap(), 1, "only the image without NVIDIA's part");
        // The processor needs no yes, and neither does an image that is here already.
        assert_eq!(start(&registry, &room()), (Ok(()), false));
        assert_eq!(start(&Registry { cached: vec![GPU_IMAGE], ..Registry::public() }, &gpu(false)), (Ok(()), true));
        assert_eq!(start(&registry, &gpu(true)), (Ok(()), true));
    }

    #[test]
    fn the_model_container_has_no_way_out() {
        let args = run_args(ID, &model(), 8192, &room());
        let line = args.join(" ");
        assert_eq!(args.iter().filter(|a| a.starts_with("--network")).count(), 1);
        for want in ["--network none", "--read-only", "--cap-drop=all", "no-new-privileges", "ducky-models:/models:ro", "--memory=", "--host 127.0.0.1", "@sha256:"] {
            assert!(line.contains(want), "{want} in {line}");
        }
        for never in ["-p", "--publish", "--privileged", "--device", "-ngl"] {
            assert!(!args.iter().any(|a| a == never), "{never} in {line}");
        }
        let gpu = run_args(ID, &model(), 8192, &Room { gpu: strings(&["--device", "nvidia.com/gpu=all"]), ..room() }).join(" ");
        assert!(gpu.contains("--device nvidia.com/gpu=all") && gpu.contains("-ngl 99") && gpu.contains(GPU_IMAGE) && gpu.contains("--network none"), "{gpu}");
    }

    #[test]
    fn too_big_for_the_budget_names_the_size() {
        assert_eq!(fits(6349, 4096, 0).unwrap_err(), "Needs 6.2 GB; the budget is 4 GB");
        assert!(fits(3000, 4096, 2048).unwrap_err().ends_with("running models hold 2 GB of it"));
        assert!(fits(4096, 4096, 0).is_ok());
        let desk = desk();
        let refused = reserve(&desk, ID, 6349, 4096).unwrap_err();
        assert_eq!((refused["code"].as_str(), refused["error"].as_str()), (Some("over_budget"), Some("Needs 6.2 GB; the budget is 4 GB")));
        assert!(desk.lock().starting.is_empty(), "no place is taken");
        assert!(reserve(&desk, ID, 1000, 4096).unwrap());
        assert!(!reserve(&desk, ID, 1000, 4096).unwrap(), "a second start joins the first");
    }

    #[test]
    fn a_longer_context_raises_the_memory() {
        let m = model();
        // 4 bytes x 32 layers x 128 per head x 8 heads = 128 KB a token.
        assert_eq!(needs_mb(m.bytes, &m.shape, 8192), 1 + 1024 + SERVER_MB);
        assert_eq!(needs_mb(m.bytes, &m.shape, 32768), 1 + 4096 + SERVER_MB);
        let cap = |context| run_args(ID, &m, context, &room()).into_iter().find(|a| a.starts_with("--memory=")).unwrap();
        assert_eq!((cap(8192), cap(32768)), ("--memory=1537m".to_string(), "--memory=4609m".to_string()));
        assert_eq!(context_of(&m), 8192, "the file names 32768; the start value is at most 8192");
        assert_eq!(context_of(&Model { shape: Shape { context: 2048, ..m.shape }, ..m.clone() }), 2048);
        assert_eq!(chosen_context(&m, Some(32768)), Ok(32768));
        assert!(chosen_context(&m, Some(32769)).is_err() && chosen_context(&m, Some(1)).is_err());
        // Numbers from a hostile file never overflow.
        let wild = Shape { context: u64::MAX, layers: u64::MAX, width: u64::MAX, heads: 1, kv_heads: u64::MAX };
        assert!(fits(needs_mb(u64::MAX, &wild, u64::MAX), 8192, 0).is_err());
    }

    /// Answers `{"from": <container>}` in two chunks.
    struct Fake;
    impl Upstream for Fake {
        fn ask(&self, container: &str, _path: &'static str, _body: Vec<u8>) -> Asked {
            let chunks: Vec<std::io::Result<Vec<u8>>> = vec![Ok(b"{\"from\":".to_vec()), Ok(format!("{container:?}}}").into_bytes())];
            Box::pin(async move { Ok(Answer { status: 200, content_type: "application/json".into(), body: Box::pin(futures_util::stream::iter(chunks)) }) })
        }
    }

    fn desk_with(ollama: &str) -> Arc<Desk> {
        let saved = Saved { key: "dk-pc".into(), models: BTreeMap::from([(ID.to_string(), model())]), ..Saved::default() };
        Desk::new(None, saved, Box::new(Fake), ollama)
    }

    /// No Ollama: nothing listens on port 1.
    fn desk() -> Arc<Desk> {
        desk_with("http://127.0.0.1:1")
    }

    fn run(desk: &Desk, last: Instant) {
        desk.lock().live.insert(ID.into(), Live { needs_mb: 1000, last, busy: 0 });
    }

    #[test]
    fn idle_stops_it() {
        let (desk, engine, start) = (desk(), Recorder::new(EngineState::Ready), Instant::now());
        run(&desk, start);
        assert!(stop_idle(&desk, &engine, start + IDLE - Duration::from_secs(1)).is_empty());
        let busy = begin(&desk, ID).unwrap();
        assert!(stop_idle(&desk, &engine, start + IDLE * 2).is_empty(), "a long answer is no idle time");
        drop(busy);
        assert!(engine.jobs().is_empty());
        assert_eq!(stop_idle(&desk, &engine, Instant::now() + IDLE), [ID]);
        assert_eq!(engine.argvs(), [strings(&["rm", "-f", "-t", "5", "ducky-model-74a4da8c9fdb"])]);
        assert!(desk.lock().live.is_empty());
    }

    #[test]
    fn a_changed_file_is_not_started() {
        let (desk, engine) = (desk(), vm(&[], "00"));
        reserve(&desk, ID, 1000, 4096).unwrap();
        let why = start_reserved(&desk, Ok(&engine), &Registry::public(), ID, &model(), 8192, &room()).unwrap_err();
        assert!(why.contains("changed since its download"), "{why}");
        assert!(!lines(&engine).iter().any(|l| l.starts_with("run -d")));
        assert!(desk.lock().starting.is_empty() && desk.lock().failed.contains_key(ID));
        let good = vm(&[], SHA);
        start_reserved(&desk, Ok(&good), &Registry::public(), ID, &model(), 8192, &room()).unwrap();
        assert!(desk.lock().live.contains_key(ID));
    }

    #[test]
    fn the_list_follows_the_engine() {
        let desk = desk();
        follow(&desk, &[json!({"Names": ["ducky-model-74a4da8c9fdb"], "Labels": {"ducky.model": ID}})]);
        assert!(desk.lock().live.contains_key(ID), "left by an earlier run: taken over");
        follow(&desk, &[]);
        assert!(desk.lock().live.is_empty());
        let row = &rows(&desk, &HashMap::new(), &[], Instant::now())[0];
        assert_eq!((row["state"].as_str(), row["name"].as_str(), row["size_bytes"].as_u64()), (Some("stopped"), Some("tiny-q4"), Some(1000)));
        assert!(row["error"].as_str().unwrap().contains("by itself"));
    }

    /// Serves `app` on a free port of this PC.
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        base
    }

    async fn post(base: &str, key: Option<&str>, model: &str) -> (u16, Value) {
        let mut request = plain_client().unwrap().post(format!("{base}/v1/chat/completions")).body(json!({"model": model, "messages": []}).to_string());
        if let Some(key) = key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let reply = request.send().await.unwrap();
        (reply.status().as_u16(), serde_json::from_str(&reply.text().await.unwrap()).unwrap())
    }

    #[tokio::test]
    async fn a_call_without_the_key_is_refused() {
        let desk = desk();
        run(&desk, Instant::now());
        let base = serve(app(Arc::clone(&desk), Entry::Pc)).await;
        assert_eq!(post(&base, None, ID).await.0, 401);
        assert_eq!(post(&base, Some("dk-p"), ID).await.0, 401);
        assert_eq!(post(&base, Some(""), ID).await.0, 401);
        let (status, said) = post(&base, Some("dk-pc"), ID).await;
        assert_eq!((status, said), (200, json!({"from": "ducky-model-74a4da8c9fdb"})));
        assert_eq!(post(&base, Some("dk-pc"), "tiny-q4").await.0, 200, "the file's name is enough");
        assert_eq!(post(&base, Some("dk-pc"), "other").await.0, 404);
        assert_eq!(desk.lock().live[ID].busy, 0, "every answer ended");
        desk.lock().live.clear();
        let (status, said) = post(&base, Some("dk-pc"), ID).await;
        assert_eq!(status, 503);
        assert!(said["error"]["message"].as_str().unwrap().contains("not running"));
        // No empty key ever opens it.
        assert!(!same_key("", ""));
        assert!(new_key().len() == 67 && new_key() != new_key());
    }

    #[tokio::test]
    async fn an_unlinked_project_cannot_reach_it() {
        let desk = desk();
        run(&desk, Instant::now());
        let door = |project: &str| Entry::Project { chat: "c1".into(), project: project.into() };
        let made = link_in(&desk, "c1", "shop").unwrap();
        assert_eq!(made.url, "http://ducky-models:8080/v1");
        assert_eq!(link_in(&desk, "c1", "shop").unwrap(), made, "a second link keeps the key");
        let (shop, blog, pc) = (serve(app(Arc::clone(&desk), door("shop"))).await, serve(app(Arc::clone(&desk), door("blog"))).await, serve(app(Arc::clone(&desk), Entry::Pc)).await);
        assert_eq!(post(&shop, Some(&made.key), ID).await.0, 200);
        assert_eq!(post(&blog, Some(&made.key), ID).await.0, 401, "another project's key");
        assert_eq!(post(&shop, Some("dk-pc"), ID).await.0, 401, "the PC's key opens no project's door");
        assert_eq!(post(&pc, Some(&made.key), ID).await.0, 401);
        assert_eq!(linked_in(&desk, "c2", "shop"), None);
        desk.save(|saved| saved.links.clear()).unwrap();
        assert_eq!(post(&shop, Some(&made.key), ID).await.0, 401, "taken back: an open door answers no more");
    }

    #[test]
    fn a_door_stands_only_for_the_linked_project() {
        let link = Link { chat: "c1".into(), project: "shop".into(), key: "k".into() };
        let row = |name: &str, chat: &str, project: &str| json!({"Names": [name], "Networks": ["other"], "Labels": {"ducky.chat": chat, "com.docker.compose.project": project}});
        let rows = [row("web", "c1", "ducky-7d4f8670-shop"), row("theirs", "c2", "shop"), row("blog", "c1", "blog"), row("near", "c1", "ducky-7d4f8670-my-shop")];
        let engine = Recorder::with(EngineState::Ready, |job| says(i32::from(job.args[..2] == ["network", "exists"]), ""));
        assert!(ensure_door(&engine, &Registry::public(), &link, &rows).unwrap());
        let ran = lines(&engine);
        let name = door_name(&link);
        assert!(ran.contains(&format!("network create --internal {name}")), "{ran:?}");
        let joined: Vec<&String> = ran.iter().filter(|l| l.starts_with("network connect")).collect();
        assert_eq!(joined, [&format!("network connect {name} web")]);
        assert!(ran.iter().any(|l| l.contains("--network-alias ducky-models") && !l.contains(" -p ")));
        // Nothing of the project runs: no door, no network.
        let idle = Recorder::new(EngineState::Ready);
        assert!(!ensure_door(&idle, &Registry::public(), &link, &rows[1..]).unwrap());
        assert!(idle.jobs().is_empty());
    }

    #[tokio::test]
    async fn ollama_is_used_and_never_managed() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let fake = Router::new().fallback(move |request: Request| {
            let log = Arc::clone(&log);
            async move {
                let path = request.uri().path().to_string();
                let body = axum::body::to_bytes(request.into_body(), MAX_BODY).await.unwrap();
                log.lock().unwrap().push(path.clone());
                if path == "/api/tags" { json!({"models": [{"name": "llama3:8b"}]}).to_string() } else { String::from_utf8_lossy(&body).into_owned() }
            }
        });
        let desk = desk_with(&serve(fake).await);
        let base = serve(app(Arc::clone(&desk), Entry::Pc)).await;
        assert_eq!(ollama_models(&desk.ollama).await.unwrap(), ["ollama/llama3:8b"]);
        assert_eq!(post(&base, None, "ollama/llama3:8b").await.0, 401, "the same key guards it");
        let (status, said) = post(&base, Some("dk-pc"), "ollama/llama3:8b").await;
        assert_eq!((status, said["model"].as_str()), (200, Some("llama3:8b")), "Ollama gets its own name");
        // Its management goes nowhere, by path or by Ducky's own start, stop and remove.
        let pull = plain_client().unwrap().post(format!("{base}/api/pull")).header("Authorization", "Bearer dk-pc").body("{}").send().await.unwrap();
        assert_eq!(pull.status().as_u16(), 404);
        assert!(desk.known("ollama/llama3:8b").unwrap_err()["error"].as_str().unwrap().contains("never starts, stops or removes"));
        assert_eq!(*seen.lock().unwrap(), ["/api/tags", "/v1/chat/completions"]);
        assert_eq!(ollama_models("http://127.0.0.1:1").await, None, "none runs: nothing is offered");
    }

    #[test]
    fn the_question_goes_in_over_stdin() {
        let args = ask_args("ducky-model-x", ASKS[0]);
        assert_eq!(args[..3], strings(&["exec", "-i", "ducky-model-x"])[..]);
        assert!(args.contains(&"@-".to_string()) && args.last().unwrap() == "http://127.0.0.1:8080/v1/chat/completions");
        assert_eq!(parse_head("HTTP/1.1 200 OK\r\nServer: x\r\ncontent-type: text/event-stream"), (200, "text/event-stream".into()));
        assert_eq!(parse_head("nonsense").0, 502);
        assert_eq!(split_name("Qwen/Tiny-GGUF/q4/tiny.gguf"), Some(("Qwen/Tiny-GGUF".into(), "q4/tiny.gguf".into())));
    }
}
