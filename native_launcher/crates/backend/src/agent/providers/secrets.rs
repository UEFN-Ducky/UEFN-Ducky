//! A provider's API keys (`backend/agent/secrets.py`: `get_key`, `set_key`, `clear_key`):
//! one sealed row per name in ducky.db's `secrets` table, sealed for this OS user as the
//! Python backend seals it, so a key saved by one backend opens in the other.
//!
//! A key is a secret: it is never logged, traced or put into an error's text. A row that
//! does not open (another Windows user's, damaged) reads as no key, as in Python. Who would
//! write a new value over it reads with [`stored_key`], which tells "not now" from "never".
//! ponytail: the Python backend keeps its keys cached per process (`_memory_cache`); a key
//! written here reaches it after its cache is cleared. Integration routes every key write
//! to one backend at a time.

use crate::store::{blocking, importers, seal, secrets, Error, Result, Store};

/// This OS user's seal. A test can make one store's refuse, as a locked keyring does.
#[derive(Clone, Copy)]
pub(crate) struct OsSeal {
    refuses: bool,
}

impl OsSeal {
    #[cfg(not(test))]
    pub fn of(_: &Store) -> OsSeal {
        OsSeal { refuses: false }
    }

    fn answers(self) -> Result<()> {
        if self.refuses {
            return Err(Error("this computer's keyring didn't give out Ducky's key (test). Unlock the keyring, then try again.".into()));
        }
        Ok(())
    }

    pub fn protect(self, value: &str) -> Result<Vec<u8>> {
        self.answers()?;
        seal::protect_secret(value)
    }

    pub fn open(self, blob: &[u8]) -> Result<String> {
        self.answers()?;
        seal::unprotect_secret(blob)
    }

    pub fn unprotect(self, sealed: &[u8]) -> Result<Vec<u8>> {
        self.answers()?;
        seal::unprotect(sealed, Some(b""))
    }

    /// What `open` gives. When it fails: an error if the seal opens nothing at all now (a
    /// locked keyring), `None` if only this doesn't open and never will here (another user's,
    /// a copied profile, damaged). The seal keeps a keyring's refusal for a minute, so the
    /// probe asks for no password again. Blocks.
    pub fn open_or_never<T>(self, open: impl Fn(OsSeal) -> Result<T>) -> Result<Option<T>> {
        if let Ok(value) = open(self) {
            return Ok(Some(value));
        }
        self.protect("probe").and_then(|probe| self.open(&probe)).map_err(|why| {
            if cfg!(windows) { Error("Windows doesn't open what Ducky saved right now. Restart the computer, then try again.".into()) } else { why }
        })?;
        // The keyring may have been unlocked in between.
        Ok(open(self).ok())
    }
}

/// `DUCKY_STORE_BACKEND(_SECRETS)=files`: keys live in `credentials.dat`, Python's to read.
fn files_backend() -> bool {
    let env = |name: &str| std::env::var(name).unwrap_or_default().trim().to_lowercase();
    let one = env("DUCKY_STORE_BACKEND_SECRETS");
    if one.is_empty() { env("DUCKY_STORE_BACKEND") == "files" } else { one == "files" }
}

fn refuse_files() -> Result<()> {
    if files_backend() {
        return Err(Error("keys are kept in files here (DUCKY_STORE_BACKEND)".into()));
    }
    Ok(())
}

/// The key saved under `name`, `None` when there is none or it does not open.
pub async fn get_key(store: &Store, name: &str) -> Result<Option<String>> {
    refuse_files()?;
    let Some(blob) = secrets::get_blob(store, name.to_string()).await? else { return Ok(None) };
    let os = OsSeal::of(store);
    let opened = blocking(move || Ok(os.open(&blob).ok())).await?;
    Ok(opened.filter(|key| !key.is_empty()))
}

