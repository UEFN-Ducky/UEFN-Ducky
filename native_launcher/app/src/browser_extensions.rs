//! The extensions the person added to the Browser: which, in which profile, on or off, and their
//! updates. Only the person adds or removes one, in Ducky's own dialog; agents and plugins can't.
//!
//! Each Ducky account has a folder of its own: the files in `<id>/<version>/`, and `list.bin`,
//! sealed for this Windows user, which says what they must be. Files that aren't word for word the
//! proven ones never reach the browser ([`check_folders`]).
//!
//! A child of `browser_pane.rs`, which holds the panes. [`super::crx`] fetches and proves the
//! files, [`super::shield`] puts them into the browser beside our blocker.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backend::store::account::LOCAL;
use backend::store::seal;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
use windows::core::PCWSTR;

use super::ask::Ask;
use super::{crx, guard, lock, profiles, read_pwstr, shield, store_page, with};

/// Under the app data folder, one folder per Ducky account.
const FOLDER: &str = "browser_extensions";
/// Where the accounts' logins are (`browser_env.rs`).
const LOGINS: &str = "browser_logins";
const FILE: &str = "list.bin";
const TEMP: &str = "list.bin.new";
/// The second secret of the seal: no other sealed Ducky file opens as this one.
const ENTROPY: &[u8] = b"browser-extensions";
/// The browser's own index of an extension's blocking rules, which it writes beside the files.
const INDEX: &str = "_metadata";
/// The store is asked for newer versions this often, and after a failure not before `RETRY`.
const LOOK_EVERY: u64 = 24 * 3600;
const RETRY: Duration = Duration::from_secs(3600);
/// An icon's file, so that its data URL stays under 200 KB.
const ICON_MAX: u64 = 150_000;
const ICON_SIZE: u32 = 48;
/// More rights than this don't fit in the Windows box that asks when the dialog can't.
const RIGHTS_SHOWN: usize = 14;

const STILL_LOCKED: &str = "Your logins are locked. Unlock them first.";
const STARTING: &str = "The Browser is still starting. Try again in a moment.";
const NO_PROFILE: &str = "There is no such profile.";
const NOT_THERE: &str = "This extension isn't in this profile.";
const NO_LINK: &str = "This is no link to an extension in the Chrome Web Store.";
const MISSING: &str = "Its files are missing or were changed. The Browser gets them from the store again.";
const UPDATE_GONE: &str = "The update's files are missing. The Browser gets them again; try once more in a few minutes.";
const NO_UPDATE: &str = "There is no update for it.";

/// One of the person's extensions as the browser of a profile is to have it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Wanted {
    pub(super) id: String,
    /// The folder of the version that counts.
    pub(super) folder: PathBuf,
    pub(super) on: bool,
    /// The profile's browser has another version of it, or none: it is added from `folder`.
    pub(super) fresh: bool,
}

// --- The list, free of WebView2 ---------------------------------------------------------------

/// One proven version of an extension.
#[derive(Clone, Debug, Default, PartialEq)]
struct Version {
    version: String,
    name: String,
    description: String,
    /// What it may do, in words, and as its manifest says it ([`grants`]).
    rights: Vec<String>,
    grants: BTreeSet<String>,
    /// [`files_hash`] of its folder.
    hash: String,
}

/// An extension in one profile.
#[derive(Clone, Debug, Default, PartialEq)]
struct There {
    on: bool,
    /// The version that profile's browser has; "" none yet.
    has: String,
    /// Why the browser refused it, in its words.
    error: String,
    /// The person removed it, and the browser still has to: its data goes with it there. Until then
    /// the files stay, else the browser wouldn't know it any more and its data would.
    gone: bool,
    /// The version (or that it is gone) the last [`List::wanted`] told. Not in the file.
    told: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    id: String,
    now: Version,
    /// A newer version that wants more rights: it waits for the person.
    next: Option<Version>,
    /// By profile as WebView2 names it, "" the main one.
    profiles: BTreeMap<String, There>,
}

impl Version {
    fn to_json(&self) -> Value {
        json!({
            "version": self.version, "name": self.name, "description": self.description,
            "rights": self.rights, "grants": self.grants, "hash": self.hash,
        })
    }

    fn from_json(from: &Value) -> Option<Version> {
        let text = |name: &str| from[name].as_str().unwrap_or_default().to_string();
        let version = Version {
            version: text("version"),
            name: text("name"),
            description: text("description"),
            rights: texts(&from["rights"]).collect(),
            grants: texts(&from["grants"]).collect(),
            hash: text("hash"),
        };
        is_version(&version.version).then_some(version)
    }
}

impl Entry {
    fn to_json(&self) -> Value {
        let there = |t: &There| json!({"on": t.on, "has": t.has, "error": t.error, "gone": t.gone});
        let profiles: serde_json::Map<String, Value> = self.profiles.iter().map(|(name, t)| (name.clone(), there(t))).collect();
        json!({"id": self.id, "now": self.now.to_json(), "next": self.next.as_ref().map(Version::to_json), "profiles": profiles})
    }

    fn from_json(from: &Value) -> Option<Entry> {
        let id = from["id"].as_str().filter(|id| is_id(id))?.to_string();
        let is = |value: &Value| value == &json!(true);
        let there = |t: &Value| There {
            on: is(&t["on"]),
            has: t["has"].as_str().unwrap_or_default().to_string(),
            error: t["error"].as_str().unwrap_or_default().to_string(),
            gone: is(&t["gone"]),
            told: None,
        };
        let profiles = from["profiles"].as_object()?.iter().map(|(name, t)| (name.clone(), there(t))).collect();
        Some(Entry { id, now: Version::from_json(&from["now"])?, next: Version::from_json(&from["next"]), profiles })
    }

    /// Of `profile`, unless the person removed it there.
    fn there(&self, profile: &str) -> Option<&There> {
        self.profiles.get(profile).filter(|t| !t.gone)
    }

    fn there_mut(&mut self, profile: &str) -> Option<&mut There> {
        self.profiles.get_mut(profile).filter(|t| !t.gone)
    }

    /// The profiles that have it.
    fn live(&self) -> Vec<String> {
        self.profiles.iter().filter(|(_, t)| !t.gone).map(|(name, _)| name.clone()).collect()
    }

    /// What the waiting update may do that this version may not, in words.
    fn wants(&self) -> Vec<String> {
        self.next.as_ref().map(|next| new_rights(&self.now.grants, &next.grants)).unwrap_or_default()
    }

    /// `version` counts from now on, in every profile that has the extension.
    fn becomes(&mut self, version: Version) {
        let same = self.now.version == version.version;
        for there in self.profiles.values_mut() {
            there.error.clear();
            if same {
                there.has.clear(); // its files were missing: the browser reads them again
            }
        }
        (self.now, self.next) = (version, None);
    }
}

/// One account's extensions.
#[derive(Default)]
struct List {
    account: String,
    dir: PathBuf,
    all: Vec<Entry>,
    /// When the store was last asked for newer versions (Unix seconds).
    looked: u64,
    /// The last try of that in this run, also one that failed.
    tried: Option<Instant>,
    /// [`TAKEN_OVER`] when it was read.
    read_at: u32,
}

