//! What an image is made of: layers, settings and tags.
//!
//! `sandbox_image_detail(image)` reads one image, the open one, and never wakes the VM. An
//! image's content can't change under its id, so what Podman said is kept and only its names
//! and users are read again. Values that look like keys never leave this file.
//!
//! `sandbox_image_tag(action, image, tag)` adds or removes one name. `add` and `remove` answer
//! `confirm` when something else uses the name; `move` and `remove_used` are the person's yes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::inventory::{self, image_names, Inventory, Row};
use super::panel::refusal;
use super::platform_notice::later_here;
use super::registry::{host_platform, Reference};
use super::rows::ducky_own;
use super::vm::control::{image_matches, is_box_image};
use super::vm::run_image::{ensure_ready, image_ok};
use super::vm::{self, Engine, JobSpec, OperationKey, OwnerKey};
use super::walls::environment::secret_name;
use crate::api::Api;

type Fields = Map<String, Value>;

/// Shown instead of a value that looks like a key.
const HIDDEN: &str = "••••";
/// Two reads have to answer before the tab gives up on a call (30 s).
const READ_TIMEOUT: Duration = Duration::from_secs(12);
const TAG_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_STEP: usize = 400;
const MAX_KEPT: usize = 32;

/// What Podman said about an image, by its id, newest last.
#[derive(Default)]
struct Kept(Mutex<Vec<(String, Value)>>);

impl Kept {
    fn get(&self, id: &str) -> Option<Value> {
        self.0.lock().ok()?.iter().find(|(kept, _)| kept == id).map(|(_, facts)| facts.clone())
    }
    fn put(&self, id: &str, facts: &Value) {
        if let Ok(mut kept) = self.0.lock() {
            kept.retain(|(other, _)| other != id);
            kept.push((id.to_string(), facts.clone()));
            let over = kept.len().saturating_sub(MAX_KEPT);
            kept.drain(..over);
        }
    }
}

