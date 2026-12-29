//! The tab's data: volumes and their backups, storage and its cleanup, clearing a project; where
//! the data lives, the VM disk's size, fast folder sync and moving a project.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::health_watch;
use crate::sandbox::inventory::{Inventory, Row};
use crate::sandbox::panel::{arg, asking_chat, local_only, no_engine, pick, refusal, rows_generation, stale_rows, unsupported};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_volumes",
    "sandbox_volume_remove",
    "sandbox_delete_volumes",
    "sandbox_volume_attach",
    "sandbox_volume_detach",
    "sandbox_clear",
    "sandbox_storage_usage",
    "sandbox_storage_preview",
    "sandbox_storage_apply",
    "sandbox_backup",
    "sandbox_backups",
    "sandbox_backup_schedule",
    "sandbox_restore",
    "sandbox_restore_copy",
    "sandbox_volume_cutover",
    "sandbox_place",
    "sandbox_vm_disk",
    "sandbox_sync",
    "sandbox_project_move",
];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::{backup_schedule, file_sync, inventory, place, vm_disk, vm_move};
    match name {
        "sandbox_backup_schedule" => backup_schedule::tab(api, name, args).await,
        "sandbox_restore" => backup::tab(api, name, args).await,
        "sandbox_place" => place::tab(api, name, args).await,
        "sandbox_vm_disk" => vm_disk::tab(api, name, args).await,
        "sandbox_sync" => file_sync::tab(api, name, args).await,
        "sandbox_project_move" => vm_move::tab(api, name, args).await,
        "sandbox_volumes" | "sandbox_volume_remove" | "sandbox_delete_volumes" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || volumes_answer(name, &args, inv.as_deref()))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        // The Volumes page's Attach / Detach: the agent tools' own code (`tools::tab_volume_action`).
        "sandbox_volume_attach" | "sandbox_volume_detach" => volume_attach_answer(name, args).await,
        "sandbox_clear" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || {
                use crate::sandbox::{containers, paths, vm};
                let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                let ids: Vec<String> = args.get("row_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                clear_rows(&rows, &asking_chat(&args), &ids, args.get("generation").and_then(Value::as_u64), rows_generation(inv.as_deref()), |chat, project| {
                    let root = match paths::sandbox_dir(chat, false) {
                        Ok(dir) => dir,
                        Err(error) => return refusal("invalid", error, None),
                    };
                    // The one volume store: the one `with_live` hands over.
                    containers::with_live(chat, project, &root, |ctx| vm::stacks::clear_live(chat, ctx.volumes, now)).unwrap_or_else(|_| no_engine())
                })
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        "sandbox_storage_usage" => tokio::task::spawn_blocking(|| {
            use crate::sandbox::{image_archive, storage};
            let measure = || {
                let data = crate::app_data_dir();
                let cache = storage::usage_cache_path();
                // A running engine is measured; no engine or a sleeping one answers the cached figures. Never started.
                let inv = match storage::production_disk() {
                    Some(disk) => storage::inventory(&disk, &cache, None),
                    None => storage::inventory(&CachedOnly, &cache, None),
                };
                let backups = crate::sandbox::paths::dir_size(&data.join(crate::cli::BACKUPS_DIR), BACKUP_FILES);
                let mut out = storage_usage_answer(inv, Some(backups), image_archive::disk_space(&data));
                // The languages lie on this PC, beside the VM's disk.
                out["usage"]["runtimes_mb"] = json!(crate::sandbox::runtimes::shelf::total_bytes() / MIB);
                out
            };
            let cached = || storage::inventory(&CachedOnly, &storage::usage_cache_path(), None);
            match STORAGE_USAGE.answer(storage_wait(cached().is_some()), measure) {
                Some(fresh) => fresh,
                // Still measuring: the figures last written to the cache, said to be old.
                None => stale(storage_usage_answer(cached(), last_backups(STORAGE_USAGE.last()), image_archive::disk_space(&crate::app_data_dir()))),
            }
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        // Podman and the resources index block: off the async threads.
        "sandbox_storage_preview" => tokio::task::spawn_blocking(move || match STORAGE_PREVIEW.answer(storage_wait(STORAGE_PREVIEW.last().is_some()), move || storage_live(name, &args)) {
            Some(fresh) => fresh,
            None => last_preview(STORAGE_PREVIEW.last(), &STORAGE_PREVIEWS),
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        "sandbox_storage_apply" => tokio::task::spawn_blocking(move || {
            let done = storage_live(name, &args);
            // What was measured before this cleanup is not how it is now.
            STORAGE_USAGE.forget();
            STORAGE_PREVIEW.forget();
            done
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        "sandbox_backup" | "sandbox_backups" | "sandbox_restore_copy" | "sandbox_volume_cutover" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || backups_live(name, &args, inv.as_deref()))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        _ => unsupported(name),
    }
}

/// `sandbox_clear(row_ids, generation)`: after the generation check, `clear` runs once per
/// (chat, project) the named rows belong to. The chat is the row's owner in the inventory;
/// an asking chat that isn't it is refused. Named volumes are kept and listed by `clear`.
fn clear_rows(rows: &[Row], asking: &str, ids: &[String], seen: Option<u64>, current: u64, mut clear: impl FnMut(&str, &str) -> Value) -> Value {
    if seen != Some(current) {
        return stale_rows();
    }
    let mut targets: Vec<(String, String)> = Vec::new();
    for id in ids {
        let Some(row) = rows.iter().find(|r| r.id == *id) else {
            return refusal("not_found", format!("No row '{id}' in the Sandbox tab; nothing was removed."), None);
        };
        if !asking.is_empty() && row.owner_chat != asking {
            return refusal("forbidden", "That project belongs to another chat; nothing was removed.".into(), None);
        }
        let project = serde_json::from_str::<Value>(&row.detail).ok().and_then(|d| d["project"].as_str().map(String::from)).filter(|p| !p.is_empty()).unwrap_or_else(|| row.name.clone());
        let target = (row.owner_chat.clone(), project);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let cleared: Vec<Value> = targets.iter().map(|(chat, project)| json!({"chat": chat, "project": project, "result": clear(chat, project)})).collect();
    json!({"ok": true, "cleared": cleared})
}

// ── the Volumes page: list, remove, the rows' delete ──────────────────────────────────

use crate::sandbox::volumes::{EngineVolume, Volume, VolumeEngine, Volumes};

/// The page's `generation`: changes whenever any listed volume is re-attached, changed, added
/// or removed, so a click made on an older list is refused. A digest of the listed volumes
/// (engine name, generation, revision; in any order), never a sum: a sum went down when one
/// volume was removed and up when another was made, so an old page's number came back and a
/// stale confirmation deleted a store. 53 bits, so the page's JavaScript reads it exactly; an
/// empty list is 0.
fn volumes_generation(vols: &[Volume]) -> u64 {
    use sha2::{Digest, Sha256};
    if vols.is_empty() {
        return 0;
    }
    let mut rows: Vec<(&str, u64, u64)> = vols.iter().map(|v| (v.engine.as_str(), v.generation, v.revision)).collect();
    rows.sort_unstable();
    let mut hash = Sha256::new();
    for (engine, generation, revision) in rows {
        hash.update(engine.as_bytes());
        hash.update([0]);
        hash.update(generation.to_le_bytes());
        hash.update(revision.to_le_bytes());
    }
    let digest = hash.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    // Never 0: that is the empty page's number.
    (u64::from_le_bytes(first) & ((1u64 << 53) - 1)).max(1)
}

fn listed(store: &Volumes, chats: &[String]) -> Vec<Volume> {
    chats.iter().flat_map(|chat| store.list(chat)).collect()
}

/// The chats the Volumes page lists, and so the set its `generation` sums: the asking one,
/// else every chat with a row plus every chat whose only trace is kept data (`kept`: a cleared
/// chat has no rows, and its volumes must stay on the page to be removed). The backup,
/// restore and cutover checks use the same set, or a page with a cleared chat's volume on it
/// sent a generation they never computed and every click was refused as stale.
fn page_chats(asking: &str, rows: &[Row], kept: impl FnOnce() -> Vec<String>) -> Vec<String> {
    let mut chats: Vec<String> = if asking.is_empty() {
        rows.iter().map(|r| r.owner_chat.clone()).chain(kept()).filter(|c| !c.is_empty()).collect()
    } else {
        vec![asking.to_string()]
    };
    chats.sort();
    chats.dedup();
    chats
}

/// One `VolumeInfo` as `VolumesPage.tsx` reads it. `identity` is the volume's own name: the
/// word a person types to remove it.
fn volume_info(v: &Volume) -> Value {
    json!({
        "id": v.engine,
        "name": v.key.name,
        "identity": v.key.name,
        // `known` false: found in the engine with no record; its owner is read from its label or name.
        "owner": {"project": v.key.project, "conv_id": v.key.chat, "chat_exists": v.state != crate::sandbox::volumes::State::Retained, "known": !v.found},
        "mounts": v.mounts.iter().map(|m| json!({"row_id": m, "name": m, "writing": true})).collect::<Vec<_>>(),
        "retained": v.state == crate::sandbox::volumes::State::Retained,
        // null: not measured yet, never "0 MB".
        "size_mb": v.size.map(|bytes| bytes / (1024 * 1024)),
        // `verified` null: listing never re-hashes; `sandbox_backups` verifies each one.
        "latest_backup": backups_of(&backups_dir(&v.key.chat), &v.engine).first().map(|(_, m)| json!({"id": backup_id(m), "created": m.created, "size_mb": m.archive_bytes / (1024 * 1024), "verified": null})),
        "last_used": v.last_used,
        "references": v.dependents.iter().collect::<Vec<_>>(),
        // Other stacks' services and lone containers of the same chat that mount it too.
        "attached_to": crate::sandbox::volumes::attach::attached_rows(v),
    })
}

/// `sandbox_volume_attach(volume, target, mode, chat_id, path)` / `sandbox_volume_detach(volume,
/// target, chat_id)`: for `chat_id`, else for the listed volume's own chat (the person at this
/// PC acts for its owner). Only that chat's volumes and targets; data is never deleted.
async fn volume_attach_answer(name: &str, args: Fields) -> Value {
    let volume = pick(&args, "volume");
    let mut chat = asking_chat(&args);
    if chat.is_empty() {
        let id = volume.clone();
        chat = tokio::task::spawn_blocking(move || crate::sandbox::containers::volume_owner(&id)).await.ok().flatten().unwrap_or_default();
    }
    if chat.is_empty() {
        return refusal("not_found", format!("No volume '{volume}' in the Sandbox tab; nothing was changed."), None);
    }
    let page = json!({"volume": volume, "target": pick(&args, "target"), "mode": pick(&args, "mode"), "path": pick(&args, "path")});
    crate::sandbox::tools::tab_volume_action(&chat, name == "sandbox_volume_attach", page).await
}

/// `sandbox_volumes()`: `VolumesInventory` plus the `generation` later clicks send back.
fn volumes_page(store: &Volumes, chats: &[String], online: bool, now: u64) -> Value {
    let vols = listed(store, chats);
    json!({"ok": true, "generation": volumes_generation(&vols), "online": online, "at": now, "volumes": vols.iter().map(volume_info).collect::<Vec<_>>(), "binds": []})
}

fn stale_volumes() -> Value {
    stale_volumes_for("deleted", "remove")
}

/// The stale answer in the action's own words (a restore said "nothing was deleted … then remove").
fn stale_volumes_for(done: &str, verb: &str) -> Value {
    refusal("stale_generation", format!("The volumes changed since the page loaded; nothing was {done}."), Some(&format!("Look at the Volumes page again, then {verb}.")))
}

/// The two-step delete, as the person at this PC. A mounted volume is refused with its users named.
fn delete_volume(store: &Volumes, engine: &dyn VolumeEngine, v: &Volume, now: u64) -> Result<(), String> {
    use crate::sandbox::volumes::Actor;
    let confirmation = store.request_delete(Actor::LocalPerson, &v.key.chat, &v.key.project, &v.key.name, now)?;
    store.confirm_delete(Actor::LocalPerson, &v.key.chat, &confirmation.token, engine, now)
}

/// `sandbox_volume_remove(volume_id, identity, generation)`: `identity` must be the volume's
/// own name and `generation` the page's current one, or nothing is deleted.
fn remove_volume(store: &Volumes, engine: &dyn VolumeEngine, chats: &[String], args: &Fields, now: u64) -> Value {
    let vols = listed(store, chats);
    if args.get("generation").and_then(Value::as_u64) != Some(volumes_generation(&vols)) {
        return stale_volumes();
    }
    let id = arg(args, "volume_id");
    let Some(v) = vols.iter().find(|v| v.engine == id) else {
        return refusal("not_found", format!("No volume '{id}' in the Sandbox tab."), None);
    };
    if arg(args, "identity") != v.key.name {
        return refusal("invalid", format!("Type the volume's name, {}, to remove it; nothing was deleted.", v.key.name), None);
    }
    match delete_volume(store, engine, v, now) {
        Ok(()) => json!({"ok": true, "deleted": [v.key.name]}),
        Err(error) => refusal("conflict", format!("{}: {error}", v.key.name), None),
    }
}

/// `sandbox_delete_volumes(row_ids, generation)`: every named volume of the rows' projects
/// (`(chat, project)` each); the first refusal stops the rest and is named.
fn delete_row_volumes(store: &Volumes, engine: &dyn VolumeEngine, chats: &[String], rows: &[(String, String)], generation: Option<u64>, now: u64) -> Value {
    let vols = listed(store, chats);
    if generation != Some(volumes_generation(&vols)) {
        return stale_volumes();
    }
    let mut deleted = Vec::new();
    for v in vols.iter().filter(|v| rows.iter().any(|(chat, project)| v.key.chat == *chat && v.key.project == *project)) {
        if let Err(error) = delete_volume(store, engine, v, now) {
            let mut out = refusal("conflict", format!("{}: {error}; the volumes after it were kept.", v.key.name), None);
            out["deleted"] = json!(deleted);
            return out;
        }
        deleted.push(v.key.name.clone());
    }
    json!({"ok": true, "deleted": deleted})
}

// ── volume backups: make, list, restore to a copy, cutover ──

use crate::sandbox::backup::{self, Manifest, VolumeIo};

/// Ducky's own backups folder for `chat`, outside every sandbox.
// ponytail: defined here; move to backup.rs or paths.rs when another caller needs it.
pub(crate) fn backups_dir(chat: &str) -> PathBuf {
    crate::app_data_dir().join("sandbox-backups").join(chat)
}

pub(crate) fn backup_id(m: &Manifest) -> String {
    m.archive.strip_suffix(".tar").unwrap_or(&m.archive).to_string()
}

/// Every backup in `dir` (their manifests), unordered.
#[allow(clippy::disallowed_methods)] // sync: the backup arms run inside spawn_blocking
pub(crate) fn all_backups(dir: &Path) -> Vec<(PathBuf, Manifest)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".manifest.json"))
        .filter_map(|p| Some((p.clone(), serde_json::from_slice::<Manifest>(&std::fs::read(&p).ok()?).ok()?)))
        .collect()
}

/// `engine`'s backups in `dir` (their manifests), newest first.
fn backups_of(dir: &Path, engine: &str) -> Vec<(PathBuf, Manifest)> {
    let mut out: Vec<(PathBuf, Manifest)> = all_backups(dir).into_iter().filter(|(_, m)| m.source.engine == engine).collect();
    out.sort_by(|a, b| b.1.created.cmp(&a.1.created).then(b.0.cmp(&a.0)));
    out
}

/// A settled job as `VolumeJob` reads it.
fn settled(id: &str, action: &str, now: u64, result: Result<Value, String>) -> Value {
    let mut job = json!({"id": id, "action": action, "started": now, "ended": now});
    match result {
        Ok(extra) => {
            job["state"] = "done".into();
            if let (Some(job), Some(extra)) = (job.as_object_mut(), extra.as_object()) {
                job.extend(extra.clone());
            }
        }
        Err(error) => {
            job["state"] = "failed".into();
            job["error"] = error.into();
        }
    }
    json!({"ok": true, "job": job})
}

/// `sandbox_job(job_id)` for a backup: `sandbox_backup` answers its job settled (id
/// `<volume>-<time>-<tag>`, [`new_backup_id`]) and writes no journal entry, so the id is found again
/// from the manifest in the asking chat's backups folder (every chat's when none is named).
#[allow(clippy::disallowed_methods)] // sync: the jobs arm runs inside spawn_blocking
pub(super) fn backup_job(args: &Fields, root: &Path) -> Option<Value> {
    let plain = |s: &str| !s.is_empty() && !s.contains(['/', '\\']) && !s.contains("..");
    let id = pick(args, "job_id").trim().to_string();
    let chat = asking_chat(args);
    if !plain(&id) || !(chat.is_empty() || plain(&chat)) {
        return None;
    }
    let dirs: Vec<PathBuf> = if chat.is_empty() { std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect() } else { vec![root.join(&chat)] };
    let (path, m) = dirs
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()))
        .filter(|p| p.to_string_lossy().ends_with(".manifest.json"))
        .filter_map(|p| Some((p.clone(), serde_json::from_slice::<Manifest>(&std::fs::read(&p).ok()?).ok()?)))
        .find(|(_, m)| backup_id(m) == id)?;
    let check = backup::verify(&path, &backup::Limits::default()).map(|_| json!({"integrity": "pass", "row_id": m.source.engine})).map_err(|e| e.to_string());
    Some(settled(&id, "backup", m.created, check))
}

