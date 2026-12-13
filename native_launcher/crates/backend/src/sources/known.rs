//! `known_projects.py`: every project Ducky knows, the ones the person opened plus every
//! UEFN island on disk, as the Projects window lists them.
//!
//! Islands are found without anyone adding them: each child of `Documents/Fortnite
//! Projects` (UEFN's default home) and of any folder that holds an island Ducky already
//! opened, when it has a `*.uefnproject` ([`Known::roots`]). The plugins' tabs come from
//! [`super::project`].
//!
//! ponytail: no 30 s cache of the roots (Python's `_TTL_S`): a listing reads a few
//! folders; cache it when a caller asks many times a second.
//! ponytail: the projects store's one-time import of `recent_projects.json` is not
//! checked here (`project_files::known` does it, private to `api`); the window's first
//! read does it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::{project, text};
use crate::api::project_paths::{documents_dir, has_uefnproject, normalize, project_slug, resolve, text as path_text, under, Known, UEFN};
use crate::api::Api;
use crate::panel_rest::editor_tools::mount_name;
use crate::store::pyjson::{pystr, truthy};

/// `read_uefnproject`: the island's first `*.uefnproject` as JSON, `{}` when missing or
/// unreadable.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn read_uefnproject(root: &Path) -> Value {
    let mut found: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("uefnproject"))).collect();
    found.sort();
    let bytes = found.first().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
    let data: Value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).unwrap_or_default();
    if data.is_object() { data } else { json!({}) }
}

/// `thumbnail_path`: the island's key art (`keyArt` in its `.uefnproject`) inside the
/// island, or "" without one.
pub fn thumbnail_path(root: &str) -> String {
    let rel = text(read_uefnproject(Path::new(root)).get("keyArt")).trim().to_string();
    if rel.is_empty() {
        return String::new();
    }
    let base = resolve(Path::new(root));
    let full = resolve(&base.join(&rel));
    if under(&full, &base) && full.is_file() { path_text(&full) } else { String::new() }
}

/// `thumbnail_for_slug`: the key art of the known project with `slug` ("" when none).
pub fn thumbnail_for_slug(known: &Known, slug: &str) -> String {
    known.roots().iter().find(|root| project_slug(root) == slug).map(|root| thumbnail_path(root)).unwrap_or_default()
}

/// `islands_needing_setup`: the known roots that are islands.
pub fn islands_needing_setup(known: &Known) -> Vec<String> {
    known.roots().into_iter().filter(|root| has_uefnproject(Path::new(root))).collect()
}

/// `project_display_name`.
fn display_name(root: &str) -> String {
    let raw = root.trim();
    if raw.is_empty() {
        return "No project".into();
    }
    Path::new(raw).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| raw.to_string())
}

fn row(known: &Known, opened: &HashMap<String, f64>, current: &str, path: &str) -> Value {
    let kind = known.kind(path);
    let island = kind == UEFN;
    json!({
        "path": path,
        "name": display_name(path),
        "slug": project_slug(path),
        "kind": kind,
        "flavor": project::flavor(known, path),
        "mount": if island && !path.is_empty() { mount_name(path) } else { String::new() },
        "source": if island { "uefn" } else { "other" },
        "last_opened": opened.get(path).copied().unwrap_or(0.0),
        "has_thumbnail": island && !thumbnail_path(path).is_empty(),
        "active": path == current,
        // The details bar: whether the island already has Ducky's listener.
        "listener_ready": island && Path::new(path).join("Content").join("Python").join("init_unreal.py").is_file(),
    })
}

/// `list_known_projects`: `{sources, projects}`. `opened` is each opened project's last
/// open time, `current` the selected project (both normalized), `plugin` the plugins'
/// `(tabs, rows)`; a plugin row on a folder already listed moves that folder to its tab.
pub fn listing(known: &Known, opened: &HashMap<String, f64>, current: &str, plugin: (Vec<Value>, Vec<Value>)) -> Value {
    let mut paths = known.roots();
    if !current.is_empty() && !paths.iter().any(|path| path == current) {
        paths.insert(0, current.to_string());
    }
    let mut rows: Vec<Value> = paths.iter().map(|path| row(known, opened, current, path)).collect();
    let (tabs, plugin_rows) = plugin;
    let mut sources = vec![json!({"id": "uefn", "label": "UEFN"}), json!({"id": "other", "label": "Other"})];
    sources.extend(tabs);
    let taken: HashSet<String> = paths.into_iter().collect();
    for claim in plugin_rows {
        if claim["path"].as_str().is_some_and(|path| taken.contains(path)) {
            for listed in rows.iter_mut().filter(|listed| listed["path"] == claim["path"]) {
                listed["source"] = claim["source"].clone();
            }
            continue;
        }
        rows.push(claim);
    }
    json!({"sources": sources, "projects": rows})
}