static KEPT: LazyLock<Kept> = LazyLock::new(Kept::default);

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (image, action, tag) = (arg("image"), arg("action"), arg("tag"));
    match name {
        "sandbox_image_detail" => live(None, String::new(), image, tag).await,
        "sandbox_image_tag" if action.is_empty() => refusal("invalid", "Say what to do with the tag: add or remove.".into(), None),
        "sandbox_image_tag" => live(None, action, image, tag).await,
        _ => super::panel::unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. Without an `action` it reads the image.
pub async fn agent(args: Value, who: Value) -> Value {
    let chat = ["conv_id", "chat_id"].iter().find_map(|key| who[*key].as_str()).unwrap_or_default().to_string();
    if chat.is_empty() {
        return refusal("invalid", "No chat was named, so there is no image to look at.".into(), None);
    }
    let arg = |key: &str| args[key].as_str().unwrap_or_default().trim().to_string();
    live(Some(chat), arg("action"), arg("image"), arg("tag")).await
}

/// Podman blocks: off the async threads.
async fn live(chat: Option<String>, action: String, image: String, tag: String) -> Value {
    if let Some(later) = later_here("image_detail") {
        return later;
    }
    tokio::task::spawn_blocking(move || {
        let Some(inv) = inventory::shared() else { return no_engine() };
        let machine = place_of(chat.as_deref(), &image);
        let engine = vm::production_of(&machine);
        let owner = OwnerKey::new("ducky", "box");
        if action.is_empty() {
            detail(&inv, engine.as_deref(), &owner, &KEPT, chat.as_deref(), &image)
        } else {
            change_tag(&inv, engine.as_deref(), &owner, chat.as_deref(), &action, &image, &tag)
        }
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The machine whose image `wanted` is: an agent's chat has all of its own in one; the page names
/// a row by its id, which says it.
fn place_of(chat: Option<&str>, wanted: &str) -> vm::Machine {
    chat.map_or_else(|| inventory::image_place(wanted).1, vm::machine_of)
}

fn no_engine() -> Value {
    refusal("disconnected", "No container engine is set up on this PC yet.".into(), Some("Open the Sandbox tab's Linux setup."))
}

// ── which image ─────────────────────────────────────────────────────────────

/// One image with every name it has: Podman may list it once per name.
struct Image {
    id: String,
    /// Tags and `name@sha256:…` alike.
    names: Vec<String>,
    owner: String,
    created: f64,
}

impl Image {
    fn from_rows(rows: &[Row], id: &str) -> Self {
        let mut image = Self { id: bare(id).to_string(), names: Vec::new(), owner: String::new(), created: 0.0 };
        for row in rows.iter().filter(|r| bare(&r.id) == image.id) {
            for name in image_names(row) {
                if !name.is_empty() && !name.contains("<none>") && !image.names.contains(&name) {
                    image.names.push(name);
                }
            }
            if image.owner.is_empty() {
                image.owner = row.owner_chat.clone();
            }
            let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
            image.created = image.created.max(detail["created"].as_f64().unwrap_or(0.0));
        }
        image
    }

    fn tags(&self) -> Vec<&str> {
        self.names.iter().map(String::as_str).filter(|name| !name.contains('@')).collect()
    }

    /// Its first tag, else its short id.
    fn title(&self) -> String {
        self.tags().first().map_or_else(|| self.id.chars().take(12).collect(), |tag| tag.to_string())
    }
}

/// A run or build answers `sha256:<hex>`; the engine lists the bare hex. A row of a chat's own
/// machine has the chat behind it ([`inventory::image_place`]).
fn bare(id: &str) -> &str {
    let (id, _) = inventory::image_place(id);
    id.strip_prefix("sha256:").unwrap_or(id)
}

fn find_image(rows: &[Row], wanted: &str) -> Result<Image, Value> {
    let exact = rows.iter().find(|r| bare(&r.id) == bare(wanted) || image_names(r).iter().any(|name| name == wanted));
    if let Some(row) = exact.filter(|_| !wanted.is_empty()) {
        return Ok(Image::from_rows(rows, &row.id));
    }
    // A short name (`api:dev`, `alpine`): only when it means one image.
    let last = wanted.rsplit('/').next().unwrap_or(wanted);
    let tagged = if last.contains(':') { wanted.to_string() } else { format!("{wanted}:latest") };
    let mut ids: Vec<&str> = rows
        .iter()
        .filter(|r| !wanted.is_empty() && image_names(r).iter().any(|name| image_matches(bare(wanted), name, bare(&r.id)) || image_matches(&tagged, name, bare(&r.id))))
        .map(|r| bare(&r.id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    match ids.as_slice() {
        [] => Err(refusal("not_found", "Ducky doesn't list that image.".into(), Some("Refresh the Images page."))),
        [id] => Ok(Image::from_rows(rows, id)),
        _ => Err(refusal("invalid", format!("'{wanted}' names more than one image."), Some("Use its full name or its id."))),
    }
}

/// Another chat's image is none of this chat's business; a shared one may be looked at.
fn may_read(image: &Image, chat: Option<&str>) -> Result<(), Value> {
    match chat {
        Some(chat) if !image.owner.is_empty() && image.owner != chat => Err(not_yours(&image.title())),
        _ => Ok(()),
    }
}

fn not_yours(name: &str) -> Value {
    refusal("forbidden", format!("{name} is not one of this chat's images; nothing was changed."), None)
}

/// The rows of `machine` in a listing: a name in another one is another image.
fn rows_in(listed: Option<inventory::Snapshot>, machine: &vm::Machine) -> Vec<Row> {
    listed.map(|s| s.rows).unwrap_or_default().into_iter().filter(|row| inventory::machine_of(row) == *machine).collect()
}

// ── what it is made of ──────────────────────────────────────────────────────

fn detail(inv: &Inventory, engine: Option<&dyn Engine>, owner: &OwnerKey, kept: &Kept, chat: Option<&str>, wanted: &str) -> Value {
    let machine = place_of(chat, wanted);
    let image = match find_image(&rows_in(inv.snapshot("image"), &machine), wanted) {
        // A run or pull since the last listing: look once more before saying no.
        Err(no) if no["code"] == "not_found" => find_image(&rows_in(inv.refresh("image"), &machine), wanted),
        found => found,
    };
    let image = match image.and_then(|image| may_read(&image, chat).map(|()| image)) {
        Ok(image) => image,
        Err(no) => return no,
    };
    let mut out = match kept.get(&image.id) {
        Some(facts) => facts,
        None => match read_facts(engine, owner, &image.id) {
            Ok(facts) => {
                kept.put(&image.id, &facts);
                facts
            }
            Err(no) => return no,
        },
    };
    let platform = out["platform"].as_str().unwrap_or_default();
    out["foreign"] = json!(!platform.is_empty() && platform != host_platform());
    out["id"] = json!(inventory::image_id(&image.id, &machine));
    out["name"] = json!(image.title());
    out["tags"] = json!(image.tags());
    out["created"] = json!(image.created);
    out["conv_id"] = json!(image.owner);
    out["own"] = json!(image.names.iter().any(|name| is_box_image(name)));
    out["used_by"] = json!(users(&rows_in(inv.snapshot("service"), &machine), &image));
    // What Ducky's own build of it was made from; null for an image from elsewhere.
    out["built"] = json!(super::build_insight::note_of(&image.id).map(|note| note.text()));
    json!({"ok": true, "image": out})
}

fn read_facts(engine: Option<&dyn Engine>, owner: &OwnerKey, id: &str) -> Result<Value, Value> {
    let Some(engine) = engine else { return Err(no_engine()) };
    // Opening a page never starts the machine.
    if !inventory::awake(&engine.state()) {
        return Err(refusal("disconnected", "The sandbox VM isn't running, so the image can't be read.".into(), Some("Start the VM, then open the image again.")));
    }
    // `history` alone has the layers' sizes, `inspect` alone the settings.
    let inspect = podman(engine, owner, &["image", "inspect", id], READ_TIMEOUT)?;
    let history = podman(engine, owner, &["history", "--no-trunc", "--format", "json", id], READ_TIMEOUT)?;
    facts(&inspect, &history).ok_or_else(|| refusal("unknown", "Ducky's Linux VM answered something unreadable about this image.".into(), Some("Try again.")))
}

fn podman(engine: &dyn Engine, owner: &OwnerKey, args: &[&str], timeout: Duration) -> Result<String, Value> {
    // A key answers once.
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let key = OperationKey(format!("image-detail-{}", CALLS.fetch_add(1, Ordering::SeqCst)));
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout };
    match engine.run(&key, owner, &job) {
        Ok(done) if done.exit_code == 0 => Ok(String::from_utf8_lossy(&done.stdout).into_owned()),
        Ok(done) => {
            // The engine's own words stay out of the answer.
            tracing::warn!("podman {} failed: {}", args[0], hide_keys(String::from_utf8_lossy(&done.stderr).trim()));
            Err(refusal("unknown", "Ducky's Linux VM couldn't do that with this image.".into(), Some("Refresh the Images page and try again.")))
        }
        Err(error) => Err(refusal("unknown", error.to_string(), None)),
    }
}

fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::Array(list) => list.iter().filter_map(Value::as_str).map(String::from).collect(),
        Value::String(one) if !one.is_empty() => vec![one.clone()],
        _ => Vec::new(),
    }
}

fn facts(inspect: &str, history: &str) -> Option<Value> {
    let inspect: Value = serde_json::from_str(inspect).ok()?;
    let history: Value = serde_json::from_str(history).ok()?;
    let image = inspect.get(0)?;
    let config = &image["Config"];
    let words = |key: &str| -> Vec<String> { hide_words(&strings(&config[key])) };
    let mut ports: Vec<&String> = config["ExposedPorts"].as_object().into_iter().flatten().map(|(port, _)| port).collect();
    ports.sort();
    let env: Vec<Value> = strings(&config["Env"])
        .iter()
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair.as_str(), ""));
            shown(name, value, secret_name(name))
        })
        .collect();
    let labels: Vec<Value> = config["Labels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.starts_with("ducky."))
        .map(|(name, value)| shown(name, value.as_str().unwrap_or_default(), secret_name(&name.replace(['.', '-', '/'], "_"))))
        .collect();
    let platform = match (image["Os"].as_str(), image["Architecture"].as_str()) {
        (Some(os), Some(arch)) if !arch.is_empty() => format!("{os}/{arch}"),
        _ => String::new(),
    };
    Some(json!({
        "digest": image["Digest"].as_str().unwrap_or_default(),
        "size": image["Size"].as_u64().unwrap_or(0),
        "platform": platform,
        "command": words("Cmd"),
        "entrypoint": words("Entrypoint"),
        "user": config["User"].as_str().unwrap_or_default(),
        "folder": config["WorkingDir"].as_str().unwrap_or_default(),
        "ports": ports,
        "env": env,
        "labels": labels,
        "layers": layers(&history),
    }))
}