/// What is to be fetched: [`List::due`].
struct Due {
    /// (id, version) of each, when it is time to ask the store.
    ask: Option<Vec<(String, String)>>,
    /// Ids whose files are gone.
    missing: BTreeSet<String>,
}

impl List {
    fn read(dir: &Path) -> List {
        let raw = std::fs::read(dir.join(FILE)).ok();
        let body = raw.and_then(|raw| seal::unprotect(&raw, Some(ENTROPY)).ok()).and_then(|body| serde_json::from_slice::<Value>(&body).ok());
        let body = body.unwrap_or_default();
        let all = body["extensions"].as_array().into_iter().flatten().filter_map(Entry::from_json).collect();
        List { dir: dir.to_path_buf(), all, looked: body["looked"].as_u64().unwrap_or(0), ..List::default() }
    }

    fn save(&self) -> std::io::Result<()> {
        let list: Vec<Value> = self.all.iter().map(Entry::to_json).collect();
        let body = json!({"looked": self.looked, "extensions": list}).to_string();
        let sealed = seal::protect(body.as_bytes(), Some(ENTROPY)).map_err(|_| std::io::Error::other("sealing failed"))?;
        std::fs::create_dir_all(&self.dir)?;
        // Never half a file, as in `browser_session.rs`.
        let mut file = std::fs::File::create(self.dir.join(TEMP))?;
        file.write_all(&sealed)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(self.dir.join(TEMP), self.dir.join(FILE))
    }

    fn keep(&self) {
        if let Err(e) = self.save() {
            eprintln!("[browser] could not save the list of extensions: {e}");
        }
    }

    fn get(&self, id: &str) -> Option<&Entry> {
        self.all.iter().find(|e| e.id == id)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.all.iter_mut().find(|e| e.id == id)
    }

    fn folder(&self, id: &str, version: &str) -> PathBuf {
        self.dir.join(id).join(version)
    }

    fn has_files(&self, id: &str, version: &str) -> bool {
        self.folder(id, version).join("manifest.json").is_file()
    }

    fn wanted(&mut self, profile: &str) -> Vec<Wanted> {
        let dir = self.dir.clone();
        let mut out = Vec::new();
        for e in &mut self.all {
            let Some(there) = e.profiles.get_mut(profile) else { continue };
            there.told = Some(e.now.version.clone());
            if !there.gone {
                let folder = dir.join(&e.id).join(&e.now.version);
                out.push(Wanted { id: e.id.clone(), folder, on: there.on, fresh: there.has != e.now.version });
            }
        }
        out
    }

    /// See [`settled`]. Those the person removed are out of that browser now.
    fn settled(&mut self, profile: &str, added: &[String], refused: &[(String, String)]) {
        for e in &mut self.all {
            let Some(there) = e.profiles.get_mut(profile) else { continue };
            // One removed or updated since the browser was told waits for the next time.
            let Some(told) = there.told.take() else { continue };
            if there.gone {
                e.profiles.remove(profile);
            } else if added.contains(&e.id) {
                there.has = told;
                there.error.clear();
            } else if let Some((_, why)) = refused.iter().find(|(id, _)| *id == e.id) {
                there.error = if why.trim().is_empty() { "The browser refused it.".into() } else { clean(why, 300) };
            }
        }
        self.sweep();
    }

    /// An extension that is in no profile any more goes with its files.
    fn sweep(&mut self) {
        let dir = self.dir.clone();
        self.all.retain(|e| {
            if e.profiles.is_empty() {
                // What can't go now goes before the next start.
                let _ = std::fs::remove_dir_all(dir.join(&e.id));
            }
            !e.profiles.is_empty()
        });
    }

    /// The person added `version` of `id` to `profile`.
    fn add(&mut self, id: &str, version: Version, profile: &str) {
        if self.all.is_empty() {
            self.looked = unix_now(); // the newest there is
        }
        if self.get(id).is_none() {
            self.all.push(Entry { id: id.to_string(), ..Entry::default() });
        }
        if let Some(e) = self.get_mut(id) {
            if e.now != version {
                e.becomes(version);
            }
            e.profiles.insert(profile.to_string(), There { on: true, ..There::default() });
        }
    }

    /// The store's newest version of an extension on the list came. True: it counts at once; false:
    /// it may do more than the person said yes to, and waits.
    fn arrived(&mut self, id: &str, version: Version) -> bool {
        let Some(e) = self.get_mut(id) else { return false };
        let counts = new_rights(&e.now.grants, &version.grants).is_empty();
        if counts {
            e.becomes(version);
        } else {
            e.next = Some(version);
        }
        counts
    }

    /// Is there anything to fetch at `now`? At most one try in [`RETRY`].
    fn due(&mut self, now: u64) -> Option<Due> {
        if self.all.is_empty() || self.tried.is_some_and(|t| t.elapsed() < RETRY) {
            return None;
        }
        let live = || self.all.iter().filter(|e| !e.live().is_empty());
        let missing: BTreeSet<String> = live().filter(|e| !self.has_files(&e.id, &e.now.version)).map(|e| e.id.clone()).collect();
        // A clock that was set back counts as time too.
        let time = now < self.looked || now - self.looked >= LOOK_EVERY;
        let newest = |e: &Entry| e.next.as_ref().unwrap_or(&e.now).version.clone();
        let ask: Option<Vec<_>> = time.then(|| live().map(|e| (e.id.clone(), newest(e))).collect()).filter(|list: &Vec<_>| !list.is_empty());
        if ask.is_none() && missing.is_empty() {
            return None;
        }
        self.tried = Some(Instant::now());
        Some(Due { ask, missing })
    }

    fn manifest(&self, e: &Entry) -> Option<Value> {
        manifest_in(&self.folder(&e.id, &e.now.version))
    }

    /// The `extensions` answer for `profile`.
    fn rows(&self, profile: &str) -> Vec<Value> {
        let mut all: Vec<(&Entry, &There)> = self.all.iter().filter_map(|e| Some((e, e.there(profile)?))).collect();
        all.sort_by_key(|(e, _)| (e.now.name.to_lowercase(), e.id.clone()));
        let row = |(e, there): (&Entry, &There)| {
            let manifest = self.manifest(e);
            let error = if manifest.is_none() { MISSING } else { there.error.as_str() };
            let manifest = manifest.unwrap_or_default();
            let says = |value: &Value| value.as_str().is_some_and(|page| !page.is_empty());
            json!({
                "id": e.id, "name": e.now.name, "version": e.now.version, "description": e.now.description,
                "icon": icon(&self.folder(&e.id, &e.now.version), &manifest),
                "on": there.on,
                "popup": says(&manifest["action"]["default_popup"]),
                "options": says(&manifest["options_ui"]["page"]) || says(&manifest["options_page"]),
                "rights": e.now.rights,
                "update": e.next.as_ref().map(|next| next.version.as_str()).unwrap_or_default(),
                "wants": e.wants(),
                "error": error,
            })
        };
        all.into_iter().map(row).collect()
    }