/// [`get_key`] for who writes a new value when there is none: a row that doesn't open now, or
/// an old key file that can't be imported yet, is an error in words for the person.
pub async fn stored_key(store: &Store, name: &str) -> Result<Option<String>> {
    refuse_files()?;
    let mut blob = secrets::get_blob(store, name.to_string()).await?;
    if blob.is_none() {
        let db = store.readers.read(|conn| Ok(conn.path().map(std::path::PathBuf::from))).await?;
        if let Some(root) = db.as_deref().and_then(std::path::Path::parent) {
            importers::ensure(store, root, "secrets").await?;
            blob = secrets::get_blob(store, name.to_string()).await?;
        }
    }
    let Some(blob) = blob else { return Ok(None) };
    let os = OsSeal::of(store);
    let opened = blocking(move || os.open_or_never(|os| os.open(&blob))).await?;
    Ok(opened.filter(|key| !key.is_empty()))
}

/// Save `value` (trimmed) under `name`; an empty value clears it (`set_key`).
pub async fn set_key(store: &Store, name: &str, value: &str) -> Result<()> {
    refuse_files()?;
    let value = value.trim().to_string();
    if value.is_empty() {
        return secrets::delete(store, name.to_string()).await;
    }
    // The same key again is no write (`save_keys`).
    if get_key(store, name).await?.as_deref() == Some(value.as_str()) {
        return Ok(());
    }
    let os = OsSeal::of(store);
    let sealed = blocking(move || os.protect(&value)).await?;
    secrets::set_blob(store, name.to_string(), sealed).await
}

pub async fn clear_key(store: &Store, name: &str) -> Result<()> {
    refuse_files()?;
    secrets::delete(store, name.to_string()).await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, LazyLock, Mutex};

    use super::*;

    /// The stores whose seal refuses, by their readers' address: tests run side by side.
    static REFUSING: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Mutex::default);

    pub(crate) fn refuse(store: &Store, refuses: bool) {
        let (mut all, id) = (REFUSING.lock().unwrap(), Arc::as_ptr(&store.readers) as usize);
        if refuses { all.insert(id) } else { all.remove(&id) };
    }

    impl OsSeal {
        pub const WORKS: OsSeal = OsSeal { refuses: false };

        pub fn of(store: &Store) -> OsSeal {
            OsSeal { refuses: REFUSING.lock().unwrap().contains(&(Arc::as_ptr(&store.readers) as usize)) }
        }
    }

    /// A row another OS user sealed: right header, never opens here.
    pub(crate) const ANOTHER_USERS: &[u8] = b"UMCP\x01sealed for another user of another computer";

    /// A new `ducky.db` in a folder of its own.
    pub(crate) fn new_store(name: &str) -> (std::path::PathBuf, Store) {
        let root = std::env::temp_dir().join(format!("ducky-{name}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&root).unwrap();
        crate::store::migrate::ensure(&root.join("ducky.db")).unwrap();
        let store = Store::open(&root.join("ducky.db")).unwrap();
        (root, store)
    }

    #[tokio::test]
    async fn a_row_that_does_not_open_now_is_an_error_and_one_that_never_will_is_none() {
        let (root, store) = new_store("stored-key");
        assert_eq!(stored_key(&store, "a").await.unwrap(), None);
        set_key(&store, "a", "one").await.unwrap();
        assert_eq!(stored_key(&store, "a").await.unwrap().as_deref(), Some("one"));
        refuse(&store, true);
        let why = stored_key(&store, "a").await.unwrap_err();
        assert!(why.0.contains("then try again."), "{why}");
        assert_eq!(get_key(&store, "a").await.unwrap(), None, "the plain read is as before");
        assert_eq!(stored_key(&store, "b").await.unwrap(), None, "no row is no row");
        refuse(&store, false);
        assert_eq!(stored_key(&store, "a").await.unwrap().as_deref(), Some("one"));
        secrets::set_blob(&store, "a".into(), ANOTHER_USERS.into()).await.unwrap();
        assert_eq!(stored_key(&store, "a").await.unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Unlocked between the first try and the probe: the second try counts.
    #[test]
    fn a_seal_that_answers_again_in_between_opens() {
        let tries = std::cell::Cell::new(0);
        let opened = OsSeal { refuses: false }.open_or_never(|_| {
            tries.set(tries.get() + 1);
            if tries.get() == 1 { Err(Error("locked".into())) } else { Ok("one") }
        });
        assert_eq!(opened, Ok(Some("one")));
    }
}