/// The build's steps, first one first (Podman lists the newest first). `largest` marks one.
fn layers(history: &Value) -> Vec<Value> {
    let list: Vec<&Value> = history.as_array().into_iter().flatten().rev().collect();
    let size = |layer: &Value| layer["size"].as_u64().or_else(|| layer["Size"].as_u64()).unwrap_or(0);
    let most = list.iter().map(|layer| size(layer)).max().unwrap_or(0);
    let largest = list.iter().position(|layer| most > 0 && size(layer) == most);
    list.iter()
        .enumerate()
        .map(|(at, layer)| {
            let text = |keys: [&str; 2]| keys.iter().find_map(|key| layer[*key].as_str()).unwrap_or_default().to_string();
            let step = Some(step_text(&text(["CreatedBy", "createdBy"]))).filter(|step| !step.is_empty()).unwrap_or_else(|| hide_keys(&text(["comment", "Comment"])));
            json!({"step": step, "size": size(layer), "largest": largest == Some(at)})
        })
        .collect()
}

/// A layer's step as its Dockerfile has it: `/bin/sh -c npm ci` is `RUN npm ci`.
fn step_text(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches("# buildkit").trim_end();
    if let Some((_, step)) = raw.split_once("#(nop)") {
        return clip(&hide_keys(step.trim()));
    }
    let body = raw.strip_prefix("RUN ").unwrap_or(raw);
    // `|2 TOKEN=x MODE=y /bin/sh -c …`: the build arguments go, they may be keys.
    let command = if body.starts_with('|') { body.split_once(" /bin/sh -c ").map(|(_, command)| command) } else { body.strip_prefix("/bin/sh -c ") };
    clip(&hide_keys(&command.map_or_else(|| raw.to_string(), |command| format!("RUN {}", command.trim()))))
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_STEP {
        return text.to_string();
    }
    text.chars().take(MAX_STEP).chain(['…']).collect()
}