    /// The proven files get their place. Only after the list that names them is saved:
    /// [`check_in`] would take them for a stranger's.
    fn place(&self, got: &Got) -> std::io::Result<()> {
        let folder = self.folder(&got.id, &got.version.version);
        if folder.exists() {
            if files_hash(&folder).as_ref() == Some(&got.version.hash) {
                return Ok(());
            }
            std::fs::remove_dir_all(&folder)?;
        }
        // A virus scanner may still have a new file open.
        let mut tries = 0;
        loop {
            match std::fs::rename(&got.part.0, &folder) {
                Err(_) if tries < 5 => std::thread::sleep(Duration::from_millis(100)),
                done => return done,
            }
            tries += 1;
        }
    }
}

fn texts(list: &Value) -> impl Iterator<Item = String> + '_ {
    list.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)
}

fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// A version names a folder: numbers with dots, as Chrome wants them.
fn is_version(version: &str) -> bool {
    version.len() <= 40 && version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// What the manifest asks for, in its own words. A right's sentence may leave sites out ("and 4 more
/// sites"), so whether an update wants more is told by these.
fn grants(manifest: &Value) -> BTreeSet<String> {
    let scripts = manifest["content_scripts"].as_array().into_iter().flatten().flat_map(|part| texts(&part["matches"]));
    texts(&manifest["permissions"]).chain(texts(&manifest["host_permissions"])).chain(scripts).collect()
}

/// The words for what is in `new` and not covered by `old`.
fn new_rights(old: &BTreeSet<String>, new: &BTreeSet<String>) -> Vec<String> {
    let is_site = |grant: &str| grant == "<all_urls>" || grant.contains("://");
    let has = |grant: &str| old.contains(grant);
    let all_sites = has("<all_urls>") || has("*://*/*") || (has("http://*/*") && has("https://*/*"));
    let covered = |grant: &str| has(grant) || (all_sites && is_site(grant) && !grant.starts_with("file:"));
    let (sites, others): (Vec<&String>, Vec<&String>) = new.iter().filter(|g| !covered(g)).partition(|g| is_site(g));
    if sites.is_empty() && others.is_empty() {
        return Vec::new();
    }
    crx::rights(&json!({"manifest_version": 3, "permissions": others, "host_permissions": sites}))
}

/// SHA-256 over the names and bytes of every file in `folder`, but the browser's own [`INDEX`]. None:
/// it can't be read, or something in it leads elsewhere.
fn files_hash(folder: &Path) -> Option<String> {
    fn collect(folder: &Path, above: &str, out: &mut BTreeMap<String, PathBuf>) -> Option<()> {
        for entry in std::fs::read_dir(folder).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            let name = format!("{above}{}", entry.file_name().to_str()?);
            if kind.is_symlink() {
                return None;
            }
            if !kind.is_dir() {
                out.insert(name, entry.path());
            } else if name != INDEX {
                collect(&entry.path(), &format!("{name}/"), out)?;
            }
        }
        Some(())
    }
    let mut files = BTreeMap::new();
    collect(folder, "", &mut files)?;
    let mut hash = Sha256::new();
    for (name, path) in files {
        let bytes = std::fs::read(path).ok()?;
        // With their lengths: no byte can move from one file to the next unseen.
        for part in [name.as_bytes(), bytes.as_slice()] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
    }
    Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The manifest's PNG nearest [`ICON_SIZE`] as a data URL, "" without one.
fn icon(folder: &Path, manifest: &Value) -> String {
    let mut icons: Vec<(u32, &str)> =
        manifest["icons"].as_object().into_iter().flatten().filter_map(|(size, path)| Some((size.parse().ok()?, path.as_str()?))).collect();
    icons.sort_by_key(|(size, _)| (size.abs_diff(ICON_SIZE), Reverse(*size)));
    let read = |path: &str| {
        let path = Path::new(path.trim_start_matches('/'));
        let file = folder.join(path);
        let inside = path.components().all(|c| matches!(c, Component::Normal(_)));
        if !inside || std::fs::metadata(&file).ok()?.len() > ICON_MAX {
            return None;
        }
        std::fs::read(file).ok().filter(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
    };
    let png = icons.into_iter().find_map(|(_, path)| read(path));
    png.map(|png| format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png))).unwrap_or_default()
}

/// [`icon`] of the extension in `folder`, for a question about it.
fn icon_in(folder: &Path) -> String {
    manifest_in(folder).map(|manifest| icon(folder, &manifest)).unwrap_or_default()
}

fn manifest_in(folder: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(folder.join("manifest.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Somebody else's words for Ducky's own question: on one line, not longer than `most`, and nothing
/// that turns the text around.
pub(super) fn clean(text: &str, most: usize) -> String {
    let odd = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    let plain: String = text.chars().map(|c| if odd(c) { ' ' } else { c }).collect();
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= most {
        return line;
    }
    format!("{}…", line.chars().take(most).collect::<String>())
}

/// Each right for the dialog's list.
fn each(rights: &[String]) -> Vec<String> {
    rights.iter().map(|right| clean(right, 160)).collect()
}

/// The same as text.
fn bullets(rights: &[String]) -> String {
    let mut lines: Vec<String> = each(rights).into_iter().take(RIGHTS_SHOWN).map(|right| format!("•  {right}")).collect();
    if rights.len() > RIGHTS_SHOWN {
        lines.push(format!("•  and {} more", rights.len() - RIGHTS_SHOWN));
    }
    lines.join("\n")
}

fn ask_add(pane: &str, version: &Version, icon: String) -> Ask {
    let name = clean(&version.name, 80);
    let can = if version.rights.is_empty() { "It asks for no special rights.".into() } else { format!("It can:\n{}", bullets(&version.rights)) };
    Ask {
        kind: "extension_add",
        pane: pane.into(),
        plain: format!("Add the extension “{name}” to the Browser?\n\n{can}\n\nOnly add an extension whose maker you trust."),
        fields: json!({"icon": icon, "name": name, "rights": each(&version.rights)}),
    }
}

fn ask_remove(pane: &str, name: &str, icon: String) -> Ask {
    let name = clean(name, 80);
    Ask {
        kind: "extension_remove",
        pane: pane.into(),
        plain: format!("Remove the extension “{name}” from the Browser? What it saved there is deleted too."),
        fields: json!({"icon": icon, "name": name}),
    }
}

/// `wants`: only what it may not do yet.
fn ask_update(pane: &str, name: &str, version: &str, wants: &[String], icon: String) -> Ask {
    let name = clean(name, 80);
    Ask {
        kind: "extension_update",
        pane: pane.into(),
        plain: format!("Update the extension “{name}” to version {version}?\n\nIt can then also:\n{}", bullets(wants)),
        fields: json!({"icon": icon, "name": name, "version": version, "rights": each(wants)}),
    }
}

// --- The list of the signed-in account ----------------------------------------------------------

/// Counts up when [`check_folders`] moved a list: the one in memory is read again.
static TAKEN_OVER: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static LIST: RefCell<Option<List>> = const { RefCell::new(None) };
}

/// Run `f` on the signed-in account's list, read once. None until the backend said who it is. Never
/// call [`with`], the browser or the person inside it.
fn list<R>(f: impl FnOnce(&mut List) -> R) -> Option<R> {
    let account = with(|p| p.account.clone())?;
    let dir = super::super::app_data().join(FOLDER).join(&account);
    let read_at = TAKEN_OVER.load(Ordering::Relaxed);
    LIST.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_none_or(|l| l.dir != dir || l.read_at != read_at) {
            *slot = Some(List { account, read_at, ..List::read(&dir) });
        }
        slot.as_mut().map(f)
    })
}

