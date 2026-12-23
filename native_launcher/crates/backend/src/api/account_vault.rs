//! The Windows Hello key that seals the Browser's saved logins (`browser_vault_box` keeps
//! the sealed file). One RSA key in the Windows Hello key store, never exported: encrypt is
//! free, every decrypt asks for the person's face, fingerprint or PIN.
//!
//! Every call here may block (Hello's prompt, the TPM): only on a blocking thread.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::time::Duration;

/// Why Windows Hello said no. The vault box turns these into page states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The person closed the prompt or said no.
    Cancelled,
    /// The security chip stayed busy over every try.
    Busy,
    /// The key is gone (Hello was reset): what it sealed can't be opened again.
    Gone,
    /// Hello can't be used here now; a sentence saying why.
    Blocked(String),
    /// Anything else: a sentence, or the code Windows gave (`0x…`).
    Failed(String),
}

impl Refused {
    /// One plain sentence the person reads.
    pub fn words(&self) -> String {
        match self {
            Refused::Cancelled => "Windows Hello was cancelled. Your logins are still there, locked.".into(),
            Refused::Busy => "Windows Hello's security chip is busy. Try again in a moment.".into(),
            Refused::Gone => "Windows Hello was reset, so your saved logins can't be opened again.".into(),
            Refused::Failed(code) if code.starts_with("0x") => format!("Windows Hello didn't work (error {code}). Nothing was changed."),
            Refused::Blocked(why) | Refused::Failed(why) => why.clone(),
        }
    }
}

/// What holds the key to the saved logins: Windows Hello, a fake in tests.
/// Encrypt is free and never asks; create and decrypt may ask the person.
pub trait Sealer {
    fn create(&self, hwnd: isize) -> Result<(), Refused>;
    fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, Refused>;
    fn decrypt(&self, data: &[u8], hwnd: isize) -> Result<Vec<u8>, Refused>;
}

/// True while a browser process holds the profile (Chromium's lockfile is open): a
/// rename onto itself is refused then. A stale lockfile from a crash doesn't count.
pub fn browser_running(profile: &Path) -> bool {
    let lock = profile.join("EBWebView").join("lockfile");
    lock.exists() && std::fs::rename(&lock, &lock).is_err()
}

/// The sealer that asks Windows Hello.
#[cfg(windows)]
pub fn hello() -> Result<Box<dyn Sealer>, Refused> {
    hello::Hello::new().map(|h| Box::new(h) as Box<dyn Sealer>)
}

#[cfg(not(windows))]
pub fn hello() -> Result<Box<dyn Sealer>, Refused> {
    Err(Refused::Blocked("Locking saved logins needs Windows Hello, which only Windows has.".into()))
}

const NTE_NO_KEY: u32 = 0x8009_000D;
const NTE_NOT_FOUND: u32 = 0x8009_0011;
const NTE_BAD_KEYSET: u32 = 0x8009_0016;
const NTE_INVALID_HANDLE: u32 = 0x8009_0026;
const ERROR_CANCELLED: u32 = 0x8007_04C7;
/// Milliseconds before each new try of a step that may pass on its own.
const WAITS: [u64; 3] = if cfg!(test) { [1, 1, 1] } else { [400, 1000, 2000] };

/// Opening a key answers these when it was never made: a first run, not an error.
#[cfg_attr(not(windows), allow(dead_code))]
fn not_made_yet(code: u32) -> bool {
    matches!(code, NTE_NO_KEY | NTE_BAD_KEYSET | NTE_NOT_FOUND)
}

/// The security chip or the camera is busy with something else.
fn busy(code: u32) -> bool {
    matches!(code, 0x8028_008B | 0x8028_0095 | 0x8028_0159 | 0x8009_8046)
}

/// These were gone at a later try on other people's PCs, after a sleep for one. Without a
/// prompt (`asks`) nobody pressed Cancel, so that code is one of them.
fn passes(code: u32, asks: bool) -> bool {
    busy(code) || matches!(code, NTE_BAD_KEYSET | NTE_INVALID_HANDLE) || (code == ERROR_CANCELLED && !asks)
}

/// `sealed`: something was sealed with the key, so a missing one is lost, not "never made".
#[cfg_attr(not(windows), allow(dead_code))]
fn refused(code: u32, sealed: bool) -> Refused {
    match code {
        0x8009_0036 | ERROR_CANCELLED => Refused::Cancelled,
        c if busy(c) => Refused::Busy,
        NTE_NO_KEY if sealed => Refused::Gone,
        0x8009_0030 => Refused::Blocked("Windows Hello has no PIN on this PC yet. Set one up in Windows Settings first.".into()),
        0x8009_0035 => Refused::Blocked("Windows Hello can't find a camera, fingerprint reader or PIN on this PC.".into()),
        0x8009_0029 => Refused::Blocked("Windows Hello can't keep keys on this PC.".into()),
        0x8007_04EC => Refused::Blocked("Windows Hello is turned off on this PC by your organization.".into()),
        c => Refused::Failed(format!("0x{c:08X}")),
    }
}

