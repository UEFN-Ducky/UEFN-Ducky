//! Sealing for this OS user plus a second secret, as the Python backend does it
//! (`backend/agent/secrets.py`, `backend/uefn_plugins/data_crypto.py`): a value sealed by
//! one backend opens in the other.
//!
//! - Windows: DPAPI (`CryptProtectData`), the second secret as its optional entropy.
//! - Linux and macOS: `version(1) | nonce(12) | AES-256-GCM`, under the master key, the
//!   second secret bound as associated data.
//!
//! Stored text is `enc1:` + base64; stored bytes are `UDE1` + the sealed bytes. Every
//! call here blocks (a system call, about 0.3 ms): only inside `spawn_blocking` or a
//! store closure.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};

use super::{Error, Result};

/// A sealed text value starts with this (`data_crypto.PREFIX`).
pub const PREFIX: &str = "enc1:";
/// A sealed file or payload starts with this (`data_crypto.FILE_MAGIC`).
pub const FILE_MAGIC: &[u8] = b"UDE1";
const ENTROPY: &[u8] = b"UEFN-Ducky-v1-credentials";
const SEAL_VERSION: u8 = 1;

/// The second secret of an account's data (`data_crypto._entropy`): none signed out,
/// the account data key signed in.
pub fn account_entropy(data_key: Option<&[u8; 32]>) -> Vec<u8> {
    match data_key {
        None => b"local".to_vec(),
        Some(key) => [b"adk:", &key[..]].concat(),
    }
}

