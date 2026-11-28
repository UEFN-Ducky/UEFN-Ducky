//! A provider's API keys (`backend/agent/secrets.py`: `get_key`, `set_key`, `clear_key`):
//! one sealed row per name in ducky.db's `secrets` table, sealed for this OS user as the
//! Python backend seals it, so a key saved by one backend opens in the other.
//!
//! A key is a secret: it is never logged, traced or put into an error's text. A row that
//! does not open (another Windows user's, damaged) reads as no key, as in Python.
//! ponytail: the Python backend keeps its keys cached per process (`_memory_cache`); a key
//! written here reaches it after its cache is cleared. Integration routes every key write
//! to one backend at a time.

use crate::store::{blocking, seal, secrets, Error, Result, Store};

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
    let opened = blocking(move || Ok(seal::unprotect_secret(&blob).ok())).await?;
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
    let sealed = blocking(move || seal::protect_secret(&value)).await?;
    secrets::set_blob(store, name.to_string(), sealed).await
}

pub async fn clear_key(store: &Store, name: &str) -> Result<()> {
    refuse_files()?;
    secrets::delete(store, name.to_string()).await
}