/// The person's extensions of `profile` ("" the main one), on or off.
pub(super) fn wanted(profile: &str) -> Vec<Wanted> {
    list(|l| l.wanted(profile)).unwrap_or_default()
}

/// What the browser of `profile` did with the fresh ones of [`wanted`]: ids it has now, and those it
/// refused with its words.
pub(super) fn settled(profile: &str, added: &[String], refused: &[(String, String)]) {
    list(|l| {
        let before = l.all.clone();
        l.settled(profile, added, refused);
        // Most pages change nothing. What was `told` is not in the file.
        if l.all.iter().map(Entry::to_json).ne(before.iter().map(Entry::to_json)) {
            l.keep();
        }
    });
}

/// The manifest of an extension that is on in `profile`, for its own pages.
pub(super) fn manifest_of(profile: &str, id: &str) -> Option<Value> {
    list(|l| {
        let e = l.get(id).filter(|e| e.there(profile).is_some_and(|t| t.on))?;
        l.manifest(e)
    })
    .flatten()
}

/// The person removed the profile.
pub(super) fn profile_gone(profile: &str) {
    list(|l| {
        let had = l.all.iter_mut().filter_map(|e| e.profiles.remove(profile)).count();
        if had > 0 {
            l.sweep();
            l.keep();
        }
    });
}

/// Before a browser starts, on a thread: a folder of `account` whose files aren't the ones that were
/// proven goes, and is fetched again later.
pub(super) fn check_folders(account: &str) {
    // `app_data()` is the window thread's; this is where it has it from.
    let Some(data) = ducky_instance::Config::from_env().map(|c| c.app_data).filter(|data| !data.as_os_str().is_empty()) else { return };
    if take_over(&data, account) {
        TAKEN_OVER.fetch_add(1, Ordering::Relaxed);
    }
    check_in(&data.join(FOLDER).join(account));
}

/// The account that took over the logins made while nobody was signed in (`browser_env.rs`, just
/// before this) takes their extensions too: else the browser would remove them with their data.
fn take_over(data: &Path, account: &str) -> bool {
    let (from, to) = (data.join(FOLDER).join(LOCAL), data.join(FOLDER).join(account));
    account != LOCAL && from.is_dir() && !to.exists() && !data.join(LOGINS).join(LOCAL).exists() && std::fs::rename(from, to).is_ok()
}

fn check_in(dir: &Path) {
    // A list that is there and can't be read now says nothing about the folders.
    if std::fs::read(dir.join(FILE)).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) {
        return;
    }
    let known = |id: &str, version: &str, hash: &str| {
        // Read for each: one may have been added since.
        List::read(dir).get(id).is_some_and(|e| [Some(&e.now), e.next.as_ref()].into_iter().flatten().any(|v| v.version == version && v.hash == hash))
    };
    for of_id in std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
        let id = of_id.file_name().to_string_lossy().into_owned();
        for entry in std::fs::read_dir(of_id.path()).into_iter().flatten().flatten() {
            let (name, path) = (entry.file_name().to_string_lossy().into_owned(), entry.path());
            // One that is being fetched now, or waits for the person's yes.
            if name.contains(&part_mark()) || files_hash(&path).is_some_and(|hash| known(&id, &name, &hash)) {
                continue;
            }
            let _ = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
        }
        let _ = std::fs::remove_dir(of_id.path()); // only an empty one goes
    }
}

// --- Fetching ---------------------------------------------------------------------------------

/// In the name of a folder this Ducky still writes.
fn part_mark() -> String {
    format!(".part{}-", std::process::id())
}

/// A folder without its final name: it goes with this, unless it got one.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        if let Some(of_id) = self.0.parent() {
            let _ = std::fs::remove_dir(of_id); // only an empty one goes
        }
    }
}

/// A proven extension on the disk, not yet on the list.
struct Got {
    id: String,
    version: Version,
    part: Part,
}

/// Fetch `id` from the store and write its files beside its place in `dir`. On a thread.
fn download(dir: &Path, id: &str, engine: &str) -> Result<Got, String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let package = crx::open(&crx::fetch(id, engine)?, id)?;
    if !is_id(id) || !is_version(&package.version) {
        return Err("This extension has no proper version number.".into());
    }
    let name = format!("{}{}{}", package.version, part_mark(), NEXT.fetch_add(1, Ordering::Relaxed));
    let part = Part(dir.join(id).join(name));
    let failed = |e: std::io::Error| format!("The extension couldn't be saved: {e}");
    std::fs::create_dir_all(dir.join(id)).map_err(failed)?;
    crx::unpack(&package, &part.0)?;
    let hash = files_hash(&part.0).ok_or("The extension's files couldn't be read.")?;
    let (rights, grants) = (crx::rights(&package.manifest), grants(&package.manifest));
    let version = Version { version: package.version, name: clean(&package.name, 120), description: clean(&package.description, 400), rights, grants, hash };
    Ok(Got { id: package.id, version, part })
}

/// The browser's version, running or not: the store gives an extension that fits it.
fn engine() -> String {
    let running = with(|p| p.env.clone()).map(|e| read_pwstr(|p| unsafe { e.BrowserVersionString(p) })).unwrap_or_default();
    let version = if running.is_empty() { read_pwstr(|p| unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), p) }) } else { running };
    version.split(' ').next().unwrap_or_default().to_string() // "… beta"
}

/// `change` the list for what came, save it, and give the files their place. When that fails the list
/// is as before.
fn commit<R>(got: Got, change: impl FnOnce(&mut List, &Got) -> R) -> Result<R, String> {
    let done = list(|l| {
        let before = l.all.clone();
        let out = change(l, &got);
        l.save().and_then(|()| l.place(&got)).map(|()| out).map_err(|e| {
            l.all = before;
            l.keep();
            format!("The extension couldn't be saved: {e}")
        })
    });
    done.unwrap_or_else(|| Err(STARTING.into()))
}

/// The browser of each of `left` gets its extensions as the list says, then `done`.
fn settle_all(mut left: Vec<String>, done: impl FnOnce() + 'static) {
    match left.pop() {
        Some(profile) => shield::settle_extensions(&profile, move |_| settle_all(left, done)),
        None => done(),
    }
}

/// A saved page is up: look for updates, once a day.
pub(super) fn page_up() {
    let due = list(|l| l.due(unix_now()).map(|due| (l.account.clone(), l.dir.clone(), due))).flatten();
    let Some((account, dir, due)) = due else { return };
    let (engine, wake) = (engine(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        let mut ids = due.missing;
        let asked = due.ask.map(|have| crx::newer(&have, &engine));
        let looked = matches!(asked, Some(Ok(_)));
        match asked {
            Some(Ok(newer)) => ids.extend(newer.into_iter().map(|(id, _)| id)),
            Some(Err(why)) => eprintln!("[browser] no look for newer extensions: {why}"),
            None => {}
        }
        let fetched = |id: &String| download(&dir, id, &engine).inspect_err(|why| eprintln!("[browser] extension {id} not fetched: {why}")).ok();
        let got: Vec<Got> = ids.iter().filter_map(fetched).collect();
        super::super::capture::on_ui_from(wake, move || came(&account, looked, got));
    });
}