/// The containers made from this image. A stack's or pod's says which: `shop/db`.
fn users(services: &[Row], image: &Image) -> Vec<Value> {
    services
        .iter()
        .filter(|row| !ducky_own(row))
        .filter_map(|row| {
            let detail: Value = serde_json::from_str(&row.detail).ok()?;
            let used = bare(detail["image"].as_str()?);
            if used != image.id && !image.names.iter().any(|name| image_matches(used, name, &image.id)) {
                return None;
            }
            let text = |key: &str| detail[key].as_str().unwrap_or_default();
            let stack = [text("project"), text("pod"), text("cluster")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
            let part = if text("service").is_empty() { row.name.as_str() } else { text("service") };
            let name = if stack.is_empty() { row.name.clone() } else { format!("{stack}/{part}") };
            Some(json!({"row_id": row.id, "name": name, "container": row.name, "stack": stack, "state": row.state, "conv_id": row.owner_chat}))
        })
        .collect()
}

// ── keys stay hidden ────────────────────────────────────────────────────────

fn shown(name: &str, value: &str, secret: bool) -> Value {
    let hidden = !value.is_empty() && (secret || key_value(value));
    json!({"name": name, "value": if hidden { HIDDEN } else { value }, "hidden": hidden})
}

/// Whether a value looks like a key whatever its name: a known token's start, a private key,
/// or an address with a password in it.
fn key_value(value: &str) -> bool {
    const STARTS: &[&str] = &[
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "glpat-", "dckr_pat_", "npm_", "sk-", "sk_live_", "xoxb-", "xoxp-", "AKIA", "ASIA", "AIza", "eyJ",
    ];
    let bare = value.trim_matches(|c: char| "\"',;[]".contains(c));
    if bare.contains("-----BEGIN") {
        return true;
    }
    if bare.len() >= 16 && STARTS.iter().any(|start| bare.starts_with(start)) && bare.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c)) {
        return true;
    }
    bare.split_once("://").is_some_and(|(_, rest)| {
        let host = rest.split('/').next().unwrap_or_default();
        host.rsplit_once('@').is_some_and(|(login, _)| login.contains(':'))
    })
}

/// The name a word sets (`--api-key=x` sets `api_key`), ready for [`secret_name`].
fn set_name(before: &str) -> String {
    let tail = before.rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).next().unwrap_or_default();
    tail.trim_start_matches('-').replace('-', "_")
}

/// Each argument with its keys hidden, and the one after a `--password`.
fn hide_words(words: &[String]) -> Vec<String> {
    let mut next = false;
    words
        .iter()
        .map(|word| {
            let hide = std::mem::replace(&mut next, word.starts_with('-') && !word.contains('=') && secret_name(&set_name(word)));
            if hide { HIDDEN.to_string() } else { hide_keys(word) }
        })
        .collect()
}

/// A line of a build or command with the values that look like keys hidden.
fn hide_keys(text: &str) -> String {
    enum Hiding {
        No,
        /// The word after `--password`.
        One,
        /// Until this quote closes.
        Quote(char),
        /// An unquoted `ENV` value may hold spaces: until the next `NAME=`.
        Pair,
    }
    let sets = ["ENV ", "ARG ", "LABEL "].iter().any(|step| text.starts_with(step));
    let mut hiding = Hiding::No;
    let mut out: Vec<String> = Vec::new();
    for word in text.split(' ') {
        let pair = word.split_once('=');
        match hiding {
            Hiding::Quote(quote) => {
                if word.contains(quote) {
                    hiding = Hiding::No;
                }
                continue;
            }
            Hiding::Pair if pair.is_none() => continue,
            Hiding::One if !word.is_empty() => {
                out.push(HIDDEN.into());
                hiding = Hiding::No;
                continue;
            }
            Hiding::One => continue,
            _ => hiding = Hiding::No,
        }
        if let Some((name, value)) = pair {
            if !value.is_empty() && (secret_name(&set_name(name)) || key_value(value)) {
                out.push(format!("{name}={HIDDEN}"));
                hiding = match value.chars().next().filter(|c| "\"'".contains(*c)) {
                    Some(quote) if !value[1..].contains(quote) => Hiding::Quote(quote),
                    Some(_) => Hiding::No,
                    None if sets => Hiding::Pair,
                    None => Hiding::No,
                };
                continue;
            }
        } else if word.starts_with('-') && secret_name(&set_name(word)) {
            hiding = Hiding::One;
        }
        out.push(if key_value(word) { HIDDEN.into() } else { word.to_string() });
    }
    out.join(" ")
}