/// Seal for this OS user; with `entropy`, both are needed to open it again.
pub fn protect(data: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>> {
    os_seal(data, entropy, true)
}

/// Inverse of [`protect`]; an error on the wrong user, key or entropy.
pub fn unprotect(blob: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>> {
    os_seal(blob, entropy, false)
}

pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

pub fn seal_text(text: &str, entropy: &[u8]) -> Result<String> {
    Ok(format!("{PREFIX}{}", BASE64.encode(protect(text.as_bytes(), Some(entropy))?)))
}

pub fn open_text(stored: &str, entropy: &[u8]) -> Result<String> {
    let sealed = stored.strip_prefix(PREFIX).ok_or_else(|| Error("value is not sealed".into()))?;
    let blob = BASE64.decode(sealed).map_err(|_| Error("sealed value is not base64".into()))?;
    String::from_utf8(unpacked(unprotect(&blob, Some(entropy))?)?).map_err(|_| Error("sealed value is not text".into()))
}

/// A text packed before it was sealed (sealed bytes don't compress) starts with this, then
/// zlib (`data_crypto._PACKED`). No JSON and no name starts with a zero byte.
const PACKED: &[u8] = b"\0Z";
/// Shorter texts are not worth packing.
const PACK_MIN_BYTES: usize = 1024;
/// Off until every Ducky a person may go back to can read packed texts: turn it on one
/// release after the one that first has [`unpacked`].
const WRITE_PACKED: bool = false;

/// [`seal_text`] for texts that can be long (chat messages): packed first, once allowed.
pub fn seal_long_text(text: &str, entropy: &[u8]) -> Result<String> {
    if WRITE_PACKED { seal_packed(text, entropy) } else { seal_text(text, entropy) }
}

fn seal_packed(text: &str, entropy: &[u8]) -> Result<String> {
    use std::io::Write;
    if text.len() < PACK_MIN_BYTES {
        return seal_text(text, entropy);
    }
    let mut packer = ZlibEncoder::new(PACKED.to_vec(), Compression::new(6));
    let packed = packer.write_all(text.as_bytes()).and_then(|()| packer.finish()).map_err(|e| Error(format!("packing failed: {e}")))?;
    Ok(format!("{PREFIX}{}", BASE64.encode(protect(&packed, Some(entropy))?)))
}

fn unpacked(plain: Vec<u8>) -> Result<Vec<u8>> {
    use std::io::Read;
    let Some(packed) = plain.strip_prefix(PACKED) else { return Ok(plain) };
    let mut text = Vec::new();
    ZlibDecoder::new(packed).read_to_end(&mut text).map_err(|_| Error("sealed value does not unpack".into()))?;
    Ok(text)
}

pub fn seal_bytes(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    Ok([FILE_MAGIC, &protect(data, Some(entropy))?].concat())
}

pub fn open_bytes(raw: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    let sealed = raw.strip_prefix(FILE_MAGIC).ok_or_else(|| Error("file is not sealed".into()))?;
    unprotect(sealed, Some(entropy))
}

/// One row of the `secrets` table (`secrets.protect_text`): `UMCP`, version 1, then the
/// value sealed for this OS user.
const SECRET_MAGIC: &[u8] = b"UMCP\x01";

pub fn protect_secret(value: &str) -> Result<Vec<u8>> {
    Ok([SECRET_MAGIC, &protect(value.as_bytes(), Some(b""))?].concat())
}

pub fn unprotect_secret(blob: &[u8]) -> Result<String> {
    let sealed = blob.strip_prefix(SECRET_MAGIC).ok_or_else(|| Error("Invalid secret blob".into()))?;
    String::from_utf8(unprotect(sealed, Some(b""))?).map_err(|_| Error("Invalid secret blob".into()))
}

#[cfg(windows)]
fn os_seal(data: &[u8], entropy: Option<&[u8]>, protect: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let blob = |bytes: &[u8]| CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
    // No entropy at all: plain user DPAPI, the way Chromium seals its cookie key.
    let salted = entropy.map(|e| [ENTROPY, e].concat());
    let (input, salt) = (blob(data), salted.as_deref().map(blob));
    let salt = salt.as_ref().map_or(null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
    // SAFETY: `input` and `salt` point at slices that outlive the call; DPAPI only reads
    // them and writes `out`, which is ours to free.
    let ok = unsafe {
        if protect {
            CryptProtectData(&input, null(), salt, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), salt, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
    };
    if ok == 0 {
        return Err(Error(if protect { "CryptProtectData failed" } else { "CryptUnprotectData failed" }.into()));
    }
    if out.pbData.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: DPAPI returned `cbData` bytes at `pbData` in a LocalAlloc buffer; copied,
    // then freed once (kept, every sealed read and write leaks its whole text).
    let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe { LocalFree(out.pbData.cast()) };
    Ok(bytes)
}

#[cfg(not(windows))]
fn os_seal(data: &[u8], entropy: Option<&[u8]>, protect: bool) -> Result<Vec<u8>> {
    let key = master_key()?;
    if protect {
        aead_seal(&key, data, entropy)
    } else {
        aead_open(&key, data, entropy)
    }
}

/// This process's master key (`secrets._linux_master_key`), found once. The unit tests
/// use a fixed key: they never touch the person's keyring or data folder.
#[cfg(not(windows))]
fn master_key() -> Result<[u8; 32]> {
    use std::time::{Duration, Instant};
    static KEY: std::sync::Mutex<Option<std::result::Result<[u8; 32], (Instant, String)>>> = std::sync::Mutex::new(None);
    let mut slot = KEY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match &*slot {
        Some(Ok(key)) => return Ok(*key),
        // Each try asks for the keyring's password again: not for every sealed row of one page.
        Some(Err((at, why))) if at.elapsed() < Duration::from_secs(60) => return Err(Error(why.clone())),
        _ => {}
    }
    let found = if cfg!(test) { Ok([42; 32]) } else { load_master_key(&crate::app_data_dir().join("master.key"), || keyring_master_key("UEFN-Ducky")) };
    *slot = Some(found.as_ref().map(|key| *key).map_err(|why| (Instant::now(), why.0.clone())));
    found
}

/// A key file that already exists wins (blobs sealed while the keyring was down stay
/// readable, as in Python); else the keyring; else a new 0600 key file. A keyring that holds a
/// key but doesn't give it out makes no file: that file would win from then on, and nothing
/// sealed before would open again. For the same reason a note is left on Linux once the key is
/// in the keyring: a start where none answers (no session bus yet) is then an error too.
#[cfg(not(windows))]
fn load_master_key(path: &std::path::Path, keyring: impl FnOnce() -> Result<Option<[u8; 32]>>) -> Result<[u8; 32]> {
    if path.is_file() {
        return file_master_key(path);
    }
    let note = path.with_extension("key.in-keyring");
    let noted = cfg!(target_os = "linux") && note.exists();
    match keyring()? {
        Some(key) => {
            if cfg!(target_os = "linux") && !noted {
                let _ = write_private(&note, KEYRING_NOTE); // the key itself is safe without it
            }
            Ok(key)
        }
        None if noted => Err(Error(format!(
            "Ducky's key is in this computer's keyring, which doesn't answer. Start the keyring, then try again. \
             To start over with a new key, delete {} (what was saved before then stays closed).",
            note.display()
        ))),
        None => file_master_key(path),
    }
}

/// `secrets._KEYRING_NOTE`.
#[cfg(not(windows))]
const KEYRING_NOTE: &[u8] = b"Ducky's master key is in this computer's keyring, not in a file here.\n";

/// A new 0600 file, linked in and never renamed over: what another process just wrote there
/// stays, and both use it.
#[cfg(not(windows))]
#[allow(clippy::disallowed_methods)] // a few bytes, once per process, on a blocking thread
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use aes_gcm::aead::rand_core::RngCore;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let folder = path.parent().unwrap_or(path);
    std::fs::create_dir_all(folder)?;
    // Unique per try, not per process: two threads of one process may start at once too.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{:08x}.tmp", std::process::id(), OsRng.next_u32()));
    let written = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| {
        f.write_all(data)?;
        f.sync_all()
    });
    let linked = written.and_then(|()| match std::fs::hard_link(&tmp, path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()), // another process's landed first
        other => other,
    });
    let _ = std::fs::remove_file(&tmp);
    linked?;
    if let Ok(dir) = std::fs::File::open(folder) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// `_file_master_key`: the file's 32 bytes, or a new key written there (0600).
///
/// A file that is there but not 32 bytes is never replaced: every sealed secret and chat
/// needs that key, so it is kept as `master.key.bad` too and the open fails loudly. A new key
/// is linked in, never renamed over: two processes starting at once both end on the one key
/// that landed first.
#[cfg(not(windows))]
#[allow(clippy::disallowed_methods)] // 32 bytes, once per process, on a blocking thread
fn file_master_key(path: &std::path::Path) -> Result<[u8; 32]> {
    let fail = |e: std::io::Error| Error(format!("master key file: {e}"));
    let read = |path: &std::path::Path| -> Result<[u8; 32]> {
        let bytes = std::fs::read(path).map_err(fail)?;
        <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
            let bad = path.with_extension("key.bad");
            let _ = std::fs::copy(path, &bad);
            Error(format!(
                "the master key file {} is damaged ({} bytes, not 32), so sealed keys and chats can't be opened. A copy is at {}: \
                 restore the file from a backup, or delete it to start over (what it sealed is then lost).",
                path.display(),
                bytes.len(),
                bad.display()
            ))
        })
    };
    if path.exists() {
        return read(path);
    }
    let key: [u8; 32] = Aes256Gcm::generate_key(&mut OsRng).into();
    write_private(path, &key).map_err(fail)?;
    read(path)
}

