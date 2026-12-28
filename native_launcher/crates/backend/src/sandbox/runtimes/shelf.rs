//! What is installed: each language's versions, their size, who uses them; adding, updating and
//! removing one, and the replaced builds that go by themselves 30 days after their last use.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};

use super::languages::{self, Language, FOLDER, LANGUAGES};
use super::{paths, versions, Target, PYTHON_VERSION, RUST_VERSION};
use crate::api::Api;
use crate::sandbox::panel::{refusal, unsupported};
use crate::sandbox::platform_notice;

const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// Its time is when the replaced build beside it was last seen in use.
const STAMP: &str = ".ducky-used";

/// One installed version.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Build {
    id: String,
    version: String,
    folders: Vec<PathBuf>,
    /// One Ducky still offers; false: a newer build replaced it.
    current: bool,
}

/// `node-24.21.0`: the name and the version, never a half-made or set-aside folder.
fn split(folder: &str) -> Option<(&str, String)> {
    let (id, version) = folder.split_once('-')?;
    let real = version.starts_with(|c: char| c.is_ascii_digit()) && !version.ends_with(".part") && !version.ends_with(".old");
    real.then(|| (id, version.replace('_', "+")))
}

fn folders(at: &Path) -> Vec<(String, PathBuf)> {
    let entries = std::fs::read_dir(at).into_iter().flatten().flatten();
    entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path())).collect()
}

/// Every installed build of a language, and the replaced ones of uv and Git.
fn builds(root: &Path, target: Target) -> Vec<Build> {
    let mut out = Vec::new();
    for (name, folder) in folders(root).into_iter().chain(folders(&root.join(FOLDER))) {
        let Some((id, version)) = split(&name) else { continue };
        let current = match id {
            "uv" | "git" => super::PORTABLE.iter().any(|spec| spec.folder == name),
            _ if LANGUAGES.iter().any(|l| l.id == id) => languages::builds(id, target).iter().any(|spec| languages::folder_of(root, spec) == folder),
            _ => continue,
        };
        if !(current && matches!(id, "uv" | "git")) {
            out.push(Build { id: id.into(), version, folders: vec![folder], current });
        }
    }
    let extra = folders(&root.join(FOLDER)).into_iter().filter_map(|(name, _)| name.strip_prefix("uv-python-").map(String::from));
    for version in std::iter::once(PYTHON_VERSION.to_string()).chain(extra) {
        let home = languages::python_home(root, &version);
        if super::python_in(&home).is_some() {
            out.push(Build { id: "python".into(), current: languages::PYTHONS.contains(&version.as_str()), version, folders: vec![home] });
        }
    }
    if super::rust_ready_in(root).is_some() {
        out.push(Build { id: "rust".into(), version: RUST_VERSION.into(), folders: vec![super::cargo_bin(root), super::rustup_home(root)], current: true });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| versions::compare(&b.version, &a.version)));
    out
}

/// The chats that use each `(language, version)`.
type Users = BTreeMap<(String, String), Vec<String>>;

fn users_in(sandboxes: &[(String, PathBuf)]) -> Users {
    let mut out = Users::new();
    for (chat, folder) in sandboxes {
        for used in languages::uses(folder) {
            out.entry(used).or_default().push(chat.clone());
        }
    }
    out
}

fn sandboxes() -> Vec<(String, PathBuf)> {
    paths::list_sandboxes().iter().filter_map(|row| Some((row["conv_id"].as_str()?.to_string(), PathBuf::from(row["path"].as_str()?)))).collect()
}

fn users_of<'a>(users: &'a Users, build: &Build) -> &'a [String] {
    users.get(&(build.id.clone(), build.version.clone())).map(Vec::as_slice).unwrap_or_default()
}

fn measure(folder: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        // Of the entry itself: a link counts nothing and is never followed.
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => total += measure(&entry.path()),
            Ok(meta) if meta.is_file() => total += meta.len(),
            _ => {}
        }
    }
    total
}