// ── tags ────────────────────────────────────────────────────────────────────

/// A tag as the store keeps it. A name with no registry and no owner stays on this PC
/// (`api:dev` is `localhost/api:dev`); `me/api` is Docker Hub's, as everywhere else.
fn tag_name(tag: &str) -> Result<String, Value> {
    let bad = |why: &str| refusal("invalid", format!("'{tag}' can't be a tag: {why}."), Some("Use a name like api:1.4 or ghcr.io/me/api:1.4."));
    if image_ok(tag).is_err() {
        return Err(bad("only small letters, digits and . _ - / : are allowed"));
    }
    let full = if tag.contains('/') { tag.to_string() } else { format!("localhost/{tag}") };
    let name = Reference::parse(&full);
    if name.digest.is_some() {
        return Err(bad("a digest names one image for good"));
    }
    if name.registry.is_empty() || name.repository.contains(':') || name.repository.split('/').any(str::is_empty) {
        return Err(bad("a part of the name is missing"));
    }
    let version = name.tag.as_deref().unwrap_or_default();
    if version.is_empty() || version.len() > 128 || version.starts_with(['.', '-']) {
        return Err(bad("the part after the : isn't a version"));
    }
    Ok(name.source())
}

/// Names Ducky finds its own images and a build's record by.
fn ducky_keeps(name: &str) -> bool {
    is_box_image(name) || name.rsplit('/').next().unwrap_or(name).starts_with("ducky-image-")
}

/// `add` / `move` / `remove` / `remove_used`. `chat` is the agent's chat: it changes its own
/// images only, and a name something else uses is the person's to give away.
fn change_tag(inv: &Inventory, engine: Option<&dyn Engine>, owner: &OwnerKey, chat: Option<&str>, action: &str, wanted: &str, tag: &str) -> Value {
    let (adds, confirmed) = match action {
        "add" => (true, false),
        "move" => (true, true),
        "remove" => (false, false),
        "remove_used" => (false, true),
        other => return refusal("invalid", format!("'{other}' is not something to do with a tag: add or remove."), None),
    };
    // Now, not a cached listing: a name given away since would be taken from its new image.
    let machine = place_of(chat, wanted);
    let rows = rows_in(inv.refresh("image").or_else(|| inv.snapshot("image")), &machine);
    let image = match find_image(&rows, wanted) {
        Ok(image) => image,
        Err(no) => return no,
    };
    if chat.is_some_and(|chat| image.owner != chat) {
        return not_yours(&image.title());
    }
    // A name the image has is taken as it stands; anything else is checked first.
    let name = match tag_name(tag) {
        _ if !adds && image.tags().contains(&tag) => tag.to_string(),
        Ok(name) => name,
        Err(no) => return no,
    };
    if ducky_keeps(&name) || (adds && name.starts_with("localhost/ducky-")) {
        return refusal("invalid", format!("{name} is a name Ducky keeps for its own images."), Some("Pick another name."));
    }
    let mut done = if adds {
        add_tag(engine, owner, &rows, &image, &name, chat, confirmed)
    } else {
        remove_tag(engine, owner, &rows_in(inv.snapshot("service"), &machine), &image, &name, chat, confirmed)
    };
    if done["ok"] == true {
        done["id"] = json!(inventory::image_id(&image.id, &machine));
    }
    // The page reads the engine again now, not a listing marked stale.
    if done["ok"] == true && inv.refresh("image").is_none() {
        inv.invalidate(Some("image"));
    }
    done
}

/// Asks for a yes. An agent can't give it.
fn ask(chat: Option<&str>, error: String, yes: &str) -> Value {
    let mut out = refusal("confirm", error, chat.map(|_| "The person can do it on the Images page."));
    if chat.is_none() {
        out["confirm"] = json!(yes);
    }
    out
}

fn tagged(image: &Image, tags: Vec<&str>, note: Option<String>) -> Value {
    json!({"ok": true, "id": image.id, "tags": tags, "note": note})
}

fn add_tag(engine: Option<&dyn Engine>, owner: &OwnerKey, rows: &[Row], image: &Image, name: &str, chat: Option<&str>, confirmed: bool) -> Value {
    let mut tags = image.tags();
    if tags.contains(&name) {
        return tagged(image, tags, None);
    }
    let holder = rows.iter().find(|r| image_names(r).iter().any(|n| n == name)).map(|r| Image::from_rows(rows, &r.id));
    if let Some(holder) = &holder {
        if chat.is_some_and(|chat| holder.owner != chat) {
            return not_yours(name);
        }
        if chat.is_some() || !confirmed {
            return ask(chat, format!("{name} already names another image. Moving it leaves that one without this name."), "move");
        }
    }
    let ran = ensure_ready(engine).map_err(|why| refusal("disconnected", why, None)).and_then(|engine| podman(engine, owner, &["tag", &image.id, name], TAG_TIMEOUT));
    if let Err(no) = ran {
        return no;
    }
    tags.push(name);
    let note = holder.filter(|h| h.tags().len() == 1).map(|h| format!("The image that had it ({}) has no name now.", h.id.chars().take(12).collect::<String>()));
    tagged(image, tags, note)
}

