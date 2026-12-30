//! The chats' files, once a day: folders whose chat is gone are removed, and the big
//! copies `view_image` kept of every picture an agent looked at (`viewed_*`) become small
//! JPEGs. No message changes: `files::media::resolve_chat_attachment` finds the JPEG under
//! the old name. Pictures the person sent and other captures are never touched.
#![allow(clippy::disallowed_methods)] // file work runs in spawn_blocking

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::{Duration, SystemTime};

use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};

use crate::api::chats::remove_chat_files;
use crate::api::Api;
use crate::store::{kv, now, Result, Store};
use crate::tools_window::view_image::small_jpeg;

const DAY: Duration = Duration::from_secs(24 * 3600);
/// A folder with no chat and no delete on record: an older copy of ducky.db, or a new one,
/// leaves chats like that until the right one is back, so their files stay this long after
/// the first pass that missed the chat.
const UNKNOWN_KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// In `cache_docs`: when a pass first missed each such folder's chat, `{id: seconds}`.
const UNKNOWN_SINCE: &str = "chat_files_unknown_since";
/// Between two pictures, so the pass is never felt in a game.
const REST: Duration = Duration::from_millis(150);

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path())
}

/// Every chat's folder, under any project.
fn chat_folders(root: &Path) -> Vec<PathBuf> {
    entries(&root.join("chats").join("projects")).flat_map(|project| entries(&project.join("conversations"))).filter(|folder| folder.is_dir()).collect()
}