/// A build never changes once it is in place, so each is measured once while Ducky runs.
fn size(build: &Build) -> u64 {
    static SIZES: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);
    let known = |folder: &PathBuf| SIZES.lock().unwrap_or_else(|poison| poison.into_inner()).get_or_insert_default().get(folder).copied();
    build
        .folders
        .iter()
        .map(|folder| {
            known(folder).unwrap_or_else(|| {
                let bytes = measure(folder);
                SIZES.lock().unwrap_or_else(|poison| poison.into_inner()).get_or_insert_default().insert(folder.clone(), bytes);
                bytes
            })
        })
        .sum()
}

/// What the languages take on disk, for the Storage page. Call from `spawn_blocking`.
pub fn total_bytes() -> u64 {
    Target::current().map_or(0, |target| builds(&paths::tools_root(), target).iter().map(size).sum())
}

/// The version that replaces `version`: the offered one of the same line (Node 22, Go 1.26),
/// else the default.
fn successor(id: &str, version: &str, target: Target) -> Option<&'static str> {
    let offered = languages::offered(id, target);
    let line: Vec<String> = versions::numbers(version)?.iter().take(if matches!(id, "node" | "java" | "dotnet") { 1 } else { 2 }).map(u64::to_string).collect();
    let line = line.join(".");
    offered.iter().copied().find(|have| versions::fits(have, &line)).or_else(|| offered.first().copied())
}

fn rows(root: &Path, target: Target, users: &Users) -> Vec<Value> {
    let builds = builds(root, target);
    let row = |id: &str, title: &str, offered: Vec<&str>, image: Option<&str>| {
        let here: Vec<&Build> = builds.iter().filter(|build| build.id == id).collect();
        let versions: Vec<Value> = here
            .iter()
            .map(|build| {
                let update = if build.current { None } else { successor(id, &build.version, target) };
                json!({"version": build.version, "bytes": size(build), "current": build.current, "update": update, "used_by": users_of(users, build)})
            })
            .collect();
        let missing: Vec<&str> = offered.into_iter().filter(|version| !here.iter().any(|build| build.version == *version)).collect();
        json!({"language": id, "title": title, "versions": versions, "offered": missing, "image": image})
    };
    let mut out: Vec<Value> = LANGUAGES
        .iter()
        .map(|l| {
            let offered = languages::offered(l.id, target);
            let image = offered.is_empty().then_some(l.image);
            row(l.id, l.title, offered, image)
        })
        .collect();
    if cfg!(windows) {
        out.push(row("rust", "Rust", vec![RUST_VERSION], None));
    }
    out
}

// ── removing ────────────────────────────────────────────────────────────────

/// Sets the folder aside first: one a program still runs from can't be moved, and stays whole.
fn delete(folder: &Path) -> Result<(), String> {
    if !folder.exists() {
        return Ok(());
    }
    let aside = super::beside(folder, ".part");
    paths::remove_tree(&aside);
    std::fs::rename(folder, &aside).map_err(|_| format!("a program still runs from {}", folder.file_name().unwrap_or_default().to_string_lossy()))?;
    paths::remove_tree(&aside);
    Ok(())
}

/// Removes one version nobody uses; the chats that use it otherwise.
fn remove_in(root: &Path, target: Target, users: &Users, id: &str, version: &str) -> Result<Vec<String>, String> {
    let Some(build) = builds(root, target).into_iter().find(|build| build.id == id && build.version == version) else {
        return Err(format!("{id} {version} is not installed"));
    };
    let used = users_of(users, &build);
    if !used.is_empty() {
        return Ok(used.to_vec());
    }
    for folder in &build.folders {
        delete(folder)?;
    }
    Ok(Vec::new())
}

