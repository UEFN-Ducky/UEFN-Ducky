//! Private revisions of checked service specs. A Compose preview (S7.22) stores the
//! checked copy here; applying it marks the revision used, and rollback (S7.23) reads
//! the earlier ones back. One JSON file per revision in a folder only Ducky reads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Revision {
    pub id: String,
    pub owner: String,
    pub project: String,
    pub created: u64,
    pub expires: u64,
    /// Hash of the files, profiles and interpolation env the preview read.
    pub fingerprint: String,
    /// Image reference -> local image ID at preview time.
    pub images: BTreeMap<String, String>,
    /// Hash of the services running at preview time.
    pub state: String,
    /// The checked spec: the copy that runs, never the source again.
    pub checked: Value,
    #[serde(default)]
    pub applied: Option<u64>,
}

/// Ids come from callers: hex and dashes only, so no path ever leaves `dir`.
fn file(dir: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(format!("not a revision id: {id}"));
    }
    Ok(dir.join(format!("{id}.json")))
}

#[cfg(unix)]
fn private(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

// ponytail: on Windows the folder sits in the user's own app data, which only that user reads.
#[cfg(not(unix))]
fn private(_dir: &Path) {}

pub fn save(dir: &Path, revision: &Revision) -> Result<(), String> {
    let path = file(dir, &revision.id)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    private(dir);
    let body = serde_json::to_vec_pretty(revision).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

pub fn load(dir: &Path, id: &str) -> Result<Revision, String> {
    let body = std::fs::read(file(dir, id)?).map_err(|_| format!("no such preview: {id}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("revision {id} is damaged: {e}"))
}

/// One owner's revisions of one project, oldest first.
pub fn list(dir: &Path, owner: &str, project: &str) -> Vec<Revision> {
    let mut out: Vec<Revision> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|body| serde_json::from_slice::<Revision>(&body).ok())
        .filter(|r| r.owner == owner && r.project == project)
        .collect();
    out.sort_by_key(|r| r.created);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_round_trip_and_ids_stay_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("ducky-revs-{}", crate::api::uuid4()));
        let mut rev = Revision {
            id: "ab12".into(), owner: "chat-1".into(), project: "shop".into(), created: 5, expires: 10,
            fingerprint: "f".into(), images: BTreeMap::new(), state: "s".into(), checked: serde_json::json!({}), applied: None,
        };
        save(&dir, &rev).unwrap();
        rev.id = "0cd3".into();
        rev.created = 1;
        save(&dir, &rev).unwrap();
        assert_eq!(load(&dir, "0cd3").unwrap(), rev);
        let ids: Vec<String> = list(&dir, "chat-1", "shop").into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["0cd3", "ab12"]);
        assert!(list(&dir, "chat-2", "shop").is_empty());
        assert!(load(&dir, "../x").unwrap_err().starts_with("not a revision id"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
