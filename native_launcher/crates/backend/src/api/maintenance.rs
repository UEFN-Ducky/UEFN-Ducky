//! Settings → App Data (`frontend/appdata_maintenance.py`): what is in Ducky's data
//! folder, clearing and deleting parts of it, each project's data, and the sweep.
//!
//! Every walk and delete runs on a blocking thread ([`disk`], [`sweep`]); a call reads
//! the rows it needs first.
//! A sweep of a multi-GB database (its weekly full check, its daily copy) outlasts the
//! common 30 s call limit, so `appdata_sweep` belongs on the server's list of methods
//! with their own limit; past any limit the sweep still finishes on its thread.
//! A database that fails its check at open is replaced by its newest snapshot
//! (`store::migrate::ensure`), so the sweep never runs on a broken file.
//! The sweep at start (`start_appdata_maintenance_async`) runs here when the launcher says
//! so ([`sweep_at_start`]): two backends sweeping would check and copy the database
//! twice. Its sealing pass is `account::settle_at_start`'s. Before it, what only a start
//! can clear goes ([`tidy_at_start`]); after it, and then daily, the chats' files
//! ([`chat_files`]).

mod chat_files;
mod disk;
mod sweep;

pub(crate) use disk::delete_project as delete_project_folders;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::project_files::given;
use super::settings::{failed, files_backend, imported, load};
use super::Api;
use crate::store::pyjson::{float_repr, pystr, truthy};
use crate::store::{account, projects, secrets, Result, Store};

type Fields = Map<String, Value>;

/// Remote Ducky's old tunnel token (`retire_cloudflare_tunnel`).
const TUNNEL_KEY: &str = "uefn-ducky/remote_named_tunnel";
/// Every table of ducky.db the page knows (`store_admin.TABLES`), in its order.
const TABLES: &[&str] = &[
    "folders", "conversations", "messages", "message_parts", "snapshots", "settings", "secrets", "projects", "workspace_state", "plugin_kv",
    "plugin_data", "scope_sync", "plugin_scopes", "space_meta", "mcp_servers", "meta", "runs", "run_entries", "run_seen", "path_index", "blobs",
    "file_versions", "watch_index", "plans", "tasks", "memory_entries", "verse_diagnostics", "digest_files", "digest_lines", "events", "usage_calls",
    "cache_docs", "captures", "search_docs", "search_vecs",
];

/// Run `work` on the data folder, off the async workers.
async fn on_disk<T: Send + 'static>(api: &Api, work: impl FnOnce(&Path) -> T + Send + 'static) -> std::result::Result<T, String> {
    let root = api.repos.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || work(&root)).await.map_err(|stopped| stopped.to_string())
}

/// The one-time import of everything an older Ducky kept in files
/// (`importers.boot.ensure_all_stores`): `{importer: report, or null when done before}`.
/// Safe on every start: each importer runs once per database. The sweep runs it.
pub async fn import_legacy_stores(api: &Api) -> std::result::Result<Fields, String> {
    import_old_files(api, None).await
}

/// One store's old files, for a read that comes before the sweep got to them.
pub(super) async fn import_legacy_store(api: &Api, name: &str) -> std::result::Result<(), String> {
    import_old_files(api, Some(name)).await.map(drop)
}

async fn import_old_files(api: &Api, only: Option<&str>) -> std::result::Result<Fields, String> {
    use crate::store::importers::{ensure_all_stores, ensure_one, phase2::Chat, Boot};
    let repos = &api.repos;
    let store = repos.store().await.map_err(failed)?;
    let settings = repos.settings().await.map_err(failed)?;
    let chats = repos.chats().await.map_err(failed)?;
    let custom = super::chat_doc::custom_duckies(repos.data_dir()).await;
    let canonical = move |doc: &Value| super::chat_doc::normalise(doc, &custom);
    let chat = repos.who().await.map(|who| Chat { chats, who, canonical: &canonical });
    let boot = Boot { store, root: repos.data_dir(), settings, chat };
    let Some(name) = only else { return Ok(ensure_all_stores(&boot).await) };
    let report = ensure_one(&boot, name).await.map_err(|e| format!("{name}: the files of an older Ducky could not be imported ({e})"))?;
    Ok(Fields::from_iter([(name.to_string(), report.unwrap_or_default())]))
}

/// The tables whose rows belong to a project.
fn project_tables(conn: &Connection) -> rusqlite::Result<Vec<&'static str>> {
    let mut found = Vec::new();
    for table in TABLES {
        if conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name='project_id'"))?.exists([])? {
            found.push(*table);
        }
    }
    Ok(found)
}