/// Runs a step again after each of [`WAITS`] while its code may pass on its own.
#[cfg_attr(not(windows), allow(dead_code))]
fn tried<T>(asks: bool, mut step: impl FnMut() -> Result<T, u32>) -> Result<T, u32> {
    for wait in WAITS {
        match step() {
            Err(code) if passes(code, asks) => std::thread::sleep(Duration::from_millis(wait)),
            done => return done,
        }
    }
    step()
}

#[cfg(windows)]
mod hello {
    //! One RSA key in the Windows Hello (Passport) key store. Inside, everything answers the
    //! code Windows gave; the [`Sealer`] calls try again and put it in words.
    use windows_sys::Win32::Security::Cryptography::{
        NCryptCreatePersistedKey, NCryptDecrypt, NCryptDeleteKey, NCryptEncrypt, NCryptFinalizeKey,
        NCryptFreeObject, NCryptGetProperty, NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
    };

    use super::{not_made_yet, refused, tried, Refused, Sealer};

    const PROVIDER: &str = "Microsoft Passport Key Storage Provider";
    const KEY_LEAF: &str = "UEFN-Ducky/Browser/Logins";
    const PROMPT: &str = "Unlock your saved Browser logins in UEFN Ducky";
    const PAD_PKCS1: u32 = 0x2;
    const SILENT: u32 = 0x40; // NCRYPT_SILENT_FLAG
    const DECRYPT_AND_SIGN: u32 = 0x3; // the usages this key store is known to take together
    const MAY_BE_IMPORTED: u32 = 0x8; // NCRYPT_ALLOW_KEY_IMPORT_FLAG
    const ASKS_EVERY_TIME: u32 = 1; // NCRYPT_NGC_CACHE_TYPE_PROPERTY_AUTH_MANDATORY_FLAG
    const NTE_BAD_DATA: u32 = 0x8009_0005;
    const NTE_NOT_SUPPORTED: u32 = 0x8009_0029;
    // Newer Windows names it NgcCacheType; older builds only know the second name.
    const CACHE_TYPE: [&str; 2] = ["NgcCacheType", "NgcCacheTypeProperty"];
    const NOT_OURS: &str = "Another program changed the Windows Hello key, so your logins weren't locked.";

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn code(status: i32) -> Result<(), u32> {
        if status == 0 { Ok(()) } else { Err(status as u32) }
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

    fn provider() -> Result<Handle, u32> {
        let mut prov = 0usize;
        let name = w(PROVIDER);
        // SAFETY: out-pointer to a local; the name outlives the call.
        code(unsafe { NCryptOpenStorageProvider(&mut prov, name.as_ptr(), 0) })?;
        Ok(Handle(prov))
    }

    impl Hello {
        pub fn new() -> Result<Self, Refused> {
            Self::named(KEY_LEAF)
        }

        fn named(leaf: &str) -> Result<Self, Refused> {
            let unreadable = || Refused::Blocked("Ducky couldn't read your Windows user, so Windows Hello can't be used.".into());
            let sid = crate::sandbox::paths::user_sid().ok_or_else(unreadable)?;
            Ok(Self { name: w(&format!("{sid}//{leaf}")) })
        }

        /// `flags`: [`SILENT`] when no prompt may come of it, else 0.
        fn open(&self, prov: &Handle, flags: u32) -> Result<Handle, u32> {
            let mut key = 0usize;
            // SAFETY: out-pointer to a local; the name outlives the call.
            code(unsafe { NCryptOpenKey(prov.0, &mut key, self.name.as_ptr(), 0, flags) })?;
            Ok(Handle(key))
        }

        fn make(&self, prov: &Handle, hwnd: isize) -> Result<(), u32> {
            let mut raw = 0usize;
            let alg = w("RSA");
            // SAFETY: out-pointer to a local; the names outlive the call.
            code(unsafe { NCryptCreatePersistedKey(prov.0, &mut raw, alg.as_ptr(), self.name.as_ptr(), 0, 0) })?;
            let key = Handle(raw);
            set(&key, "Length", &2048u32.to_ne_bytes())?;
            set(&key, "Key Usage", &DECRYPT_AND_SIGN.to_ne_bytes())?;
            // A key that might open without asking is no lock: then rather none.
            if !CACHE_TYPE.iter().any(|name| set(&key, name, &ASKS_EVERY_TIME.to_ne_bytes()).is_ok()) {
                return Err(NTE_NOT_SUPPORTED);
            }
            context(&key, hwnd);
            // SAFETY: the key handle is ours until `key` drops.
            code(unsafe { NCryptFinalizeKey(key.0, 0) })
        }
    }

    /// The key asks every time and was made in this store. Another program can put one under our
    /// name first: one that opens silently, or that it imported and so knows. An error (not a
    /// no) when Windows doesn't say: a passing fault must never cost the key of a locked vault.
    fn trusted(key: &Handle) -> Result<bool, u32> {
        let usage = get(key, "Key Usage")?;
        let asks = get(key, CACHE_TYPE[0]).or_else(|_| get(key, CACHE_TYPE[1]))?;
        Ok(usage & MAY_BE_IMPORTED == 0 && asks == ASKS_EVERY_TIME)
    }

    /// One encrypt or decrypt, in one call: one for the size alone would ask twice.
    fn crypt(key: &Handle, data: &[u8], decrypt: bool) -> Result<Vec<u8>, u32> {
        let mut out = vec![0u8; 512];
        let mut size = 0u32;
        let (len, cap, pad) = (data.len() as u32, out.len() as u32, std::ptr::null());
        // SAFETY: input and output buffers outlive the call; `size` is a local.
        code(unsafe {
            if decrypt {
                NCryptDecrypt(key.0, data.as_ptr(), len, pad, out.as_mut_ptr(), cap, &mut size, PAD_PKCS1)
            } else {
                NCryptEncrypt(key.0, data.as_ptr(), len, pad, out.as_mut_ptr(), cap, &mut size, PAD_PKCS1)
            }
        })?;
        out.truncate(size as usize);
        Ok(out)
    }

    fn set(key: &Handle, name: &str, value: &[u8]) -> Result<(), u32> {
        let name = w(name);
        // SAFETY: NCrypt copies `value`; both buffers outlive the call.
        code(unsafe { NCryptSetProperty(key.0, name.as_ptr(), value.as_ptr(), value.len() as u32, 0) })
    }

    /// A DWORD property.
    fn get(key: &Handle, name: &str) -> Result<u32, u32> {
        let name = w(name);
        let (mut value, mut size) = (0u32, 0u32);
        // SAFETY: a 4-byte local as the output; `size` is a local.
        code(unsafe { NCryptGetProperty(key.0, name.as_ptr(), (&mut value as *mut u32).cast(), 4, &mut size, 0) })?;
        if size == 4 { Ok(value) } else { Err(NTE_BAD_DATA) }
    }

    fn delete(key: Handle) -> Result<(), u32> {
        let raw = key.0;
        std::mem::forget(key); // deleting frees it
        // SAFETY: a handle NCrypt gave us; freed here only when the delete didn't.
        unsafe {
            let deleted = code(NCryptDeleteKey(raw, 0));
            if deleted.is_err() {
                NCryptFreeObject(raw);
            }
            deleted
        }
    }

    /// The window the prompt sits on and its words. Hello asks without them too.
    fn context(key: &Handle, hwnd: isize) {
        if hwnd != 0 {
            let _ = set(key, "HWND Handle", &(hwnd as usize).to_ne_bytes());
        }
        let words: Vec<u8> = w(PROMPT).iter().flat_map(|u| u.to_ne_bytes()).collect();
        let _ = set(key, "Use Context", &words);
    }

    impl Sealer for Hello {
        /// Make the key (Windows Hello asks the person to confirm) unless a trusted one exists.
        fn create(&self, hwnd: isize) -> Result<(), Refused> {
            let made = tried(true, || {
                let prov = provider()?;
                match self.open(&prov, 0) {
                    Ok(key) if trusted(&key)? => return Ok(()),
                    Ok(key) => delete(key)?,
                    Err(c) if not_made_yet(c) => {}
                    Err(c) => return Err(c),
                }
                self.make(&prov, hwnd)
            });
            made.map_err(|c| refused(c, false))
        }

        fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, Refused> {
            let sealed = tried(false, || {
                let prov = provider()?;
                let key = self.open(&prov, SILENT)?;
                if trusted(&key)? { crypt(&key, data, false).map(Some) } else { Ok(None) }
            });
            sealed.map_err(|c| refused(c, true))?.ok_or_else(|| Refused::Failed(NOT_OURS.into()))
        }

        fn decrypt(&self, data: &[u8], hwnd: isize) -> Result<Vec<u8>, Refused> {
            let opened = tried(true, || {
                let prov = provider()?;
                let key = self.open(&prov, 0)?;
                context(&key, hwnd);
                // Ask even when Windows still remembers the last answer. Older builds don't know
                // the property; the key itself asks every time there.
                let _ = set(&key, "PinCacheIsGestureRequired", &1u32.to_ne_bytes());
                crypt(&key, data, true)
            });
            opened.map_err(|c| refused(c, true))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        #[ignore = "talks to the real Windows Hello"]
        fn a_key_never_made_is_not_made_yet_and_asks_nothing() {
            let hello = Hello::named(&format!("UEFN-Ducky/Test/{}", crate::api::uuid4())).unwrap();
            let opened = hello.open(&provider().unwrap(), SILENT).map(|_| "a key").map_err(|c| format!("0x{c:08X}"));
            assert_eq!(opened, Err("0x8009000D".into()));
            assert_eq!(hello.encrypt(b"x"), Err(Refused::Gone));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn codes_mean_what_windows_hello_meant() {
        for c in [0x8009_0036, ERROR_CANCELLED] {
            assert_eq!(refused(c, true), Refused::Cancelled);
            assert_eq!(refused(c, false), Refused::Cancelled);
        }
        for c in [0x8028_008B, 0x8028_0095, 0x8028_0159, 0x8009_8046] {
            assert_eq!(refused(c, true), Refused::Busy);
        }
        assert_eq!(refused(NTE_NO_KEY, true), Refused::Gone);
        assert_eq!(refused(NTE_NO_KEY, false), Refused::Failed("0x8009000D".into()));
        // Seen on PCs whose key was there: never a reason to give the logins up.
        assert_eq!(refused(NTE_BAD_KEYSET, true), Refused::Failed("0x80090016".into()));
        for c in [0x8009_0030, 0x8009_0035, 0x8009_0029, 0x8007_04EC] {
            assert!(matches!(refused(c, true), Refused::Blocked(_)), "{c:08X}");
        }
        assert_eq!(refused(0x8009_0034, true), Refused::Failed("0x80090034".into()));
    }

    #[test]
    fn a_key_never_made_is_not_an_error() {
        for c in [NTE_NO_KEY, NTE_BAD_KEYSET, NTE_NOT_FOUND] {
            assert!(not_made_yet(c));
        }
        assert!(!not_made_yet(0x8009_0036) && !not_made_yet(0x8028_008B));
    }

    /// (what a step that always answers `code` ends with, how often it ran)
    fn always(code: u32, asks: bool) -> (Result<(), u32>, usize) {
        let calls = Cell::new(0);
        let end = tried(asks, || {
            calls.set(calls.get() + 1);
            Err(code)
        });
        (end, calls.get())
    }

    #[test]
    fn what_may_pass_is_tried_again_the_rest_once() {
        for code in [0x8028_0095, NTE_BAD_KEYSET, NTE_INVALID_HANDLE] {
            assert_eq!(always(code, true), (Err(code), WAITS.len() + 1), "{code:08X}");
        }
        assert_eq!(always(0x8009_0036, true), (Err(0x8009_0036), 1), "the person said no");
        assert_eq!(always(ERROR_CANCELLED, true).1, 1, "the person said no");
        assert_eq!(always(ERROR_CANCELLED, false).1, WAITS.len() + 1, "nobody was asked");
        let calls = Cell::new(0);
        let then_ok = tried(true, || {
            calls.set(calls.get() + 1);
            if calls.get() < 2 { Err(0x8009_8046) } else { Ok(7) }
        });
        assert_eq!((then_ok, calls.get()), (Ok(7), 2));
    }

    #[test]
    fn every_refusal_reads_as_plain_words() {
        assert_eq!(Refused::Cancelled.words(), "Windows Hello was cancelled. Your logins are still there, locked.");
        assert_eq!(Refused::Failed("0x80090034".into()).words(), "Windows Hello didn't work (error 0x80090034). Nothing was changed.");
        assert_eq!(Refused::Failed("The locked file is cut short.".into()).words(), "The locked file is cut short.");
        let all = [
            Refused::Cancelled,
            Refused::Busy,
            Refused::Gone,
            refused(0x8009_0030, true),
            refused(0x8009_0035, true),
            refused(0x8009_0029, true),
            refused(0x8007_04EC, true),
            Refused::Failed("0x80090034".into()),
        ];
        for r in all {
            let words = r.words();
            assert!(words.starts_with(|c: char| c.is_ascii_uppercase()), "{words}");
            assert!(words.ends_with('.') && !words.contains('\n') && words.len() < 100, "{words}");
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn elsewhere_hello_is_blocked_and_says_it_needs_windows() {
        assert!(matches!(hello(), Err(Refused::Blocked(why)) if why.contains("Windows")));
    }
}