/// The page's port (`panel_bind.panel_port`), one below the listener's.
/// ponytail: the rule of `sandbox::panel_port` and `api/project_files/disk.rs`'s, both
/// private there.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn panel_port() -> i64 {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|port| port.trim().parse::<i64>().ok()).filter(|port| *port != 0);
    let saved = || {
        let file: Value = std::fs::read(crate::app_data_dir().join("panel_port.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
        file["port"].as_i64().filter(|port| (1026..65535).contains(port))
    };
    pinned.or_else(saved).unwrap_or(4200) - 1
}

/// `quote(text, safe='')`.
fn quote(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// `build_project_thumb_url`: the Projects window card's key art.
fn thumb_url(port: i64, slug: &str) -> String {
    thumb_url_with(port, slug, crate::local_secret().as_deref())
}

fn thumb_url_with(port: i64, slug: &str, secret: Option<&str>) -> String {
    let slug = quote(slug);
    format!("http://127.0.0.1:{port}{}", signed_path_with(secret, "project-thumb", &slug, &slug))
}

/// The UI port's `server::media_signature`: HMAC-SHA256 of `ducky-media:<scope>` keyed with
/// the local secret, as 32 hex characters.
pub fn media_signature(secret: &str, scope: &str) -> String {
    let mac = crate::workflows::nodes::files::hmac_sha256(secret.as_bytes(), format!("ducky-media:{scope}").as_bytes());
    mac.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// A media link the window's `<img>`, `<video>` or iframe can open on macOS and Linux, where
/// it can't send the secret header: `/<route>/~<sig>/<rest>`, the signature over
/// `<route>/<scope>` (`scope` = `rest` for one file, its first folder for a model's or a
/// plugin's files; both percent-encoded as in the URL). The UI port checks it and strips it
/// (`server::SIGNED_ROUTES`). No secret file yet: the plain path.
pub fn signed_path(route: &str, scope: &str, rest: &str) -> String {
    signed_path_with(crate::local_secret().as_deref(), route, scope, rest)
}

pub fn signed_path_with(secret: Option<&str>, route: &str, scope: &str, rest: &str) -> String {
    match secret {
        Some(secret) => format!("/{route}/~{}/{rest}", media_signature(secret, &format!("{route}/{scope}"))),
        None => format!("/{route}/{rest}"),
    }
}

/// Islands whose one-time deploy a rescan started in this process (`_deployed_roots`).
/// ponytail: `panel_rest::editor_tools` keeps its own set for a switch; an island both
/// switched to and rescanned is deployed twice, which only refreshes its files.
static DEPLOYED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn deployed() -> std::sync::MutexGuard<'static, Option<HashSet<String>>> {
    DEPLOYED.lock().unwrap_or_else(|e| e.into_inner())
}

/// `deploy_new_islands`: islands a rescan found get the listener now, in the background.
/// ponytail: each failure is recorded (Python reports one per island until it works).
fn deploy_new_islands(api: &Arc<Api>, roots: Vec<String>) {
    for root in roots {
        if !has_uefnproject(Path::new(&root)) || !deployed().get_or_insert_with(HashSet::new).insert(root.clone()) {
            continue;
        }
        let api = Arc::clone(api);
        tokio::spawn(async move {
            let known = crate::bridge::deploy::known_roots(&api).await;
            let port = crate::bridge::listener::listener().port();
            let island = PathBuf::from(&root);
            let done = tokio::task::spawn_blocking(move || crate::bridge::deploy::deploy_listener(&island, port, true, &known)).await;
            if let Err(failed) = done.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| e.to_string())) {
                deployed().get_or_insert_with(HashSet::new).remove(&root);
                crate::api::reports::record_error(&api, "deploy", &format!("Deploy failed for {root}: {failed}")).await;
            }
        });
    }
}

