//! Browser-tab logins at rest (`frontend/ui_web/browser_vault.py`).
//!
//! Default (`memory`): panes run InPrivate in their own profile folder, so no cookie or
//! login reaches the disk. With the browser pref `keepLogins` (`saved`), panes use the
//! saved profile, and the key Chromium seals its cookies with (Local State
//! `os_crypt.encrypted_key`: plain user DPAPI) is on disk only while Ducky runs. The rest
//! of the time a Windows Hello key holds it: TPM-bound, never exported, and every unlock
//! asks for the person's face, fingerprint or PIN. A watcher process takes the plain copy
//! out of Local State once Ducky and its browser have exited, however they exit.
//!
//! The cookie key is never logged; errors name only the step that failed.
//! Every call here blocks (files, DPAPI, Hello's prompt): only on a blocking thread.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{Map, Value};

use crate::store::seal;

#[cfg(windows)]
const KEY_LEAF: &str = "UEFN-Ducky/Browser/Logins";
#[cfg(windows)]
const PROMPT: &str = "Unlock your saved Browser logins in UEFN Ducky";
const LEGACY_LOGIN_FILES: [&str; 8] = [
    "Network/Cookies", "Network/Cookies-journal", "Cookies", "Cookies-journal",
    "Login Data", "Login Data-journal", "Web Data", "Web Data-journal",
];

/// What holds the cookie key while Ducky is closed: Windows Hello, the OS seal on Linux,
/// a fake in tests. Encrypt is free; decrypt may ask the person.
pub trait Sealer {
    fn create(&self, hwnd: isize) -> Result<(), String>;
    fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, String>;
    fn decrypt(&self, data: &[u8], hwnd: isize) -> Result<Vec<u8>, String>;
}

/// `saved`: the profile that keeps logins; anything else: the one InPrivate panes use.
pub fn profile_dir(mode: &str) -> PathBuf {
    let p = crate::app_data_dir().join(if mode == "saved" { "webview2_browser" } else { "webview2_browser_private" });
    let _ = std::fs::create_dir_all(&p);
    p
}

fn local_state(profile: &Path) -> PathBuf {
    profile.join("EBWebView").join("Local State")
}

fn vault(profile: &Path) -> PathBuf {
    profile.join("logins.hello")
}

fn read_state(profile: &Path) -> Map<String, Value> {
    match std::fs::read(local_state(profile)).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `json.dumps(state, separators=(",", ":"))`: compact, non-ASCII as `\uXXXX`.
/// ponytail: floats print as serde_json prints them, not Python's repr; Chromium reads both.
pub fn state_bytes(state: &Map<String, Value>) -> Vec<u8> {
    let text = serde_json::to_string(state).unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if (' '..='~').contains(&ch) {
            out.push(ch);
        } else {
            out.extend(ch.encode_utf16(&mut [0; 2]).iter().map(|u| format!("\\u{u:04x}")));
        }
    }
    out.into_bytes()
}

/// Temp file in the same folder, then rename over the target.
/// ponytail: no retry on a sharing violation (Python's replace_with_retries); add it if
/// an antivirus scan ever holds Local State.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".{}.tmp", crate::api::uuid4()));
    let done = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done.map_err(|e| e.to_string())
}

fn write_state(profile: &Path, state: &Map<String, Value>) -> Result<(), String> {
    write_atomic(&local_state(profile), &state_bytes(state))
}

/// The DPAPI blob of Chromium's cookie key, or None when Local State has none.
fn sealed_key(state: &Map<String, Value>) -> Option<Vec<u8>> {
    let raw = state.get("os_crypt")?.get("encrypted_key")?.as_str().unwrap_or("");
    let blob = BASE64.decode(raw).ok()?;
    blob.strip_prefix(b"DPAPI").map(<[u8]>::to_vec)
}

fn drop_key(state: &mut Map<String, Value>) {
    if let Some(Value::Object(os)) = state.get_mut("os_crypt") {
        os.remove("encrypted_key");
    }
}

/// True while a browser process holds the profile (Chromium's lockfile is open): a
/// rename onto itself is refused then. A stale lockfile from a crash doesn't count.
pub fn browser_running(profile: &Path) -> bool {
    let lock = profile.join("EBWebView").join("lockfile");
    lock.exists() && std::fs::rename(&lock, &lock).is_err()
}

