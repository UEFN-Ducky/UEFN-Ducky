//! Saving a small file whole: a new file beside it, then a rename, so a crash or a full disk
//! leaves the old one.
//!
//! Not for these, which need more: a person's own files (`files::writer`: their rights, links
//! and line ends), sealed files and ones that must survive a power cut (`store::sealed_file`),
//! programs (rights of their own) and folders.

use std::io;
use std::path::Path;

use crate::store::sealed_file::{replace, tmp_for};

/// `path` holds exactly `data` afterwards, or what it held before. Makes its folder. Waits up
/// to two seconds while another program has the file open (Windows refuses the rename then).
/// It blocks: only on a blocking thread.
#[allow(clippy::disallowed_methods)]
pub fn save(path: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let fresh = tmp_for(path);
    std::fs::write(&fresh, data).and_then(|()| replace(&fresh, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&fresh);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-save-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn a_save_makes_the_folder_replaces_the_file_and_leaves_nothing_beside_it() {
        let dir = folder("whole");
        let path = dir.join("deep").join("list.json");
        save(&path, "one").unwrap();
        save(&path, vec![b'2']).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"2");
        assert_eq!(names(&dir.join("deep")), ["list.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_that_fails_says_so_and_cleans_up() {
        let dir = folder("fails");
        // A folder with something in it stands where the file belongs: no rename replaces that.
        std::fs::create_dir_all(dir.join("list.json").join("in")).unwrap();
        assert!(save(&dir.join("list.json"), "text").is_err());
        assert_eq!(names(&dir), ["list.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_another_program_holds_open_is_waited_for() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder("held");
        let path = dir.join("list.json");
        save(&path, "old").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap(); // others may only read
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || save(&path, "new")
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        drop(held);
        waiter.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