/// `PanelApi.list_known_projects(rescan)`: the Projects window's tabs (UEFN, Other, plugin
/// sources) and every known project; a rescan also sets up the listener on islands that
/// appeared since boot.
pub async fn list_known_projects(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    use crate::store::projects as rows;
    let rescan = args.get("rescan").is_some_and(truthy);
    let settings = crate::api::settings::load(&api).await?;
    let current = text(settings.fields.get("uefn_project_root"));
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let opened_rows = rows::opened_rows(store).await.map_err(|e| e.0)?;
    let mut known = Known {
        kinds: rows::kinds(store).await.map_err(|e| e.0)?.into_iter().collect(),
        opened: opened_rows.iter().map(|(path, _)| path.clone()).collect(),
        removed: rows::removed_paths(store).await.map_err(|e| e.0)?,
        ..Known::default()
    };
    let sources = super::sources("project_sources").await;
    let replies = super::ask(&sources).await;
    let work = move || {
        known.documents = documents_dir();
        let mut opened = HashMap::new();
        for (path, when) in opened_rows {
            let norm = normalize(&path);
            if !norm.is_empty() {
                opened.entry(norm).or_insert(when);
            }
        }
        let plugin = project::listing(&sources, replies, &known);
        let mut out = listing(&known, &opened, &normalize(&current), plugin);
        let port = panel_port();
        for listed in out["projects"].as_array_mut().into_iter().flatten() {
            if truthy(&listed["has_thumbnail"]) {
                listed["thumbnail_url"] = thumb_url(port, &pystr(&listed["slug"])).into();
            }
        }
        out
    };
    let out = tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())?;
    if rescan {
        let islands = out["projects"].as_array().into_iter().flatten().filter(|r| r["kind"] == UEFN).map(|r| pystr(&r["path"])).collect();
        deploy_new_islands(&api, islands);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_matches_the_servers() {
        // Same vector as `server` `the_signature_matches_the_backends`.
        assert_eq!(media_signature("s3cret", "project-media/art%2Fpic%20one.png"), "27db0706f8d542a4cc232c61565e7ec1");
        let model = signed_path_with(Some("s3cret"), "model-files", "art", "art/");
        assert_eq!(model, format!("/model-files/~{}/art/", media_signature("s3cret", "model-files/art")));
        assert_eq!(signed_path_with(None, "plugin-ui", "rojo", "rojo/index.html"), "/plugin-ui/rojo/index.html");
    }

    fn island(parent: &Path, name: &str, key_art: bool) -> String {
        let root = parent.join(name);
        std::fs::create_dir_all(root.join("Content")).unwrap();
        let mut data = json!({"title": name, "plugins": [{"name": name, "bIsRoot": true}]});
        if key_art {
            std::fs::create_dir_all(root.join("Resources")).unwrap();
            std::fs::write(root.join("Resources").join("Icon128.png"), b"\x89PNG").unwrap();
            data["keyArt"] = "Resources/Icon128.png".into();
        }
        std::fs::write(root.join(format!("{name}.uefnproject")), data.to_string()).unwrap();
        path_text(&resolve(&root))
    }

    #[test]
    fn islands_on_disk_are_listed_and_a_plugin_claims_its_folder() {
        let dir = resolve(&std::env::temp_dir().join(format!("ducky-known-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir);
        let fortnite = dir.join("Docs").join("Fortnite Projects");
        let a = island(&fortnite, "CardGame", true);
        let b = island(&fortnite, "Tycoony", false);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = path_text(&resolve(&repo));
        let known = Known { opened: vec![repo.clone()], documents: dir.join("Docs"), ..Known::default() };
        let opened = HashMap::from([(repo.clone(), 5.0)]);
        let plugin = (vec![json!({"id": "roblox:rojo", "label": "Roblox"})], vec![json!({"path": repo, "source": "roblox:rojo"})]);
        let out = listing(&known, &opened, &a, plugin);
        let by_path: HashMap<String, &Value> = out["projects"].as_array().unwrap().iter().map(|r| (pystr(&r["path"]), r)).collect();
        assert_eq!(by_path.len(), 3);
        assert_eq!((&by_path[&a]["source"], &by_path[&a]["has_thumbnail"], &by_path[&a]["active"]), (&json!("uefn"), &json!(true), &json!(true)));
        assert_eq!(by_path[&b]["has_thumbnail"], false);
        assert_eq!((&by_path[&repo]["source"], &by_path[&repo]["last_opened"]), (&json!("roblox:rojo"), &json!(5.0)));
        let labels: Vec<&Value> = out["sources"].as_array().unwrap().iter().map(|s| &s["label"]).collect();
        assert_eq!(labels, [&json!("UEFN"), &json!("Other"), &json!("Roblox")]);
        assert!(thumbnail_path(&a).ends_with("Icon128.png"));
        assert_eq!(thumb_url_with(4199, "a b_1", None), "http://127.0.0.1:4199/project-thumb/a%20b_1");
        let sig = media_signature("s3cret", "project-thumb/a%20b_1");
        assert_eq!(thumb_url_with(4199, "a b_1", Some("s3cret")), format!("http://127.0.0.1:4199/project-thumb/~{sig}/a%20b_1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
