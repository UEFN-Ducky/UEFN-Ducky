//! Windows Controlled folder access (`frontend/folder_access.py`, the refusal half).
//!
//! Defender's ransomware protection lets only trusted apps write into protected folders
//! such as Documents, and refuses the rest with a bare "Access is denied". A refused
//! write says how to allow Ducky ([`refusal_hint`]) only when Defender's log (event 1123,
//! readable without admin rights) shows it refused that folder.

#![allow(clippy::disallowed_methods)] // sync: async callers wrap it in spawn_blocking

use std::path::Path;

pub const LOG: &str = "Microsoft-Windows-Windows Defender/Operational";
pub const BLOCKED_EVENT: u32 = 1123;
pub const BY_HAND: &str = "Open Windows Security → Virus & threat protection → Ransomware protection → Allow an app through Controlled folder access, and add UEFN-Ducky.exe (and the agent's program).";
pub const REFUSED_HINT: &str = "Windows Controlled folder access (ransomware protection) refused this write. To let UEFN Ducky save there, open Windows Security → Virus & threat protection → Ransomware protection → Allow an app through Controlled folder access, and add UEFN-Ducky.exe (and the agent's program). Add UEFN-Ducky-Bridge.exe too, then restart UEFN Ducky.";
pub const REFUSAL_WINDOW_S: u64 = 120;

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let len = text[from..].find(end)?;
    Some(&text[from..from + len])
}

/// ponytail: the five XML entities; Defender writes no numeric ones in these fields.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&")
}

/// `(time, program, refused file)` per block in `wevtutil /f:xml` text.
pub fn parse_blocked(xml: &str) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for event in xml.split("</Event>") {
        let when = between(event, "<TimeCreated SystemTime='", "'");
        let name = between(event, "<Data Name='Process Name'>", "</Data>").filter(|name| !name.is_empty() && !name.contains('<'));
        let target = between(event, "<Data Name='Path'>", "</Data>").filter(|path| !path.contains('<'));
        if let (Some(when), Some(name)) = (when, name) {
            let target = target.map(|t| dos_path(unescape(t).trim())).unwrap_or_default();
            found.push((when.to_string(), dos_path(unescape(name).trim()), target));
        }
    }
    found
}

/// `\Device\HarddiskVolume3\x` as `C:\x` (Defender writes either form).
fn dos_path(path: &str) -> String {
    #[cfg(windows)]
    if path.to_lowercase().starts_with("\\device\\") {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
        }
        let mut buf = vec![0u16; 1024];
        for letter in 'A'..='Z' {
            let name: Vec<u16> = format!("{letter}:").encode_utf16().chain([0]).collect();
            // SAFETY: both buffers live for the call; the length is the buffer's own.
            let got = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
            if got == 0 {
                continue;
            }
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            let device = String::from_utf16_lossy(&buf[..end]);
            if path.to_lowercase().starts_with(&format!("{}\\", device.to_lowercase())) {
                return format!("{letter}:{}", &path[device.len()..]);
            }
        }
    }
    path.to_string()
}

/// Defender's blocks in the last `window_ms`.
#[cfg(windows)]
pub fn blocks(window_ms: u64) -> Vec<(String, String, String)> {
    use std::os::windows::process::CommandExt;
    let query = format!("/q:*[System[(EventID={BLOCKED_EVENT}) and TimeCreated[timediff(@SystemTime) <= {window_ms}]]]");
    // ponytail: no 20 s limit as Python's; wevtutil answers a local log query at once.
    match std::process::Command::new("wevtutil").args(["qe", LOG, &query, "/c:200", "/rd:true", "/f:xml"]).creation_flags(0x0800_0000).output() {
        Ok(out) => parse_blocked(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => Vec::new(),
    }
}

#[cfg(not(windows))]
pub fn blocks(_window_ms: u64) -> Vec<(String, String, String)> {
    Vec::new() // Linux and macOS: no Defender to ask
}

/// [`REFUSED_HINT`] when Controlled folder access refused a write in `path`'s folder in the
/// last two minutes, else "" (folder permissions are not ours to explain).
pub fn refusal_hint(path: &Path, blocks: impl Fn(u64) -> Vec<(String, String, String)>) -> &'static str {
    if !cfg!(windows) {
        return "";
    }
    let case = |p: &Path| super::paths::normcase(&p.to_string_lossy());
    let folders = [case(path), path.parent().map(case).unwrap_or_default()];
    let refused = blocks(REFUSAL_WINDOW_S * 1000).into_iter().any(|(_, _, file)| !file.is_empty() && Path::new(&file).parent().is_some_and(|parent| folders.contains(&case(parent))));
    if refused { REFUSED_HINT } else { "" }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = "<Event><System><TimeCreated SystemTime='2026-11-28T10:00:00Z'/></System><EventData><Data Name='Process Name'>C:\\Tools\\agent.exe</Data><Data Name='Path'>C:\\Docs\\Isle\\a &amp; b.verse</Data></EventData></Event><Event><System><TimeCreated SystemTime='2026-11-28T10:00:01Z'/></System><EventData><Data Name='Path'>C:\\x</Data></EventData></Event>";

    #[test]
    fn blocks_parse_and_hint_only_for_the_refused_folder() {
        assert_eq!(BY_HAND[1..], REFUSED_HINT[REFUSED_HINT.find("pen Windows").unwrap()..REFUSED_HINT.find(" Add UEFN-Ducky-Bridge").unwrap()]);
        let found = parse_blocked(XML);
        assert_eq!(found, vec![("2026-11-28T10:00:00Z".into(), "C:\\Tools\\agent.exe".into(), "C:\\Docs\\Isle\\a & b.verse".into())]);
        let hint = |path: &str| refusal_hint(Path::new(path), |window| {
            assert_eq!(window, 120_000);
            found.clone()
        });
        let expect = if cfg!(windows) { REFUSED_HINT } else { "" };
        assert_eq!(hint("C:\\Docs\\Isle\\new.verse"), expect);
        assert_eq!(hint("C:\\Docs\\Isle"), expect);
        assert_eq!(hint("C:\\Other\\new.verse"), "");
    }
}