/// Deletes the replaced builds unused for [`KEEP`]. One seen in use, or for the first time,
/// starts its 30 days now. The one still active because its successor isn't here stays.
fn prune_in(root: &Path, target: Target, users: &Users, now: SystemTime) -> Vec<String> {
    let all = builds(root, target);
    let mut gone = Vec::new();
    for build in all.iter().filter(|build| !build.current) {
        let folder = &build.folders[0];
        let replaced = match build.id.as_str() {
            "uv" | "git" => super::PORTABLE.iter().any(|spec| spec.name == build.id && spec.os == target.os && spec.arch == target.arch && super::ready(&root.join(spec.folder), spec.check)),
            id => all.iter().any(|other| other.id == id && other.current),
        };
        let stamp = folder.join(STAMP);
        let unused_since = std::fs::metadata(&stamp).and_then(|meta| meta.modified()).ok();
        match unused_since {
            Some(since) if replaced && users_of(users, build).is_empty() => {
                if now.duration_since(since).is_ok_and(|age| age > KEEP) && delete(folder).is_ok() {
                    gone.push(format!("{} {}", build.id, build.version));
                }
            }
            _ => {
                // With bytes: emptying an empty file may leave its time as it was.
                let _ = std::fs::write(&stamp, "last seen in use\n");
            }
        }
    }
    gone
}

/// The replaced builds nobody used for 30 days go. Runs when Ducky starts and after each setup.
pub async fn prune() {
    let _held = super::LOCK.lock().await;
    let _ = tokio::task::spawn_blocking(|| Target::current().map(|target| prune_in(&paths::tools_root(), target, &users_in(&sandboxes()), SystemTime::now()))).await;
}

// ── the tab ─────────────────────────────────────────────────────────────────

/// Downloads the card started: `None` while one runs, else why it failed.
static ADDING: Mutex<BTreeMap<(String, String), Option<String>>> = Mutex::new(BTreeMap::new());

fn adding() -> std::sync::MutexGuard<'static, BTreeMap<(String, String), Option<String>>> {
    ADDING.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Starts the download and answers at once: .NET alone is 300 MB. `from`: the replaced version
/// whose sandboxes move to the new one when it is ready. One under a publisher's own terms is
/// refused with them until the person agreed (`agree`).
async fn start(language: Option<&'static Language>, target: Target, version: &'static str, from: Option<String>) -> Value {
    let id = language.map_or("rust", |l| l.id);
    let key = (id.to_string(), version.to_string());
    let started = json!({"ok": true, "language": id, "version": version, "adding": true});
    if adding().get(&key).is_some_and(Option::is_none) {
        return started;
    }
    if let Some(language) = language {
        if let Some(terms) = languages::due(language.id, target, version).await {
            return terms.refusal();
        }
    }
    adding().insert(key.clone(), None);
    tokio::spawn(async move {
        let out = match language {
            Some(language) => languages::install(language.id, target, version).await,
            None => super::setup_rust().await,
        };
        if out["ok"] != true {
            adding().insert(key, Some(out["error"].as_str().unwrap_or("The download failed.").to_string()));
            return;
        }
        if let Some(from) = from {
            let _ = tokio::task::spawn_blocking(move || move_users(&sandboxes(), id, &from, version)).await;
        }
        adding().remove(&key);
        prune().await;
    });
    started
}

fn move_users(sandboxes: &[(String, PathBuf)], id: &str, from: &str, to: &str) {
    for (_, folder) in sandboxes {
        if languages::uses(folder).get(id).is_some_and(|version| version == from) {
            let _ = languages::remember(folder, id, to);
        }
    }
}

fn invalid(error: String) -> Value {
    refusal("invalid", error, None)
}

