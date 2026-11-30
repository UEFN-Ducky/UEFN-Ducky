//! `chats/folders.py::merge_into_one_list`: duckies, groups and folders an older version
//! stored per island move into the one list, with each chat's own folder (its
//! attachments). Nothing is deleted: folders keep their nesting and their duckies,
//! Archive merges into one, and each island's rows go after the ones already in the
//! list, the open island's first. A island that can't move stays where it is, whole, and
//! is tried again on the next start.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};

use super::moves::chat_folder;
use super::{by_order, failed, is_archive, pystr, sort_order, text, Folder, Sidebar, ARCHIVE, ONE_LIST};
use crate::api::project_paths::project_slug;
use crate::api::settings::load;

/// The accounts merged in this process (`_one_list_done`), behind the lock every merge takes.
fn merged() -> &'static tokio::sync::Mutex<HashSet<String>> {
    static DONE: OnceLock<tokio::sync::Mutex<HashSet<String>>> = OnceLock::new();
    DONE.get_or_init(Default::default)
}

/// Chat folders moved so far, `(to, from)`: put back when a later step fails.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn move_folders(moves: Vec<(PathBuf, PathBuf)>, must_be_free: bool) -> Result<Vec<(PathBuf, PathBuf)>, (String, Vec<(PathBuf, PathBuf)>)> {
    let mut done = Vec::new();
    for (src, dest) in moves {
        if !src.exists() || (!must_be_free && dest.exists()) {
            continue;
        }
        let step = || -> Result<(), String> {
            if dest.exists() {
                let id = dest.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                return Err(format!("Conversation directory already exists: {id}"));
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::rename(&src, &dest).map_err(|e| e.to_string())
        };
        match step() {
            Ok(()) => done.push((dest, src)),
            Err(error) => return Err((error, done)),
        }
    }
    Ok(done)
}

#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn put_back(moved: Vec<(PathBuf, PathBuf)>) {
    for (dest, src) in moved.into_iter().rev() {
        if dest.exists() && !src.exists() {
            if let Some(parent) = src.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(&dest, &src);
        }
    }
}

/// `(the chat's folder on its island, its folder on `target`)`.
fn chat_moves(data_dir: &Path, home: &HashMap<String, String>, ids: &[String], target: &str) -> Vec<(PathBuf, PathBuf)> {
    ids.iter().map(|id| (chat_folder(data_dir, &home[id], id), chat_folder(data_dir, target, id))).collect()
}

/// `_folder_subtree`: these folders and every folder nested in them, parents first;
/// Archive never.
fn folder_subtree(folders: &[Folder], roots: &[String]) -> Vec<Folder> {
    let known = |id: &str| folders.iter().any(|folder| folder.id == id);
    let mut queue: std::collections::VecDeque<String> = roots.iter().filter(|id| known(id) && !is_archive(id)).cloned().collect();
    let (mut out, mut seen): (Vec<Folder>, HashSet<String>) = (Vec::new(), HashSet::new());
    while let Some(id) = queue.pop_front() {
        let Some(folder) = folders.iter().rfind(|folder| folder.id == id) else { continue };
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(folder.clone());
        queue.extend(folders.iter().filter(|child| child.parent_id == id).map(|child| child.id.clone()));
    }
    out
}

/// What [`Sidebar::merge`] reads once.
struct Islands {
    folders: Vec<(String, Vec<Folder>)>,
    chats: Vec<(String, Value)>,
    /// Chat id to the island it is stored on.
    home: HashMap<String, String>,
}

impl Islands {
    fn folders_of(&self, slug: &str) -> &[Folder] {
        self.folders.iter().find(|(one, _)| one == slug).map_or(&[], |(_, rows)| rows.as_slice())
    }

    fn chats_of<'a>(&'a self, slug: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.chats.iter().filter(move |(one, _)| one == slug).map(|(_, chat)| chat)
    }
}