fn id_of(folder: &Path) -> String {
    folder.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn older_than(path: &Path, age: Duration) -> bool {
    let written = fs::metadata(path).and_then(|about| about.modified());
    written.is_ok_and(|at| SystemTime::now().duration_since(at).is_ok_and(|since| since > age))
}

/// Nothing at `path` or below it is newer than [`UNKNOWN_KEEP`]. What can't be read may be.
fn all_old(path: &Path) -> bool {
    older_than(path, UNKNOWN_KEEP) && (!path.is_dir() || fs::read_dir(path).is_ok_and(|inside| inside.flatten().all(|entry| all_old(&entry.path()))))
}

/// Nothing in the folder is new, and it holds no chat of its own (an older Ducky's
/// `conversation.json` that was never imported).
fn long_unused(folder: &Path) -> bool {
    !folder.join("conversation.json").exists() && all_old(folder)
}

/// The ids whose chat was already missing [`UNKNOWN_KEEP`] ago, and what to remember for the
/// next pass: a chat that is back, or whose folder went, is forgotten.
fn long_missing(unknown: Vec<String>, since: &Value, now: f64) -> (Vec<String>, Map<String, Value>) {
    let kept: Map<String, Value> = unknown.into_iter().map(|id| (id.clone(), json!(since[&id].as_f64().unwrap_or(now)))).collect();
    let due = kept.iter().filter(|(_, at)| at.as_f64().is_some_and(|at| now - at > UNKNOWN_KEEP.as_secs_f64()));
    (due.map(|(id, _)| id.clone()).collect(), kept)
}

/// The ids no account has a chat for: (id, whether its delete is on record).
async fn without_chat(store: &Store, ids: Vec<String>) -> Result<Vec<(String, bool)>> {
    store
        .readers
        .read(move |conn| {
            let mut chat = conn.prepare("SELECT 1 FROM conversations WHERE id=?1")?;
            let mut mark = conn.prepare("SELECT 1 FROM workspace_state WHERE key=?1")?;
            let mut gone = Vec::new();
            for id in ids {
                if chat.query_row([&id], |_| Ok(())).optional()?.is_none() {
                    let marked = mark.exists([format!("deleted_chat:{id}")])?;
                    gone.push((id, marked));
                }
            }
            Ok(gone)
        })
        .await
}

/// Remove the folders whose chat is gone; how many went. A database that can't be read
/// removes nothing.
async fn sweep(store: &Store, root: &Path) -> usize {
    let at = root.to_path_buf();
    let Ok(folders) = tokio::task::spawn_blocking(move || chat_folders(&at)).await else { return 0 };
    let Ok(gone) = without_chat(store, folders.iter().map(|folder| id_of(folder)).collect()).await else { return 0 };
    let (marked, unknown): (Vec<_>, Vec<_>) = gone.into_iter().partition(|(_, marked)| *marked);
    let since = kv::get_doc(store, "cache_docs", UNKNOWN_SINCE.into()).await.ok().flatten().unwrap_or_default();
    let (due, kept) = long_missing(unknown.into_iter().map(|(id, _)| id).collect(), &since, now());
    if since != Value::Object(kept.clone()) {
        // Not saved: the month starts with the next pass.
        let _ = kv::set_doc(store, "cache_docs", UNKNOWN_SINCE.into(), Value::Object(kept)).await;
    }
    let clear = move || {
        let goes = |folder: &PathBuf| {
            let id = id_of(folder);
            marked.iter().any(|(gone, _)| *gone == id) || (due.contains(&id) && long_unused(folder))
        };
        let doomed: Vec<PathBuf> = folders.into_iter().filter(goes).collect();
        let _ = remove_chat_files(doomed.clone());
        doomed.iter().filter(|folder| !folder.exists()).count()
    };
    tokio::task::spawn_blocking(clear).await.unwrap_or(0)
}

/// The copies to look at: a day old, so no agent is still working with one.
fn viewed(root: &Path) -> Vec<PathBuf> {
    let picture = |path: &PathBuf| {
        let end = path.extension().map(|end| end.to_string_lossy().to_lowercase()).unwrap_or_default();
        id_of(path).starts_with("viewed_") && ["png", "jpg", "jpeg", "webp"].contains(&end.as_str()) && older_than(path, DAY)
    };
    chat_folders(root).iter().flat_map(|folder| entries(&folder.join("attachments"))).filter(picture).collect()
}

/// Make one copy small; the bytes it gave back. The JPEG is written whole beside the
/// original before that goes, and keeps its time. A sealed file is no picture and stays.
fn shrink(path: &Path) -> Option<u64> {
    let raw = fs::read(path).ok()?;
    let small = small_jpeg(&raw)?;
    let written = fs::metadata(path).and_then(|about| about.modified()).ok()?;
    let (to, part) = (path.with_extension("jpg"), path.with_extension("jpg.part"));
    let whole = fs::write(&part, &small)
        .and_then(|()| fs::File::options().write(true).open(&part)?.set_modified(written))
        .and_then(|()| fs::rename(&part, &to));
    if whole.is_err() {
        let _ = fs::remove_file(&part);
        return None;
    }
    if to != path && fs::remove_file(path).is_err() {
        // Still open somewhere: both stay for today, the next pass tries again.
        return None;
    }
    Some((raw.len() - small.len()) as u64)
}

/// One pass: `{folders, pictures, freed_bytes}`.
pub(super) async fn pass(api: &Api, rest: Duration) -> Value {
    let Ok(store) = api.repos.store().await else { return json!({}) };
    let root = api.repos.data_dir().to_path_buf();
    let folders = sweep(store, &root).await;
    let (mut pictures, mut freed) = (0, 0);
    for path in tokio::task::spawn_blocking(move || viewed(&root)).await.unwrap_or_default() {
        if let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || shrink(&path)).await {
            pictures += 1;
            freed += bytes;
        }
        tokio::time::sleep(rest).await;
    }
    json!({"folders": folders, "pictures": pictures, "freed_bytes": freed})
}