async fn list(api: &Arc<Api>, target: Target) -> Value {
    let found = tokio::task::spawn_blocking(move || rows(&paths::tools_root(), target, &users_in(&sandboxes()))).await;
    let Ok(mut items) = found else { return invalid("The installed languages could not be read.".into()) };
    let mut titles: HashMap<String, String> = HashMap::new();
    let mut total = 0;
    for version in items.iter_mut().flat_map(|item| item["versions"].as_array_mut().into_iter().flatten()) {
        total += version["bytes"].as_u64().unwrap_or(0);
        let mut named = Vec::new();
        for chat in version["used_by"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !titles.contains_key(chat) {
                titles.insert(chat.to_string(), crate::sandbox::chat_title(api, chat).await);
            }
            let title = titles[chat].trim();
            named.push(json!({"chat": chat, "title": if title.is_empty() { chat } else { title }}));
        }
        version["used_by"] = json!(named);
    }
    let adding: Vec<Value> = adding().iter().map(|((language, version), error)| json!({"language": language, "version": version, "error": error})).collect();
    json!({"ok": true, "items": items, "total_bytes": total, "adding": adding})
}

/// `sandbox_runtimes(action, language, version)`: `list`, `add`, `update` or `remove`, and
/// `agree`: the person's yes to the terms an `add` or `update` was refused with.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Map<String, Value>) -> Value {
    if name != "sandbox_runtimes" {
        return unsupported(name);
    }
    if let Some(later) = platform_notice::later_here("runtimes") {
        return later;
    }
    let Some(target) = Target::current() else { return unsupported(name) };
    let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (action, id, version) = (arg("action"), arg("language"), arg("version"));
    if action == "list" {
        return list(&api, target).await;
    }
    let language = LANGUAGES.iter().find(|l| l.id == id);
    if language.is_none() && !(id == "rust" && cfg!(windows)) {
        return invalid(format!("'{id}' is not a language Ducky sets up."));
    }
    let offered = language.map_or_else(|| vec![RUST_VERSION], |l| languages::offered(l.id, target));
    match action.as_str() {
        "add" => match (offered.iter().copied().find(|have| version.is_empty() || *have == version), language) {
            (Some(version), _) => start(language, target, version, None).await,
            (None, Some(language)) if offered.is_empty() => languages::use_image(language),
            _ => invalid(format!("{id} {version} is not on offer; there are {}.", offered.join(", "))),
        },
        "update" => match successor(&id, &version, target) {
            Some(to) if language.is_some() && !offered.contains(&version.as_str()) => start(language, target, to, Some(version)).await,
            _ => invalid(format!("There is no newer {id} than {version} here.")),
        },
        "agree" => match language.and_then(|language| languages::terms_of(language.id, target)) {
            Some(terms) => terms.agree_tab().await,
            None => invalid(format!("{id} has no terms to agree to.")),
        },
        "remove" => {
            let _held = super::LOCK.lock().await;
            let (at, which) = (id.clone(), version.clone());
            let done = tokio::task::spawn_blocking(move || remove_in(&paths::tools_root(), target, &users_in(&sandboxes()), &at, &which)).await.map_err(|error| error.to_string()).and_then(|done| done);
            match done {
                Ok(chats) if chats.is_empty() => json!({"ok": true}),
                Ok(chats) => {
                    let mut titles = Vec::new();
                    for chat in &chats {
                        let title = crate::sandbox::chat_title(&api, chat).await;
                        titles.push(if title.trim().is_empty() { chat.clone() } else { title });
                    }
                    refusal("busy", format!("{id} {version} is in use by {}.", titles.join(", ")), Some("Clear that chat's sandbox, or set it up with another version, then remove this one."))
                }
                Err(error) => refusal("busy", format!("{id} {version} was not removed: {error}."), None),
            }
        }
        _ => invalid(format!("unknown action '{action}': list, add, update, remove or agree")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Arch, Os};
    use super::*;

    const LINUX: Target = Target { os: Os::Linux, arch: Arch::X64 };
    const OLD: &str = "22.9.0";

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-shelf-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(file: PathBuf) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "four").unwrap();
    }

    /// A tools folder with today's Node 22 and one it replaced.
    fn shelf(root: &Path) -> (PathBuf, &'static str) {
        let pinned = languages::builds("node", LINUX).into_iter().find(|spec| spec.version.starts_with("22.")).unwrap();
        put(languages::folder_of(root, pinned).join(pinned.check));
        let old = root.join(FOLDER).join(format!("node-{OLD}"));
        put(old.join("bin/node"));
        (old, pinned.version)
    }

    fn used(chat: &str, version: &str) -> Users {
        Users::from([(("node".to_string(), version.to_string()), vec![chat.to_string()])])
    }

    #[test]
    fn an_old_unused_build_goes() {
        let dir = scratch();
        let (old, pinned) = shelf(&dir);
        let now = SystemTime::now();
        let later = now + KEEP + Duration::from_secs(60);
        // The first look starts its 30 days; it is never deleted at first sight.
        assert!(prune_in(&dir, LINUX, &Users::new(), later).is_empty() && old.is_dir());
        assert!(prune_in(&dir, LINUX, &Users::new(), now + Duration::from_secs(3600)).is_empty() && old.is_dir());
        // In use: it stays, however old.
        assert!(prune_in(&dir, LINUX, &used("chat-a", OLD), later).is_empty() && old.is_dir());
        assert_eq!(prune_in(&dir, LINUX, &Users::new(), later), [format!("node {OLD}")]);
        assert!(!old.exists());
        assert!(dir.join(FOLDER).join(format!("node-{pinned}")).is_dir(), "the one on offer stays");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_old_build_without_its_successor_stays() {
        let dir = scratch();
        let old = dir.join(FOLDER).join(format!("node-{OLD}"));
        put(old.join("bin/node"));
        let later = SystemTime::now() + KEEP * 2;
        for _ in 0..2 {
            assert!(prune_in(&dir, LINUX, &Users::new(), later).is_empty() && old.is_dir());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_in_use_is_not_removed_and_the_chat_is_named() {
        let dir = scratch();
        let (old, _) = shelf(&dir);
        assert_eq!(remove_in(&dir, LINUX, &used("chat-a", OLD), "node", OLD), Ok(vec!["chat-a".to_string()]));
        assert!(old.is_dir());
        assert_eq!(remove_in(&dir, LINUX, &Users::new(), "node", OLD), Ok(Vec::new()));
        assert!(!old.exists() && !super::super::beside(&old, ".part").exists());
        assert!(remove_in(&dir, LINUX, &Users::new(), "node", OLD).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_list_has_versions_sizes_and_what_can_be_added() {
        let dir = scratch();
        let (_, pinned) = shelf(&dir);
        put(dir.join(FOLDER).join("go-1.27.5.part/bin/go"));
        put(dir.join("podman-5.0.0/podman"));
        let rows = rows(&dir, LINUX, &used("chat-a", OLD));
        let row = |id: &str| rows.iter().find(|row| row["language"] == id).unwrap();
        let node = row("node");
        assert_eq!(node["versions"][0], json!({"version": pinned, "bytes": 4, "current": true, "update": null, "used_by": []}));
        assert_eq!(node["versions"][1], json!({"version": OLD, "bytes": 4, "current": false, "update": pinned, "used_by": ["chat-a"]}));
        assert_eq!(node["offered"].as_array().unwrap().len(), 2, "the two other lines");
        assert_eq!(row("go")["versions"], json!([]), "a half-made folder is no version");
        assert_eq!(row("ruby")["image"], "ruby:3");
        assert!(rows.iter().all(|row| row["language"] != "podman"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_update_takes_the_sandboxes_along() {
        let dir = scratch();
        let (a, b) = (dir.join("a"), dir.join("b"));
        for (sandbox, version) in [(&a, OLD), (&b, "24.21.0")] {
            std::fs::create_dir_all(sandbox).unwrap();
            languages::remember(sandbox, "node", version).unwrap();
        }
        let all = [("a".to_string(), a.clone()), ("b".to_string(), b.clone())];
        move_users(&all, "node", OLD, "22.24.0");
        assert_eq!((languages::uses(&a)["node"].as_str(), languages::uses(&b)["node"].as_str()), ("22.24.0", "24.21.0"));
        assert_eq!(users_in(&all)[&("node".to_string(), "22.24.0".to_string())], ["a"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