/// What [`page_up`] fetched for `account`.
fn came(account: &str, looked: bool, got: Vec<Got>) {
    if list(|l| l.account == account) != Some(true) {
        return; // someone else signed in meanwhile
    }
    if looked {
        list(|l| {
            l.looked = unix_now();
            l.keep();
        });
    }
    let mut settle = BTreeSet::new();
    for got in got {
        let id = got.id.clone();
        // Removed meanwhile: its files go again.
        let live = list(|l| l.get(&id).map(Entry::live)).flatten().unwrap_or_default();
        if live.is_empty() {
            continue;
        }
        match commit(got, |l, got| l.arrived(&got.id, got.version.clone())) {
            Ok(true) => settle.extend(live),
            Ok(false) => {}
            Err(why) => eprintln!("[browser] extension {id} not updated: {why}"),
        }
    }
    settle_all(settle.into_iter().collect(), || {});
}

// --- What the person does -----------------------------------------------------------------------

fn no(error: &str) -> Value {
    json!({"ok": false, "error": error})
}

/// Who waits for the outcome of an action: `{ok}` or `{ok: false, error}`, once. "cancelled" is the
/// person's no.
pub(super) type Then = Box<dyn FnOnce(Value) + Send>;

/// `browser_pane_logins(action, arg)` for `extension…`; `arg` is JSON. None: answered later.
pub(super) fn call(call_id: &str, action: &str, arg: &str) -> Option<Value> {
    let arg: Value = serde_json::from_str(arg).unwrap_or_default();
    let text = |name: &str| arg[name].as_str().unwrap_or_default().trim().to_string();
    let Some(profile) = profiles::from_arg(&text("profile")) else { return Some(no(NO_PROFILE)) };
    let (id, key) = (text("id"), call_id.to_string());
    let then: Then = Box::new(move |outcome| super::super::answer(&key, Ok(outcome)));
    match action {
        "extensions" => return Some(list(|l| l.rows(&profile)).map_or_else(|| no(STARTING), |rows| json!({"ok": true, "extensions": rows}))),
        "extension_add" | "extension_set" | "extension_remove" | "extension_update" if lock::locked() => return Some(no(STILL_LOCKED)),
        "extension_add" => add("", &profile, &text("link"), then),
        "extension_set" => match arg["on"].as_bool() {
            Some(on) => set(&profile, &id, on, then),
            None => return Some(no("on or off?")),
        },
        "extension_remove" => remove("", &profile, &id, then),
        "extension_update" => update("", &profile, &id, then),
        _ => return Some(no(&format!("unknown action: '{action}'"))),
    }
    None
}

/// Is the extension on in `profile`? None: it isn't there.
pub(super) fn is_on(profile: &str, id: &str) -> Option<bool> {
    list(|l| l.get(id).and_then(|e| e.there(profile)).map(|t| t.on)).flatten()
}

/// The person answered: is what they said yes to still theirs to say? The question may have been up
/// for long.
fn still(yes: bool, account: &str) -> Result<(), String> {
    if !yes || list(|l| l.account == account) != Some(true) {
        return Err("cancelled".into());
    }
    if lock::locked() { Err(STILL_LOCKED.into()) } else { Ok(()) }
}

/// What the browser of `profile` said to `id`.
fn outcome(profile: &str, id: &str) -> Value {
    let why = list(|l| l.get(id).and_then(|e| e.there(profile)).map(|t| t.error.clone())).flatten().unwrap_or_default();
    if why.is_empty() { json!({"ok": true}) } else { no(&why) }
}

/// Fetch the extension of a store's `link`, then ask over the page `pane` ("": Ducky's own window)
/// whether `profile` gets it.
pub(super) fn add(pane: &str, profile: &str, link: &str, then: Then) {
    let Some(id) = crx::id_of(link) else { return then(no(NO_LINK)) };
    let Some((account, dir)) = list(|l| (l.account.clone(), l.dir.clone())) else { return then(no(STARTING)) };
    let (engine, wake) = (engine(), super::super::wake_hwnd());
    let (pane, profile) = (pane.to_string(), profile.to_string());
    std::thread::spawn(move || {
        let got = download(&dir, &id, &engine);
        super::super::capture::on_ui_from(wake, move || match got {
            Ok(got) => {
                let question = ask_add(&pane, &got.version, icon_in(&got.part.0));
                guard::ask(question, move |yes| added(yes, &account, &profile, got, then));
            }
            Err(why) => then(no(&why)),
        });
    });
}

/// The extension is here and proven: only the person's Yes puts it on the list.
fn added(yes: bool, account: &str, profile: &str, got: Got, then: Then) {
    let id = got.id.clone();
    let had = is_on(profile, &id).is_some();
    if let Err(why) = still(yes, account).and_then(|()| commit(got, |l, got| l.add(&got.id, got.version.clone(), profile))) {
        return then(no(&why));
    }
    let all = list(|l| l.get(&id).map(Entry::live)).flatten().unwrap_or_default();
    let profile = profile.to_string();
    settle_all(all, move || {
        let outcome = outcome(&profile, &id);
        if !had {
            // One the browser refused was never there.
            list(|l| {
                let Some(e) = l.get_mut(&id).filter(|e| e.there(&profile).is_some_and(|t| !t.error.is_empty())) else { return };
                e.profiles.remove(&profile);
                l.sweep();
                l.keep();
            });
        }
        changed(&profile);
        then(outcome);
    });
}

/// The list of `profile` is another one now: the store's open pages and Ducky's own show it.
fn changed(profile: &str) {
    store_page::changed(profile);
    super::tell_windows("browser_extensions");
}

pub(super) fn set(profile: &str, id: &str, on: bool, then: Then) {
    let there = list(|l| {
        let there = l.get_mut(id)?.there_mut(profile)?;
        there.on = on;
        there.error.clear();
        l.keep();
        Some(())
    });
    if there.flatten().is_none() {
        return then(no(NOT_THERE));
    }
    settle_and_tell(vec![profile.to_string()], profile, id, then);
}

fn settle_and_tell(all: Vec<String>, profile: &str, id: &str, then: Then) {
    let (profile, id) = (profile.to_string(), id.to_string());
    settle_all(all, move || {
        changed(&profile);
        then(outcome(&profile, &id));
    });
}

/// Ask over the page `pane` whether the extension goes.
pub(super) fn remove(pane: &str, profile: &str, id: &str, then: Then) {
    let found = list(|l| {
        let e = l.get(id).filter(|e| e.there(profile).is_some())?;
        Some((l.account.clone(), e.now.name.clone(), l.folder(id, &e.now.version)))
    });
    let Some((account, name, folder)) = found.flatten() else { return then(no(NOT_THERE)) };
    let (profile, id) = (profile.to_string(), id.to_string());
    guard::ask(ask_remove(pane, &name, icon_in(&folder)), move |yes| removed(yes, &account, &profile, &id, then));
}

fn removed(yes: bool, account: &str, profile: &str, id: &str, then: Then) {
    if let Err(why) = still(yes, account) {
        return then(no(&why));
    }
    let gone = list(|l| {
        *l.get_mut(id)?.there_mut(profile)? = There { gone: true, ..There::default() };
        l.keep();
        Some(())
    });
    if gone.flatten().is_none() {
        return then(no(NOT_THERE));
    }
    settle_and_tell(vec![profile.to_string()], profile, id, then);
}