fn remove_tag(engine: Option<&dyn Engine>, owner: &OwnerKey, services: &[Row], image: &Image, name: &str, chat: Option<&str>, confirmed: bool) -> Value {
    let mut tags = image.tags();
    if !tags.contains(&name) {
        return refusal("not_found", format!("{} doesn't have the tag {name}.", image.title()), Some("Refresh the Images page."));
    }
    // Started by this very name: its next start would look for it.
    let by_name = Image { id: image.id.clone(), names: vec![name.to_string()], owner: String::new(), created: 0.0 };
    let used: Vec<String> = users(services, &by_name).iter().filter_map(|user| user["name"].as_str().map(String::from)).collect();
    if !used.is_empty() && (chat.is_some() || !confirmed) {
        return ask(chat, format!("{} was started as {name}. Without this tag its next start may not find the image.", used.join(", ")), "remove_used");
    }
    let ran = ensure_ready(engine).map_err(|why| refusal("disconnected", why, None)).and_then(|engine| podman(engine, owner, &["untag", &image.id, name], TAG_TIMEOUT));
    if let Err(no) = ran {
        return no;
    }
    tags.retain(|tag| *tag != name);
    let note = tags.is_empty().then(|| format!("That was its last tag: the image stays, without a name, as {}.", image.id.chars().take(12).collect::<String>()));
    tagged(image, tags, note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::{setup, FakeProbe};
    use crate::sandbox::overview::parse_images;
    use crate::sandbox::rows::parse_ps;
    use crate::sandbox::vm::run_image::tests::{said, Recorder};
    use crate::sandbox::vm::EngineState;

    const IMAGES: &str = r#"[
      {"Id":"a1","Names":["localhost/api:dev"],"Size":356515840,"Created":1700000000,"Labels":{"ducky.chat":"chat-a"}},
      {"Id":"b1","Names":["localhost/site:1"],"Size":1,"Created":1,"Labels":{"ducky.chat":"chat-b"}},
      {"Id":"p1","Names":["docker.io/library/postgres:17","docker.io/library/postgres@sha256:77"],"Size":1,"Created":1,"Labels":{}}
    ]"#;
    const PS: &str = r#"[
      {"Id":"c1","Names":["shop-db-1"],"Image":"docker.io/library/postgres:17","State":"running","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"c2","Names":["lone"],"Image":"docker.io/library/postgres:17","State":"exited","Labels":{"ducky.chat":"chat-a"}},
      {"Id":"c3","Names":["web"],"Image":"localhost/site:1","State":"running","Labels":{"ducky.chat":"chat-b"}}
    ]"#;
    const INSPECT: &str = r#"[{
      "Id":"a1","Digest":"sha256:feed","Os":"linux","Architecture":"riscv64","Size":356515840,
      "Config":{"User":"node","WorkingDir":"/app","Cmd":["server.js","--password","hunter2"],"Entrypoint":["node"],
        "ExposedPorts":{"9000/tcp":{},"3000/tcp":{}},
        "Env":["PATH=/usr/bin","API_TOKEN=abc123","DB=postgres://me:hunter2@db/shop","EMPTY_KEY="],
        "Labels":{"org.opencontainers.image.title":"api","build.api-key":"abc123","ducky.chat":"chat-a"}}
    }]"#;
    /// Newest first, as Podman lists it.
    const HISTORY: &str = r#"[
      {"id":"a1","size":0,"CreatedBy":"/bin/sh -c #(nop)  CMD [\"server.js\"]"},
      {"id":"x3","size":222298112,"CreatedBy":"RUN /bin/sh -c npm ci # buildkit"},
      {"id":"x2","size":1024,"CreatedBy":"|1 NPM_TOKEN=abc123 /bin/sh -c echo hi"},
      {"id":"x1","size":0,"CreatedBy":"/bin/sh -c #(nop) ENV API_TOKEN=abc123 and more MODE=dev"},
      {"id":"x0","size":134216704,"CreatedBy":"COPY /rootfs / # buildkit"}
    ]"#;

    fn owner() -> OwnerKey {
        OwnerKey::new("ducky", "box")
    }

    fn loaded() -> (Arc<Inventory>, Arc<FakeProbe>) {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let mut rows = parse_images(IMAGES).unwrap();
        rows.extend(parse_ps(PS).unwrap());
        *probe.rows.lock().unwrap() = rows;
        inv.refresh("image");
        inv.refresh("service");
        (inv, probe)
    }

    fn podman_fake(state: EngineState) -> Recorder {
        Recorder::with(state, |job| match job.args[0].as_str() {
            "image" => said(0, INSPECT),
            "history" => said(0, HISTORY),
            _ => said(0, ""),
        })
    }

    fn change(inv: &Inventory, engine: &Recorder, chat: Option<&str>, action: &str, image: &str, tag: &str) -> Value {
        change_tag(inv, Some(engine), &owner(), chat, action, image, tag)
    }

    #[test]
    fn layers_have_their_step_and_size() {
        let (inv, _) = loaded();
        let out = detail(&inv, Some(&podman_fake(EngineState::Ready)), &owner(), &Kept::default(), None, "a1");
        assert_eq!(out["ok"], true, "{out}");
        let layers = out["image"]["layers"].as_array().unwrap();
        let steps: Vec<&str> = layers.iter().filter_map(|l| l["step"].as_str()).collect();
        assert_eq!(steps, ["COPY /rootfs /", "ENV API_TOKEN=•••• MODE=dev", "RUN echo hi", "RUN npm ci", "CMD [\"server.js\"]"], "first step first");
        assert_eq!(layers[3]["size"], 222298112);
        let largest: Vec<bool> = layers.iter().map(|l| l["largest"] == true).collect();
        assert_eq!(largest, [false, false, false, true, false]);
    }

    #[test]
    fn the_settings_are_read() {
        let (inv, _) = loaded();
        let out = detail(&inv, Some(&podman_fake(EngineState::Ready)), &owner(), &Kept::default(), None, "api:dev");
        let image = &out["image"];
        assert_eq!(image["name"], "localhost/api:dev", "{out}");
        assert_eq!(image["entrypoint"], json!(["node"]));
        assert_eq!(image["ports"], json!(["3000/tcp", "9000/tcp"]));
        assert_eq!((&image["user"], &image["folder"], &image["digest"]), (&json!("node"), &json!("/app"), &json!("sha256:feed")));
        assert_eq!(image["platform"], "linux/riscv64");
        assert_eq!(image["foreign"], true);
        assert_eq!(image["created"], 1700000000.0);
    }

    #[test]
    fn a_key_in_a_variable_is_masked() {
        let (inv, _) = loaded();
        let out = detail(&inv, Some(&podman_fake(EngineState::Ready)), &owner(), &Kept::default(), None, "a1");
        let text = out.to_string();
        assert!(!text.contains("abc123") && !text.contains("hunter2"), "{text}");
        assert_eq!(
            out["image"]["env"],
            json!([
                {"name": "PATH", "value": "/usr/bin", "hidden": false},
                {"name": "API_TOKEN", "value": HIDDEN, "hidden": true},
                {"name": "DB", "value": HIDDEN, "hidden": true},
                {"name": "EMPTY_KEY", "value": "", "hidden": false},
            ])
        );
        assert_eq!(out["image"]["command"], json!(["server.js", "--password", HIDDEN]));
        assert_eq!(out["image"]["labels"].as_array().unwrap().len(), 2, "Ducky's own label stays out");
    }

    #[test]
    fn keys_in_a_step_are_masked_and_the_rest_stays() {
        for (step, want) in [
            ("RUN TOKEN=\"a b\" npm ci", "RUN TOKEN=•••• npm ci"),
            ("RUN login --password hunter2 now", "RUN login --password •••• now"),
            ("RUN login --api-key=hunter2 now", "RUN login --api-key=•••• now"),
            ("RUN git clone https://me:hunter2@host/x y", "RUN git clone •••• y"),
            ("RUN apt-get install -y curl=8.1", "RUN apt-get install -y curl=8.1"),
        ] {
            assert_eq!(hide_keys(step), want);
        }
    }

    #[test]
    fn its_containers_and_stacks_are_named() {
        let (inv, _) = loaded();
        let out = detail(&inv, Some(&podman_fake(EngineState::Ready)), &owner(), &Kept::default(), None, "postgres:17");
        let names: Vec<&str> = out["image"]["used_by"].as_array().unwrap().iter().filter_map(|u| u["name"].as_str()).collect();
        assert_eq!(names, ["shop/db", "lone"], "{out}");
        assert_eq!(out["image"]["used_by"][0]["row_id"], "c1");
        assert_eq!(out["image"]["tags"], json!(["docker.io/library/postgres:17"]), "a digest is no tag");
    }

    #[test]
    fn an_image_is_read_once_and_a_sleeping_vm_stays_asleep() {
        let (inv, _) = loaded();
        let kept = Kept::default();
        let asleep = podman_fake(EngineState::Sleeping);
        assert_eq!(detail(&inv, Some(&asleep), &owner(), &kept, None, "a1")["code"], "disconnected");
        let engine = podman_fake(EngineState::Ready);
        assert_eq!(detail(&inv, Some(&engine), &owner(), &kept, None, "a1")["ok"], true);
        assert_eq!(detail(&inv, Some(&engine), &owner(), &kept, None, "a1")["ok"], true);
        assert_eq!(engine.argvs().len(), 2, "inspect and history, once");
        assert_eq!(detail(&inv, Some(&asleep), &owner(), &kept, None, "a1")["ok"], true, "what was read is kept");
        assert!(asleep.argvs().is_empty());
        assert_eq!(detail(&inv, Some(&engine), &owner(), &kept, Some("chat-b"), "a1")["code"], "forbidden", "another chat's");
    }

    #[test]
    fn two_tags_one_image() {
        let (inv, _) = loaded();
        let engine = podman_fake(EngineState::Ready);
        let out = change(&inv, &engine, Some("chat-a"), "add", "api:dev", "ghcr.io/me/api:1.4");
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["tags"], json!(["localhost/api:dev", "ghcr.io/me/api:1.4"]));
        assert_eq!(engine.argvs(), [["tag", "a1", "ghcr.io/me/api:1.4"]]);
        // A name it has already: nothing runs.
        assert_eq!(change(&inv, &engine, Some("chat-a"), "add", "a1", "api:dev")["ok"], true);
        assert_eq!(engine.argvs().len(), 1);
    }

    #[test]
    fn removing_one_tag_keeps_the_image() {
        let (inv, probe) = loaded();
        let engine = podman_fake(EngineState::Ready);
        let two = r#"[{"Id":"a1","Names":["localhost/api:dev","ghcr.io/me/api:1.4"],"Size":1,"Created":1,"Labels":{"ducky.chat":"chat-a"}}]"#;
        *probe.rows.lock().unwrap() = parse_images(two).unwrap();
        let out = change(&inv, &engine, Some("chat-a"), "remove", "a1", "ghcr.io/me/api:1.4");
        assert_eq!(out["tags"], json!(["localhost/api:dev"]), "{out}");
        assert!(out["note"].is_null());
        assert_eq!(engine.argvs(), [["untag", "a1", "ghcr.io/me/api:1.4"]], "never rmi");

        *probe.rows.lock().unwrap() = parse_images(IMAGES).unwrap();
        let out = change(&inv, &engine, Some("chat-a"), "remove", "a1", "localhost/api:dev");
        assert_eq!(out["ok"], true, "{out}");
        assert!(out["note"].as_str().unwrap().contains("without a name"), "{out}");
    }

    #[test]
    fn another_chats_tag_is_refused() {
        let (inv, _) = loaded();
        let engine = podman_fake(EngineState::Ready);
        for (action, image, tag) in [
            ("add", "b1", "mine:1"),
            ("remove", "b1", "localhost/site:1"),
            ("add", "a1", "site:1"),
            ("move", "a1", "site:1"),
            ("remove", "p1", "docker.io/library/postgres:17"),
        ] {
            assert_eq!(change(&inv, &engine, Some("chat-a"), action, image, tag)["code"], "forbidden", "{action} {tag}");
        }
        assert!(engine.argvs().is_empty());
    }

    #[test]
    fn a_tag_in_use_elsewhere_is_asked_for_first() {
        let (inv, _) = loaded();
        let engine = podman_fake(EngineState::Ready);
        let asked = change(&inv, &engine, None, "add", "a1", "site:1");
        assert_eq!((&asked["code"], &asked["confirm"]), (&json!("confirm"), &json!("move")), "{asked}");
        let asked = change(&inv, &engine, None, "remove", "p1", "docker.io/library/postgres:17");
        assert_eq!((&asked["code"], &asked["confirm"]), (&json!("confirm"), &json!("remove_used")), "{asked}");
        assert!(asked["error"].as_str().unwrap().starts_with("shop/db, lone was started as"), "{asked}");
        assert!(engine.argvs().is_empty(), "nothing ran before the yes");
        let moved = change(&inv, &engine, None, "move", "a1", "site:1");
        assert!(moved["note"].as_str().unwrap().contains("b1"), "the image left without a name is said: {moved}");
        assert_eq!(change(&inv, &engine, None, "remove_used", "p1", "docker.io/library/postgres:17")["ok"], true);
    }

    #[test]
    fn a_bad_name_never_reaches_the_engine() {
        let (inv, _) = loaded();
        let engine = podman_fake(EngineState::Ready);
        for tag in ["", "--all", "Api:1", "api@sha256:aa", "ghcr.io/me//api:1", "a/b:c:d", "api:", "api:-1", "ducky-box:3", "localhost/ducky-0a1b/x:1"] {
            assert_eq!(change(&inv, &engine, None, "add", "a1", tag)["code"], "invalid", "{tag}");
        }
        assert!(engine.argvs().is_empty());
        assert_eq!(tag_name("me/api").unwrap(), "docker.io/me/api:latest");
        assert_eq!(tag_name("api:1.4").unwrap(), "localhost/api:1.4");
    }
}
