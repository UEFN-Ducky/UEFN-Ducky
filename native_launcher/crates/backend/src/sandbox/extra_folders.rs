//! One more folder of the PC a sandbox may read (off until turned on).
//!
//! The person picks one folder for one project; its programs read it at `/extra/<name>` and can
//! never write there: no choice for that exists. Refused are a drive's root, the user folder and
//! every place with keys, also when the picked folder only contains one. The real path is
//! checked at the pick and again at each start ([`for_start`]).
//!
//! Kept in one file under `app_data_dir()`, which the walls deny to every sandbox.

#![allow(clippy::disallowed_methods)] // sync code only: async callers wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::paths;
use super::vm::mounts::Mount;
use crate::api::Api;

type Fields = Map<String, Value>;
/// Chat id to its folder.
type Saved = BTreeMap<String, Folder>;

/// Where the folder appears in a container.
const GUEST_ROOT: &str = "/extra";
/// A folder with one of these names holds logins, wherever it lies.
const KEY_NAMES: [&str; 8] = [".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker", ".cargo", ".password-store"];
/// The look into the picked folder ends after this many entries, this deep.
const LOOK_ENTRIES: usize = 20_000;
const LOOK_DEPTH: usize = 4;

pub const ONLY_YOU: &str = "Only the person can let a sandbox read one more folder; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab, this project's Details, Connections, Extra folder.";
/// The limit the text names.
pub const HARD_LINKS: &str = "Links that lead out of the folder are not followed. A hard link can't be told from a file: a file in this folder that is also linked somewhere else can be read.";
/// Said with it: Ducky's Linux VM has none of the PC's other folders, and showing it one is the
/// person's decision still to be made.
const PROGRAMS_ONLY: &str = "Programs in the sandbox read it at its own path. Containers can't yet: Ducky's Linux VM sees Ducky's own folder only.";
const REMAKE: &str = "Programs that already run stay as they are. Start them again to use the change.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Folder {
    /// As the person picked it.
    picked: PathBuf,
    /// What it really was then.
    real: PathBuf,
}

/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());

fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-extra-folders.json")
}

/// A missing or damaged file is no folder, so damage never opens anything.
fn read(path: &Path) -> Saved {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    serde_json::from_value(value["folders"].take()).unwrap_or_default()
}

fn write(path: &Path, saved: &Saved) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The folder choice could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "folders": saved}).to_string()).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

/// The user folder and the places nothing in a sandbox may read.
#[derive(Clone, Debug, Default)]
struct Places {
    home: PathBuf,
    /// Logins, browser profiles, app data, Ducky's own data.
    keys: Vec<PathBuf>,
}

fn places() -> Result<Places, String> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok_or("Ducky could not find your user folder, so no extra folder can be checked.")?;
    // Browsers keep their profiles in these: AppData, Application Support, ~/.config, ~/.mozilla.
    let in_home = ["AppData", "Library", ".config", ".mozilla", ".local/share", ".var", "snap", ".password-store"];
    let mut keys: Vec<PathBuf> = in_home.iter().chain(&KEY_NAMES).map(|name| home.join(name)).collect();
    keys.extend(["APPDATA", "LOCALAPPDATA"].iter().filter_map(|k| var(k)));
    keys.push(crate::app_data_dir());
    // The sandboxes, the tools and the VM's choices lie together (`paths::base`).
    keys.extend(paths::root().parent().map(Path::to_path_buf));
    Ok(Places { home, keys })
}

fn is_link(path: &Path) -> bool {
    // Windows junctions read as links too (`FileType::is_symlink` covers mount points).
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// What a look into the folder found, links never followed.
#[derive(Debug, Default, PartialEq)]
struct Look {
    /// The first folder in it that holds logins.
    keys: Option<PathBuf>,
    /// Links that lead out of it.
    links_out: usize,
}

fn look(real: &Path) -> Look {
    let (mut found, mut seen, mut folders) = (Look::default(), 0usize, vec![(real.to_path_buf(), 0usize)]);
    while let Some((folder, depth)) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            // ponytail: a huge folder is looked into only so far; the fixed places are always checked.
            if seen > LOOK_ENTRIES {
                return found;
            }
            let path = entry.path();
            if is_link(&path) {
                found.links_out += usize::from(!paths::is_inside(&path, real));
            } else if path.is_dir() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if KEY_NAMES.contains(&name.as_str()) {
                    found.keys.get_or_insert(path);
                } else if depth + 1 < LOOK_DEPTH {
                    folders.push((path, depth + 1));
                }
            }
        }
    }
    found
}