fn find_volume<'a>(vols: &'a [Volume], id: &str) -> Result<&'a Volume, Value> {
    vols.iter().find(|v| v.engine == id).ok_or_else(|| refusal("not_found", format!("No volume '{id}' in the Sandbox tab."), None))
}

/// `<volume>-<seconds>-<tag>`: the tag is the volume's own engine name hashed, so volumes of one
/// name in two chats (or two projects) backed up in the same second never share an id. The tab
/// restores by the id alone, and a shared one restored the other chat's data.
pub(crate) fn new_backup_id(v: &Volume, now: u64) -> String {
    use sha2::{Digest, Sha256};
    let name: String = v.key.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let tag: String = Sha256::digest(v.engine.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{name}-{now}-{tag}")
}

/// `sandbox_backup(row_id, label)`: `preflight` (writers must be stopped) then `export_volume`
/// into the owner's backups folder, then `verify`. The owner is the volume's own, from the
/// store. `protected` (the label `protected`) is written into the manifest. A volume whose
/// size nobody could measure is still backed up (a full disk stops it and leaves nothing
/// behind); the job says the room was not checked.
#[allow(clippy::too_many_arguments)]
fn backup_answer(io: &dyn VolumeIo, vols: &[Volume], volume_id: &str, protected: bool, dir_of: &dyn Fn(&str) -> PathBuf, free_bytes: u64, forbidden: &[PathBuf], now: u64) -> Value {
    use backup::{Consistency, Limits, Source};
    let v = match find_volume(vols, volume_id) {
        Ok(v) => v,
        Err(refused) => return refused,
    };
    let id = new_backup_id(v, now);
    let source = Source { chat: v.key.chat.clone(), project: v.key.project.clone(), name: v.key.name.clone(), engine: v.engine.clone() };
    let dir = dir_of(&v.key.chat);
    // The disk watch waits for room and stops it before the disk is full; a test has no disks.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held = if cfg!(test) {
        None
    } else {
        let end = Arc::clone(&stop);
        match health_watch::big_job("backup", &v.key.name, Box::new(move |_| end.store(true, std::sync::atomic::Ordering::SeqCst)), Box::new(|| {})) {
            Ok(held) => Some(held),
            Err(no) => return no,
        }
    };
    let made = backup::preflight(io, &source, v.size.unwrap_or(0), free_bytes, &dir, forbidden, Consistency::WritersStopped)
        .and_then(|mut pf| {
            pf.protected = protected;
            backup::export_volume(io, &pf, &id, now, &Limits::default(), &mut |_| held.iter().for_each(health_watch::Running::beat), &stop)
        })
        .and_then(|made| backup::verify(&made.manifest_path, &Limits::default()))
        .map(|made| json!({"integrity": "pass", "backup": made.summary()}))
        .map_err(|why| if held.as_ref().is_some_and(health_watch::Running::stopped) { "The disk is nearly full, so the backup was stopped; nothing half-made is kept.".to_string() } else { why });
    let mut answer = settled(&id, "backup", now, made);
    if v.size.is_none() {
        answer["job"]["note"] = format!("{}'s size couldn't be measured, so the free space wasn't checked first.", v.key.name).into();
    }
    answer
}