/// `project_row_counts`: `{project id: {table: rows}}`.
async fn row_counts(store: &Store) -> Result<Fields> {
    store
        .readers
        .read(|conn| {
            let mut out = Fields::new();
            let mut count = |table: &str, sql: &str| -> rusqlite::Result<()> {
                let mut query = conn.prepare(sql)?;
                let mut rows = query.query([])?;
                while let Some(row) = rows.next()? {
                    // `str(project_id)`.
                    let project = match row.get_ref(0)? {
                        ValueRef::Null => "None".to_string(),
                        ValueRef::Integer(n) => n.to_string(),
                        ValueRef::Real(n) => float_repr(n),
                        ValueRef::Text(text) | ValueRef::Blob(text) => String::from_utf8_lossy(text).into_owned(),
                    };
                    out.entry(project).or_insert_with(|| json!({}))[table] = json!(row.get::<_, i64>(1)?);
                }
                Ok(())
            };
            for table in project_tables(conn)? {
                count(table, &format!("SELECT project_id, count(*) FROM {table} GROUP BY project_id"))?;
            }
            count("messages", "SELECT c.project_id, count(*) FROM messages m JOIN conversations c ON c.id = m.conv_id GROUP BY c.project_id")?;
            Ok(out)
        })
        .await
}

/// `delete_project_rows`: every row of one project, in one transaction; how many went.
/// Chats and folders go only for the signed-in account; another account's stay.
async fn delete_rows(store: &Store, project: String) -> Result<i64> {
    let account = account::current(store).await?.id;
    store
        .writer
        .write("maintenance::delete_rows", move |conn| {
            let count = |sql: &str, of: &[&String]| conn.query_row(sql, rusqlite::params_from_iter(of), |row| row.get::<_, i64>(0));
            // What goes with its parent (messages, run entries, seen marks) is counted first.
            let mut removed = count("SELECT count(*) FROM messages WHERE conv_id IN (SELECT id FROM conversations WHERE project_id=?1 AND account_id=?2)", &[&project, &account])?;
            for child in ["run_entries", "run_seen"] {
                removed += count(&format!("SELECT count(*) FROM {child} WHERE run_id IN (SELECT run_id FROM runs WHERE project_id=?1)"), &[&project])?;
            }
            for table in project_tables(conn)? {
                removed += if table == "conversations" || table == "folders" {
                    conn.execute(&format!("DELETE FROM {table} WHERE project_id=?1 AND account_id=?2"), [&project, &account])?
                } else {
                    conn.execute(&format!("DELETE FROM {table} WHERE project_id=?1"), [&project])?
                } as i64;
            }
            Ok(removed + conn.execute("DELETE FROM projects WHERE id=?1", [&project])? as i64)
        })
        .await
}

pub async fn appdata_overview(api: Arc<Api>, _args: Fields) -> std::result::Result<Value, String> {
    on_disk(&api, disk::overview).await
}

pub async fn appdata_children(api: Arc<Api>, args: Fields) -> std::result::Result<Value, String> {
    let rel = given(&args, "rel");
    on_disk(&api, move |root| disk::children(root, &rel)).await
}

/// Empty a folder (and keep it) or delete a file.
pub async fn appdata_clear(api: Arc<Api>, args: Fields) -> std::result::Result<Value, String> {
    let rel = given(&args, "rel");
    on_disk(&api, move |root| disk::clear(root, &rel)).await
}

pub async fn appdata_delete(api: Arc<Api>, args: Fields) -> std::result::Result<Value, String> {
    let rel = given(&args, "rel");
    on_disk(&api, move |root| disk::delete(root, &rel)).await
}

pub async fn appdata_clear_caches(api: Arc<Api>, _args: Fields) -> std::result::Result<Value, String> {
    on_disk(&api, disk::clear_caches).await
}

pub async fn appdata_projects(api: Arc<Api>, _args: Fields) -> std::result::Result<Value, String> {
    let settings = load(&api).await?;
    imported(&api, "projects", "recent_projects.json").await?;
    let store = api.repos.store().await.map_err(failed)?;
    let opened: Vec<String> = projects::opened_rows(store).await.map_err(failed)?.into_iter().map(|(path, _opened)| path).collect();
    let rows = row_counts(store).await.map_err(failed)?;
    let current = if truthy(settings.get("uefn_project_root")) { pystr(settings.get("uefn_project_root")) } else { String::new() };
    on_disk(&api, move |root| disk::projects(root, &opened, &current, &rows)).await
}