/// The folder `picked` really is, or why it may not be read.
fn check(picked: &Path, places: &Places) -> Result<PathBuf, String> {
    let shown = picked.display();
    let text = picked.to_string_lossy();
    if text.starts_with(r"\\") || text.starts_with("//") {
        return Err(format!("{shown} is on another computer. Pick a folder on this PC."));
    }
    if !picked.is_absolute() || text.contains(['\n', '\r', '\0']) {
        return Err(format!("'{shown}' is not a whole folder path."));
    }
    if !picked.is_dir() {
        return Err(format!("{shown} is not there. If it is on a drive that is unplugged, connect it and start again."));
    }
    let real = paths::resolved(picked);
    // A mount is written `source:target`: a colon of the folder's own would name another target.
    if !cfg!(windows) && real.to_string_lossy().contains(':') {
        return Err(format!("{shown} has a ':' in its path, which a container can't take. Rename it or pick another folder."));
    }
    let (norm, home) = (paths::norm(&real), paths::norm(&places.home));
    if norm.parent().is_none() {
        return Err(format!("{shown} is a whole drive. Pick one folder on it."));
    }
    if home.starts_with(&norm) {
        return Err(format!("{shown} is or holds your user folder, with your logins in it. Pick a folder inside it."));
    }
    for key in &places.keys {
        let key_norm = paths::norm(key);
        if norm.starts_with(&key_norm) {
            return Err(format!("{shown} lies in {}, where programs keep logins and profiles. Pick another folder.", key.display()));
        }
        if key_norm.starts_with(&norm) {
            return Err(format!("{shown} contains {}, where programs keep logins and profiles. Pick a folder without it.", key.display()));
        }
    }
    if real.components().any(|part| KEY_NAMES.contains(&part.as_os_str().to_string_lossy().to_lowercase().as_str())) {
        return Err(format!("{shown} is a place for logins. Pick another folder."));
    }
    if let Some(keys) = look(&real).keys {
        return Err(format!("{shown} contains {}, a place for logins. Pick a folder without it.", keys.display()));
    }
    Ok(real)
}

/// `/extra/<name>`: the folder's own name in letters every shell and `-v` can take.
fn guest(real: &Path) -> String {
    let name = real.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let plain: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect();
    let plain = plain.trim_matches(['-', '.']);
    format!("{GUEST_ROOT}/{}", if plain.is_empty() { "folder" } else { plain })
}

fn start_at(path: &Path, places: &Places, chat: &str) -> Result<Option<Mount>, String> {
    let Some(folder) = read(path).remove(chat).filter(|_| !chat.is_empty()) else { return Ok(None) };
    let off = |why: String| format!("The extra folder was not opened: {why} You can change it in the Sandbox tab.");
    let real = check(&folder.picked, places).map_err(off)?;
    if paths::norm(&real) != paths::norm(&folder.real) {
        return Err(off(format!("{} now leads to {}, not to {} as when you allowed it. Pick it again if that is right.", folder.picked.display(), real.display(), folder.real.display())));
    }
    Ok(Some(Mount { source: real.to_string_lossy().into_owned(), guest: guest(&real), read_only: true }))
}

/// What a start of this chat's sandbox may read besides its own folders, checked again now;
/// always read only. None: nothing allowed. An error is the sentence to show: the folder is not
/// opened, and no empty folder stands in for it. A container takes the mount; a program behind
/// the walls gets its `source` among the read-only folders. Sync code.
pub fn for_start(chat: &str) -> Result<Option<Mount>, String> {
    let path = file();
    // The usual case, nothing allowed, needs no look at the PC's folders.
    if !read(&path).contains_key(chat) {
        return Ok(None);
    }
    start_at(&path, &places()?, chat)
}

fn shown(path: &Path, places: &Places, chat: &str) -> Value {
    let folder = read(path).remove(chat).map(|folder| {
        let now = start_at(path, places, chat);
        json!({
            "path": folder.picked.to_string_lossy(), "guest": guest(&folder.real), "read_only": true,
            "links_out": if now.is_ok() { look(&folder.real).links_out } else { 0 }, "problem": now.err(),
        })
    });
    json!({"ok": true, "folder": folder, "limit": format!("{PROGRAMS_ONLY} {HARD_LINKS}")})
}

