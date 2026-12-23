//! What a machine held when Ducky stopped it: the names of its saved-data volumes
//! (`ducky-vol-*`), listed while it still answered.
//!
//! Removing the VM never starts a stopped machine to look into it, so every stopped one with a
//! disk counted as holding data: after an idle stop (ten minutes without use) an uninstall left
//! the machine behind, empty or not. `cli::read_vm_facts` reads this note instead: the same
//! volumes and the same backup check as for a running machine.
//!
//! A note only ever answers for that one machine, stopped by Ducky and not run since. Every
//! start and every use drops it, and a disk written after the stop (an older Ducky, a start by
//! hand) makes it worth nothing. No note that counts: the stopped machine stays, as before.
#![allow(clippy::disallowed_methods)] // one small file, from the engine's own threads and the removal's process

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// How long after the list the stop itself may still write the disk: the polite stop and the
/// forced one (`engine::CALL_LIMIT` each), then WSL letting go of it.
const STOP_TIME: Duration = Duration::from_secs(5 * 60);

/// `<app data>/vm/volumes-at-stop/<machine>.json`, outside every folder a machine owns.
pub fn file(app_data: &Path, machine: &str) -> PathBuf {
    app_data.join("vm").join("volumes-at-stop").join(format!("{machine}.json"))
}

/// Keep `volumes` for `machine`, about to stop.
pub fn write(app_data: &Path, machine: &str, volumes: &[String]) -> std::io::Result<()> {
    write_at(app_data, machine, volumes, SystemTime::now())
}

fn write_at(app_data: &Path, machine: &str, volumes: &[String], now: SystemTime) -> std::io::Result<()> {
    let file = file(app_data, machine);
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let at = now.duration_since(UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or_default();
    std::fs::write(file, json!({"machine": machine, "volumes": volumes, "at": at}).to_string())
}

/// The machine runs, is about to, or is gone: its note counts no more.
pub fn forget(app_data: &Path, machine: &str) {
    let _ = std::fs::remove_file(file(app_data, machine));
}

/// The volumes the stopped `machine` holds, by a note that counts: whole, this machine's, and
/// none of its `disks` written since. None otherwise, also with no disk to look at.
pub fn volumes(app_data: &Path, machine: &str, disks: &[PathBuf]) -> Option<Vec<String>> {
    let note: Value = serde_json::from_slice(&std::fs::read(file(app_data, machine)).ok()?).ok()?;
    if note["machine"] != machine {
        return None;
    }
    let until = UNIX_EPOCH.checked_add(Duration::from_secs(note["at"].as_u64()?))?.checked_add(STOP_TIME)?;
    let untouched = |disk: &PathBuf| std::fs::metadata(disk).and_then(|meta| meta.modified()).is_ok_and(|written| written <= until);
    if disks.is_empty() || !disks.iter().all(untouched) {
        return None;
    }
    note["volumes"].as_array()?.iter().map(|name| name.as_str().map(String::from)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: &str = "ducky-0123456789ab";

    /// A data folder of its own with one disk file in it.
    fn scratch(tag: &str) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("ducky-at-stop-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("diffdisk");
        std::fs::write(&disk, "disk").unwrap();
        (dir, vec![disk])
    }

    #[test]
    fn a_note_answers_for_its_own_untouched_machine_only() {
        let (dir, disks) = scratch("own");
        assert_eq!(volumes(&dir, VM, &disks), None, "no note");
        let held = vec!["ducky-vol-chat1.db".to_string()];
        write(&dir, VM, &held).unwrap();
        assert_eq!(volumes(&dir, VM, &disks), Some(held));
        write(&dir, VM, &[]).unwrap();
        assert_eq!(volumes(&dir, VM, &disks), Some(Vec::new()), "empty is an answer too");
        assert_eq!(volumes(&dir, "ducky-aaaaaaaaaaaa", &disks), None, "another machine");
        // Another machine's note under this one's file name.
        std::fs::copy(file(&dir, VM), file(&dir, "ducky-aaaaaaaaaaaa")).unwrap();
        assert_eq!(volumes(&dir, "ducky-aaaaaaaaaaaa", &disks), None);
        assert_eq!(volumes(&dir, VM, &[]), None, "no disk to look at");
        assert_eq!(volumes(&dir, VM, &[disks[0].clone(), dir.join("gone")]), None, "a disk it can't read");
        forget(&dir, VM);
        assert_eq!(volumes(&dir, VM, &disks), None);
        forget(&dir, VM); // twice is fine
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_disk_written_after_the_stop_makes_the_note_worth_nothing() {
        let (dir, disks) = scratch("late");
        let now = std::fs::metadata(&disks[0]).unwrap().modified().unwrap();
        // The stop itself writes the disk for a while.
        write_at(&dir, VM, &[], now - Duration::from_secs(60)).unwrap();
        assert_eq!(volumes(&dir, VM, &disks), Some(Vec::new()));
        // An older Ducky, or the person, ran the machine an hour later.
        write_at(&dir, VM, &[], now - Duration::from_secs(3600)).unwrap();
        assert_eq!(volumes(&dir, VM, &disks), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_that_does_not_read_whole_is_no_note() {
        let (dir, disks) = scratch("half");
        std::fs::create_dir_all(file(&dir, VM).parent().unwrap()).unwrap();
        for text in ["", "{", r#"{"machine":"ducky-0123456789ab","volumes":[]}"#, r#"{"machine":"ducky-0123456789ab","at":99999999999}"#,
            r#"{"machine":"ducky-0123456789ab","at":99999999999,"volumes":["a",1]}"#, r#"{"machine":"ducky-0123456789ab","at":18446744073709551615,"volumes":[]}"#]
        {
            std::fs::write(file(&dir, VM), text).unwrap();
            assert_eq!(volumes(&dir, VM, &disks), None, "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