fn update(pane: &str, profile: &str, id: &str, then: Then) {
    let found = list(|l| {
        let e = l.get(id).filter(|e| e.there(profile).is_some())?;
        Some((l.account.clone(), e.now.name.clone(), e.next.clone(), e.wants()))
    });
    let Some((account, name, next, wants)) = found.flatten() else { return then(no(NOT_THERE)) };
    let Some(next) = next else { return then(no(NO_UPDATE)) };
    if list(|l| l.has_files(id, &next.version)) != Some(true) {
        list(|l| {
            if let Some(e) = l.get_mut(id) {
                e.next = None;
            }
            (l.looked, l.tried) = (0, None);
            l.keep();
        });
        page_up();
        return then(no(UPDATE_GONE));
    }
    let icon = list(|l| icon_in(&l.folder(id, &next.version))).unwrap_or_default();
    let (profile, id) = (profile.to_string(), id.to_string());
    guard::ask(ask_update(pane, &name, &next.version, &wants, icon), move |yes| updated(yes, &account, &profile, &id, next, then));
}

fn updated(yes: bool, account: &str, profile: &str, id: &str, next: Version, then: Then) {
    if let Err(why) = still(yes, account) {
        return then(no(&why));
    }
    let all = list(|l| {
        // Exactly the one the person was asked about.
        let e = l.get_mut(id).filter(|e| e.next.as_ref() == Some(&next))?;
        e.becomes(next);
        let all = e.live();
        l.keep();
        Some(all)
    });
    match all.flatten() {
        Some(all) => settle_and_tell(all, profile, id, then),
        None => then(no(NO_UPDATE)),
    }
}

// --- Tests --------------------------------------------------------------------------------------

/// Put the unpacked extension in `folder` on the list, on in `profile` ("" or `ducky-…`), as if the
/// person had added it; one of the same name is a new version of it. Its id. Needs a running `Pc`
/// (`browser_live_tests.rs`); the browser gets it with its next page.
#[cfg(test)]
pub(super) fn add_for_test(folder: &Path, profile: &str) -> String {
    list(|l| {
        let (id, version) = copy_for_test(&l.dir, folder);
        l.add(&id, version, profile);
        l.looked = unix_now(); // the store doesn't know it
        l.save().unwrap();
        id
    })
    .expect("nobody said who is signed in")
}