impl Sidebar<'_> {
    /// `merge_into_one_list`, once per process and account; gives how many chats moved.
    pub(super) async fn one_list(&self) -> Result<usize, String> {
        let key = format!("{}|{}", self.api.repos.data_dir().display(), self.who.id);
        if merged().lock().await.contains(&key) {
            return Ok(0);
        }
        let mut done = merged().lock().await;
        if done.contains(&key) {
            return Ok(0);
        }
        let outside = self.chats.rows_outside(self.who.id.clone(), ONE_LIST.into()).await.map_err(failed);
        // A failed island is tried again on the next start, not on the next list.
        let answer = match outside {
            Ok(true) => self.merge().await,
            Ok(false) => Ok(0),
            Err(error) => Err(error),
        };
        done.insert(key);
        answer
    }

    async fn islands(&self) -> Result<Islands, String> {
        let mut islands = Islands { folders: Vec::new(), chats: Vec::new(), home: HashMap::new() };
        for (slug, rows) in self.chats.folders_list_all_projects(self.who.clone()).await.map_err(failed)? {
            islands.folders.push((slug, rows.iter().map(Folder::from).collect()));
        }
        islands.chats = self.chats.conv_list_all_projects(self.who.clone(), false).await.map_err(failed)?;
        islands.home = islands.chats.iter().map(|(slug, chat)| (pystr(&chat["id"]), slug.clone())).collect();
        Ok(islands)
    }

    /// `move_chats_to_project`: duckies and folders (with everything nested in them, each
    /// group's chat and every chat those started) onto `target`, into `dest` (a folder
    /// there, or the top). Checked before any write; a failed write puts the chat folders back.
    pub(super) async fn to_project(&self, chat_ids: &[String], folder_ids: &[String], target: &str, dest: &str) -> Result<(), String> {
        if target.is_empty() {
            return Err("target project is required".into());
        }
        if is_archive(dest) {
            return Err("Cannot move into Archive".into());
        }
        let islands = self.islands().await?;
        let mut moving: Vec<(String, Folder)> = Vec::new();
        for id in folder_ids.iter().filter(|id| !id.is_empty() && !is_archive(id)) {
            let Some((home, rows)) = islands.folders.iter().find(|(_, rows)| rows.iter().any(|folder| folder.id == *id)) else {
                return Err(format!("Unknown folder: {id}"));
            };
            for folder in folder_subtree(rows, std::slice::from_ref(id)) {
                if !moving.iter().any(|(_, seen)| seen.id == folder.id) {
                    moving.push((home.clone(), folder));
                }
            }
        }
        let moving_ids: HashSet<String> = moving.iter().map(|(_, folder)| folder.id.clone()).collect();
        if !dest.is_empty() && moving_ids.contains(dest) {
            return Err("Cannot move a folder into itself".into());
        }
        let there: HashSet<&str> = islands.folders_of(target).iter().map(|folder| folder.id.as_str()).collect();
        if !dest.is_empty() && !there.contains(dest) {
            return Err(format!("Unknown folder: {dest}"));
        }
        if let Some((_, clash)) = moving.iter().find(|(_, folder)| there.contains(folder.id.as_str())) {
            return Err(format!("Target already has folder: {}", clash.id));
        }
        let chat_ids: Vec<&String> = chat_ids.iter().filter(|id| !id.trim().is_empty()).collect();
        if let Some(unknown) = chat_ids.iter().find(|id| !islands.home.contains_key(**id)) {
            return Err(format!("Unknown conversation: {unknown}"));
        }
        let mut wanted: Vec<String> = moving.iter().filter(|(_, folder)| !folder.group_hub_id.is_empty()).map(|(_, folder)| folder.group_hub_id.clone()).collect();
        wanted.extend(islands.chats.iter().filter(|(_, chat)| moving_ids.contains(&text(&chat["folder_id"]))).map(|(_, chat)| pystr(&chat["id"])));
        wanted.extend(chat_ids.into_iter().cloned());
        let mut chats: Vec<String> = Vec::new();
        for id in wanted {
            if !islands.home.contains_key(&id) || chats.contains(&id) {
                continue;
            }
            chats.push(id.clone());
            for child in self.descendants(&id).await? {
                if islands.home.contains_key(&child) && !chats.contains(&child) {
                    chats.push(child);
                }
            }
        }
        // Chats already on the target stay put; a folder already there is not moved again.
        chats.retain(|id| islands.home[id] != target);
        moving.retain(|(home, _)| home != target);
        if chats.is_empty() && moving.is_empty() {
            return Ok(());
        }
        for (_, folder) in moving.iter_mut().filter(|(_, folder)| !moving_ids.contains(&folder.parent_id)) {
            folder.parent_id = dest.to_string();
        }
        let stored_folder = |id: &String| islands.chats.iter().find(|(_, chat)| pystr(&chat["id"]) == *id).map(|(_, chat)| text(&chat["folder_id"])).unwrap_or_default();
        let rows: Vec<(String, String)> = chats.iter().map(|id| {
            let folder = stored_folder(id);
            (id.clone(), if moving_ids.contains(&folder) { folder } else { dest.to_string() })
        }).collect();
        let folders = moving.into_iter().map(|(home, folder)| (home, folder.id, folder.parent_id)).collect();
        self.move_rows(chat_moves(self.api.repos.data_dir(), &islands.home, &chats, target), true, target, folders, rows).await
    }

    async fn merge(&self) -> Result<usize, String> {
        let islands = self.islands().await?;

        let settings = load(self.api).await?;
        let open = settings.get("uefn_project_root");
        let open = if crate::store::pyjson::truthy(open) { pystr(open) } else { String::new() };
        let current = tokio::task::spawn_blocking(move || project_slug(&open)).await.map_err(|e| e.to_string())?;
        let mut sources: Vec<String> = Vec::new();
        let named = std::iter::once(current).chain(islands.folders.iter().map(|(slug, _)| slug.clone())).chain(islands.chats.iter().map(|(slug, _)| slug.clone()));
        for slug in named {
            let has_rows = islands.chats_of(&slug).next().is_some() || islands.folders_of(&slug).iter().any(|folder| !is_archive(&folder.id));
            if slug != ONE_LIST && has_rows && !sources.contains(&slug) {
                sources.push(slug);
            }
        }
        if sources.is_empty() {
            return Ok(0);
        }
        self.folders().await?; // the list's Archive folder is there before archived duckies arrive
        let here: Vec<&Folder> = islands.folders_of(ONE_LIST).iter().filter(|folder| !is_archive(&folder.id)).collect();
        let here_ids: HashSet<&str> = here.iter().map(|folder| folder.id.as_str()).collect();
        let tops = here.iter().filter(|folder| !here_ids.contains(folder.parent_id.as_str())).map(|folder| folder.sort_order);
        let tops = tops.chain(islands.chats_of(ONE_LIST).filter(|chat| text(&chat["folder_id"]).is_empty()).map(|chat| sort_order(&chat["sort_order"])));
        let mut next = tops.fold(-1.0, f64::max) + 1.0;

        let (mut layout_folders, mut layout_chats, mut moved) = (Vec::new(), Vec::new(), 0);
        for slug in &sources {
            let folders: Vec<Folder> = islands.folders_of(slug).iter().filter(|folder| !is_archive(&folder.id)).cloned().collect();
            let ids: HashSet<&str> = folders.iter().map(|folder| folder.id.as_str()).collect();
            let chats: Vec<&Value> = islands.chats_of(slug).collect();
            let archived: Vec<String> = chats.iter().filter(|chat| is_archive(&text(&chat["folder_id"]))).map(|chat| pystr(&chat["id"])).collect();
            let mut top_folders: Vec<&Folder> = folders.iter().filter(|folder| !ids.contains(folder.parent_id.as_str())).collect();
            top_folders.sort_by(|a, b| by_order(a.sort_order, b.sort_order));
            let mut top_chats: Vec<&Value> = chats.iter().copied().filter(|chat| {
                let folder = text(&chat["folder_id"]);
                !is_archive(&folder) && !ids.contains(folder.as_str())
            }).collect();
            top_chats.sort_by(|a, b| by_order(sort_order(&a["sort_order"]), sort_order(&b["sort_order"])));
            let top_folder_ids: Vec<String> = top_folders.iter().map(|folder| folder.id.clone()).collect();
            let top_chat_ids: Vec<String> = top_chats.iter().map(|chat| pystr(&chat["id"])).collect();
            let step = async {
                if !top_chat_ids.is_empty() || !top_folder_ids.is_empty() {
                    self.move_in(&islands, slug, &top_chat_ids, &top_folder_ids).await?;
                }
                if !archived.is_empty() {
                    self.move_archived_in(&islands, &archived).await?;
                }
                Ok::<(), String>(())
            };
            if let Err(error) = step.await {
                eprintln!("could not move the duckies of {slug} into the one list: {error}");
                continue; // that island's rows stay where they are, whole
            }
            let at = |i: usize| next + i as f64;
            layout_folders.extend(top_folder_ids.iter().enumerate().map(|(i, id)| json!({"id": id, "parent_id": "", "sort_order": at(i)})));
            layout_chats.extend(top_chat_ids.iter().enumerate().map(|(i, id)| json!({"id": id, "folder_id": "", "sort_order": at(i)})));
            next += top_folder_ids.len().max(top_chat_ids.len()) as f64;
            moved += chats.len();
        }
        if !layout_folders.is_empty() || !layout_chats.is_empty() {
            self.lay_out(&layout_folders, &layout_chats).await?;
        }
        Ok(moved)
    }

    /// `move_chats_to_project(chats, folders, ONE_LIST, "")` for one island's top rows:
    /// the folders with everything nested in them, the chats in them, each group's chat
    /// and every chat each of those started. Checked before any write; a failed write
    /// puts the chat folders back.
    async fn move_in(&self, islands: &Islands, slug: &str, chat_ids: &[String], folder_ids: &[String]) -> Result<(), String> {
        let mut moving = folder_subtree(islands.folders_of(slug), folder_ids);
        let moving_ids: HashSet<String> = moving.iter().map(|folder| folder.id.clone()).collect();
        let here: HashSet<&str> = islands.folders_of(ONE_LIST).iter().map(|folder| folder.id.as_str()).collect();
        if let Some(clash) = moving.iter().find(|folder| here.contains(folder.id.as_str())) {
            return Err(format!("Target already has folder: {}", clash.id));
        }
        if let Some(unknown) = chat_ids.iter().find(|id| !islands.home.contains_key(*id)) {
            return Err(format!("Unknown conversation: {unknown}"));
        }
        let mut wanted: Vec<String> = moving.iter().filter(|folder| !folder.group_hub_id.is_empty()).map(|folder| folder.group_hub_id.clone()).collect();
        wanted.extend(islands.chats.iter().filter(|(_, chat)| moving_ids.contains(&text(&chat["folder_id"]))).map(|(_, chat)| pystr(&chat["id"])));
        wanted.extend(chat_ids.iter().cloned());
        let mut chats: Vec<String> = Vec::new();
        for id in wanted {
            if !islands.home.contains_key(&id) || chats.contains(&id) {
                continue;
            }
            chats.push(id.clone());
            for child in self.descendants(&id).await? {
                if islands.home.contains_key(&child) && !chats.contains(&child) {
                    chats.push(child);
                }
            }
        }
        chats.retain(|id| islands.home[id] != ONE_LIST);
        for folder in moving.iter_mut().filter(|folder| !moving_ids.contains(&folder.parent_id)) {
            folder.parent_id = String::new();
        }
        let stored_folder = |id: &String| islands.chats.iter().find(|(_, chat)| pystr(&chat["id"]) == *id).map(|(_, chat)| text(&chat["folder_id"])).unwrap_or_default();
        let rows: Vec<(String, String)> = chats.iter().map(|id| {
            let folder = stored_folder(id);
            (id.clone(), if moving_ids.contains(&folder) { folder } else { String::new() })
        }).collect();
        let folders = moving.into_iter().map(|folder| (slug.to_string(), folder.id, folder.parent_id)).collect();
        self.move_rows(chat_moves(self.api.repos.data_dir(), &islands.home, &chats, ONE_LIST), true, ONE_LIST, folders, rows).await
    }

    /// `_move_archived_to_one_list`: archived duckies go to the list's Archive, their
    /// folders too (one already there stays as it is).
    async fn move_archived_in(&self, islands: &Islands, ids: &[String]) -> Result<(), String> {
        let rows = ids.iter().map(|id| (id.clone(), ARCHIVE.to_string())).collect();
        self.move_rows(chat_moves(self.api.repos.data_dir(), &islands.home, ids, ONE_LIST), false, ONE_LIST, Vec::new(), rows).await
    }

    /// The chat folders first, then the rows in one transaction; a failure puts the
    /// folders back.
    async fn move_rows(&self, disk: Vec<(PathBuf, PathBuf)>, must_be_free: bool, target: &str, folders: Vec<(String, String, String)>, chats: Vec<(String, String)>) -> Result<(), String> {
        let moved = match tokio::task::spawn_blocking(move || move_folders(disk, must_be_free)).await.map_err(|e| e.to_string())? {
            Ok(moved) => moved,
            Err((error, moved)) => {
                let _ = tokio::task::spawn_blocking(move || put_back(moved)).await;
                return Err(error);
            }
        };
        let stored = self.chats.move_to_project(self.who.id.clone(), target.into(), folders, chats).await.map_err(failed);
        if stored.is_err() {
            let _ = tokio::task::spawn_blocking(move || put_back(moved)).await;
        }
        stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, parent: &str) -> Folder {
        Folder { id: id.into(), name: id.into(), parent_id: parent.into(), sort_order: 0.0, group_hub_id: String::new() }
    }

    #[test]
    fn a_folder_moves_with_everything_nested_in_it() {
        let folders = [folder("a", ""), folder("b", "a"), folder("c", "b"), folder("d", ""), folder(ARCHIVE, "")];
        let ids = |rows: Vec<Folder>| rows.into_iter().map(|folder| folder.id).collect::<Vec<_>>();
        assert_eq!(ids(folder_subtree(&folders, &["a".into()])), ["a", "b", "c"]);
        assert_eq!(ids(folder_subtree(&folders, &["archive".into(), "zz".into(), "d".into()])), ["d"]);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_taken_folder_stops_the_move_and_the_moved_ones_go_back() {
        let root = std::env::temp_dir().join(format!("ducky-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (island, list) = (root.join("island"), root.join("list"));
        for id in ["one", "two"] {
            std::fs::create_dir_all(island.join(id)).unwrap();
        }
        std::fs::create_dir_all(list.join("two")).unwrap();
        let moves = vec![(island.join("one"), list.join("one")), (island.join("two"), list.join("two"))];
        let (error, moved) = move_folders(moves.clone(), true).unwrap_err();
        assert_eq!(error, "Conversation directory already exists: two");
        assert!(list.join("one").exists() && !island.join("one").exists());
        put_back(moved);
        assert!(island.join("one").exists() && !list.join("one").exists());
        // An archived chat whose folder is already in the list keeps both and moves on.
        assert_eq!(move_folders(moves, false).unwrap().len(), 1);
        assert!(list.join("one").exists() && island.join("two").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