/// Put the cookie key back for this run (the sealer asks); "" or why the saved logins
/// stay locked. The first time it only creates the Hello key: nothing is locked yet.
/// `Ok(true)` asks the caller to start the watcher.
pub fn unlock_in(profile: &Path, hwnd: isize, sealer: &dyn Sealer) -> Result<bool, String> {
    if browser_running(profile) {
        return Ok(false); // this Ducky (or one before it) already unlocked it
    }
    let vault = vault(profile);
    if vault.is_file() {
        let blob = std::fs::read(&vault).map_err(|e| e.to_string())?;
        let key = sealer.decrypt(&blob, hwnd)?;
        let dpapi = seal::protect(&key, None).map_err(|e| e.0)?;
        let mut state = read_state(profile);
        let os = state.entry("os_crypt").or_insert_with(|| Value::Object(Map::new()));
        if !os.is_object() {
            *os = Value::Object(Map::new());
        }
        if let Value::Object(os) = os {
            os.insert("encrypted_key".into(), Value::String(BASE64.encode([b"DPAPI", &dpapi[..]].concat())));
        }
        write_state(profile, &state)?;
    } else {
        sealer.create(hwnd)?;
    }
    Ok(true)
}

/// Seal Chromium's cookie key and take it out of Local State, only while no browser
/// holds the profile. "" when locked (or nothing to lock). A key that couldn't be sealed
/// is never dropped.
pub fn lock_in(profile: &Path, sealer: &dyn Sealer) -> String {
    if browser_running(profile) {
        return "the browser still has the profile open".into();
    }
    let mut state = read_state(profile);
    let Some(sealed) = sealed_key(&state) else { return String::new() };
    let locked = seal::unprotect(&sealed, None)
        .map_err(|e| e.0)
        .and_then(|key| sealer.encrypt(&key))
        .and_then(|blob| write_atomic(&vault(profile), &blob));
    if let Err(why) = locked {
        return format!("not locked, the key stays as it was: {why}");
    }
    drop_key(&mut state);
    write_state(profile, &state).err().unwrap_or_default()
}

/// Memory-only mode: logins an older Ducky left in the saved profile with no Hello lock
/// are deleted (cookie key and login files), so nothing stealable stays on disk.
pub fn forget_unlocked_in(profile: &Path) {
    if vault(profile).is_file() || browser_running(profile) {
        return; // locked by Hello, or in use
    }
    let mut state = read_state(profile);
    if sealed_key(&state).is_none() {
        return;
    }
    let base = profile.join("EBWebView").join("Default");
    for rel in LEGACY_LOGIN_FILES {
        match std::fs::remove_file(base.join(rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("browser_vault: could not delete {rel}: {e}"),
            _ => {}
        }
    }
    drop_key(&mut state);
    let _ = write_state(profile, &state);
}

/// The sealer this OS uses: Windows Hello, or the OS seal elsewhere.
pub fn default_sealer() -> Result<Box<dyn Sealer>, String> {
    #[cfg(windows)]
    return Ok(Box::new(hello::Hello::new()?));
    #[cfg(not(windows))]
    return Ok(Box::new(OsSeal));
}

/// Linux stand-in for Windows Hello: the OS seal (`secrets.seal`, entropy `browser-vault`).
/// ponytail: no per-unlock prompt; add one (polkit / fprintd) if Linux wants Hello's ask.
pub struct OsSeal;

impl Sealer for OsSeal {
    fn create(&self, _hwnd: isize) -> Result<(), String> {
        Ok(())
    }
    fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        seal::protect(data, Some(b"browser-vault")).map_err(|e| e.0)
    }
    fn decrypt(&self, data: &[u8], _hwnd: isize) -> Result<Vec<u8>, String> {
        seal::unprotect(data, Some(b"browser-vault")).map_err(|e| e.0)
    }
}

/// The browser pref `keepLogins` in every plugin's prefs (`prefs_plugin_get("browser")`):
/// false unless set.
pub fn keeps_logins(prefs: &Value) -> bool {
    crate::store::pyjson::truthy(&prefs["browser"]["keepLogins"])
}

/// `keep_logins`: the signed-in account's browser pref, false when it can't be read.
pub async fn keep_logins(api: std::sync::Arc<crate::api::Api>) -> bool {
    let Some(prefs) = crate::plugins::host_cache::methods().remove("plugin_prefs_get_all") else { return false };
    match (prefs.run)(api, Map::new()).await {
        Ok(answer) => keeps_logins(&answer["prefs"]),
        Err(_) => false,
    }
}

pub fn hello_available() -> bool {
    #[cfg(windows)]
    return hello::Hello::new().is_ok();
    #[cfg(not(windows))]
    return true;
}

