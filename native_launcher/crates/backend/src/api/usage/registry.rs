//! Setup and the uninstaller read this PC's id and the switch in `HKCU\Software\UEFN Ducky`,
//! so one PC counts once from download to uninstall. Only the installed app touches it.

use std::sync::Mutex;

use serde_json::{Map, Value};

/// A test's stand-in for the key (`registry_override`).
pub static STAND_IN: Mutex<Option<Map<String, Value>>> = Mutex::new(None);
#[cfg_attr(not(windows), allow(dead_code))]
const KEY: &str = r"Software\UEFN Ducky";

fn stand_in() -> std::sync::MutexGuard<'static, Option<Map<String, Value>>> {
    STAND_IN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Never a dev build, a test or a sandboxed copy.
/// ponytail: Python also skips a copy `auto_apply_skip_reason` names; a release build
/// outside a sandbox or test is taken as the installed app.
pub fn on() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    stand_in().is_some() || (cfg!(windows) && !cfg!(debug_assertions) && !["DUCKY_SANDBOX", "PYTEST_CURRENT_TEST", "PYTEST_VERSION"].iter().any(|name| set(name)))
}

pub fn read() -> Map<String, Value> {
    if let Some(values) = stand_in().clone() {
        return values;
    }
    if !on() {
        return Map::new();
    }
    os_read()
}

pub fn write(values: Map<String, Value>) {
    if let Some(kept) = stand_in().as_mut() {
        kept.extend(values);
        return;
    }
    if on() {
        os_write(&values);
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
fn os_read() -> Map<String, Value> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let key = wide(KEY);
    let mut out = Map::new();
    for name in ["InstallId", "InstallSince", "UsageStats"] {
        let value = wide(name);
        let (mut text, mut bytes) = (vec![0u16; 512], 1024u32);
        // SAFETY: `key` and `value` end in NUL; `text` holds `bytes` bytes.
        if unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) } == 0 {
            let read = String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]);
            out.insert(name.into(), read.trim_end_matches('\0').into());
            continue;
        }
        let (mut number, mut bytes) = (0u32, 4u32);
        // SAFETY: as above; `number` holds the 4 bytes a DWORD is.
        if unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut number as *mut u32).cast(), &mut bytes) } == 0 {
            out.insert(name.into(), number.into());
        }
    }
    out
}

#[cfg(windows)]
fn os_write(values: &Map<String, Value>) {
    use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ};
    let key = wide(KEY);
    for (name, value) in values {
        let name = wide(name);
        match value.as_u64() {
            Some(number) => {
                let number = number as u32;
                // SAFETY: `key` and `name` end in NUL; the data is the 4 bytes of `number`.
                unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_DWORD, (&number as *const u32).cast(), 4) };
            }
            None => {
                let data = wide(&crate::api::site::text(value));
                // SAFETY: as above; `data` ends in NUL and is `len * 2` bytes.
                unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
            }
        }
    }
}

#[cfg(not(windows))]
fn os_read() -> Map<String, Value> {
    Map::new()
}

#[cfg(not(windows))]
fn os_write(_values: &Map<String, Value>) {}