/// A pass now and then daily, while this API lives.
pub(super) async fn daily(api: Weak<Api>) {
    loop {
        let Some(alive) = api.upgrade() else { return };
        pass(&alive, REST).await;
        drop(alive);
        tokio::time::sleep(DAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::http::Repos;
    use std::sync::Arc;

    fn put(root: &Path, project: &str, id: &str, name: &str, bytes: &[u8], days: u64) -> PathBuf {
        let folder = root.join("chats/projects").join(project).join("conversations").join(id);
        let path = folder.join("attachments").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        let at = SystemTime::now() - DAY * days as u32;
        fs::File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
        path
    }

    /// A picture with detail, as a screenshot has.
    fn big_png() -> Vec<u8> {
        let shot = image::RgbImage::from_fn(1600, 800, |x, y| {
            let n = x.wrapping_mul(2_654_435_761).wrapping_add(y.wrapping_mul(40_503)) >> 7;
            image::Rgb([n as u8, (n >> 8) as u8, (n >> 16) as u8])
        });
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(shot).write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    #[tokio::test]
    async fn gone_chats_lose_their_folder_and_kept_chats_get_small_copies() {
        let root = std::env::temp_dir().join(format!("ducky-chat-files-{}", crate::api::uuid4()));
        fs::create_dir_all(&root).unwrap();
        let api = Api::new(Arc::new(Repos::new(root.clone())), Default::default());
        let store = api.repos.store().await.unwrap();
        store
            .writer
            .write("test::chats", |conn| {
                let columns = "id, project_id, folder_id, title, created, updated, state, account_id";
                for (id, account) in [("mine", "me"), ("theirs", "another")] {
                    conn.execute(&format!("INSERT INTO conversations({columns}) VALUES (?1, '_no_project', '', 't', 1, 1, '{{}}', ?2)"), [id, account])?;
                }
                Ok(())
            })
            .await
            .unwrap();
        crate::store::kv::set_doc(store, "workspace_state", "deleted_chat:deleted".into(), json!(1)).await.unwrap();

        let big = big_png();
        let old = put(&root, "_no_project", "mine", "viewed_shot_1.png", &big, 3);
        let today = put(&root, "_no_project", "mine", "viewed_shot_2.png", &big, 0);
        let sent = put(&root, "_no_project", "mine", "1_0_mine.png", &big, 90);
        let sealed = put(&root, "_no_project", "theirs", "viewed_shot_3.png", b"UDF1 not to be read", 90);
        let deleted = put(&root, "_no_project", "deleted", "uefn_window_1.png", b"x", 0);
        let restored = put(&root, "_no_project", "restored", "a.png", b"x", 5);

        let first = pass(&api, Duration::ZERO).await;
        assert_eq!((&first["folders"], &first["pictures"]), (&json!(1), &json!(1)), "{first}");
        assert!(!deleted.exists() && restored.is_file() && sealed.is_file());
        let small = old.with_extension("jpg");
        assert!(!old.exists() && fs::metadata(&small).unwrap().len() < big.len() as u64);
        assert!(older_than(&small, DAY), "the copy keeps its time");
        assert!(fs::read(&today).unwrap() == big && fs::read(&sent).unwrap() == big);
        assert_eq!(pass(&api, Duration::ZERO).await, json!({"folders": 0, "pictures": 0, "freed_bytes": 0}));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_month_starts_when_the_chat_is_first_missed_and_ends_when_it_is_back() {
        let since = json!({"old": 1.0, "back": 1.0});
        let (due, kept) = long_missing(vec!["new".into(), "old".into()], &since, UNKNOWN_KEEP.as_secs_f64() + 2.0);
        assert_eq!(due, ["old"]);
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["new", "old"]);
        assert!(long_missing(vec!["old".into()], &Value::Null, now()).0.is_empty(), "nothing remembered: the month starts now");
    }

    #[tokio::test]
    async fn an_unknown_folder_waits_a_month_and_an_unimported_chat_stays() {
        let root = std::env::temp_dir().join(format!("ducky-unknown-chat-{}", crate::api::uuid4()));
        fs::create_dir_all(&root).unwrap();
        let api = Api::new(Arc::new(Repos::new(root.clone())), Default::default());
        let aged = |path: &Path| {
            let old = SystemTime::now() - DAY * 40;
            // A folder's own time can only be set through a handle Windows opens for folders.
            let mut open = fs::File::options();
            open.read(true);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::custom_flags(open.write(true), 0x0200_0000);
            open.open(path).unwrap().set_modified(old).unwrap();
        };
        let folder = |file: &Path| file.parent().unwrap().parent().unwrap().to_path_buf();
        let old = folder(&put(&root, "Isle_1", "old", "a.png", b"x", 40));
        let fresh = folder(&put(&root, "Isle_1", "fresh", "a.png", b"x", 2));
        let legacy = folder(&put(&root, "Isle_1", "legacy", "a.png", b"x", 40));
        fs::write(legacy.join("conversation.json"), "{}").unwrap();
        for path in [&old, &fresh, &legacy] {
            aged(&path.join("attachments"));
            aged(path);
        }
        assert!(long_unused(&old) && !long_unused(&fresh) && !long_unused(&legacy));
        // Old files, but the chat is missed for the first time: ducky.db may be an older copy.
        assert_eq!(pass(&api, Duration::ZERO).await["folders"], json!(0));
        assert!(old.is_dir());
        let store = api.repos.store().await.unwrap();
        let missed = now() - 31.0 * DAY.as_secs_f64();
        kv::set_doc(store, "cache_docs", UNKNOWN_SINCE.into(), json!({"old": missed, "fresh": missed, "legacy": missed})).await.unwrap();
        assert_eq!(pass(&api, Duration::ZERO).await["folders"], json!(1));
        assert!(!old.exists() && fresh.is_dir() && legacy.is_dir());
        let _ = fs::remove_dir_all(root);
    }
}