/// `_keyring_master_key`: service "UEFN-Ducky", user "master-key", base64, the entry
/// Python's `keyring` reads and writes. None when there is no keyring (no D-Bus) or it takes no
/// new entry; an error when it is there and can't be read (locked, and the person closed the
/// question for its password), since a key may be in it.
#[cfg(not(windows))]
fn keyring_master_key(service: &str) -> Result<Option<[u8; 32]>> {
    use super::os_keyring;
    let Ok(entry) = os_keyring::Entry::new(service, "master-key") else { return Ok(None) };
    match entry.get_password() {
        Ok(stored) => {
            if let Some(key) = BASE64.decode(stored.trim()).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) {
                return Ok(Some(key));
            }
        }
        Err(os_keyring::Error::NoEntry) => {}
        // The Keychain also fails here when a Mac has none: a key file, as before.
        Err(_) if cfg!(target_os = "macos") => return Ok(None),
        Err(why) => return Err(Error(format!("this computer's keyring didn't give out Ducky's key ({why}). Unlock the keyring, then try again."))),
    }
    let key: [u8; 32] = Aes256Gcm::generate_key(&mut OsRng).into();
    let text = BASE64.encode(key);
    if entry.set_password(&text).is_err() {
        return Ok(None);
    }
    // Read back: some backends accept a write and keep nothing.
    Ok(entry.get_password().is_ok_and(|back| back == text).then_some(key))
}