/// [`unlock_in`] on the saved profile; starts the watcher once unlocked.
pub fn unlock(hwnd: isize) -> String {
    if cfg!(target_os = "macos") {
        // ponytail: WebKit keeps the saved store's cookies itself (no Chromium key to seal);
        // add a Touch ID ask (LocalAuthentication) if macOS wants Hello's prompt.
        return String::new();
    }
    let profile = profile_dir("saved");
    match default_sealer().and_then(|s| unlock_in(&profile, hwnd, s.as_ref())) {
        Ok(started) => {
            if started {
                start_watcher();
            }
            String::new()
        }
        Err(why) => {
            eprintln!("browser_vault: saved browser logins stay locked: {why}");
            why
        }
    }
}

pub fn lock() -> String {
    match default_sealer() {
        Ok(s) => lock_in(&profile_dir("saved"), s.as_ref()),
        Err(why) => format!("not locked, the key stays as it was: {why}"),
    }
}

pub fn forget_unlocked_logins() {
    forget_unlocked_in(&profile_dir("saved"));
}

/// `--browser-relock <pid>`: wait for Ducky and its browser to exit, then lock. Exit code.
pub fn relock_after(pid: u32, wait: Duration) -> i32 {
    wait_for_exit(pid);
    let deadline = Instant::now() + wait;
    while browser_running(&profile_dir("saved")) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    let why = lock();
    if !why.is_empty() {
        eprintln!("browser_vault: relock: {why}");
    }
    i32::from(!why.is_empty())
}

