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
    String::from_utf8(unprotect(&blob, Some(entropy))?).map_err(|_| Error("sealed value is not text".into()))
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
    static KEY: std::sync::Mutex<Option<[u8; 32]>> = std::sync::Mutex::new(None);
    let mut slot = KEY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(if cfg!(test) { [42; 32] } else { load_master_key(&crate::app_data_dir().join("master.key"), keyring_master_key)? });
    }
    Ok(slot.expect("set above"))
}

/// A key file that already exists wins (blobs sealed while the keyring was down stay
/// readable, as in Python); else the keyring; else a new 0600 key file.
#[cfg(not(windows))]
fn load_master_key(path: &std::path::Path, keyring: impl FnOnce() -> Option<[u8; 32]>) -> Result<[u8; 32]> {
    if path.is_file() {
        return file_master_key(path);
    }
    keyring().map_or_else(|| file_master_key(path), Ok)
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
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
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
    let folder = path.parent().unwrap_or(path);
    std::fs::create_dir_all(folder).map_err(fail)?;
    let key: [u8; 32] = Aes256Gcm::generate_key(&mut OsRng).into();
    // Unique per try, not per process: two threads of one process may start at once too.
    let tmp = path.with_extension(format!("key.{}.{:02x}{:02x}{:02x}{:02x}.tmp", std::process::id(), key[0], key[1], key[2], key[3]));
    let written = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| {
        f.write_all(&key)?;
        f.sync_all()
    });
    let linked = written.and_then(|()| match std::fs::hard_link(&tmp, path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()), // another process's key landed first
        other => other,
    });
    let _ = std::fs::remove_file(&tmp);
    linked.map_err(fail)?;
    if let Ok(dir) = std::fs::File::open(folder) {
        let _ = dir.sync_all();
    }
    read(path)
}

/// `_keyring_master_key`: service "UEFN-Ducky", user "master-key", base64, the entry
/// Python's `keyring` reads and writes. None when no keyring answers (no D-Bus, a
/// locked collection), as Python treats any keyring error.
#[cfg(not(windows))]
fn keyring_master_key() -> Option<[u8; 32]> {
    let entry = keyring::Entry::new("UEFN-Ducky", "master-key").ok()?;
    match entry.get_password() {
        Ok(stored) => {
            if let Some(key) = BASE64.decode(stored.trim()).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) {
                return Some(key);
            }
        }
        Err(keyring::Error::NoEntry) => {}
        Err(_) => return None,
    }
    let key: [u8; 32] = Aes256Gcm::generate_key(&mut OsRng).into();
    let text = BASE64.encode(key);
    entry.set_password(&text).ok()?;
    // Read back: some backends accept a write and keep nothing.
    (entry.get_password().ok()? == text).then_some(key)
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
        let path = dir.join("master.key");
        // No file: the keyring's key, and no file is made.
        assert_eq!(load_master_key(&path, || Some([3; 32])).unwrap(), [3; 32]);
        assert!(!path.exists());
        // No keyring: a new 0600 file, read back the next time.
        let made = load_master_key(&path, || None).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), made);
        // A file that exists wins over the keyring.
        assert_eq!(load_master_key(&path, || Some([3; 32])).unwrap(), made);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn a_damaged_key_file_is_kept_and_refused_never_replaced() {
        let dir = std::env::temp_dir().join(format!("ducky-seal-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("master.key");
        std::fs::write(&path, [7u8; 31]).unwrap();
        let err = load_master_key(&path, || Some([3; 32])).unwrap_err();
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
