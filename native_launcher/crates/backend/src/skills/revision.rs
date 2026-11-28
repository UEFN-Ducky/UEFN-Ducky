//! `skills_revision`: a fingerprint of every pack's index sources on disk (SKILL.md and each
//! `references/*.md`), stored on a chat with its frozen skill index.

use std::time::UNIX_EPOCH;

use sha1::{Digest, Sha1};

use super::discovery::{is_md, Pass, PACK_FILE, REFERENCES_DIR};

/// ponytail: not memoized for 2 s as Python's is; its callers ask once per change.
#[allow(clippy::disallowed_methods)] // callers run it inside spawn_blocking
pub fn skills_revision(pass: &Pass) -> String {
    let mut h = Sha1::new();
    for pid in pass.list_pack_ids() {
        h.update(pid.as_bytes());
        let Some(root) = pass.pack_roots(&pid).into_iter().find(|r| r.join(PACK_FILE).is_file()) else { continue };
        let mut refs: Vec<_> = std::fs::read_dir(root.join(REFERENCES_DIR)).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| is_md(p)).collect();
        refs.sort();
        for path in std::iter::once(root.join(PACK_FILE)).chain(refs) {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            h.update(format!("{name}:{ns}:{}", meta.len()).as_bytes());
        }
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}