/// Everything Ducky keeps for one project: its folders, then its rows.
pub async fn appdata_delete_project(api: Arc<Api>, args: Fields) -> std::result::Result<Value, String> {
    let slug = given(&args, "slug");
    if !disk::plain_name(&slug) {
        return Ok(json!({"ok": true, "removed": 0}));
    }
    let folder = slug.clone();
    let folders = on_disk(&api, move |root| disk::delete_project(root, &folder)).await?;
    let store = api.repos.store().await.map_err(failed)?;
    // Rows that will not go are no reason to say the folders did not.
    let rows = delete_rows(store, slug.trim().to_string()).await.unwrap_or_else(|refused| {
        eprintln!("deleting a project's rows failed: {refused}");
        0
    });
    Ok(json!({"ok": true, "removed": folders + rows}))
}

/// Show a part of the data folder in the file manager (`appdata_open`); the folder
/// itself is made when missing. A path outside it, or one that is gone, opens nothing.
pub async fn appdata_open(api: Arc<Api>, args: Fields) -> std::result::Result<Value, String> {
    let rel = given(&args, "rel");
    let opened = on_disk(&api, move |root| {
        let path = disk::resolve_rel(root, &rel)?;
        if rel.trim().is_empty() {
            #[allow(clippy::disallowed_methods)] // on a blocking thread
            let _ = std::fs::create_dir_all(&path);
        }
        path.exists().then_some(path)
    });
    // Nothing opens under the tests (they mark their environment).
    if let Some(path) = opened.await?.filter(|_| std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none()) {
        let opener = if cfg!(windows) { "explorer.exe" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        // Not waited on: the file manager outlives the call.
        let _ = tokio::process::Command::new(opener).arg(path).stdin(std::process::Stdio::null()).spawn();
    }
    Ok(Value::Null)
}

/// The backend has started: one sweep off the start-up path ([`crate::owns_service`]),
/// never under the isolated tests.
pub fn sweep_at_start(api: Arc<Api>) {
    if !crate::owns_service("DUCKY_START_SWEEP_OWNER") || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return;
    }
    tokio::spawn(async move {
        tidy_at_start(&api).await;
        let chats = Arc::downgrade(&api);
        if let Err(failed) = appdata_sweep(api, Fields::new()).await {
            eprintln!("AppData maintenance failed: {failed}");
        }
        chat_files::daily(chats).await;
    });
}

/// What the old window cleared at each start and nothing cleared since 1.2.534, so the
/// folders only grew: the undo trash of earlier runs (`purge_undo_trash`: nothing in it can
/// be restored), all but the newest tool pictures (`_prune_old_captures`) and all but the
/// newest sessions' performance reports (`_prune_old_session_docs`). What went, by name.
pub(crate) async fn tidy_at_start(api: &Api) -> Value {
    let Ok(store) = api.repos.store().await else { return json!({}) };
    let opened: Vec<String> = projects::opened_rows(store).await.unwrap_or_default().into_iter().map(|(path, _opened)| path).collect();
    let files = on_disk(api, move |root| {
        let trash = crate::files::project_ops::purge_stale_trash(root, &opened);
        let pictures = crate::files::media::prune_captures(&root.join("tool_captures"), crate::files::media::KEEP_TOOL_CAPTURES);
        (trash, pictures)
    });
    let (trash, pictures) = files.await.unwrap_or_default();
    let reports = super::reports::perf::prune_sessions(store).await;
    json!({"undo_trash": trash, "tool_pictures": pictures, "perf_reports": reports})
}