fn aad(entropy: Option<&[u8]>) -> Vec<u8> {
    match entropy {
        None => vec![0],
        Some(entropy) => [&[1u8][..], ENTROPY, entropy].concat(),
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn aead_seal(key: &[u8; 32], data: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>> {
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let sealed = Aes256Gcm::new(key.into())
        .encrypt(&nonce, Payload { msg: data, aad: &aad(entropy) })
        .map_err(|_| Error("Seal failed".into()))?;
    Ok([&[SEAL_VERSION][..], nonce.as_slice(), &sealed].concat())
}

#[cfg_attr(windows, allow(dead_code))]
fn aead_open(key: &[u8; 32], blob: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>> {
    if blob.len() < 29 || blob[0] != SEAL_VERSION {
        return Err(Error("Unseal failed: not a sealed blob".into()));
    }
    Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(&blob[1..13]), Payload { msg: &blob[13..], aad: &aad(entropy) })
        .map_err(|_| Error("Unseal failed".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    }

    /// Blobs made by Python's `_linux_seal` (cryptography's AESGCM), key 00..1f.
    #[test]
    fn the_linux_seal_opens_what_python_sealed() {
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let with_key = hex("016465666768696a6b6c6d6e6f20d8770a158676fa4b0134426465fe11fe3731216caa7d12550165");
        let entropy = account_entropy(Some(&[0; 32]));
        assert_eq!(aead_open(&key, &with_key, Some(&entropy)).unwrap(), "héllo duck".as_bytes());
        let plain = hex("016465666768696a6b6c6d6e6f3877bf0f175d8e2d89f9e14385debad16387d62c01");
        assert_eq!(aead_open(&key, &plain, None).unwrap(), b"plain");
        // The wrong second secret, a cut blob and another version all fail.
        assert_eq!(aead_open(&key, &with_key, Some(b"local")), Err(Error("Unseal failed".into())));
        assert_eq!(aead_open(&key, &with_key, None), Err(Error("Unseal failed".into())));
        assert!(aead_open(&key, &with_key[..28], Some(&entropy)).is_err());
        assert!(aead_open(&key, &[&[2u8][..], &with_key[1..]].concat(), Some(&entropy)).is_err());
    }

    #[test]
    fn the_linux_seal_round_trips_and_never_repeats() {
        let key = [7u8; 32];
        let (a, b) = (aead_seal(&key, b"duck", Some(b"local")).unwrap(), aead_seal(&key, b"duck", Some(b"local")).unwrap());
        assert!(a != b && a.len() == 1 + 12 + 4 + 16 && a[0] == 1);
        assert_eq!(aead_open(&key, &a, Some(b"local")).unwrap(), b"duck");
        assert!(aead_open(&[8u8; 32], &a, Some(b"local")).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_key_file_wins_then_the_keyring_then_a_new_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ducky-seal-{}", std::process::id()));
        let (path, note) = (dir.join("master.key"), dir.join("master.key.in-keyring"));
        // No file: the keyring's key, and no key file is made.
        assert_eq!(load_master_key(&path, || Ok(Some([3; 32]))).unwrap(), [3; 32]);
        assert!(!path.exists());
        // On Linux a private note says where the key is, written once: a later start where no
        // keyring answers is an error that names the note, and makes no file.
        if cfg!(target_os = "linux") {
            assert_eq!(std::fs::metadata(&note).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::read(&note).unwrap(), KEYRING_NOTE);
            std::fs::write(&note, "mine").unwrap();
            assert_eq!(load_master_key(&path, || Ok(Some([3; 32]))).unwrap(), [3; 32]);
            assert_eq!(std::fs::read(&note).unwrap(), b"mine");
            let refused = load_master_key(&path, || Ok(None)).unwrap_err();
            assert!(refused.0.contains("doesn't answer") && refused.0.contains(&note.display().to_string()), "{refused}");
            assert!(!path.exists());
            std::fs::remove_file(&note).unwrap(); // the person starts over
        }
        assert!(!note.exists());
        // A keyring that keeps its key to itself: an error, and no file that would win later.
        assert_eq!(load_master_key(&path, || Err(Error("locked".into()))), Err(Error("locked".into())));
        assert!(!path.exists());
        // No keyring: a new 0600 file, read back the next time.
        let made = load_master_key(&path, || Ok(None)).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), made);
        // A file that exists wins over the keyring.
        assert_eq!(load_master_key(&path, || Ok(Some([3; 32]))).unwrap(), made);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no note and no leftover beside it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ducky_app/backend/agent/secrets.py` in a process of its own, on this test's keyring.
    /// `DUCKY_KEYRING_TEST_PYTHON`: a Python with `keyring` and `cryptography`.
    #[cfg(target_os = "linux")]
    fn python_key(service: &str, folder: &std::path::Path) -> std::result::Result<Vec<u8>, String> {
        let code = "import sys; from pathlib import Path; from backend.agent import secrets as s; \
                    s._KEYRING_SERVICE = sys.argv[1]; s.master_key_path = lambda: Path(sys.argv[2]) / 'master.key'; \
                    print(s._linux_master_key().hex())";
        let app = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app");
        let python = std::env::var_os("DUCKY_KEYRING_TEST_PYTHON").unwrap_or_else(|| "python3".into());
        let out = std::process::Command::new(python).args(["-c", code, service]).arg(folder).current_dir(app).output().unwrap();
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(hex(String::from_utf8(out.stdout).unwrap().trim()))
    }

    /// How to run it: `os_keyring::tests::own_bus` and `python_key`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus of its own with a Secret Service, and a Python with keyring"]
    fn a_key_made_by_rust_or_python_is_the_others_too() {
        use crate::store::os_keyring::tests::{count, lock, own_bus, unlock};
        own_bus();
        let dir = std::env::temp_dir().join(format!("ducky-seal-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (service, rust_first) in [("Ducky test rust first", true), ("Ducky test python first", false)] {
            let folder = dir.join(service);
            let (path, note) = (folder.join("master.key"), folder.join("master.key.in-keyring"));
            let rust = || load_master_key(&path, || keyring_master_key(service)).unwrap().to_vec();
            let python = || python_key(service, &folder).unwrap();
            let first = if rust_first { rust() } else { python() };
            assert_eq!(std::fs::read(&note).unwrap(), KEYRING_NOTE, "the same note from both");
            assert_eq!(if rust_first { python() } else { rust() }, first);
            lock();
            let refused = python_key(service, &folder).unwrap_err();
            assert!(refused.contains("Unlock the keyring, then try again."), "{refused}");
            unlock();
            assert_eq!(python(), first);
            assert!(!path.exists() && count(service) == 1);
            crate::store::os_keyring::Entry::new(service, "master-key").unwrap().delete_credential().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How to run it: `os_keyring::tests::own_bus`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus of its own with a Secret Service"]
    fn a_locked_keyring_makes_no_new_key_and_gives_the_old_one_once_unlocked() {
        use crate::store::os_keyring::tests::{count, lock, own_bus, unlock};
        own_bus();
        let service = "Ducky test locked";
        let path = std::env::temp_dir().join(format!("ducky-seal-locked-{}", std::process::id())).join("master.key");
        let key = keyring_master_key(service).unwrap().unwrap();
        lock();
        let refused = load_master_key(&path, || keyring_master_key(service)).unwrap_err();
        println!("locked: {refused}");
        assert!(refused.0.contains("Unlock the keyring") && !path.exists());
        unlock();
        assert_eq!(load_master_key(&path, || keyring_master_key(service)).unwrap(), key);
        assert!(!path.exists());
        assert_eq!(count(service), 1);
        crate::store::os_keyring::Entry::new(service, "master-key").unwrap().delete_credential().unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_damaged_key_file_is_kept_and_refused_never_replaced() {
        let dir = std::env::temp_dir().join(format!("ducky-seal-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("master.key");
        std::fs::write(&path, [7u8; 31]).unwrap();
        let err = load_master_key(&path, || Ok(Some([3; 32]))).unwrap_err();
        assert!(err.0.contains("damaged (31 bytes"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), [7u8; 31], "untouched");
        assert_eq!(std::fs::read(dir.join("master.key.bad")).unwrap(), [7u8; 31]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn two_starts_at_once_end_on_one_key() {
        let dir = std::env::temp_dir().join(format!("ducky-seal-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("master.key");
        let keys: Vec<[u8; 32]> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..8).map(|_| s.spawn(|| file_master_key(&path).unwrap())).collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]), "every start reads the key that landed");
        assert_eq!(std::fs::read(&path).unwrap(), keys[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_packed_text_is_much_smaller_and_reads_like_any_other() {
        let entropy = account_entropy(None);
        let long = r#"{"role": "assistant", "text": "héllo 🦆"}"#.repeat(200);
        let (plain, packed) = (seal_text(&long, &entropy).unwrap(), seal_packed(&long, &entropy).unwrap());
        assert!(packed.len() * 4 < plain.len(), "{} against {}", packed.len(), plain.len());
        assert_eq!(open_text(&packed, &entropy).unwrap(), long);
        assert_eq!(open_text(&seal_packed("short", &entropy).unwrap(), &entropy).unwrap(), "short");
        // What is written today still opens in a Ducky without `unpacked`.
        let today = BASE64.decode(&seal_long_text(&long, &entropy).unwrap()[PREFIX.len()..]).unwrap();
        assert_eq!(unprotect(&today, Some(&entropy)).unwrap().starts_with(PACKED), WRITE_PACKED);
        let broken = format!("{PREFIX}{}", BASE64.encode(protect(b"\0Zduck", Some(&entropy)).unwrap()));
        assert!(open_text(&broken, &entropy).is_err());
    }

    #[test]
    fn text_and_bytes_round_trip_on_this_os() {
        let (local, account) = (account_entropy(None), account_entropy(Some(&[9; 32])));
        let sealed = seal_text("héllo 🦆", &account).unwrap();
        assert!(is_sealed(&sealed) && !sealed.contains("llo"));
        assert_eq!(open_text(&sealed, &account).unwrap(), "héllo 🦆");
        assert!(open_text(&sealed, &local).is_err(), "another account's key must not open it");
        assert!(open_text("plain", &local).is_err());
        let file = seal_bytes(&[0, 1, 2, 255], &local).unwrap();
        assert!(file.starts_with(FILE_MAGIC));
        assert_eq!(open_bytes(&file, &local).unwrap(), [0, 1, 2, 255]);
        assert!(open_bytes(&[0, 1, 2], &local).is_err() && open_bytes(&file, &account).is_err());
        assert_eq!(open_text(&seal_text("", &local).unwrap(), &local).unwrap(), "");
    }
}