#[cfg(windows)]
fn wait_for_exit(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    // SAFETY: a handle we open, wait on and close; a gone pid gives a null handle.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            WaitForSingleObject(h, 4_000_000_000); // ~46 days: the longest finite wait
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_exit(pid: u32) {
    // ponytail: /proc poll (Linux); macOS never starts the watcher.
    while Path::new(&format!("/proc/{pid}")).exists() {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A process outside Ducky that locks the saved logins once this one has exited.
/// The binary answers `--browser-relock <pid>` with [`relock_after`].
pub fn start_watcher() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--browser-relock", &std::process::id().to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW; breakaway from the job first.
        for extra in [0x0100_0000u32, 0] {
            if cmd.creation_flags(0x8 | 0x200 | 0x0800_0000 | extra).spawn().is_ok() {
                return;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = cmd.spawn();
}

#[cfg(windows)]
mod hello {
    //! One RSA key in the Windows Hello (Passport) key store: encrypt is free, decrypt asks.
    use windows_sys::Win32::Security::Cryptography::{
        NCryptCreatePersistedKey, NCryptDecrypt, NCryptEncrypt, NCryptFinalizeKey, NCryptFreeObject,
        NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
    };

    use super::{Sealer, KEY_LEAF, PROMPT};

    const PROVIDER: &str = "Microsoft Passport Key Storage Provider";
    const NTE_BAD_KEYSET: u32 = 0x8009_0016;
    const NTE_NOT_FOUND: u32 = 0x8009_0011;
    const PAD_PKCS1: u32 = 0x2;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn ok(status: i32, what: &str) -> Result<(), String> {
        if status == 0 { Ok(()) } else { Err(format!("{what} failed (0x{:08X})", status as u32)) }
    }

    /// Frees an NCrypt handle when dropped.
    struct Handle(usize);
    impl Drop for Handle {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: a handle NCrypt gave us, freed once.
                unsafe { NCryptFreeObject(self.0) };
            }
        }
    }

    pub struct Hello {
        name: Vec<u16>,
    }

    fn user_sid() -> Result<String, String> {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .creation_flags(0x0800_0000)
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let sid = text.trim().rsplit(',').next().unwrap_or("").trim().trim_matches('"').to_string();
        if sid.starts_with("S-1-") { Ok(sid) } else { Err("Couldn't read this Windows user's id".into()) }
    }

    impl Hello {
        pub fn new() -> Result<Self, String> {
            let me = Self { name: w(&format!("{}//{KEY_LEAF}", user_sid()?)) };
            me.provider()?;
            Ok(me)
        }

        fn provider(&self) -> Result<Handle, String> {
            let mut prov = 0usize;
            let name = w(PROVIDER);
            // SAFETY: out-pointer to a local; the name outlives the call.
            ok(unsafe { NCryptOpenStorageProvider(&mut prov, name.as_ptr(), 0) }, "Opening Windows Hello")?;
            Ok(Handle(prov))
        }

        fn open(&self, prov: &Handle) -> Result<Option<Handle>, String> {
            let mut key = 0usize;
            // SAFETY: as above.
            let status = unsafe { NCryptOpenKey(prov.0, &mut key, self.name.as_ptr(), 0, 0) };
            if matches!(status as u32, NTE_BAD_KEYSET | NTE_NOT_FOUND) {
                return Ok(None);
            }
            ok(status, "Opening the Windows Hello key")?;
            Ok(Some(Handle(key)))
        }

        fn set(key: &Handle, name: &str, value: &[u8]) -> i32 {
            let name = w(name);
            // SAFETY: NCrypt copies `value`; both buffers outlive the call.
            unsafe { NCryptSetProperty(key.0, name.as_ptr(), value.as_ptr(), value.len() as u32, 0) }
        }

        fn context(key: &Handle, hwnd: isize) {
            if hwnd != 0 {
                Self::set(key, "HWND Handle", &(hwnd as usize).to_ne_bytes());
            }
            let msg: Vec<u8> = w(PROMPT).iter().flat_map(|u| u.to_ne_bytes()).collect();
            Self::set(key, "Use Context", &msg);
        }

        fn crypt(&self, data: &[u8], hwnd: isize, decrypt: bool) -> Result<Vec<u8>, String> {
            let prov = self.provider()?;
            let key = self.open(&prov)?.ok_or("The Windows Hello key for saved logins is gone")?;
            if decrypt {
                Self::context(&key, hwnd);
            }
            let mut out = vec![0u8; 512]; // one call: a sizing call would ask twice
            let mut size = 0u32;
            let (len, cap, pad) = (data.len() as u32, out.len() as u32, std::ptr::null());
            // SAFETY: input and output buffers outlive the call; `size` is a local.
            let status = unsafe {
                if decrypt {
                    NCryptDecrypt(key.0, data.as_ptr(), len, pad, out.as_mut_ptr(), cap, &mut size, PAD_PKCS1)
                } else {
                    NCryptEncrypt(key.0, data.as_ptr(), len, pad, out.as_mut_ptr(), cap, &mut size, PAD_PKCS1)
                }
            };
            ok(status, if decrypt { "Unlocking with Windows Hello" } else { "Locking with Windows Hello" })?;
            out.truncate(size as usize);
            Ok(out)
        }
    }

    impl Sealer for Hello {
        /// Make the key (Windows Hello asks the person to confirm) unless it exists.
        fn create(&self, hwnd: isize) -> Result<(), String> {
            let prov = self.provider()?;
            if self.open(&prov)?.is_some() {
                return Ok(());
            }
            let mut raw = 0usize;
            let alg = w("RSA");
            // SAFETY: out-pointer to a local; the names outlive the call.
            ok(unsafe { NCryptCreatePersistedKey(prov.0, &mut raw, alg.as_ptr(), self.name.as_ptr(), 0, 0) },
               "Creating the Windows Hello key")?;
            let key = Handle(raw);
            Self::set(&key, "Length", &2048u32.to_ne_bytes());
            Self::set(&key, "Key Usage", &1u32.to_ne_bytes()); // NCRYPT_ALLOW_DECRYPT_FLAG
            // Every decrypt asks: no cached unlock another program could reuse.
            if Self::set(&key, "NgcCacheType", &1u32.to_ne_bytes()) != 0 {
                Self::set(&key, "NgcCacheTypeProperty", &1u32.to_ne_bytes());
            }
            Self::context(&key, hwnd);
            // SAFETY: the key handle is ours until `key` drops.
            ok(unsafe { NCryptFinalizeKey(key.0, 0) }, "Creating the Windows Hello key")
        }
        fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            self.crypt(data, 0, false)
        }
        fn decrypt(&self, data: &[u8], hwnd: isize) -> Result<Vec<u8>, String> {
            self.crypt(data, hwnd, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn keep_logins_is_the_browser_pref_or_false() {
        use serde_json::json;
        assert!(keeps_logins(&json!({"browser": {"keepLogins": true}})));
        assert!(!keeps_logins(&json!({"browser": {"keepLogins": false}})));
        assert!(!keeps_logins(&json!({"browser": {}})));
        assert!(!keeps_logins(&json!({"other": {"keepLogins": true}})));
        assert!(!keeps_logins(&json!({})));
    }

    /// Stands in for Windows Hello: reversible, counts the unlocks it was asked for.
    #[derive(Default)]
    struct Fake {
        fail: bool,
        asked: Cell<u32>,
        created: Cell<u32>,
    }

    impl Sealer for Fake {
        fn create(&self, _: isize) -> Result<(), String> {
            self.created.set(self.created.get() + 1);
            Ok(())
        }
        fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            if self.fail {
                return Err("Locking with Windows Hello failed (0x80090030)".into());
            }
            Ok([b"HELLO".as_slice(), &data.iter().rev().copied().collect::<Vec<_>>()].concat())
        }
        fn decrypt(&self, data: &[u8], _: isize) -> Result<Vec<u8>, String> {
            self.asked.set(self.asked.get() + 1);
            if self.fail {
                return Err("Unlocking with Windows Hello failed (0x800704C7)".into());
            }
            Ok(data[5..].iter().rev().copied().collect())
        }
    }

    fn key() -> [u8; 32] {
        std::array::from_fn(|i| i as u8)
    }

    fn profile() -> PathBuf {
        let p = std::env::temp_dir().join(format!("ducky-vault-{}", crate::api::uuid4()));
        std::fs::create_dir_all(p.join("EBWebView/Default/Network")).unwrap();
        let sealed = BASE64.encode([b"DPAPI".as_slice(), &seal::protect(&key(), None).unwrap()].concat());
        let state = serde_json::json!({"os_crypt": {"encrypted_key": sealed, "audit_enabled": true}, "browser": {"x": "é"}});
        std::fs::write(local_state(&p), state.to_string()).unwrap();
        p
    }

    #[test]
    fn local_state_bytes_are_pythons() {
        let state = serde_json::json!({"a": 1, "b": [2], "c": "é"});
        assert_eq!(state_bytes(state.as_object().unwrap()), format!(r#"{{"a":1,"b":[2],"c":"{}u00e9"}}"#, '\\').as_bytes()); // ensure_ascii, as Python
    }

    // DPAPI-backed, as Python's tests (skipped off Windows).
    #[test]
    #[cfg_attr(not(windows), ignore)]
    fn lock_then_unlock_round_trips_the_cookie_key() {
        let p = profile();
        let fake = Fake::default();
        assert_eq!(lock_in(&p, &fake), "");
        let state = read_state(&p);
        assert!(state["os_crypt"].get("encrypted_key").is_none());
        assert_eq!(state["os_crypt"]["audit_enabled"], true);
        assert_eq!(state["browser"]["x"], "é");
        assert!(!std::fs::read(vault(&p)).unwrap().windows(32).any(|w| w == key()));
        assert_eq!(unlock_in(&p, 0, &fake), Ok(true));
        assert_eq!(fake.asked.get(), 1);
        assert_eq!(seal::unprotect(&sealed_key(&read_state(&p)).unwrap(), None).unwrap(), key());
        let _ = std::fs::remove_dir_all(p);
    }

    #[test]
    #[cfg_attr(not(windows), ignore)]
    fn first_unlock_only_makes_the_key_and_failures_keep_things_locked() {
        let p = profile();
        let fake = Fake::default();
        assert_eq!(unlock_in(&p, 0, &fake), Ok(true));
        assert_eq!((fake.created.get(), fake.asked.get()), (1, 0));
        assert!(sealed_key(&read_state(&p)).is_some());
        // A key that can't be sealed is never dropped.
        assert!(lock_in(&p, &Fake { fail: true, ..Default::default() }).contains("not locked"));
        assert!(sealed_key(&read_state(&p)).is_some() && !vault(&p).exists());
        // A refused unlock keeps it locked.
        assert_eq!(lock_in(&p, &fake), "");
        let why = unlock_in(&p, 0, &Fake { fail: true, ..Default::default() }).unwrap_err();
        assert!(why.contains("Windows Hello") && sealed_key(&read_state(&p)).is_none() && vault(&p).is_file());
        let _ = std::fs::remove_dir_all(p);
    }

    #[test]
    #[cfg_attr(not(windows), ignore)]
    fn memory_mode_deletes_only_unlocked_logins() {
        let p = profile();
        let cookies = p.join("EBWebView/Default/Network/Cookies");
        std::fs::write(&cookies, b"sqlite").unwrap();
        forget_unlocked_in(&p);
        assert!(!cookies.exists() && sealed_key(&read_state(&p)).is_none());
        let p2 = profile();
        assert_eq!(lock_in(&p2, &Fake::default()), "");
        let cookies = p2.join("EBWebView/Default/Network/Cookies");
        std::fs::write(&cookies, b"sqlite").unwrap();
        forget_unlocked_in(&p2);
        assert!(cookies.exists());
        let _ = (std::fs::remove_dir_all(p), std::fs::remove_dir_all(p2));
    }
}