/// `sandbox_backups(row_id, cursor)`: `SandboxPage<SandboxBackup>`, newest first, each one
/// re-checked with `verify` (`verified` false names a damaged or missing archive). A volume
/// the store no longer lists (Ducky's VM was removed, and its records with it) is read from the
/// asking `chats`' own backups folders on disk: a protected backup outlives the VM. A running
/// backend may still believe in an engine another process removed, so this never asks it.
fn backups_answer(vols: &[Volume], chats: &[String], volume_id: &str, cursor: &str, dir_of: &dyn Fn(&str) -> PathBuf) -> Value {
    let dirs: Vec<PathBuf> = match find_volume(vols, volume_id) {
        Ok(v) => vec![dir_of(&v.key.chat)],
        Err(_) if !chats.is_empty() => chats.iter().map(|chat| dir_of(chat)).collect(),
        Err(refused) => return refused,
    };
    let mut all: Vec<(PathBuf, Manifest)> = dirs.iter().flat_map(|dir| backups_of(dir, volume_id)).collect();
    all.sort_by(|a, b| b.1.created.cmp(&a.1.created).then(b.0.cmp(&a.0)));
    let from = cursor.parse::<usize>().unwrap_or(0).min(all.len());
    let to = (from + 50).min(all.len());
    let items: Vec<Value> = all[from..to]
        .iter()
        .map(|(path, m)| {
            let check = backup::verify(path, &backup::Limits::default());
            let label = if m.protected { json!("protected") } else { Value::Null };
            json!({"id": backup_id(m), "row_id": volume_id, "created": m.created, "size_mb": m.archive_bytes / (1024 * 1024), "label": label, "protected": m.protected, "scheduled": m.scheduled, "verified": check.is_ok(), "error": check.err()})
        })
        .collect();
    json!({"ok": true, "items": items, "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `sandbox_restore_copy(backup_id, target_project, generation)`: `restore_copy` into a NEW
/// volume, read back and compared; the source and the backup are never written. The owner
/// is the backup's source chat, from its manifest. The verified copy is registered in
/// `store` (`Volumes::register_restored`), so a later cutover finds it, also after a restart.
#[allow(clippy::too_many_arguments)]
fn restore_answer(io: &dyn VolumeIo, store: &Volumes, vols: &[Volume], args: &Fields, current: u64, dir_of: &dyn Fn(&str) -> PathBuf, now: u64) -> Value {
    if args.get("generation").and_then(Value::as_u64) != Some(current) {
        return stale_volumes_for("restored", "restore");
    }
    let wanted = pick(args, "backup_id");
    // The listed volumes' chats and the asking chat: a removed VM's volumes are listed no more,
    // and their protected backups still restore. Only each chat's own folder, its own backups.
    let asking = asking_chat(args);
    let mut chats: Vec<&str> = vols.iter().map(|v| v.key.chat.as_str()).chain(Some(asking.as_str()).filter(|c| !c.is_empty())).collect();
    chats.sort();
    chats.dedup();
    // Backups made before [`new_backup_id`] are named `<volume>-<seconds>`: two chats that backed
    // up in the same second share one. The asking chat's own is meant; with no asking chat
    // nothing says which, so neither is restored.
    let mut found: Vec<(PathBuf, Manifest)> = chats.iter().filter_map(|chat| all_backups(&dir_of(chat)).into_iter().find(|(_, m)| backup_id(m) == wanted && m.source.chat == *chat)).collect();
    let own = found.iter().position(|(_, m)| m.source.chat == asking);
    if own.is_none() && found.len() > 1 {
        return refusal("conflict", format!("Two chats have a backup named '{wanted}', so nothing was restored. Ask for the restore in the chat that made it."), None);
    }
    if found.is_empty() {
        return refusal("not_found", format!("No backup '{wanted}' in the Sandbox tab."), None);
    }
    let (manifest_path, manifest) = found.swap_remove(own.unwrap_or(0));
    let src = &manifest.source;
    let project = Some(pick(args, "target_project")).filter(|p| !p.trim().is_empty()).unwrap_or_else(|| src.project.clone());
    let source = vols.iter().find(|v| v.engine == src.engine);
    // Into another project: the very volume that project's stack mounts under the same name,
    // only while it is new, so its stack reads the restored data. Into the source's own
    // project: a copy beside it, for the cutover.
    let into_other = project != src.project;
    let copy = if into_other {
        crate::sandbox::volumes::engine_name(&crate::sandbox::volumes::VolumeKey { chat: src.chat.clone(), project: project.clone(), name: src.name.clone() })
    } else {
        format!("{}-copy-{now}", src.engine)
    };
    // The source volume's OWN generation (not the page's sum): what `register_restored` records.
    let source_generation = source.map_or(0, |v| v.generation);
    let kind = source.map_or(crate::sandbox::volumes::Kind::Volume, |v| v.kind);
    // Ownership is the backup's own: its chat and project. Only the asking chat's volumes are
    // listed (`job_chats`), so another chat's backup is never found above.
    let restored = backup::restore_copy(io, &manifest_path, &src.chat, &src.project, &copy, &backup::Limits::default(), &std::sync::atomic::AtomicBool::new(false));
    let result = restored.and_then(|r| {
        let recorded = if into_other {
            store.declare(&src.chat, &project, kind, &json!({ src.name.as_str(): null }), now).map(|_| ())
        } else {
            store.register_restored(&r.engine, &src.engine, &src.chat, &project, source_generation, now)
        };
        match recorded {
            Ok(()) => Ok(json!({"integrity": "pass", "copy_id": r.engine, "project": project, "entries": r.entries})),
            Err(error) => {
                // A copy the store doesn't know could never be switched to or listed: take it back.
                let _ = io.remove(&r.engine);
                Err(format!("The copy was restored but could not be recorded, so it was removed: {error}"))
            }
        }
    });
    settled(&format!("restore-{wanted}"), "restore", now, result)
}

/// `sandbox_volume_cutover(volume_id, copy_id, generation)`: after the page's generation
/// check, `apply(volume, copy_id)` switches the declared volume (production:
/// `Volumes::cut_over` with the volume's OWN generation). `copy_id` is a registered restored
/// copy, or the rollback volume to switch back. Its refusal (live mount, stale generation,
/// unregistered or foreign copy) is the error text, unchanged; the prior volume is kept.
fn cutover_answer(vols: &[Volume], args: &Fields, current: u64, apply: impl FnOnce(&Volume, &str) -> Result<(), String>) -> Value {
    if args.get("generation").and_then(Value::as_u64) != Some(current) {
        return stale_volumes_for("switched", "switch");
    }
    let v = match find_volume(vols, &pick(args, "volume_id")) {
        Ok(v) => v,
        Err(refused) => return refused,
    };
    let copy_id = pick(args, "copy_id");
    match apply(v, &copy_id) {
        Ok(()) => json!({"ok": true, "cutover": {"service": v.key.name, "prior": v.engine, "restored": copy_id}}),
        Err(error) => refusal("conflict", error, None),
    }
}

/// Podman in `machine` as `backup::VolumeIo`; `None` when its engine doesn't run (nothing woken).
pub(crate) fn podman_io(machine: &crate::sandbox::vm::Machine) -> Option<backup::PodmanIo> {
    use crate::sandbox::vm::engine::{self, Paths};
    let e = engine::started_of(machine)?;
    let (os, name, which) = (e.os(), e.machine().to_string(), machine.clone());
    Some(backup::PodmanIo { podman: Box::new(move |args: &[&str]| engine::podman(os, &Paths::of(&which), &name).command(args)) })
}

fn backups_live(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{containers, image_archive, paths};
    let rows: Vec<Row> = inv.map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
    // The Volumes page's own chats, so the generation it showed is the one checked here.
    let chats = page_chats(&asking_chat(args), &rows, containers::volume_owners);
    let Some(first) = chats.first().cloned() else { return refusal("not_found", "No sandbox volumes on this PC.".into(), None) };
    let root = match paths::sandbox_dir(&first, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // The one store: the one `with_live` hands over.
    let answer = containers::with_live(&first, &first, &root, |ctx| {
        let vols = listed(ctx.volumes, &chats);
        if name == "sandbox_backups" {
            return backups_answer(&vols, &chats, &pick(args, "row_id"), &pick(args, "cursor"), &backups_dir);
        }
        if name == "sandbox_volume_cutover" {
            // The index only: no engine call. `builtin` is only reached by a local caller.
            return local_only(true, "switch a volume to a restored copy", || {
                cutover_answer(&vols, args, volumes_generation(&vols), |v, copy| ctx.volumes.cut_over(&v.engine, copy, v.generation))
            });
        }
        if crate::sandbox::vm::engine::every_started().is_empty() {
            return no_engine();
        }
        // The page lists the volumes of every machine; each call goes to the one that has it.
        let io = backup::MachineIo(podman_io);
        if name == "sandbox_backup" {
            let row = pick(args, "row_id");
            // A volume nobody has looked at yet has no size: measured now, so the room check counts it.
            let vols = if vols.iter().any(|v| v.engine == row && v.size.is_none()) {
                crate::sandbox::storage::measure_sizes_into(ctx.volumes);
                listed(ctx.volumes, &chats)
            } else {
                vols
            };
            let chat = vols.iter().find(|v| v.engine == row).map_or(first.clone(), |v| v.key.chat.clone());
            let dir = backups_dir(&chat);
            // The page's one word for it (the tab sends none): a protected backup.
            let protected = pick(args, "label").trim().eq_ignore_ascii_case("protected");
            let begun = std::time::Instant::now();
            let out = backup_answer(&io, &vols, &row, protected, &backups_dir, image_archive::disk_free(&dir), &[paths::root()], now);
            let name = vols.iter().find(|v| v.engine == row).map_or(row.as_str(), |v| v.key.name.as_str());
            crate::sandbox::notices::long_job(&chat, "backup", &format!("Backup of {name}"), begun.elapsed().as_secs_f64(), out["job"]["error"].as_str());
            return out;
        }
        restore_answer(&io, ctx.volumes, &vols, args, volumes_generation(&vols), &backups_dir, now)
    });
    answer.unwrap_or_else(|error| refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")))
}

// ── the Storage page: usage, cleanup preview and apply ──

use crate::sandbox::storage::{self, Disk};

/// A `storage::Disk` that is never ready: `storage::inventory` then answers the last
/// measured figures from its cache and nothing reaches (or wakes) the engine.
struct CachedOnly;

impl Disk for CachedOnly {
    fn engine_id(&self) -> String {
        String::new()
    }
    fn state(&self) -> crate::sandbox::vm::EngineState {
        crate::sandbox::vm::EngineState::Sleeping
    }
    fn ducky_machine(&self) -> bool {
        false
    }
    fn items(&self, _: usize) -> crate::sandbox::vm::VmResult<Vec<storage::Item>> {
        Err(crate::sandbox::vm::VmError::Unavailable { op: "storage items" })
    }
    fn usage(&self) -> storage::Usage {
        storage::Usage::default()
    }
    fn remove(&self, _: &storage::Item) -> crate::sandbox::vm::VmResult<()> {
        Err(crate::sandbox::vm::VmError::Unavailable { op: "storage remove" })
    }
}

const MIB: u64 = 1024 * 1024;

/// `sandbox_storage_usage`: `StorageUsage` from the last measured inventory (`live` false
/// when read from the cache) and this PC's free space. A figure never measured is 0 and
/// named in `unknown`. `backups` is the size of their folder on this PC: the engine lists none,
/// so the inventory's own sum is 0 whatever is there.
fn storage_usage_answer(inv: Option<storage::Inventory>, backups: Option<u64>, (host_free, host_total): (u64, u64)) -> Value {
    let mut unknown: Vec<&str> = Vec::new();
    let mut mb = |name: &'static str, bytes: Option<u64>| match bytes {
        Some(b) => b / MIB,
        None => {
            unknown.push(name);
            0
        }
    };
    let i = inv.clone();
    let get = |f: fn(&storage::Inventory) -> Option<u64>| i.as_ref().and_then(f);
    let layers = get(|i| Some(i.private_layers? + i.shared_layers?));
    let cache = get(|i| Some(i.build_cache? + i.artifacts?));
    let usage = json!({
        "host_free_mb": if host_free == u64::MAX { mb("host_free_mb", None) } else { host_free / MIB },
        "host_total_mb": if host_total == u64::MAX { mb("host_total_mb", None) } else { host_total / MIB },
        // What the VM's disk takes on this PC now, not its ceiling (`usage.allocation`).
        "vm_allocated_mb": get(|i| i.usage.host).map(|b| b / MIB),
        "active_data_mb": mb("active_data_mb", get(|i| i.volumes)),
        "image_layers_mb": mb("image_layers_mb", layers),
        "shared_layers_mb": mb("shared_layers_mb", get(|i| i.shared_layers)),
        "cache_mb": mb("cache_mb", cache),
        "backups_mb": mb("backups_mb", backups),
    });
    let live = inv.as_ref().is_some_and(|i| i.live);
    let note = match &inv {
        None => Some("Ducky's VM hasn't been measured yet; sizes appear once it runs.".to_string()),
        Some(i) if !i.live => Some(format!("Measured {} s ago; the VM isn't woken to measure again.", (crate::sandbox::compose_preview::now_secs() as f64 - i.at).max(0.0).round())),
        _ => None,
    };
    json!({"ok": true, "usage": usage, "live": live, "measured_at": inv.as_ref().map(|i| i.at), "unknown": unknown, "note": note})
}

/// Files looked at in the backups folder: a backup is one archive and its manifest.
const BACKUP_FILES: usize = 100_000;

/// The backups' size in the last measured answer, in bytes; `None` when none was measured yet.
fn last_backups(last: Option<Value>) -> Option<u64> {
    let last = last?;
    let unknown = last["unknown"].as_array().is_some_and(|names| names.iter().any(|name| name == "backups_mb"));
    last["usage"]["backups_mb"].as_u64().filter(|_| !unknown).map(|mb| mb * MIB)
}

/// The ids each storage preview offers, by preview id: apply takes only these.
static STORAGE_PREVIEWS: std::sync::Mutex<Vec<(String, Vec<String>)>> = std::sync::Mutex::new(Vec::new());

/// How long a Storage read waits for its measurement before it answers what it last had.
/// `podman system df` and the image listing took past the tab's 30 s (S9.23 rerun 2: 3
/// services, 1 volume, 5 images), so both reads timed out every time.
const STORAGE_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
/// The same while there is nothing to show yet: a page of dashes says less than "Loading". Two
/// reads that wait for each other still end within the tab's 30 s.
const STORAGE_FIRST_WAIT: std::time::Duration = std::time::Duration::from_secs(12);

fn storage_wait(has_figures: bool) -> std::time::Duration {
    if has_figures { STORAGE_WAIT } else { STORAGE_FIRST_WAIT }
}

/// A measurement's answer, with the time it was ready.
type Coming = std::sync::mpsc::Receiver<(std::time::Instant, Value)>;
static STORAGE_USAGE: Measured = Measured::new();
static STORAGE_PREVIEW: Measured = Measured::new();

/// One slow measurement at a time, on its own thread: a call waits for it up to its limit,
/// else answers `None` and the measurement goes on; its answer is the next call's (one that asks
/// again until it is there gets it, and starts no other).
/// One running longer than [`Measured::GIVE_UP`] is left behind and a new one starts.
struct Measured {
    /// When it began, and where its answer comes.
    running: std::sync::Mutex<Option<(std::time::Instant, Coming)>>,
    last: std::sync::Mutex<Option<Value>>,
}

impl Measured {
    const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(300);
    /// How long an answer nobody waited for is still how it is now.
    const FRESH: std::time::Duration = std::time::Duration::from_secs(60);

    const fn new() -> Self {
        Measured { running: std::sync::Mutex::new(None), last: std::sync::Mutex::new(None) }
    }

    fn last(&self) -> Option<Value> {
        self.last.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn keep(&self, value: &Value) {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(value.clone());
    }

    /// Leaves the measurement under way behind: its answer is never given.
    fn forget(&self) {
        *self.running.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// A fresh answer within `wait`, else `None` (the last one is [`Measured::last`]).
    fn answer(&self, wait: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Option<Value> {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        // One that ended since the last call: its answer, or a new measurement when it is old.
        if let Some((started, rx)) = running.as_ref() {
            match rx.try_recv() {
                Ok((ready, done)) => {
                    self.keep(&done);
                    *running = None;
                    if ready.elapsed() < Self::FRESH {
                        return Some(done);
                    }
                }
                Err(TryRecvError::Disconnected) => *running = None,
                Err(TryRecvError::Empty) if started.elapsed() > Self::GIVE_UP => *running = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if running.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new().name("sandbox-storage-measure".into()).spawn(move || {
                let done = work();
                let _ = tx.send((std::time::Instant::now(), done));
            });
            if let Err(error) = spawned {
                return Some(refusal("unknown", error.to_string(), None));
            }
            *running = Some((std::time::Instant::now(), rx));
        }
        let rx = &running.as_ref()?.1;
        match rx.recv_timeout(wait) {
            Ok((_, done)) => {
                self.keep(&done);
                *running = None;
                Some(done)
            }
            Err(RecvTimeoutError::Disconnected) => {
                *running = None;
                Some(refusal("unknown", "The storage measurement stopped before it answered.".into(), Some("Try again.")))
            }
            Err(RecvTimeoutError::Timeout) => None,
        }
    }
}

/// An answer read while a newer measurement runs: `stale` and `measuring` true.
fn stale(mut answer: Value) -> Value {
    if let Some(map) = answer.as_object_mut() {
        map.insert("stale".into(), true.into());
        map.insert("measuring".into(), true.into());
    }
    answer
}

/// The cleanup preview while a new one is being made: the last one, `stale`, only while apply
/// still takes its id; else an empty preview that says it is still measuring (no id to apply).
fn last_preview(last: Option<Value>, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let offered = |id: &str| kept.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|(known, _)| known == id);
    match last.filter(|v| v["ok"] == true && v["preview"]["preview_id"].as_str().is_some_and(offered)) {
        Some(mut answer) => {
            answer["preview"]["stale"] = true.into();
            stale(answer)
        }
        None => stale(json!({
            "ok": true,
            "preview": {"preview_id": "", "items": [], "measured_at": Value::Null, "stale": true},
            "reclaimable_mb": Value::Null,
            "note": "Ducky is still measuring the VM's storage; preview again in a moment.",
        })),
    }
}

/// `sandbox_storage_preview`: `CleanupPreview` over `storage::preview_cleanup` (only while
/// the engine is already ready; never started for this).
fn storage_preview_answer(disk: &dyn Disk, index: &crate::sandbox::resources::Index, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let preview = match storage::preview_cleanup(disk, index, &crate::sandbox::templates::protect()) {
        Ok(preview) => preview,
        Err(error) => return refusal("disconnected", error, None),
    };
    let ids: Vec<String> = preview.remove.iter().map(|(id, _, _)| id.clone()).collect();
    {
        let mut all = kept.lock().unwrap_or_else(|p| p.into_inner());
        all.push((preview.id.clone(), ids));
        let excess = all.len().saturating_sub(8);
        all.drain(..excess);
    }
    // An unmeasured size goes out as 0, which the page shows as "size not measured".
    let item = |id: String, name: &str| {
        let size = preview.sizes.get(name);
        let kind = match size.map(|s| s.piece) {
            Some(storage::Piece::Image) => "image",
            Some(storage::Piece::BuildCache) => "build_cache",
            _ => "cache",
        };
        let mb = |b: Option<u64>| b.map_or(0, |b| b / MIB);
        json!({"id": id, "kind": kind, "label": name, "size_mb": mb(size.and_then(|s| s.bytes)), "unique_mb": mb(size.and_then(|s| s.unique)), "last_used": 0})
    };
    let mut items: Vec<Value> = preview.remove.iter().map(|(id, name, _)| item(id.clone(), name.as_str())).collect();
    items.extend(preview.retained.iter().map(|(name, why)| {
        let mut kept = item(format!("kept:{name}"), name.as_str());
        kept["protected"] = why.as_str().into();
        kept
    }));
    json!({"ok": true, "preview": {"preview_id": preview.id, "items": items, "measured_at": crate::sandbox::compose_preview::now_secs(), "stale": false}, "reclaimable_mb": preview.reclaim.map(|b| b / MIB)})
}

/// `sandbox_storage_apply(preview_id, ids)`: only ids that preview offered; every other
/// item of it is protected for this run. An unknown, used or expired preview removes nothing.
fn storage_apply_answer(args: &Fields, disk: &dyn Disk, index: &crate::sandbox::resources::Index, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let preview_id = pick(args, "preview_id");
    let ids: Vec<String> = args.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let offered = {
        let mut all = kept.lock().unwrap_or_else(|p| p.into_inner());
        let Some(i) = all.iter().position(|(id, _)| *id == preview_id) else {
            return refusal("stale_generation", "This cleanup preview was used, expired or never made; nothing was removed.".into(), Some("Preview again."));
        };
        all.remove(i).1
    };
    if let Some(stray) = ids.iter().find(|id| !offered.contains(id)) {
        return refusal("invalid", format!("{stray} isn't in that preview; nothing was removed."), Some("Preview again."));
    }
    let protect: std::collections::BTreeMap<String, String> = offered.iter().filter(|id| !ids.contains(id)).map(|id| (id.clone(), "not picked".to_string())).chain(crate::sandbox::templates::protect()).collect();
    match storage::apply_cleanup(storage::Actor::LocalPerson, &preview_id, disk, index, &protect) {
        Ok(applied) => {
            let mut outcomes: Vec<Value> = applied.removed.iter().map(|n| json!({"id": n, "state": "removed", "freed_mb": 0})).collect();
            outcomes.extend(applied.skipped.iter().filter(|(_, why)| why != "not picked").map(|(n, why)| json!({"id": n, "state": "changed", "freed_mb": 0, "error": why})));
            outcomes.extend(applied.failed.iter().map(|(n, e)| json!({"id": n, "state": "failed", "freed_mb": 0, "error": e})));
            let store_delta = applied.store_freed.map_or(0, |b| -((b / MIB) as i64));
            json!({"ok": true, "result": {"outcomes": outcomes, "store_delta_mb": store_delta, "host_free_delta_mb": applied.host_freed.map_or(0, |b| b / MIB)}})
        }
        Err(error) if error.contains("preview again") => refusal("stale_generation", error, Some("Preview again.")),
        Err(error) => refusal("conflict", error, None),
    }
}

/// The Storage page's "engine is off" answer: no engine on this PC, or it is asleep. Nothing ran.
fn storage_off() -> Value {
    refusal("disconnected", "Ducky's Linux VM isn't running, so there is nothing to preview or clean up; it is never started for cleanup.".into(), Some("Start the VM in the Sandbox tab, then preview again."))
}

/// `sandbox_storage_preview` over a disk. The listing comes FIRST: listing through
/// `storage::PodmanDisk` confirms the records of images Ducky built, so an index loaded
/// before it would show a freshly built image as "ownership uncertain". Only then is the
/// index loaded (`load`) and the preview made. A disk that is not ready is never listed.
fn storage_preview_live(disk: &dyn Disk, cache: &Path, load: impl FnOnce() -> Result<crate::sandbox::resources::Index, String>, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    if disk.state() != crate::sandbox::vm::EngineState::Ready {
        return storage_off();
    }
    let _ = storage::inventory(disk, cache, None);
    match load() {
        Ok(index) => storage_preview_answer(disk, &index, kept),
        Err(error) => refusal("unknown", error, None),
    }
}

/// `sandbox_storage_preview` and `sandbox_storage_apply` over Ducky's Podman, only while its
/// engine is already running (`production_disk` is `None` otherwise: it is never started or
/// woken for cleanup). Apply is the person's own click only, and removes by exact id.
fn storage_live(name: &str, args: &Fields) -> Value {
    use crate::sandbox::resources;
    let Some(disk) = storage::production_disk() else { return storage_off() };
    let load = || resources::Index::load(&resources::index_path());
    if name == "sandbox_storage_preview" {
        return storage_preview_live(&disk, &storage::usage_cache_path(), load, &STORAGE_PREVIEWS);
    }
    // `builtin` is only reached by a local caller, and the name is no agent tool.
    local_only(true, "free storage", || match load() {
        Ok(index) => storage_apply_answer(args, &disk, &index, &STORAGE_PREVIEWS),
        Err(error) => refusal("unknown", error, None),
    })
}

/// Ducky's Podman, for a confirmed volume delete.
struct PodmanVolumes;

impl VolumeEngine for PodmanVolumes {
    fn available(&self) -> bool {
        // The page's own call: answered within its 30 s, never a long look at the machine.
        crate::sandbox::vm::pod_stats::machine_ready_for_page()
    }

    fn remove(&self, engine_name: &str) -> Result<(), String> {
        let machine = crate::sandbox::vm::machine_with(engine_name);
        crate::sandbox::volumes::podman_text(&machine, &["volume", "rm", engine_name], 60).map(drop).map_err(|why| format!("{why}; nothing was deleted"))
    }
}

/// How long the Volumes page waits for the engine's volume list. The read holds the volume
/// index lock ([`Volumes::adopt_listed`]) and the page's own call ends after 30 s: with a
/// 30 s read a busy engine made the page time out (and every backup and stack up wait behind
/// it) instead of showing the volumes the index already has.
const LISTING_LIMIT: std::time::Duration = std::time::Duration::from_secs(8);

impl PodmanVolumes {
    /// The `ducky-vol-*` volumes of every machine that is up, read as the VM removal reads them.
    /// The page's limit is shared: they are asked at once.
    fn listing(&self) -> Result<Vec<EngineVolume>, String> {
        use crate::sandbox::vm;
        let one = |machine: vm::Machine| crate::sandbox::volumes::podman_text(&machine, &["volume", "ls", "--format", "json"], LISTING_LIMIT.as_secs()).and_then(|said| crate::sandbox::volumes::engine_volumes(&said));
        let mut answers: Vec<_> = std::thread::scope(|all| {
            let asked: Vec<_> = vm::engine::every_started().into_iter().filter(|(_, e)| !e.stopping()).map(|(machine, _)| all.spawn(move || one(machine))).collect();
            asked.into_iter().filter_map(|asked| asked.join().ok()).collect()
        });
        // One that sleeps fails its call; what the others said counts.
        if !answers.iter().any(Result::is_ok) {
            return answers.pop().unwrap_or_else(|| Err("the container engine is not running".into()));
        }
        Ok(answers.into_iter().flatten().flatten().collect())
    }
}

/// The person's tab (no asking chat) first records the engine volumes the index has no entry
/// for ([`Volumes::adopt`]), so it lists every volume that blocks removing the Linux VM. An
/// agent's call adopts nothing and still sees only its own chat's volumes.
fn adopt_for_tab(store: &Volumes, asking: &str, engine: impl FnOnce() -> Result<Vec<EngineVolume>, String>, now: u64) -> Vec<String> {
    if !asking.is_empty() {
        return Vec::new();
    }
    // An unread engine leaves the page as the index has it; the removal reads the engine itself.
    // Read under the index lock: a listing from before another process's delete brought its row back.
    store.adopt_listed(engine, now).unwrap_or_default()
}

/// The Volumes page's three calls on the ONE volume store (`containers::with_live` hands
/// out the instance `containers.rs` opened). The chats: the asking one, else every chat with
/// a row in the Sandbox tab.
fn volumes_answer(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{containers, paths};
    let rows: Vec<Row> = inv.map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let online = PodmanVolumes.available();
    if online {
        if let Ok(store) = containers::live_volumes() {
            adopt_for_tab(store, &asking_chat(args), || PodmanVolumes.listing(), now);
        }
    }
    let chats = page_chats(&asking_chat(args), &rows, containers::volume_owners);
    let Some(first) = chats.first().cloned() else {
        return if name == "sandbox_volumes" { json!({"ok": true, "generation": 0, "online": false, "at": now, "volumes": [], "binds": []}) } else { refusal("not_found", "No sandbox volumes on this PC.".into(), None) };
    };
    let root = match paths::sandbox_dir(&first, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    // ponytail: `row_id` → (chat, project) from the row's `detail.project`, else its chat's own project.
    let picked: Vec<(String, String)> = args
        .get("row_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|id| rows.iter().find(|r| r.id == id))
        .map(|r| {
            let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            (r.owner_chat.clone(), detail["project"].as_str().map_or_else(|| r.owner_chat.clone(), String::from))
        })
        .collect();
    let answer = containers::with_live(&first, &first, &root, |ctx| match name {
        "sandbox_volumes" => volumes_page(ctx.volumes, &chats, online, now),
        "sandbox_volume_remove" => remove_volume(ctx.volumes, &PodmanVolumes, &chats, args, now),
        _ => delete_row_volumes(ctx.volumes, &PodmanVolumes, &chats, &picked, args.get("generation").and_then(Value::as_u64), now),
    });
    answer.unwrap_or_else(|error| refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::panel::tests::{api, body_in, container, fields, scratch};
    use crate::sandbox::panel::{call, call_in, find, Access, Caller, Reply, Service, Services, UNSERVED};
    use crate::sandbox::tab::builds::job_chats;

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("data.rs"), name)
    }

    #[test]
    fn a_stale_restore_or_switch_says_its_own_action() {
        let restore = super::stale_volumes_for("restored", "restore");
        assert_eq!(restore["code"], "stale_generation");
        assert!(restore["error"].as_str().unwrap().ends_with("nothing was restored.") && restore["fix"].as_str().unwrap().ends_with("then restore."), "{restore}");
        assert!(!restore.to_string().contains("deleted") && !restore.to_string().contains("remove"));
        let remove = super::stale_volumes();
        assert!(remove["error"].as_str().unwrap().contains("nothing was deleted") && remove["fix"].as_str().unwrap().ends_with("then remove."));
        let source = include_str!("data.rs");
        let body = |name: &str| source[source.find(name).unwrap()..].split("\n}\n").next().unwrap().to_string();
        assert!(body("fn restore_answer(").contains("stale_volumes_for(\"restored\", \"restore\")"));
        assert!(body("fn cutover_answer(").contains("stale_volumes_for(\"switched\", \"switch\")"));
    }

    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        // An action no feature knows and a backup that does not exist: nothing is moved or resized.
        for name in ["sandbox_restore", "sandbox_backup_schedule", "sandbox_place", "sandbox_sync", "sandbox_project_move"] {
            assert!(SERVED.contains(&name), "{name}");
            let args = || fields(&[("action", json!("nope")), ("backup_id", json!("panel-none")), ("chat_id", json!("panel-none-chat")), ("project", json!("panel-none"))]);
            let out = call(api(), name, args(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
            assert_eq!(call(api(), name, args(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
        // The disk's own look (an unknown action answers `unsupported` there).
        let disk = call(api(), "sandbox_vm_disk", fields(&[("action", json!("read"))]), Caller::Local).await;
        assert!(crate::sandbox::platform_notice::on_this_pc::answered(&disk), "{disk}");
    }

    #[test]
    fn volume_attach_and_detach_bind_new_parameters_after_the_chat() {
        assert_eq!(find("sandbox_volume_attach").map(|m| (m.params, m.access)), Some((&["volume", "target", "mode='ro'", "chat_id=''", "path=''"][..], Access::Write)));
        assert_eq!(find("sandbox_volume_detach").map(|m| m.params), Some(&["volume", "target", "chat_id=''"][..]));
        assert!(SERVED.contains(&"sandbox_volume_attach") && SERVED.contains(&"sandbox_volume_detach"));
        assert!(body_of("volume_attach_answer").contains("tools::tab_volume_action(&chat, name == \"sandbox_volume_attach\", page)"), "the page runs the agent tools' own code");
    }

    #[test]
    fn the_restore_checks_the_generation_over_the_chats_the_volumes_page_listed() {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        store.declare("chat-a", "shop", Kind::Volume, &json!({"orders": null}), 1).unwrap();
        // A cleared chat's kept volume: no row, still on the page to be removed.
        store.declare("chat-b", "old", Kind::Volume, &json!({"data": null}), 1).unwrap();
        let rows = [container("svc-a", "chat-a", "running")];
        let kept = || vec!["chat-b".to_string()];
        let page = volumes_page(&store, &page_chats("", &rows, kept), true, 2);
        let checked = volumes_generation(&listed(&store, &page_chats("", &rows, kept)));
        assert_eq!(page["generation"], json!(checked), "the tab sends the page's generation back unchanged: {page}");
        // The old check summed the rows' chats only: never the page's number while a kept volume was listed.
        let rows_only = volumes_generation(&listed(&store, &job_chats(&Fields::new(), &rows)));
        assert_ne!(json!(rows_only), page["generation"], "{page}");
        // An agent naming its chat gets that chat's page and check.
        assert_eq!(page_chats("chat-a", &rows, kept), ["chat-a"]);
        // Two listings of the same set, in another order or later, give the same generation.
        let mut later = listed(&store, &page_chats("", &rows, kept));
        later.reverse();
        assert_eq!(volumes_generation(&later), checked);
        let source = include_str!("data.rs");
        let body = |name: &str| source[source.find(name).unwrap()..].split("\n}\n").next().unwrap().to_string();
        for f in ["fn backups_live(", "fn volumes_answer("] {
            assert!(body(f).contains("page_chats(&asking_chat(args), &rows, containers::volume_owners)"), "{f} lists the page's chats");
        }
    }

    struct NoCompose;

    impl crate::sandbox::vm::stacks::Runner for NoCompose {
        fn resolve(&self, _: &Path, _: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn compose(&self, _: &[String], _: Option<&[u8]>, _: u64) -> Result<String, String> {
            Ok(String::new())
        }
        fn volume_create(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// Podman volumes in memory; every import is recorded by volume.
    #[derive(Default)]
    struct FakeIo {
        data: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
        imports: std::sync::Mutex<Vec<String>>,
        writers: Vec<String>,
    }

    impl VolumeIo for FakeIo {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(self.writers.clone())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.data.lock().unwrap().contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
            let bytes = self.data.lock().unwrap().get(engine).cloned().ok_or("no such volume")?;
            out.write_all(&bytes).map_err(|e| e.to_string())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            self.data.lock().unwrap().insert(engine.into(), Vec::new());
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn std::io::Read) -> Result<(), String> {
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            self.imports.lock().unwrap().push(engine.into());
            self.data.lock().unwrap().insert(engine.into(), bytes);
            Ok(())
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.data.lock().unwrap().remove(engine);
            Ok(())
        }
    }

    /// chat-a's `shop_db` volume (an empty tar) and a FakeIo holding it.
    fn shop_db() -> (Volumes, FakeIo, String) {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        store.declare("chat-a", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        let engine = store.list("chat-a")[0].engine.clone();
        let io = FakeIo::default();
        io.data.lock().unwrap().insert(engine.clone(), vec![0u8; 1024]);
        (store, io, engine)
    }

    #[test]
    fn a_backup_lists_after_it_is_made() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        assert_eq!(made["job"]["state"], "done", "{made}");
        assert_eq!(made["job"]["integrity"], "pass");
        let listed = backups_answer(&vols, &[], &engine, "", &dir_of);
        assert_eq!(listed["items"].as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed["items"][0]["verified"], true);
        assert_eq!((&listed["items"][0]["protected"], &listed["items"][0]["label"], &listed["items"][0]["scheduled"]), (&json!(false), &Value::Null, &json!(false)));
        // A protected one: its manifest says so, the list says so, and it still verifies.
        let kept = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 101);
        let manifest: Value = serde_json::from_slice(&std::fs::read(kept["job"]["backup"]["manifest"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(manifest["protected"], true, "{manifest}");
        let listed = backups_answer(&vols, &[], &engine, "", &dir_of);
        assert_eq!((&listed["items"][0]["protected"], &listed["items"][0]["label"], &listed["items"][0]["verified"]), (&json!(true), &json!("protected"), &json!(true)), "newest first: {listed}");
        assert_eq!(listed["items"][1]["protected"], false);
        assert_eq!((&listed["items"][0]["id"], &listed["items"][1]["id"]), (&kept["job"]["id"], &made["job"]["id"]));
        assert!(include_str!("data.rs").contains(&["backup::export_volume(io, &pf, ", "&id"].concat()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_backup_counts_the_volumes_measured_size_and_says_when_it_has_none() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups-size");
        let dir_of = |chat: &str| base.join(chat);
        // Not measured: no size on the page, and the backup is made and says so.
        let vols = store.list("chat-a");
        assert_eq!(volume_info(&vols[0])["size_mb"], Value::Null, "never 0 MB");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        assert_eq!(made["job"]["state"], "done", "{made}");
        assert!(made["job"]["note"].as_str().unwrap().contains("couldn't be measured"), "{made}");
        // Measured: its size is shown and a disk without room for it is refused before anything is written.
        store.record_sizes(&std::collections::BTreeMap::from([(engine.clone(), 5 * 1024 * 1024)])).unwrap();
        let vols = store.list("chat-a");
        assert_eq!(volume_info(&vols[0])["size_mb"], 5);
        let full = backup_answer(&io, &vols, &engine, false, &dir_of, 1024 * 1024, &[], 200);
        assert_eq!(full["job"]["state"], "failed", "{full}");
        assert!(full["job"]["error"].as_str().unwrap().contains("not enough space") && full["job"]["note"].is_null(), "{full}");
        assert_eq!(backups_answer(&vols, &[], &engine, "", &dir_of)["items"].as_array().map(Vec::len), Some(1), "only the first");
        // The live backup measures a volume that has no size yet, before it checks the room.
        let source = include_str!("data.rs");
        let live = &source[source.find("fn backups_live(").unwrap()..];
        let (measure, backup) = (live.find("storage::measure_sizes_into(ctx.volumes)").unwrap(), live.find("let out = backup_answer(").unwrap());
        assert!(measure < backup);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backups_list_from_disk_once_the_volume_is_listed_no_more_for_the_asking_chat_only() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups-gone");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let kept = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 100);
        assert_eq!(kept["job"]["state"], "done", "{kept}");
        // Another chat's folder holds a backup claiming the same volume: never listed for chat-a.
        let theirs = backup_answer(&io, &vols, &engine, false, &|_: &str| base.join("chat-b"), u64::MAX, &[], 200);
        assert_eq!(theirs["job"]["state"], "done", "{theirs}");
        // The VM is gone: no engine and the store lists nothing.
        let listed = backups_answer(&[], &["chat-a".to_string()], &engine, "", &dir_of);
        assert_eq!(listed["items"].as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!((&listed["items"][0]["id"], &listed["items"][0]["protected"], &listed["items"][0]["verified"]), (&kept["job"]["id"], &json!(true), &json!(true)), "{listed}");
        // The panel route keeps the asking chat (it dropped it, so a removed VM's chat was unknown).
        let kept = crate::api::router::named("sandbox_backups", Some(&json!({"row_id": engine, "chat_id": "chat-a"}))).unwrap();
        assert_eq!(kept["chat_id"], "chat-a", "{kept:?}");
        // No asking chat: a volume the store doesn't list is not found.
        assert_eq!(backups_answer(&[], &[], &engine, "", &dir_of)["code"], "not_found");
        // Another chat asking finds nothing of chat-a's.
        assert_eq!(backups_answer(&[], &["chat-c".to_string()], &engine, "", &dir_of)["items"], json!([]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_backups_job_id_is_found_by_sandbox_job() {
        let (store, io, engine) = shop_db();
        let base = scratch("backup-jobs");
        let dir_of = |chat: &str| base.join(chat);
        let made = backup_answer(&io, &store.list("chat-a"), &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        for asking in [vec![], vec![("chat_id", json!("chat-a"))]] {
            let mut args: Vec<(&str, Value)> = asking.clone();
            args.push(("job_id", json!(id)));
            let found = backup_job(&fields(&args), &base).unwrap_or_else(|| panic!("{id} for {asking:?}"));
            assert_eq!((&found["job"]["id"], &found["job"]["action"], &found["job"]["state"]), (&json!(id), &json!("backup"), &json!("done")), "{found}");
            assert_eq!(found["job"]["row_id"], json!(engine));
        }
        assert!(backup_job(&fields(&[("chat_id", json!("chat-b")), ("job_id", json!(id))]), &base).is_none(), "another chat's backup");
        assert!(backup_job(&fields(&[("job_id", json!("../chat-a"))]), &base).is_none());
        assert!(backup_job(&fields(&[("job_id", json!("nope-1"))]), &base).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_restore_never_writes_the_source_volume() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let stale = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current + 1))]), current, &dir_of, 101);
        assert_eq!(stale["code"], "stale_generation", "{stale}");
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let copy = out["job"]["copy_id"].as_str().unwrap();
        assert_ne!(copy, engine);
        assert_eq!(*io.imports.lock().unwrap(), [copy.to_string()], "only the new copy is written");
        assert_eq!(io.data.lock().unwrap()[&engine], vec![0u8; 1024], "the source is untouched");
        assert_eq!(store.link(copy).map(|l| l.role), Some(crate::sandbox::volumes::Role::Restored), "the copy is registered");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_restore_into_another_project_is_the_volume_its_stack_mounts() {
        use crate::sandbox::volumes::{engine_name, VolumeKey};
        let (store, io, engine) = shop_db();
        let base = scratch("restore-other");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let into = |project: &str, vols: &[Volume], current: u64| {
            restore_answer(&io, &store, vols, &fields(&[("backup_id", json!(id)), ("target_project", json!(project)), ("generation", json!(current))]), current, &dir_of, 101)
        };
        let out = into("shop-copy", &vols, current);
        assert_eq!(out["job"]["state"], "done", "{out}");
        // The name `shop-copy`'s stack mounts for `shop_db` (`stacks::attach_volumes`), declared for it.
        let mounted = engine_name(&VolumeKey { chat: "chat-a".into(), project: "shop-copy".into(), name: "shop_db".into() });
        assert_eq!(out["job"]["copy_id"], mounted.as_str());
        assert_eq!(store.access("chat-a", "shop-copy", "shop_db").map(|v| v.engine), Ok(mounted.clone()));
        assert_eq!(*io.imports.lock().unwrap(), std::slice::from_ref(&mounted), "only the new volume is written");
        assert_eq!(io.data.lock().unwrap()[&engine], vec![0u8; 1024], "the source's name and data are untouched");
        // Not fresh any more: a second restore into it is refused and writes nothing.
        let vols = store.list("chat-a");
        let again = into("shop-copy", &vols, volumes_generation(&vols));
        assert_eq!(again["job"]["state"], "failed", "{again}");
        assert_eq!(io.imports.lock().unwrap().len(), 1);
        // Another chat's view never finds chat-a's backup.
        let theirs = into("mine", &[], 0);
        assert_eq!(theirs["code"], "not_found", "{theirs}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_volumes_page_stops_waiting_for_the_engine_well_inside_its_own_call() {
        // The page's call ends after 30 s; the read holds the index lock, so two pages in a row must fit.
        assert!(LISTING_LIMIT.as_secs() * 2 < 30, "{LISTING_LIMIT:?}");
        // The look at the machine and the list together leave the page more than 10 s.
        assert!((crate::sandbox::vm::pod_stats::PAGE_LOOK + LISTING_LIMIT).as_secs() < 20);
        let store = Volumes::in_memory();
        let slow = || Err::<Vec<EngineVolume>, String>("timed out after 8s".into());
        assert!(adopt_for_tab(&store, "", slow, 5).is_empty(), "a slow engine adds nothing and the page goes on");
    }

    #[test]
    fn a_restore_takes_the_asking_chats_backup_when_another_chat_has_the_same_id() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore-same-id");
        let dir_of = |chat: &str| base.join(chat);
        let mut vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        // Another chat, first by name, backed up a volume of the same name in the same second.
        std::fs::create_dir_all(dir_of("chat-0")).unwrap();
        std::fs::copy(dir_of("chat-a").join(format!("{id}.tar")), dir_of("chat-0").join(format!("{id}.tar"))).unwrap();
        let mut theirs: Value = serde_json::from_slice(&std::fs::read(dir_of("chat-a").join(format!("{id}.manifest.json"))).unwrap()).unwrap();
        theirs["source"]["chat"] = "chat-0".into();
        std::fs::write(dir_of("chat-0").join(format!("{id}.manifest.json")), theirs.to_string()).unwrap();
        // The person's tab lists both chats' volumes.
        let mut other = vols[0].clone();
        other.key.chat = "chat-0".into();
        other.engine = format!("{}-theirs", other.engine);
        vols.insert(0, other);
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-copy")), ("generation", json!(current)), ("chat_id", json!("chat-a"))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let copy = out["job"]["copy_id"].as_str().unwrap();
        assert!(copy.contains("chat-a") && !copy.contains("chat-0"), "restored into the other chat: {copy}");
        // The tab names no chat: nothing says which of the two is meant, so neither is restored.
        let written = io.imports.lock().unwrap().len();
        let tab = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-tab")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(tab["code"], "conflict", "{tab}");
        assert_eq!(io.imports.lock().unwrap().len(), written, "nothing was restored");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// walls fixtures-x64 (data_stale_confirmation_is_refused): two chats backed up their `data`
    /// volumes in the same second, and the tab's restore gave one chat the other's data.
    #[test]
    fn same_named_volumes_backed_up_in_the_same_second_restore_their_own_data() {
        use crate::sandbox::volumes::Kind;
        let (store, io, mine) = shop_db();
        store.declare("chat-0", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        store.declare("chat-a", "blog", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        let vols: Vec<Volume> = ["chat-0", "chat-a"].iter().flat_map(|chat| store.list(chat)).collect();
        assert_eq!(vols.len(), 3);
        for v in &vols {
            io.data.lock().unwrap().insert(v.engine.clone(), vec![0u8; 1024]);
        }
        let base = scratch("restore-same-second");
        let dir_of = |chat: &str| base.join(chat);
        let ids: Vec<String> = vols
            .iter()
            .map(|v| {
                let made = backup_answer(&io, &vols, &v.engine, false, &dir_of, u64::MAX, &[], 100);
                assert_eq!(made["job"]["state"], "done", "{made}");
                made["job"]["id"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(ids.iter().collect::<std::collections::BTreeSet<_>>().len(), 3, "{ids:?}");
        // As the tab asks: the id and no chat.
        let at = vols.iter().position(|v| v.engine == mine).unwrap();
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(ids[at])), ("target_project", json!("shop-copy")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let own = crate::sandbox::volumes::engine_name(&crate::sandbox::volumes::VolumeKey { chat: "chat-a".into(), project: "shop-copy".into(), name: "shop_db".into() });
        assert_eq!(out["job"]["copy_id"], own.as_str());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_backup_is_found_in_the_asking_chats_folder_once_the_vm_and_its_record_are_gone() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore-gone");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        // The VM was removed: no volume in the engine, no record in a fresh index.
        io.data.lock().unwrap().remove(&engine);
        let fresh = Volumes::in_memory();
        let ask = |chat: &str| restore_answer(&io, &fresh, &[], &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(0)), ("chat_id", json!(chat))]), 0, &dir_of, 101);
        assert_eq!(ask("chat-b")["code"], "not_found", "another chat's folder is never searched");
        // Found through the asking chat's own folder (no volume lists it any more), and restored
        // into another project's fresh volume as ever; never into the source's own name.
        let out = restore_answer(&io, &fresh, &[], &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-new")), ("generation", json!(0)), ("chat_id", json!("chat-a"))]), 0, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        assert_ne!(out["job"]["copy_id"], engine.as_str());
        assert_eq!(ask("chat-a")["job"]["state"], "failed", "into its own project: a copy that can't be registered without its source is taken back");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// chat-a's `shop_db` backed up and restored to a copy: `(store, declared engine, copy engine)`.
    fn restored_shop_db(tag: &str) -> (Volumes, String, String) {
        let (store, io, engine) = shop_db();
        let base = scratch(tag);
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        let copy = out["job"]["copy_id"].as_str().unwrap_or_else(|| panic!("{out}")).to_string();
        let _ = std::fs::remove_dir_all(&base);
        (store, engine, copy)
    }

    #[test]
    fn a_restore_then_cutover_switches_with_the_volumes_own_generation() {
        use crate::sandbox::volumes::Role;
        let (store, engine, copy) = restored_shop_db("cutover-own-gen");
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let own = vols.iter().find(|v| v.engine == engine).unwrap().generation;
        assert_ne!(page, own, "the page's sum is not the volume's generation");
        let args = |volume: &str, copy: &str, generation: u64| fields(&[("volume_id", json!(volume)), ("copy_id", json!(copy)), ("generation", json!(generation))]);
        // A page that loaded before the restore: refused, nothing switched.
        let stale = cutover_answer(&vols, &args(&engine, &copy, page + 1), page, |_, _| panic!("a stale page switched a volume"));
        assert_eq!(stale["code"], "stale_generation", "{stale}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(Role::Restored), "nothing changed");
        let mut passed = None;
        let out = cutover_answer(&vols, &args(&engine, &copy, page), page, |v, copy| {
            passed = Some(v.generation);
            store.cut_over(&v.engine, copy, v.generation)
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(passed, Some(own), "cut_over got the volume's own generation");
        assert_eq!(out["cutover"], json!({"service": "shop_db", "prior": engine, "restored": copy}));
        assert_eq!(store.link(&engine).map(|l| l.role), Some(Role::Rollback), "the old volume is kept as the rollback");
        // The undo: the rollback volume as `copy_id` switches back.
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let back = cutover_answer(&vols, &args(&copy, &engine, page), page, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(back["ok"], true, "{back}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(Role::Rollback));
        // A copy nobody registered is cut_over's refusal, unchanged.
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let stray = cutover_answer(&vols, &args(&engine, "ducky-vol-stray", page), page, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(stray["code"], "conflict", "{stray}");
        assert_eq!(stray["error"], "ducky-vol-stray is not a registered restored copy");
    }

    #[test]
    fn an_agent_caller_cannot_cut_over() {
        let out = local_only(false, "switch a volume to a restored copy", || panic!("an agent switched a volume"));
        assert_eq!(out["code"], "forbidden", "{out}");
        let live = body_of("backups_live");
        assert!(live.contains("local_only(true, \"switch a volume to a restored copy\", ||"), "the cutover is gated");
        assert!(live.contains("ctx.volumes.cut_over(&v.engine, copy, v.generation)"), "the volume's own generation, never the page's sum");
        assert!(live.contains("restore_answer(&io, ctx.volumes,"), "a restore registers its copy in the one store");
        assert!(SERVED.contains(&"sandbox_volume_cutover") && !UNSERVED.iter().any(|(name, _)| *name == "sandbox_volume_cutover"));
    }

    #[test]
    fn a_cutover_with_the_service_running_is_refused() {
        let (store, io, engine) = shop_db();
        let base = scratch("cutover");
        let dir_of = |chat: &str| base.join(chat);
        let made = backup_answer(&io, &store.list("chat-a"), &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let vols = store.list("chat-a");
        let current = volumes_generation(&vols);
        let restored = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        let copy = restored["job"]["copy_id"].as_str().unwrap_or_else(|| panic!("{restored}")).to_string();
        store.mount("chat-a", "shop", "shop_db", "ducky-db", "shop", 102).unwrap();
        let running = store.list("chat-a");
        let gen = volumes_generation(&running);
        let args = fields(&[("volume_id", json!(engine)), ("copy_id", json!(copy)), ("generation", json!(gen))]);
        let out = cutover_answer(&running, &args, gen, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(out["code"], "conflict", "{out}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(crate::sandbox::volumes::Role::Restored), "the copy is still a copy");
        assert!(out["error"].as_str().unwrap_or_default().contains("stop"), "{out}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ready (or sleeping) engine holding leftovers; records each removal.
    struct FakeDisk {
        ready: bool,
        items: std::sync::Mutex<Vec<storage::Item>>,
        removed: std::sync::Mutex<Vec<String>>,
    }

    impl FakeDisk {
        fn with(ready: bool, ids: &[&str]) -> Self {
            let item = |id: &str| storage::Item { id: id.into(), name: format!("leftover-{id}"), piece: storage::Piece::Artifact, token: None, layers: vec![], bytes: Some(MIB), users: vec![], done: true };
            FakeDisk { ready, items: std::sync::Mutex::new(ids.iter().map(|id| item(id)).collect()), removed: Default::default() }
        }
    }

    impl Disk for FakeDisk {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> crate::sandbox::vm::EngineState {
            if self.ready { crate::sandbox::vm::EngineState::Ready } else { crate::sandbox::vm::EngineState::Sleeping }
        }
        fn ducky_machine(&self) -> bool {
            true
        }
        fn items(&self, _: usize) -> crate::sandbox::vm::VmResult<Vec<storage::Item>> {
            assert!(self.ready, "a sleeping engine is never listed");
            Ok(self.items.lock().unwrap().clone())
        }
        fn usage(&self) -> storage::Usage {
            storage::Usage { allocation: Some(64 * MIB), host: None, store: Some(self.items.lock().unwrap().len() as u64 * MIB), volumes: None }
        }
        fn remove(&self, item: &storage::Item) -> crate::sandbox::vm::VmResult<()> {
            self.removed.lock().unwrap().push(item.id.clone());
            self.items.lock().unwrap().retain(|i| i.id != item.id);
            Ok(())
        }
    }

    #[test]
    fn usage_never_wakes_a_sleeping_vm() {
        let dir = scratch("storage-usage");
        let cache = dir.join("usage.json");
        std::fs::write(&cache, json!({"machine_allocation": 64 * MIB, "private_layers": 300 * MIB, "shared_layers": 100 * MIB, "volumes": 50 * MIB, "measured_at": 1.0}).to_string()).unwrap();
        // FakeDisk::items panics when asleep: the inventory must come from the cache.
        let inv = storage::inventory(&FakeDisk::with(false, &["a"]), &cache, None);
        let out = storage_usage_answer(inv, None, (10 * 1024 * MIB, 200 * 1024 * MIB));
        assert_eq!(out["live"], false, "{out}");
        assert_eq!(out["usage"]["image_layers_mb"], 400);
        assert_eq!(out["usage"]["shared_layers_mb"], 100);
        assert_eq!(out["usage"]["active_data_mb"], 50);
        assert_eq!(out["usage"]["host_free_mb"], 10 * 1024);
        // The disk's real size: never "of 0 MB".
        assert_eq!(out["usage"]["host_total_mb"], 200 * 1024);
        assert!(!out["unknown"].as_array().unwrap().contains(&json!("host_total_mb")), "{out}");
        assert!(out["unknown"].as_array().unwrap().contains(&json!("cache_mb")), "never-measured figures are named: {out}");
        assert!(body_of("answer").contains("storage::inventory(&CachedOnly,"), "production reads the cache only");
        assert!(body_of("answer").contains("[\"runtimes_mb\"] = json!(crate::sandbox::runtimes::shelf::total_bytes()"), "the languages' size is measured with the rest");
        let none = storage_usage_answer(None, None, (u64::MAX, u64::MAX));
        assert!(none["unknown"].as_array().unwrap().contains(&json!("host_total_mb")), "an unread disk is named: {none}");
        assert!(none["note"].is_string(), "{none}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_backups_are_measured_on_this_pc_and_never_guessed() {
        let dir = scratch("storage-backups");
        std::fs::create_dir_all(dir.join("chat-a")).unwrap();
        std::fs::write(dir.join("chat-a/b1.tar"), vec![0u8; 3 * MIB as usize]).unwrap();
        // The engine lists no backup, so a measured inventory says 0 bytes of them.
        let measured = || storage::inventory(&FakeDisk::with(true, &["a"]), &dir.join("usage.json"), None);
        assert_eq!(measured().unwrap().backups, Some(0));
        let unknown = |out: &Value| out["unknown"].as_array().unwrap().contains(&json!("backups_mb"));
        let unmeasured = storage_usage_answer(measured(), None, (MIB, MIB));
        assert!(unknown(&unmeasured), "no look at the folder is no measurement: {unmeasured}");
        let out = storage_usage_answer(measured(), Some(crate::sandbox::paths::dir_size(&dir.join("chat-a"), BACKUP_FILES)), (MIB, MIB));
        assert_eq!(out["usage"]["backups_mb"], 3, "{out}");
        assert!(!unknown(&out), "{out}");
        // While the next measurement runs the last figure stays; before the first there is none.
        assert_eq!(last_backups(Some(out)), Some(3 * MIB));
        assert_eq!((last_backups(Some(unmeasured)), last_backups(None)), (None, None));
        assert!(body_of("answer").contains("dir_size(&data.join(crate::cli::BACKUPS_DIR)"), "the folder's size is measured with the rest");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_removes_only_ids_from_its_preview() {
        let disk = FakeDisk::with(true, &["a", "b"]);
        let index = crate::sandbox::resources::Index::new();
        let kept = std::sync::Mutex::new(Vec::new());
        let preview = storage_preview_answer(&disk, &index, &kept);
        let id = preview["preview"]["preview_id"].as_str().unwrap_or_else(|| panic!("{preview}")).to_string();
        let offered: Vec<&str> = preview["preview"]["items"].as_array().unwrap().iter().filter(|i| i.get("protected").is_none()).filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(offered, ["a", "b"], "{preview}");
        assert_eq!(preview["preview"]["items"][0]["size_mb"], 1, "each leftover's own measured size, never 0: {preview}");
        assert_eq!(preview["preview"]["items"][0]["unique_mb"], 1, "{preview}");
        let out = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*disk.removed.lock().unwrap(), ["a"], "only the picked id goes");
        assert_eq!(out["result"]["outcomes"].as_array().unwrap().len(), 1, "{out}");
        // An id the preview never offered removes nothing.
        let again = storage_preview_answer(&disk, &index, &kept);
        let id = again["preview"]["preview_id"].as_str().unwrap().to_string();
        let stray = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["zzz"]))]), &disk, &index, &kept);
        assert_eq!(stray["code"], "invalid", "{stray}");
        assert_eq!(disk.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_stale_preview_removes_nothing() {
        let disk = FakeDisk::with(true, &["a"]);
        let index = crate::sandbox::resources::Index::new();
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_apply_answer(&fields(&[("preview_id", json!("old")), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(out["code"], "stale_generation", "{out}");
        let preview = storage_preview_answer(&disk, &index, &kept);
        let id = preview["preview"]["preview_id"].as_str().unwrap().to_string();
        assert_eq!(storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept)["ok"], true);
        let used = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(used["code"], "stale_generation", "a used preview removes nothing: {used}");
        assert_eq!(disk.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_preview_with_the_engine_off_runs_nothing() {
        // FakeDisk::items panics when asleep: the off state lists nothing and loads no index.
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_preview_live(&FakeDisk::with(false, &["a"]), Path::new("unused.json"), || panic!("the index was loaded with the engine off"), &kept);
        assert_eq!(out["code"], "disconnected", "{out}");
        assert_eq!(out, storage_off());
        assert!(kept.lock().unwrap().is_empty(), "no preview was kept");
        let live = body_of("storage_live");
        assert!(live.contains("let Some(disk) = storage::production_disk() else { return storage_off() };"), "no engine: the off state before anything else");
        assert!(body_of("answer").contains("Some(disk) => storage::inventory(&disk, &cache, None),"), "usage measures a running engine");
    }

    #[test]
    fn a_preview_lists_before_it_loads_the_index() {
        let dir = scratch("storage-order");
        let cache = dir.join("usage.json");
        let disk = FakeDisk::with(true, &["a", "b"]);
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_preview_live(
            &disk,
            &cache,
            || {
                // `storage::inventory` writes its cache after it listed the disk.
                assert!(cache.exists(), "the index was loaded before the disk was listed");
                Ok(crate::sandbox::resources::Index::new())
            },
            &kept,
        );
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["preview"]["items"].as_array().map(Vec::len), Some(2), "{out}");
        assert_eq!(kept.lock().unwrap().len(), 1);
        let failed = storage_preview_live(&disk, &cache, || Err("index unreadable".into()), &kept);
        assert_eq!(failed["error"], "index unreadable", "{failed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_caller_cannot_apply_a_cleanup() {
        let out = local_only(false, "free storage", || panic!("an agent freed storage"));
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(body_of("storage_live").contains("local_only(true, \"free storage\", || match load() {"), "apply is gated");
        // storage.rs refuses anyone but the person too.
        let disk = FakeDisk::with(true, &["a"]);
        let index = crate::sandbox::resources::Index::new();
        let preview = storage::preview_cleanup(&disk, &index, &Default::default()).unwrap();
        assert!(storage::apply_cleanup(storage::Actor::Agent, &preview.id, &disk, &index, &Default::default()).is_err());
        assert!(disk.removed.lock().unwrap().is_empty());
        for name in ["sandbox_storage_preview", "sandbox_storage_apply"] {
            assert!(SERVED.contains(&name) && !UNSERVED.iter().any(|(n, _)| *n == name), "{name}");
        }
    }

    #[test]
    fn a_slow_storage_measurement_never_holds_the_call() {
        use std::time::{Duration, Instant};
        let measured = Measured::new();
        let slow = |n: i64| move || {
            std::thread::sleep(Duration::from_millis(400));
            json!({"ok": true, "n": n})
        };
        // The first call can't wait out the measurement: it answers within its limit, empty.
        let started = Instant::now();
        assert_eq!(measured.answer(Duration::from_millis(50), slow(1)), None);
        assert!(started.elapsed() < Duration::from_millis(300), "{:?}", started.elapsed());
        // A call while it still runs starts no second one and answers at once.
        assert_eq!(measured.answer(Duration::from_millis(10), slow(99)), None);
        std::thread::sleep(Duration::from_millis(500));
        // The ended one is this call's answer: a page that asks until it is there gets it. Started
        // anew each time, it stayed "still measuring" for good.
        assert_eq!(measured.answer(Duration::from_millis(10), || panic!("measured again")), Some(json!({"ok": true, "n": 1})), "the second call started no measurement");
        assert_eq!(measured.last(), Some(json!({"ok": true, "n": 1})));
        // The next one measures again, and a cleanup leaves what was under way behind.
        assert_eq!(measured.answer(Duration::from_millis(10), slow(2)), None);
        measured.forget();
        assert_eq!(measured.answer(Duration::from_secs(5), || json!({"ok": true, "n": 4})), Some(json!({"ok": true, "n": 4})));
        // With nothing to show the first look waits longer, two of them still within the tab's 30 s.
        assert!(storage_wait(false) > storage_wait(true) && storage_wait(false) * 2 < Duration::from_secs(30));
        // A quick measurement answers fresh.
        let quick = Measured::new();
        assert_eq!(quick.answer(Duration::from_secs(5), || json!({"ok": true, "n": 3})), Some(json!({"ok": true, "n": 3})));
        assert_eq!(quick.last(), Some(json!({"ok": true, "n": 3})));
    }

    #[test]
    fn a_stale_cleanup_preview_is_offered_only_while_apply_takes_it() {
        let kept = std::sync::Mutex::new(vec![("p1".to_string(), vec!["a".to_string()])]);
        let last = json!({"ok": true, "preview": {"preview_id": "p1", "items": [{"id": "a"}], "stale": false}, "reclaimable_mb": 5});
        let out = last_preview(Some(last.clone()), &kept);
        assert_eq!((&out["preview"]["preview_id"], &out["preview"]["stale"], &out["stale"]), (&json!("p1"), &json!(true), &json!(true)));
        assert_eq!(out["preview"]["items"], json!([{"id": "a"}]));
        // Applied (or expired): its id can't be applied, so it is never shown again.
        kept.lock().unwrap().clear();
        let out = last_preview(Some(last), &kept);
        assert_eq!((&out["ok"], &out["preview"]["preview_id"], &out["preview"]["items"], &out["measuring"]), (&json!(true), &json!(""), &json!([]), &json!(true)));
        assert_eq!(last_preview(None, &kept)["preview"]["stale"], true);
        assert_eq!(stale(json!({"ok": true}))["stale"], true);
    }

    #[test]
    fn a_clear_runs_for_the_rows_owner_only() {
        let mut shop = container("shop", "chat-1", "running");
        shop.kind = "project".into();
        shop.detail = json!({"project": "shop"}).to_string();
        let rows = [shop, container("blog", "chat-2", "running")];
        let ids = ["shop".to_string()];
        let mut ran = Vec::new();
        let out = clear_rows(&rows, "", &ids, Some(3), 3, |chat, project| {
            ran.push((chat.to_string(), project.to_string()));
            json!({"ok": true})
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(ran, [("chat-1".to_string(), "shop".to_string())], "only the row's owner is cleared");
        let foreign = clear_rows(&rows, "chat-2", &ids, Some(3), 3, |_, _| panic!("another chat's project is never cleared"));
        assert_eq!(foreign["code"], "forbidden", "{foreign}");
        let stale = clear_rows(&rows, "", &ids, Some(2), 3, |_, _| panic!("a stale click clears nothing"));
        assert_eq!(stale["code"], "stale_generation", "{stale}");
    }

    #[test]
    fn a_clear_keeps_named_volumes() {
        use crate::sandbox::volumes::{Kind, State};
        let dir = scratch("clear");
        let stacks = crate::sandbox::vm::stacks::Stacks::open(dir.join("state")).unwrap();
        let volumes = Volumes::in_memory();
        volumes.declare("chat-a", "shop", Kind::Volume, &json!({"orders": null}), 1).unwrap();
        let row = Row { id: "shop".into(), kind: "project".into(), name: "shop".into(), owner_chat: "chat-a".into(), state: "running".into(), detail: "{}".into() };
        let out = clear_rows(&[row], "", &["shop".to_string()], Some(2), 2, |chat, _| crate::sandbox::vm::stacks::clear(chat, &stacks, &volumes, &NoCompose, 3));
        let out = &out["cleared"][0]["result"];
        assert!(out.get("volumes").is_some_and(|v| v.get("error").is_none()), "{out}");
        let kept = volumes.list("chat-a");
        assert_eq!(kept.len(), 1, "the named volume is kept");
        assert_eq!(kept[0].state, State::Retained);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── the Volumes page ──

    /// The engine side of a delete: records each `volume rm`.
    #[derive(Default)]
    struct Removes(std::sync::Mutex<Vec<String>>);

    impl VolumeEngine for Removes {
        fn available(&self) -> bool {
            true
        }
        fn remove(&self, engine_name: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(engine_name.into());
            Ok(())
        }
    }

    /// `shop_db` for chat-a, `cache` for chat-b; answers chat-a's volume id.
    fn two_chats() -> (Volumes, String) {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        let id = store.declare("chat-a", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap()["shop_db"].clone();
        store.declare("chat-b", "blog", Kind::Volume, &json!({"cache": null}), 1).unwrap();
        (store, id)
    }

    fn chat_a() -> Vec<String> {
        vec!["chat-a".to_string()]
    }

    fn remove_args(id: &str, identity: &str, generation: u64) -> Fields {
        fields(&[("volume_id", json!(id)), ("identity", json!(identity)), ("generation", json!(generation))])
    }

    #[test]
    fn the_volumes_page_lists_one_chats_volumes() {
        let (store, id) = two_chats();
        let page = volumes_page(&store, &chat_a(), true, 9);
        assert_eq!(page["ok"], true, "{page}");
        let vols = page["volumes"].as_array().unwrap();
        assert_eq!(vols.len(), 1, "only chat-a's: {page}");
        assert_eq!((vols[0]["id"].as_str(), vols[0]["name"].as_str(), vols[0]["identity"].as_str()), (Some(id.as_str()), Some("shop_db"), Some("shop_db")));
        assert_eq!(vols[0]["owner"]["conv_id"], "chat-a");
        assert_eq!(page["generation"], volumes_generation(&store.list("chat-a")));
        assert_eq!(page["online"], true);
    }

    #[test]
    fn a_remove_with_the_wrong_name_deletes_nothing() {
        let (store, id) = two_chats();
        let engine = Removes::default();
        let generation = volumes_generation(&store.list("chat-a"));
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop", generation), 5);
        assert_eq!(out["code"], "invalid", "{out}");
        assert_eq!(store.list("chat-a").len(), 1, "still there");
        assert!(engine.0.lock().unwrap().is_empty(), "no volume rm ran");
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop_db", generation), 5);
        assert_eq!(out["ok"], true, "{out}");
        assert!(store.list("chat-a").is_empty());
        assert_eq!(*engine.0.lock().unwrap(), vec![id]);
        assert_eq!(store.list("chat-b").len(), 1, "another chat's volume is untouched");
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_remove_a_volume() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Storage, spy);
        services.set(Service::Backups, spy);
        for name in ["sandbox_volumes", "sandbox_volume_remove", "sandbox_delete_volumes", "sandbox_volume_cutover", "sandbox_volume_attach", "sandbox_volume_detach"] {
            let out = call_in(&services, api(), name, remove_args("ducky-vol-x", "shop_db", 0), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst), "no handler ran for a remote caller");
    }

    #[test]
    fn an_old_pages_generation_never_comes_back() {
        let (store, _) = two_chats();
        let page = listed(&store, &store.chats());
        let old = volumes_generation(&page);
        assert!(old > 0 && old < 1 << 53, "{old}: a number the page's JavaScript reads exactly");
        assert_eq!(volumes_generation(&[]), 0);
        // One volume removed and another made with the same numbers: a sum came back to the
        // old page's number, so its stale confirmation was taken as current.
        let mut now = page.clone();
        now[0].engine = format!("{}-new", now[0].engine);
        assert_eq!(now.iter().map(|v| v.generation + v.revision).sum::<u64>(), page.iter().map(|v| v.generation + v.revision).sum::<u64>());
        assert_ne!(volumes_generation(&now), old);
        // Numbers moved between two volumes: also a change.
        let mut moved = page.clone();
        if moved.len() > 1 {
            moved[0].generation += 1;
            moved[1].generation -= 1;
            assert_ne!(volumes_generation(&moved), old);
        }
    }

    #[test]
    fn a_stale_generation_removes_nothing() {
        let (store, id) = two_chats();
        let engine = Removes::default();
        let stale = volumes_generation(&store.list("chat-a")) + 1;
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop_db", stale), 5);
        assert_eq!(out["code"], "stale_generation", "{out}");
        let rows = delete_row_volumes(&store, &engine, &chat_a(), &[("chat-a".into(), "shop".into())], Some(stale), 5);
        assert_eq!(rows["code"], "stale_generation", "{rows}");
        assert_eq!(store.list("chat-a").len(), 1);
        assert!(engine.0.lock().unwrap().is_empty());
    }

    #[test]
    fn an_engine_volume_with_no_record_is_listed_for_the_tab_only_and_removed_as_any() {
        let (store, _) = two_chats();
        let stray = "ducky-vol-ducky-fx-504624-0-d1e1650.shop.data";
        let engine = || crate::sandbox::volumes::engine_volumes(&json!([{"Name": stray, "Labels": null}]).to_string());
        // An agent of another chat: nothing adopted, nothing more listed.
        assert!(adopt_for_tab(&store, "chat-b", engine, 5).is_empty());
        assert_eq!(volumes_page(&store, &store.chats(), true, 5)["volumes"].as_array().unwrap().len(), 2);
        // The person's tab: listed, owner unknown, removed through the same name and generation.
        assert_eq!(adopt_for_tab(&store, "", engine, 5), [stray]);
        assert!(adopt_for_tab(&store, "", || Err("engine down".into()), 6).is_empty(), "an unread engine changes nothing");
        let chats = store.chats();
        let page = volumes_page(&store, &chats, true, 6);
        let row = page["volumes"].as_array().unwrap().iter().find(|v| v["id"] == stray).cloned().unwrap_or_else(|| panic!("not listed: {page}"));
        assert_eq!((row["owner"]["known"].as_bool(), row["owner"]["conv_id"].as_str(), row["identity"].as_str()), (Some(false), Some("ducky-fx-504624-0-d1e1650"), Some("data")));
        assert_eq!(volumes_page(&store, &chat_a(), true, 6)["volumes"].as_array().unwrap().len(), 1, "chat-a's own page doesn't gain it");
        let removes = Removes::default();
        let out = remove_volume(&store, &removes, &chats, &remove_args(stray, "data", page["generation"].as_u64().unwrap()), 7);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*removes.0.lock().unwrap(), vec![stray.to_string()]);
    }
}