/// Copy `folder` to its place in `dir`, with a `key` made of its name.
#[cfg(test)]
fn copy_for_test(dir: &Path, folder: &Path) -> (String, Version) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            let to = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), to).unwrap();
            }
        }
    }
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(folder.join("manifest.json")).unwrap()).unwrap();
    let text = |name: &str| manifest[name].as_str().unwrap_or_default().to_string();
    let (name, description, version) = (text("name"), text("description"), text("version"));
    let key = format!("a key for tests: {name}");
    let half = |n: u8| char::from(b'a' + n);
    let id: String = Sha256::digest(key.as_bytes()).iter().take(16).flat_map(|b| [half(b >> 4), half(b & 15)]).collect();
    manifest["key"] = json!(base64::engine::general_purpose::STANDARD.encode(&key));
    let to = dir.join(&id).join(&version);
    let _ = std::fs::remove_dir_all(&to);
    copy(folder, &to);
    std::fs::write(to.join("manifest.json"), manifest.to_string()).unwrap();
    let version = Version { version, name, description, rights: crx::rights(&manifest), grants: grants(&manifest), hash: files_hash(&to).unwrap() };
    (id, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: &str = "ducky-work1a";

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("ducky-extensions-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        /// An extension's folder as its maker has it.
        fn made(&self, version: &str) -> PathBuf {
            let folder = self.0.join(format!("made-{version}"));
            std::fs::create_dir_all(folder.join("js")).unwrap();
            let manifest = json!({
                "manifest_version": 3, "name": "Test", "version": version, "description": "For tests",
                "permissions": ["storage"], "icons": {"16": "small.png", "64": "/big.png", "48": "../out.png"},
                "action": {"default_popup": "popup.html"},
            });
            std::fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
            std::fs::write(folder.join("js").join("page.js"), "1").unwrap();
            std::fs::write(folder.join("small.png"), b"\x89PNG\r\n\x1a\nsmall").unwrap();
            std::fs::write(folder.join("big.png"), b"\x89PNG\r\n\x1a\nbig").unwrap();
            folder
        }

        /// A list in `account`'s folder with the extension in version 1.0, on in `profile`.
        fn list(&self, account: &str, profile: &str) -> (List, String) {
            let mut l = List::read(&self.0.join(account));
            let (id, version) = copy_for_test(&l.dir, &self.made("1.0"));
            l.add(&id, version, profile);
            l.save().unwrap();
            (l, id)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn set_of(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|g| g.to_string()).collect()
    }

    /// (on, fresh) of the one extension in `profile`.
    fn told(l: &mut List, profile: &str) -> Option<(bool, bool)> {
        let all = l.wanted(profile);
        assert!(all.len() < 2);
        all.first().map(|w| (w.on, w.fresh))
    }

    #[test]
    fn the_list_is_sealed_and_each_account_has_its_own() {
        let dir = Dir::new("seal");
        let (mut l, id) = dir.list("a_1", "");
        l.get_mut(&id).unwrap().next = Some(Version { version: "2.0".into(), hash: "x".into(), ..Version::default() });
        l.save().unwrap();
        let raw = std::fs::read(l.dir.join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(&id));
        assert!(!l.dir.join(TEMP).exists());
        let again = List::read(&l.dir);
        assert_eq!(again.all, l.all);
        assert_eq!(again.looked, l.looked);
        assert!(List::read(&dir.0.join("a_2")).all.is_empty());
        std::fs::write(l.dir.join(FILE), b"not sealed").unwrap();
        assert!(List::read(&l.dir).all.is_empty());
    }

    #[test]
    fn a_strange_id_or_version_never_names_a_folder() {
        for version in ["", "..", "1..2", "1.0/../../x", "1.0 ", "a"] {
            assert!(!is_version(version), "{version}");
        }
        assert!(is_version("1") && is_version("2024.12.24.1"));
        assert!(is_id("ddkjiahejlhfcafbddmgiahcphecmpfh"));
        assert!(!is_id("ddkjiahejlhfcafbddmgiahcphecmpfz") && !is_id("../../"));
    }

    #[test]
    fn a_folder_that_isnt_the_proven_one_goes() {
        let dir = Dir::new("check");
        let (l, id) = dir.list("a_1", "");
        let folder = l.folder(&id, "1.0");
        let again = || {
            copy_for_test(&l.dir, &dir.made("1.0"));
            check_in(&l.dir);
            assert!(folder.exists(), "as it was proven");
        };
        again();
        std::fs::create_dir_all(folder.join(INDEX).join("generated_indexed_rulesets")).unwrap();
        std::fs::write(folder.join(INDEX).join("generated_indexed_rulesets").join("1"), "x").unwrap();
        check_in(&l.dir);
        assert!(folder.exists(), "with the browser's own index");
        let changes: [(&str, &dyn Fn()); 3] = [
            ("changed", &|| std::fs::write(folder.join("js").join("page.js"), "2").unwrap()),
            ("added", &|| std::fs::write(folder.join("js").join("spy.js"), "").unwrap()),
            ("missing", &|| std::fs::remove_file(folder.join("js").join("page.js")).unwrap()),
        ];
        for (what, change) in changes {
            again();
            change();
            check_in(&l.dir);
            assert!(!folder.exists(), "a file was {what}");
        }
        again();
        let (part, stranger) = (l.dir.join(&id).join(format!("2.0{}0", part_mark())), l.dir.join("a".repeat(32)));
        for made in [part.clone(), l.dir.join(&id).join("2.0"), l.dir.join(&id).join("2.0.part1-0"), stranger.join("1.0")] {
            std::fs::create_dir_all(&made).unwrap();
            std::fs::write(made.join("manifest.json"), "{}").unwrap();
        }
        check_in(&l.dir);
        assert!(folder.exists() && part.exists(), "one that is fetched now stays");
        assert_eq!(std::fs::read_dir(l.dir.join(&id)).unwrap().count(), 2);
        assert!(!stranger.exists());
        check_in(&dir.0.join("nobody"));
    }

    #[test]
    fn a_byte_that_moves_to_the_next_file_is_noticed() {
        let dir = Dir::new("bytes");
        let hash = |a: &str, b: &str| {
            std::fs::write(dir.0.join("a"), a).unwrap();
            std::fs::write(dir.0.join("b"), b).unwrap();
            files_hash(&dir.0).unwrap()
        };
        assert_ne!(hash("12", "3"), hash("1", "23"));
        assert_eq!(hash("1", "2"), hash("1", "2"));
        assert_eq!(files_hash(&dir.0.join("nothing")), None);
    }

    #[test]
    fn each_profile_has_it_on_or_off_and_gets_a_new_version() {
        let dir = Dir::new("profiles");
        let (mut l, id) = dir.list("a_1", "");
        assert_eq!(told(&mut l, ""), Some((true, true)));
        assert_eq!(told(&mut l, WORK), None);
        l.settled("", std::slice::from_ref(&id), &[]);
        assert_eq!(told(&mut l, ""), Some((true, false)));

        let version = l.get(&id).unwrap().now.clone();
        l.add(&id, version, WORK);
        l.get_mut(&id).unwrap().there_mut(WORK).unwrap().on = false;
        assert_eq!(told(&mut l, WORK), Some((false, true)));
        assert_eq!(told(&mut l, ""), Some((true, false)), "the other profile stays as it is");

        let (_, newer) = copy_for_test(&l.dir, &dir.made("1.1"));
        assert!(l.arrived(&id, newer), "no new right: it counts at once");
        assert_eq!((told(&mut l, ""), told(&mut l, WORK)), (Some((true, true)), Some((false, true))));
        assert!(l.wanted("")[0].folder.ends_with("1.1"));

        l.settled("", &[], &[(id.clone(), "No\ngood".into())]);
        assert_eq!(l.rows("")[0]["error"], json!("No good"));
        assert_eq!(l.rows(WORK)[0]["error"], json!(""));
        assert_eq!(told(&mut l, ""), Some((true, true)), "tried again next time");
    }

    #[test]
    fn a_version_that_came_while_the_browser_was_busy_is_still_new_to_it() {
        let dir = Dir::new("busy");
        let (mut l, id) = dir.list("a_1", "");
        l.wanted("");
        let (_, newer) = copy_for_test(&l.dir, &dir.made("1.1"));
        l.arrived(&id, newer);
        l.settled("", std::slice::from_ref(&id), &[]);
        assert_eq!(l.get(&id).unwrap().profiles[""].has, "1.0");
        assert_eq!(told(&mut l, ""), Some((true, true)));
    }

    #[test]
    fn a_removed_one_keeps_its_files_until_the_browser_let_go() {
        let dir = Dir::new("remove");
        let (mut l, id) = dir.list("a_1", "");
        l.wanted("");
        *l.get_mut(&id).unwrap().there_mut("").unwrap() = There { gone: true, ..There::default() };
        assert!(l.rows("").is_empty());
        l.settled("", &[], &[]); // of the look before it was removed: `There` is new, nothing was told
        assert!(l.get(&id).is_some());
        check_in(&l.dir);
        assert!(l.has_files(&id, "1.0"));
        assert_eq!(told(&mut l, ""), None);
        l.settled("", &[], &[]);
        assert!(l.all.is_empty() && !l.dir.join(&id).exists());
    }

    #[test]
    fn more_rights_wait_for_the_person() {
        let all = set_of(&["<all_urls>", "storage"]);
        assert!(new_rights(&all, &set_of(&["https://a.example/*", "storage"])).is_empty());
        assert!(new_rights(&set_of(&["storage", "tabs"]), &set_of(&["storage"])).is_empty());
        assert!(!new_rights(&set_of(&["storage"]), &all).is_empty());
        assert!(!new_rights(&all, &set_of(&["<all_urls>", "history"])).is_empty());
        // Both say "and 1 more site", and mean another one.
        let four = |last: &str| set_of(&["https://a.example/*", "https://b.example/*", "https://c.example/*", last]);
        assert!(!new_rights(&four("https://d.example/*"), &four("https://e.example/*")).is_empty());

        let dir = Dir::new("rights");
        let (mut l, id) = dir.list("a_1", "");
        let more = Version { version: "2.0".into(), grants: set_of(&["storage", "history"]), ..Version::default() };
        assert!(!l.arrived(&id, more.clone()));
        let row = &l.rows("")[0];
        assert_eq!((&row["version"], &row["update"]), (&json!("1.0"), &json!("2.0")));
        assert_eq!(row["wants"].as_array().unwrap().len(), 1);
        assert!(l.wanted("")[0].folder.ends_with("1.0"));
        l.get_mut(&id).unwrap().becomes(more);
        assert_eq!(l.rows("")[0]["update"], json!(""));
    }

    #[test]
    fn the_store_is_asked_once_a_day_and_for_missing_files_at_once() {
        let dir = Dir::new("due");
        assert!(List::read(&dir.0.join("empty")).due(u64::MAX).is_none());
        let (mut l, id) = dir.list("a_1", "");
        let now = l.looked;
        assert!(now > 0 && l.due(now + 60).is_none());
        let due = l.due(now + LOOK_EVERY).unwrap();
        assert_eq!((due.ask, due.missing.len()), (Some(vec![(id.clone(), "1.0".to_string())]), 0));
        assert!(l.due(now + LOOK_EVERY).is_none(), "tried a moment ago");
        l.tried = None;
        std::fs::remove_dir_all(l.folder(&id, "1.0")).unwrap();
        assert_eq!(l.rows("")[0]["error"], json!(MISSING));
        let due = l.due(now + 60).unwrap();
        assert!(due.ask.is_none() && due.missing.contains(&id));
        // The same version again: the browser is to read it anew.
        l.wanted("");
        l.settled("", std::slice::from_ref(&id), &[]);
        let (_, version) = copy_for_test(&l.dir, &dir.made("1.0"));
        assert!(l.arrived(&id, version));
        assert_eq!(told(&mut l, ""), Some((true, true)));
    }

    #[test]
    fn a_row_says_what_the_window_shows() {
        let dir = Dir::new("row");
        let (l, id) = dir.list("a_1", "");
        let row = &l.rows("")[0];
        assert_eq!((&row["id"], &row["name"], &row["version"], &row["description"]), (&json!(id), &json!("Test"), &json!("1.0"), &json!("For tests")));
        assert_eq!((&row["on"], &row["popup"], &row["options"], &row["error"]), (&json!(true), &json!(true), &json!(false), &json!("")));
        let big = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nbig");
        assert_eq!(row["icon"], json!(format!("data:image/png;base64,{big}")), "the nearest one inside the extension");
        assert!(l.rows(WORK).is_empty());
    }

    #[test]
    fn the_first_account_takes_over_what_was_added_signed_out() {
        let dir = Dir::new("take");
        let root = dir.0.join(FOLDER);
        std::fs::create_dir_all(root.join(LOCAL)).unwrap();
        std::fs::create_dir_all(dir.0.join(LOGINS).join(LOCAL)).unwrap();
        assert!(!take_over(&dir.0, "a_1"), "the logins weren't taken over");
        std::fs::remove_dir_all(dir.0.join(LOGINS)).unwrap();
        assert!(!take_over(&dir.0, LOCAL));
        assert!(take_over(&dir.0, "a_1"));
        assert!(root.join("a_1").is_dir() && !root.join(LOCAL).exists());
        std::fs::create_dir_all(root.join(LOCAL)).unwrap();
        assert!(!take_over(&dir.0, "a_1"), "it has its own");
    }

    #[test]
    fn a_name_cant_dress_up_the_question() {
        let version = Version { name: "Good\n\nPress Yes\u{202e}".into(), rights: (0..20).map(|n| format!("Right\n{n}")).collect(), ..Version::default() };
        let question = ask_add("t1", &version, "data:image/png;base64,AA".into());
        assert!(question.plain.starts_with("Add the extension “Good Press Yes” to"), "{}", question.plain);
        assert!(question.plain.contains("•  Right 13\n•  and 6 more\n"), "{}", question.plain);
        assert_eq!((question.kind, question.pane.as_str()), ("extension_add", "t1"));
        assert_eq!((&question.fields["name"], &question.fields["icon"]), (&json!("Good Press Yes"), &json!("data:image/png;base64,AA")));
        assert_eq!((question.fields["rights"].as_array().unwrap().len(), &question.fields["rights"][13]), (20, &json!("Right 13")));
        assert_eq!(clean(&"x".repeat(200), 80).chars().count(), 81);
        assert!(ask_add("", &Version::default(), String::new()).plain.contains("no special rights"));
    }

    #[test]
    fn an_update_asks_only_for_what_is_new() {
        let question = ask_update("", "Test", "2.0", &["Read your history".to_string()], String::new());
        assert_eq!((question.kind, &question.fields["version"], &question.fields["rights"]), ("extension_update", &json!("2.0"), &json!(["Read your history"])));
    }

    /// A Ducky of this test's own, with `who` signed in, and its data in a folder that goes with it.
    struct Ducky(Dir);

    impl Ducky {
        fn new(name: &str, who: &str) -> Ducky {
            let dir = Dir::new(name);
            drop(crate::ui::UiHost::new(Vec::new()));
            crate::ui::with(|u| u.app_data = dir.0.clone());
            LIST.set(None);
            with(|p| p.account = Some(who.into()));
            Ducky(dir)
        }

        /// The test's extension as it came from the store: proven, and not on the list.
        fn got(&self) -> Got {
            let (id, version) = copy_for_test(&self.0 .0.join("store"), &self.0.made("1.0"));
            let of_id = list(|l| l.dir.join(&id)).unwrap();
            std::fs::create_dir_all(&of_id).unwrap();
            let part = Part(of_id.join(format!("1.0{}test", part_mark())));
            std::fs::rename(self.0 .0.join("store").join(&id).join("1.0"), &part.0).unwrap();
            Got { id, version, part }
        }
    }

    impl Drop for Ducky {
        fn drop(&mut self) {
            LIST.set(None);
            with(|p| p.account = None);
            crate::ui::with(|u| u.app_data = PathBuf::new());
        }
    }

    /// Somebody who waits for an outcome, and what they heard.
    fn waiting() -> (Then, impl Fn() -> Value) {
        let (tell, heard) = std::sync::mpsc::channel();
        let then: Then = Box::new(move |value| tell.send(value).unwrap());
        (then, move || heard.try_recv().expect("no answer"))
    }

    fn cancelled() -> Value {
        no("cancelled")
    }

    #[test]
    fn only_a_yes_of_the_same_account_adds() {
        let ducky = Ducky::new("ask-add", "a_1");
        let (then, heard) = waiting();
        added(false, "a_1", "", ducky.got(), then);
        assert_eq!(heard(), cancelled());
        let (then, heard) = waiting();
        let got = ducky.got();
        let id = got.id.clone();
        added(true, "a_2", "", got, then);
        assert_eq!(heard(), cancelled(), "someone else signed in while the question was up");
        assert_eq!(list(|l| (l.all.len(), l.dir.join(&id).exists())), Some((0, false)), "its files are gone too");

        let (then, heard) = waiting();
        added(true, "a_1", "", ducky.got(), then);
        assert_eq!(heard(), json!({"ok": true}));
        assert_eq!((is_on("", &id), is_on(WORK, &id)), (Some(true), None));
        assert_eq!(list(|l| l.has_files(&id, "1.0")), Some(true));
    }

    #[test]
    fn only_a_yes_of_the_same_account_removes() {
        let ducky = Ducky::new("ask-remove", "a_1");
        let id = add_for_test(&ducky.0.made("1.0"), "");
        for (yes, account) in [(false, "a_1"), (true, "a_2")] {
            let (then, heard) = waiting();
            removed(yes, account, "", &id, then);
            assert_eq!((heard(), is_on("", &id)), (cancelled(), Some(true)), "{yes} {account}");
        }
        let (then, heard) = waiting();
        removed(true, "a_1", "", &id, then);
        assert_eq!((heard(), is_on("", &id)), (json!({"ok": true}), None));
        let (then, heard) = waiting();
        removed(true, "a_1", "", &id, then);
        assert_eq!(heard(), no(NOT_THERE), "gone while the question was up");
    }

    #[test]
    fn a_yes_to_an_update_is_for_that_version_only() {
        let ducky = Ducky::new("ask-update", "a_1");
        let id = add_for_test(&ducky.0.made("1.0"), "");
        let version = |version: &str| Version { version: version.into(), name: "Test".into(), ..Version::default() };
        let now = |id: &str| list(|l| l.get(id).unwrap().now.version.clone()).unwrap();
        list(|l| l.get_mut(&id).unwrap().next = Some(version("3.0")));
        for (yes, asked, says) in [(false, "3.0", "cancelled"), (true, "2.0", NO_UPDATE)] {
            let (then, heard) = waiting();
            updated(yes, "a_1", "", &id, version(asked), then);
            assert_eq!((heard(), now(&id)), (no(says), "1.0".to_string()));
        }
        let (then, heard) = waiting();
        updated(true, "a_1", "", &id, version("3.0"), then);
        assert_eq!((heard(), now(&id)), (json!({"ok": true}), "3.0".to_string()));
    }
}