/// `sandbox_extra_folders(action, folder, chat_id)`: `get`, `allow` or `take_back`; each answers
/// the folder as it stands.
fn answer(path: &Path, places: &Places, args: &Fields) -> Value {
    let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (action, folder, chat) = (said("action"), said("folder"), said("chat_id"));
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
    }
    let picked = match action {
        "get" => return shown(path, places, chat),
        "take_back" => None,
        "allow" => match check(Path::new(folder), places) {
            Ok(real) => Some(Folder { picked: folder.into(), real }),
            Err(why) => return refusal("invalid", why, None),
        },
        _ => return refusal("invalid", format!("'{action}' is not get, allow or take_back; nothing was changed."), None),
    };
    let done = {
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut saved = read(path);
        match picked {
            Some(folder) => saved.insert(chat.to_string(), folder),
            None => saved.remove(chat),
        };
        write(path, &saved)
    };
    if let Err(why) = done {
        return refusal("unknown", why, None);
    }
    let mut out = shown(path, places, chat);
    out["note"] = REMAKE.into();
    out
}

/// The tab's calls: the person's own clicks.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("extra_folders") {
        return later;
    }
    let work = move || match places() {
        Ok(places) => answer(&file(), &places, &args),
        Err(why) => refusal("unknown", why, None),
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent can ask, not add: it gets the sentence that says where the person clicks, never an
/// Allow card, so "Allow everything" can't answer it.
pub fn request() -> Value {
    refusal("forbidden", ONLY_YOU.into(), Some(WHERE))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct World {
        base: PathBuf,
        file: PathBuf,
        places: Places,
    }

    /// `<base>/pc/users/p` is the user folder, `<base>/pc/assets` a folder to share.
    fn world() -> World {
        let base = paths::resolved(&std::env::temp_dir()).join(format!("ducky-extra-{}", crate::api::uuid4()));
        let pc = base.join("pc");
        for dir in ["users/p/.ssh", "users/p/AppData/Local/Browser", "users/p/Documents/art", "assets/wood", "ducky"] {
            std::fs::create_dir_all(pc.join(dir)).unwrap();
        }
        std::fs::write(pc.join("assets/wood/oak.txt"), "oak").unwrap();
        let home = pc.join("users/p");
        let keys = vec![home.join(".ssh"), home.join("AppData"), pc.join("ducky")];
        World { file: base.join("sandbox-extra-folders.json"), places: Places { home, keys }, base }
    }

    impl World {
        fn at(&self, rel: &str) -> PathBuf {
            self.base.join("pc").join(rel)
        }
        fn ask(&self, action: &str, folder: &Path) -> Value {
            answer(&self.file, &self.places, json!({"action": action, "folder": folder.to_string_lossy(), "chat_id": "shop"}).as_object().unwrap())
        }
        fn start(&self, chat: &str) -> Result<Option<Mount>, String> {
            start_at(&self.file, &self.places, chat)
        }
        fn refused(&self, rel: &str) -> String {
            let out = self.ask("allow", &self.at(rel));
            assert_eq!(out["ok"], false, "{rel}: {out}");
            assert_eq!(self.start("shop"), Ok(None), "{rel}: nothing was saved");
            out["error"].as_str().unwrap().to_string()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn it_is_off_until_the_person_picks_one() {
        let w = world();
        assert_eq!(w.ask("get", Path::new(""))["folder"], Value::Null);
        assert!(!w.file.exists(), "a look writes nothing");
        let out = w.ask("allow", &w.at("assets"));
        assert_eq!((out["folder"]["guest"].clone(), out["folder"]["problem"].clone(), out["note"].clone()), (json!("/extra/assets"), Value::Null, json!(REMAKE)));
        assert!(["hard link", "Containers can't yet"].iter().all(|part| out["limit"].as_str().unwrap().contains(part)));
        assert_eq!(w.start("blog"), Ok(None), "one project only");
        assert_eq!(w.ask("take_back", Path::new(""))["folder"], Value::Null);
        assert_eq!(w.start("shop"), Ok(None));
    }

    #[test]
    fn a_write_fails() {
        let w = world();
        let mut args = json!({"action": "allow", "folder": w.at("assets").to_string_lossy(), "chat_id": "shop"});
        // Whatever a caller adds, the mount stays read only: the container's own writes fail on it.
        args["read_only"] = false.into();
        args["mode"] = "rw".into();
        answer(&w.file, &w.places, args.as_object().unwrap());
        let mount = w.start("shop").unwrap().unwrap();
        assert!(mount.read_only && mount.volume().ends_with(":/extra/assets:ro"), "{}", mount.volume());
        // A file changed by hand brings no writing either.
        let text = std::fs::read_to_string(&w.file).unwrap().replace("\"picked\"", "\"read_only\":false,\"picked\"");
        std::fs::write(&w.file, text).unwrap();
        assert!(w.start("shop").unwrap().is_none_or(|m| m.read_only));
    }

    #[test]
    fn the_user_folder_is_refused() {
        let w = world();
        assert!(w.refused("users/p").contains("user folder"));
        assert!(w.refused("users").contains("user folder"), "and what holds it");
        for key in ["users/p/.ssh", "users/p/AppData/Local/Browser", "ducky"] {
            assert!(w.refused(key).contains("logins"), "{key}");
        }
        assert!(w.refused("nowhere").contains("not there"));
        let root = w.base.ancestors().last().unwrap().to_path_buf();
        assert!(check(&root, &w.places).unwrap_err().contains("whole drive"));
        assert!(check(Path::new(r"\\nas\share"), &w.places).unwrap_err().contains("another computer"));
        assert!(check(Path::new("assets"), &w.places).is_err());
        assert_eq!(w.ask("allow", &w.at("users/p/Documents/art"))["ok"], true, "a plain folder in it is fine");
    }

    #[test]
    fn a_parent_of_a_key_folder_is_refused() {
        let w = world();
        std::fs::create_dir_all(w.at("backup/old/.ssh")).unwrap();
        let why = w.refused("backup");
        assert!(why.contains("contains") && why.contains(".ssh"), "{why}");
        let mut places = w.places.clone();
        places.keys.push(w.at("assets/wood"));
        assert!(check(&w.at("assets"), &places).unwrap_err().contains("contains"));
        // One that turned up later counts at the next start.
        assert_eq!(w.ask("allow", &w.at("assets"))["ok"], true);
        std::fs::create_dir_all(w.at("assets/.aws")).unwrap();
        assert!(w.start("shop").unwrap_err().contains(".aws"));
    }

    #[test]
    fn a_link_out_is_not_followed() {
        let w = world();
        paths::tests::link_folder(&w.at("users/p/.ssh"), &w.at("assets/way-out"));
        let found = look(&w.at("assets"));
        assert_eq!(found, Look { keys: None, links_out: 1 }, "seen as a link, not entered");
        let out = w.ask("allow", &w.at("assets"));
        assert_eq!(out["folder"]["links_out"], 1);
        // Only the folder itself is opened; where the link leads is opened by nobody.
        assert_eq!(w.start("shop").unwrap().unwrap().source, w.at("assets").to_string_lossy());
        w.ask("take_back", Path::new(""));
        // The picked folder being such a link itself is judged by where it leads.
        assert!(w.refused("assets/way-out").contains("logins"));
    }

    #[test]
    fn a_folder_that_moved_is_not_mounted() {
        let w = world();
        std::fs::create_dir_all(w.at("other")).unwrap();
        paths::tests::link_folder(&w.at("assets"), &w.at("shared"));
        assert_eq!(w.ask("allow", &w.at("shared"))["ok"], true);
        assert_eq!(w.start("shop").unwrap().unwrap().guest, "/extra/assets");
        // The same name leads somewhere else now.
        let _ = std::fs::remove_dir(w.at("shared")).or_else(|_| std::fs::remove_file(w.at("shared")));
        paths::tests::link_folder(&w.at("other"), &w.at("shared"));
        let why = w.start("shop").unwrap_err();
        assert!(why.contains("now leads to") && why.contains("other"), "{why}");
        assert!(w.ask("get", Path::new(""))["folder"]["problem"].as_str().unwrap().contains("now leads to"));
        // Gone, like an unplugged drive: a sentence, no empty folder.
        let _ = std::fs::remove_dir(w.at("shared")).or_else(|_| std::fs::remove_file(w.at("shared")));
        assert!(w.start("shop").unwrap_err().contains("unplugged"));
        assert!(!w.at("shared").exists(), "none is made");
    }

    #[test]
    fn the_name_in_the_container_is_plain() {
        for (path, want) in [("/d/My Assets (2)", "/extra/my-assets--2"), ("/d/a:b", "/extra/a-b"), ("/d/...", "/extra/folder"), ("/d/Äpfel", "/extra/pfel")] {
            assert_eq!(guest(Path::new(path)), want);
        }
    }

    #[test]
    fn an_agent_can_ask_not_add() {
        let out = request();
        assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("forbidden")));
        assert!(out["fix"].as_str().unwrap().contains("Sandbox tab"));
        assert_eq!(file().parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
    }
}