/// `maintain_appdata`: the sweep, run now. The files of an older Ducky are imported first:
/// what the import parks under `legacy/` is what the sweep retires later.
pub async fn appdata_sweep(api: Arc<Api>, _args: Fields) -> std::result::Result<Value, String> {
    if files_backend("settings") {
        return Err("settings are kept in files here (DUCKY_STORE_BACKEND)".into());
    }
    let store = api.repos.store().await.map_err(failed)?;
    let imported = import_legacy_stores(&api).await?.values().filter(|report| !report.is_null()).count();
    let chats = |conn: &Connection| conn.prepare("SELECT DISTINCT project_id FROM conversations WHERE project_id IS NOT NULL")?.query_map([], |row| row.get(0))?.collect();
    let with_chats: HashSet<String> = store.readers.read(chats).await.map_err(failed)?;
    let (result, tunnel) = on_disk(&api, move |root| sweep::run(root, &with_chats, imported)).await?;
    if tunnel {
        let _ = secrets::delete(store, TUNNEL_KEY.into()).await;
    }
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // the tests lay the files out
mod tests {
    use super::super::{chats, project_files};
    use super::*;
    use crate::agent::plans::store as plans;
    use crate::store::http::Repos;
    use std::path::PathBuf;

    const CHAT: &str = "24b2ea2d-88d5-486a-887b-975fd878a92a";
    /// The slug the old release gave its project.
    const SLUG: &str = "LegacyIsland_8fe41f6c7d4aeac1";

    /// An app on `<temp>/app`.
    fn api_in(name: &str) -> (Arc<Api>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-old-files-{name}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("app")).unwrap();
        (Api::new(Arc::new(Repos::new(dir.join("app"))), Default::default()), dir)
    }

    /// The data folder and the island as the last release that kept them in files left them
    /// (the samples of `backend/store/test_upgrade_boot.py`). Gives the island's path.
    fn old_ducky(dir: &Path) -> String {
        let samples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/backend/store/fixtures/legacy");
        let (app, island) = (dir.join("app"), dir.join("Island"));
        std::fs::create_dir_all(island.join("Content")).unwrap();
        let put = |sample: &str, to: PathBuf| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(samples.join(sample), to).unwrap();
        };
        let island_path = island.to_string_lossy().into_owned();
        let mut settings: Value = serde_json::from_slice(&std::fs::read(samples.join("panel_settings.json")).unwrap()).unwrap();
        settings["uefn_project_root"] = json!(island_path);
        std::fs::write(app.join("panel_settings.json"), settings.to_string()).unwrap();
        std::fs::write(app.join("recent_projects.json"), json!({"projects": [island_path]}).to_string()).unwrap();
        std::fs::write(app.join("window_bounds.json"), r#"{"main": {"x": 1, "y": 2, "width": 800, "height": 600}}"#).unwrap();
        let old_chats = app.join("chats/projects").join(SLUG);
        put("folders.json", old_chats.join("folders.json"));
        put("conversation.json", old_chats.join("conversations").join(CHAT).join("conversation.json"));
        put("file_history_version.json", app.join("file_history").join(SLUG).join("Content/Hello.verse/1789087318718.json"));
        put("plan_template.json", app.join("plan_templates/c5dc917f66b3.json"));
        put("memory_MEMORY.md", app.join("memory/projects").join(SLUG).join("architecture/MEMORY.md"));
        put("project_plan.json", island.join(".ducky/plans").join(format!("{CHAT}.json")));
        island_path
    }

    /// `chats/` holds the attachments too. Its being there was read as 'chats are not imported
    /// yet', so a PC that began on 1.2.534 or later lost its chat list with its first picture.
    #[tokio::test]
    async fn a_new_pc_with_one_saved_picture_still_lists_its_chats() {
        let (api, dir) = api_in("new-pc");
        let picture = dir.join("app/chats/projects/_no_project/conversations/c1/attachments/1_shot.png");
        std::fs::create_dir_all(picture.parent().unwrap()).unwrap();
        std::fs::write(&picture, "x").unwrap();
        assert_eq!(chats::list_all_conversations(Arc::clone(&api), Fields::new()).await, Ok(json!([])));
        assert!(chats::list_folders(Arc::clone(&api), Fields::new()).await.is_ok());
        assert!(picture.is_file(), "the picture stays where it is");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The old window cleared these at each start; from 1.2.534 nothing did, so they only grew.
    #[tokio::test]
    async fn a_start_clears_earlier_runs_undo_trash_old_tool_pictures_and_old_perf_reports() {
        let (api, dir) = api_in("tidy");
        let app = dir.join("app");
        let store = api.repos.store().await.unwrap();
        let open = |slug: &str, path: &Path, kind: &str| projects::Open { slug: slug.into(), path: path.to_string_lossy().into_owned(), name: slug.into(), when: None, kind: kind.into() };
        // An island Ducky has opened and a folder project's trash under app data, both left by an earlier run.
        let (island, repo) = (dir.join("Isle"), dir.join("Repo"));
        let island_trash = island.join(".undo-trash").join("tok1").join("old.verse");
        let folder_trash = app.join("tmp").join("undo-trash").join("Repo_1234").join("tok2").join("old.txt");
        for file in [&island_trash, &folder_trash, &island.join("Content").join("kept.verse")] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        std::fs::write(island.join("Isle.uefnproject"), "{}").unwrap();
        // A folder project's own folder of that name is the person's: never touched.
        std::fs::create_dir_all(repo.join(".undo-trash").join("mine")).unwrap();
        projects::touch(store, open("Isle_1", &island, "uefn")).await.unwrap();
        projects::touch(store, open("Repo_1234", &repo, "folder")).await.unwrap();
        // More tool pictures than are kept (the oldest first) and a file that is no picture.
        let captures = app.join("tool_captures");
        std::fs::create_dir_all(&captures).unwrap();
        let keep = crate::files::media::KEEP_TOOL_CAPTURES;
        for n in 0..keep + 3 {
            let picture = captures.join(format!("shot_{n:03}.{}", if n % 2 == 0 { "png" } else { "jpg" }));
            std::fs::write(&picture, "x").unwrap();
            let saved = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + n as u64);
            std::fs::File::options().write(true).open(&picture).unwrap().set_modified(saved).unwrap();
        }
        std::fs::write(captures.join("notes.json"), "{}").unwrap();
        // More sessions' performance reports than are kept.
        for n in 0..14 {
            crate::store::kv::set_doc(store, "cache_docs", format!("perf_report:session-{n:04}"), json!({"n": n})).await.unwrap();
        }

        assert_eq!(tidy_at_start(&api).await, json!({"undo_trash": 2, "tool_pictures": 3, "perf_reports": 4}));
        assert!(!island.join(".undo-trash").exists() && !app.join("tmp").join("undo-trash").exists());
        assert!(island.join("Content").join("kept.verse").is_file() && repo.join(".undo-trash").join("mine").is_dir());
        for (name, kept) in [("shot_000.png", false), ("shot_001.jpg", false), ("shot_002.png", false), ("shot_003.jpg", true), ("notes.json", true)] {
            assert_eq!(captures.join(name).is_file(), kept, "{name}");
        }
        assert_eq!(std::fs::read_dir(&captures).unwrap().count(), keep + 1);
        let reports = crate::store::kv::list_docs(store, "cache_docs", "perf_report:session-".into()).await.unwrap();
        assert_eq!((reports.len(), reports.keys().next().map(String::as_str)), (10, Some("perf_report:session-0004")));
        // The next start finds nothing to do.
        assert_eq!(tidy_at_start(&api).await, json!({"undo_trash": 0, "tool_pictures": 0, "perf_reports": 0}));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The page asks for everything at once, before the sweep at start got anywhere.
    #[tokio::test]
    async fn an_older_duckys_files_open_at_the_first_read_and_the_sweep_takes_the_rest() {
        let (api, dir) = api_in("upgrade");
        let island = old_ducky(&dir);
        let list = || chats::list_all_conversations(Arc::clone(&api), Fields::new());
        let (settings, first, second, known, plan) = tokio::join!(load(&api), list(), list(), project_files::known(&api), plans::load_plan(&api, CHAT, &island));
        assert_eq!(settings.unwrap().get("uefn_project_root"), &json!(island));
        for listed in [first, second] {
            let ids: Vec<Value> = listed.unwrap().as_array().unwrap().iter().map(|row| row["id"].clone()).collect();
            assert_eq!(ids, [json!(CHAT)]);
        }
        assert_eq!(known.unwrap().1.opened, std::slice::from_ref(&island));
        // The island kept its plan in files; it is the chat's now, in the one list.
        assert_eq!(plan.unwrap().map(|plan| plan["id"].clone()), Some(json!("58fdf90bdfa8")));

        let sweep = || async { appdata_sweep(Arc::clone(&api), Fields::new()).await.unwrap()["db_imported"].as_u64().unwrap() };
        assert!(sweep().await >= 5, "the stores nobody read yet");
        assert!(plans::list_templates(&api).await.unwrap().iter().any(|row| row["template_id"] == "c5dc917f66b3"));
        for gone in ["panel_settings.json", "recent_projects.json", "plan_templates", "memory", "file_history", "chats/projects/LegacyIsland_8fe41f6c7d4aeac1/folders.json"] {
            assert!(!dir.join("app").join(gone).exists(), "{gone} is a row now");
        }
        assert!(dir.join("app/window_bounds.json").is_file(), "the launcher still reads it");
        assert_eq!(sweep().await, 0, "once per database");
        let _ = std::fs::remove_dir_all(dir);
    }
}
