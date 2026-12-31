//! The one line that matters out of a crash dump (`frontend/minidump.py`): the
//! exception, the module it hit and which process it was, for the crash report. The
//! dump itself never leaves the PC; module names are cut to their file name, so no
//! user path leaks.
#![allow(clippy::disallowed_methods)] // runs on a blocking thread at start, or in a test probe

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

const HEADER_SIZE: usize = 32; // MINIDUMP_HEADER
const DIR_ENTRY_SIZE: usize = 12; // MINIDUMP_DIRECTORY: type, size, rva
const MODULE_SIZE: usize = 108; // MINIDUMP_MODULE
const MODULE_LIST: u32 = 4;
const EXCEPTION: u32 = 6;
const CRASHPAD_INFO: u32 = 0x4350_0001;
const OUT_OF_MEMORY: u64 = 0xE000_0008;
const NO_MEMORY: u64 = 0xC000_0017;
const ACCESS_VIOLATION: u64 = 0xC000_0005;
pub const KEEP_DUMPS: usize = 3;

fn code_name(code: u64) -> String {
    let known = [
        (OUT_OF_MEMORY, "OUT_OF_MEMORY"),
        (ACCESS_VIOLATION, "ACCESS_VIOLATION"),
        (0xC000_0409, "FAIL_FAST"),
        (0x8000_0003, "BREAKPOINT"),
        (0xC000_00FD, "STACK_OVERFLOW"),
        (0xC000_0374, "HEAP_CORRUPTION"),
        (NO_MEMORY, "NO_MEMORY"),
    ];
    known.iter().find(|(known, _)| *known == code).map_or_else(|| format!("0x{code:08X}"), |(_, name)| (*name).to_string())
}

/// What a dump says (`parse`'s dict); `unreadable` holds why it could not be read.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Info {
    pub unreadable: Option<String>,
    pub code: Option<u64>,
    pub code_name: String,
    pub address: Option<u64>,
    pub module: String,
    pub offset: Option<u64>,
    pub main_module: String,
    pub process_type: String,
    pub params: Vec<u64>,
}

impl Info {
    fn unreadable(error: &str) -> Info {
        Info { unreadable: Some(if error.is_empty() { "unreadable".into() } else { error.into() }), ..Info::default() }
    }

    /// As Python's dict.
    pub fn to_json(&self) -> Value {
        match &self.unreadable {
            Some(error) => json!({"unreadable": true, "error": error}),
            None => json!({
                "code": self.code, "code_name": self.code_name, "address": self.address, "module": self.module, "offset": self.offset,
                "main_module": self.main_module, "process_type": self.process_type, "params": self.params,
            }),
        }
    }
}

/// A read past the end (`_Bad("truncated")`).
struct Truncated;

fn u32_at(data: &[u8], at: usize) -> Result<u32, Truncated> {
    data.get(at..at.checked_add(4).ok_or(Truncated)?).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or(Truncated)
}

fn u64_at(data: &[u8], at: usize) -> Result<u64, Truncated> {
    let bytes = data.get(at..at.checked_add(8).ok_or(Truncated)?).ok_or(Truncated)?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| Truncated)?))
}

fn sized(data: &[u8], rva: usize) -> Result<&[u8], Truncated> {
    let size = u32_at(data, rva)? as usize;
    data.get(rva + 4..rva + 4 + size).ok_or(Truncated)
}

/// MINIDUMP_STRING: byte length, then UTF-16LE (a bad unit reads as U+FFFD).
fn utf16(data: &[u8], rva: usize) -> Result<String, Truncated> {
    let raw = sized(data, rva)?;
    let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    let mut text = String::from_utf16_lossy(&units);
    if raw.len() % 2 == 1 {
        text.push('\u{FFFD}');
    }
    Ok(text)
}

/// Crashpad MinidumpUTF8String / MinidumpByteArray: length, then bytes.
fn utf8(data: &[u8], rva: usize) -> Result<String, Truncated> {
    Ok(String::from_utf8_lossy(sized(data, rva)?).trim_end_matches('\0').to_string())
}

fn base_name(path: &str) -> String {
    path.replace('/', "\\").rsplit('\\').next().unwrap_or_default().to_string()
}

/// Crashpad's simple annotations, then each module's (`ptype` is in one of them,
/// depending on the Crashpad version): a key seen first in the top list wins there by
/// its last value, in the modules' lists by its first.
fn annotations(data: &[u8], rva: usize) -> Result<HashMap<String, String>, Truncated> {
    let mut out = HashMap::new();
    let at = |offset: usize| u32_at(data, rva + offset).map(|v| v as usize);
    // MinidumpCrashpadInfo: version, report_id[16], client_id[16], simple_annotations
    // (size, rva), module_list (size, rva).
    let simple = at(4 + 32 + 4)?;
    if at(4 + 32)? != 0 {
        for i in 0..(u32_at(data, simple)? as usize).min(256) {
            let (key, value) = (u32_at(data, simple + 4 + 8 * i)? as usize, u32_at(data, simple + 8 + 8 * i)? as usize);
            out.insert(utf8(data, key)?, utf8(data, value)?);
        }
    }
    if at(4 + 32 + 8)? == 0 {
        return Ok(out);
    }
    let modules = at(4 + 32 + 12)?;
    for i in 0..(u32_at(data, modules)? as usize).min(512) {
        // MinidumpModuleCrashpadInfoLink: module index, location (size, rva).
        let info = u32_at(data, modules + 4 + 12 * i + 8)? as usize;
        // MinidumpModuleCrashpadInfo: version, list_annotations, simple_annotations, annotation_objects.
        if u32_at(data, info + 12)? != 0 {
            let simple = u32_at(data, info + 16)? as usize;
            for j in 0..(u32_at(data, simple)? as usize).min(256) {
                let key = utf8(data, u32_at(data, simple + 4 + 8 * j)? as usize)?;
                let value = utf8(data, u32_at(data, simple + 8 + 8 * j)? as usize)?;
                out.entry(key).or_insert(value);
            }
        }
        if u32_at(data, info + 20)? != 0 {
            let objects = u32_at(data, info + 24)? as usize;
            for j in 0..(u32_at(data, objects)? as usize).min(512) {
                // MinidumpAnnotation: name rva, type u16, reserved u16, value rva. A bad one is skipped.
                let entry = objects + 4 + 12 * j;
                let pair = || -> Result<(String, String), Truncated> { Ok((utf8(data, u32_at(data, entry)? as usize)?, utf8(data, u32_at(data, entry + 8)? as usize)?)) };
                if let Ok((key, value)) = pair() {
                    out.entry(key).or_insert(value);
                }
            }
        }
    }
    Ok(out)
}

/// `parse`: what a Windows minidump says, or why it is not a whole one.
pub fn parse(data: &[u8]) -> Info {
    match parse_whole(data) {
        Ok(info) => info,
        Err(error) => Info::unreadable(error),
    }
}

fn parse_whole(data: &[u8]) -> Result<Info, &'static str> {
    let truncated = |_: Truncated| "truncated";
    if data.len() < HEADER_SIZE {
        return Err("truncated");
    }
    if &data[..4] != b"MDMP" {
        return Err("not a minidump");
    }
    let streams = u32_at(data, 8).map_err(truncated)? as usize;
    let dir = u32_at(data, 12).map_err(truncated)? as usize;
    if dir + streams * DIR_ENTRY_SIZE > data.len() {
        return Err("truncated");
    }
    let mut found: HashMap<u32, usize> = HashMap::new();
    for i in 0..streams {
        let entry = dir + i * DIR_ENTRY_SIZE;
        let kind = u32_at(data, entry).map_err(truncated)?;
        let rva = u32_at(data, entry + 8).map_err(truncated)? as usize;
        found.entry(kind).or_insert(rva);
    }
    let mut modules: Vec<(u64, u64, String)> = Vec::new();
    if let Some(&rva) = found.get(&MODULE_LIST) {
        for i in 0..(u32_at(data, rva).map_err(truncated)? as usize).min(4096) {
            let at = rva + 4 + i * MODULE_SIZE;
            let base = u64_at(data, at).map_err(truncated)?;
            let size = u64::from(u32_at(data, at + 8).map_err(truncated)?);
            let name = utf16(data, u32_at(data, at + 20).map_err(truncated)? as usize).map_err(truncated)?;
            modules.push((base, size, base_name(&name)));
        }
    }
    let mut info = Info { main_module: modules.first().map(|m| m.2.clone()).unwrap_or_default(), ..Info::default() };
    if let Some(&rva) = found.get(&EXCEPTION) {
        // MINIDUMP_EXCEPTION_STREAM: thread id, align, then MINIDUMP_EXCEPTION.
        let code = u64::from(u32_at(data, rva + 8).map_err(truncated)?);
        let address = u64_at(data, rva + 24).map_err(truncated)?;
        let count = (u32_at(data, rva + 32).map_err(truncated)? as usize).min(15);
        info.params = (0..count).map(|i| u64_at(data, rva + 40 + 8 * i)).collect::<Result<_, _>>().map_err(truncated)?;
        (info.code, info.code_name, info.address) = (Some(code), code_name(code), Some(address));
        if let Some((base, _, name)) = modules.iter().find(|(base, size, _)| *base <= address && address - base < *size) {
            (info.module, info.offset) = (name.clone(), Some(address - base));
        }
    }
    if let Some(&rva) = found.get(&CRASHPAD_INFO) {
        if let Ok(said) = annotations(data, rva) {
            info.process_type = said.get("ptype").cloned().unwrap_or_default();
        }
    }
    Ok(info)
}

/// `read_signal`: a Linux `.sigcrash` (the app's crash signal report) in [`parse`]'s shape.
pub fn read_signal(data: &[u8]) -> Info {
    let Ok(raw) = serde_json::from_slice::<Value>(data) else { return Info::unreadable("unreadable") };
    let field = |key: &str| raw.get(key).ok_or_else(|| format!("'{key}'"));
    let read = || -> Result<Info, String> {
        let code = field("code")?;
        let code = code.as_u64().or_else(|| code.as_str().and_then(|text| text.trim().parse().ok())).ok_or("unreadable")?;
        let text = |value: Option<&Value>| value.filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default();
        Ok(Info {
            code: Some(code),
            code_name: crate::store::pyjson::pystr(field("signal")?),
            module: text(raw.get("module")),
            main_module: text(raw.get("process")),
            ..Info::default()
        })
    };
    read().unwrap_or_else(|error| Info::unreadable(&error))
}

/// WebView2's crash handler may still be writing the dump when the next start reads it (Dec 10
/// 2026: a report whose one dump was `truncated`): one that is cut off and this fresh is read
/// again, this many times.
const FRESH_S: f64 = 60.0;
const READ_AGAIN: usize = 3;

pub fn read(path: &Path) -> Info {
    read_waiting(path, || std::thread::sleep(std::time::Duration::from_secs(2)))
}

fn read_waiting(path: &Path, wait: impl Fn()) -> Info {
    let cut_off = |info: &Info| info.unreadable.as_deref() == Some("truncated");
    let fresh = || fs::metadata(path).and_then(|meta| meta.modified()).is_ok_and(|at| at.elapsed().map_or(true, |age| age.as_secs_f64() < FRESH_S));
    let mut info = read_once(path);
    for _ in 0..READ_AGAIN {
        if !cut_off(&info) || !fresh() {
            break;
        }
        wait();
        info = read_once(path);
    }
    if cut_off(&info) {
        let size = fs::metadata(path).map_or(0, |meta| meta.len());
        info.unreadable = Some(format!("truncated, {} KB", size.div_ceil(1024)));
    }
    info
}

fn read_once(path: &Path) -> Info {
    match fs::read(path) {
        Ok(data) if path.extension().is_some_and(|ext| ext == "sigcrash") => read_signal(&data),
        Ok(data) => parse(&data),
        Err(error) => Info::unreadable(&error.to_string()),
    }
}

fn process_label(info: &Info) -> String {
    let named = [
        ("browser", "WebView2 browser process"),
        ("renderer", "WebView2 page process"),
        ("gpu-process", "WebView2 GPU process"),
        ("utility", "WebView2 utility process"),
        ("crashpad-handler", "WebView2 crash handler"),
    ];
    if !info.process_type.is_empty() {
        return named.iter().find(|(kind, _)| *kind == info.process_type).map_or_else(|| format!("WebView2 {} process", info.process_type), |(_, label)| (*label).to_string());
    }
    match info.main_module.to_lowercase().as_str() {
        "msedgewebview2.exe" => "WebView2 process".into(),
        "" => "a process".into(),
        _ => format!("{} process", info.main_module),
    }
}

fn place(info: &Info) -> String {
    if !info.module.is_empty() {
        return match info.offset {
            None => info.module.clone(), // a Linux signal report: no address
            Some(offset) => format!("{}+0x{offset:x}", info.module),
        };
    }
    info.address.map_or_else(|| "an unknown place".into(), |address| format!("0x{address:x}"))
}

/// e.g. "WebView2 browser process: OUT_OF_MEMORY at KERNELBASE.dll+0xc483a (2 MB allocation failed)".
pub fn summary(info: &Info) -> String {
    if let Some(error) = &info.unreadable {
        return format!("unreadable dump ({error})");
    }
    let Some(code) = info.code else { return format!("{}: no exception recorded", process_label(info)) };
    let mut text = format!("{}: {} at {}", process_label(info), info.code_name, place(info));
    match (code, info.params.as_slice()) {
        // Chromium's OOM exception passes the failed allocation size first.
        (OUT_OF_MEMORY, [size, ..]) if *size != 0 => {
            const MB: u64 = 1024 * 1024;
            text += &if *size >= MB { format!(" ({:.0} MB allocation failed)", *size as f64 / MB as f64) } else { format!(" ({size} bytes allocation failed)") };
        }
        (ACCESS_VIOLATION, [how, at, ..]) => {
            let verb = match how {
                0 => "reading",
                1 => "writing",
                8 => "running",
                _ => "touching",
            };
            text += &format!(" ({verb} 0x{at:x})");
        }
        _ => {}
    }
    text
}

/// The exception code as one word for the anonymous count (`xc0000005`); `""` without one.
pub fn code_word(info: &Info) -> String {
    info.code.filter(|_| info.unreadable.is_none()).map(|code| format!("x{code:08x}")).unwrap_or_default()
}

/// One plain sentence for the crash report: `app` is the app's own dump.
pub fn cause(info: &Info, app: bool) -> String {
    let Some(code) = info.code.filter(|_| info.unreadable.is_none()) else { return String::new() };
    let (who, tail) = if app { ("Ducky's app process".to_string(), String::new()) } else { ("The chat window".to_string(), format!(" ({})", process_label(info))) };
    if [OUT_OF_MEMORY, NO_MEMORY].contains(&code) {
        return format!("{who} ran out of memory{tail}.");
    }
    format!("{who} crashed{tail}: {} in {}.", info.code_name, place(info))
}

/// The dumps of `folder` named `prefix…suffix`, with when each was written, oldest first.
pub fn dumps_in(folder: &Path, prefix: &str, suffix: &str) -> Vec<(f64, PathBuf)> {
    let mut out: Vec<(f64, PathBuf)> = Vec::new();
    for path in fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_file() && name.starts_with(prefix) && name.ends_with(suffix) {
            let at = meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64());
            out.push((at, path));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// `prune`: keep the `keep` newest dumps of the folder; delete the rest.
pub fn prune(folder: &Path, prefix: &str, suffix: &str, keep: usize) {
    let dumps = dumps_in(folder, prefix, suffix);
    for (_, old) in &dumps[..dumps.len().saturating_sub(keep)] {
        let _ = fs::remove_file(old);
    }
}

/// The parity tests' way in: `{info, summary, cause}` of the bytes a test made.
pub fn check(given: &Value) -> Value {
    let data: Vec<u8> = given["bytes"].as_array().into_iter().flatten().filter_map(Value::as_u64).map(|b| b as u8).collect();
    let info = if given["signal"].as_bool().unwrap_or(false) { read_signal(&data) } else { parse(&data) };
    json!({"info": info.to_json(), "summary": summary(&info), "cause": cause(&info, given["app"].as_bool().unwrap_or(false))})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dump with one module and an exception inside it.
    fn dump(code: u32, params: &[u64]) -> Vec<u8> {
        let mut data = vec![0u8; 400];
        data[..4].copy_from_slice(b"MDMP");
        data[8..12].copy_from_slice(&2u32.to_le_bytes()); // streams
        data[12..16].copy_from_slice(&32u32.to_le_bytes()); // directory
        let entry = |data: &mut Vec<u8>, at: usize, kind: u32, rva: u32| {
            data[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            data[at + 8..at + 12].copy_from_slice(&rva.to_le_bytes());
        };
        entry(&mut data, 32, MODULE_LIST, 64);
        entry(&mut data, 44, EXCEPTION, 240); // past the module name (180..222)
        data[64..68].copy_from_slice(&1u32.to_le_bytes());
        data[68..76].copy_from_slice(&0x1000u64.to_le_bytes());
        data[76..80].copy_from_slice(&0x100u32.to_le_bytes());
        data[88..92].copy_from_slice(&180u32.to_le_bytes());
        let name: Vec<u8> = "C:\\x\\KernelBase.dll".encode_utf16().flat_map(u16::to_le_bytes).collect();
        data[180..184].copy_from_slice(&(name.len() as u32).to_le_bytes());
        data[184..184 + name.len()].copy_from_slice(&name);
        data[248..252].copy_from_slice(&code.to_le_bytes());
        data[264..272].copy_from_slice(&0x1010u64.to_le_bytes());
        data[272..276].copy_from_slice(&(params.len() as u32).to_le_bytes());
        for (i, p) in params.iter().enumerate() {
            data[280 + 8 * i..288 + 8 * i].copy_from_slice(&p.to_le_bytes());
        }
        data
    }

    #[test]
    fn a_dump_still_being_written_is_read_again() {
        let path = std::env::temp_dir().join(format!("ducky-dump-{}.dmp", crate::api::uuid4()));
        let whole = dump(0xC000_0005, &[1, 0xdead]);
        fs::write(&path, &whole[..100]).unwrap();
        let reads = std::cell::Cell::new(0);
        let info = read_waiting(&path, || {
            reads.set(reads.get() + 1);
            if reads.get() == 2 {
                fs::write(&path, &whole).unwrap();
            }
        });
        assert_eq!((info.module.as_str(), reads.get()), ("KernelBase.dll", 2));
        // One that stays short is given up on, and says how much there was.
        fs::write(&path, &whole[..100]).unwrap();
        reads.set(10);
        assert_eq!(summary(&read_waiting(&path, || reads.set(reads.get() + 1))), "unreadable dump (truncated, 1 KB)");
        assert_eq!(reads.get(), 10 + READ_AGAIN);
        // An old one isn't waited for.
        fs::File::options().write(true).open(&path).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120)).unwrap();
        read_waiting(&path, || panic!("an old dump was waited for"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_dump_says_what_crashed_and_where() {
        let info = parse(&dump(0xC000_0005, &[1, 0xdead]));
        assert_eq!(summary(&info), "KernelBase.dll process: ACCESS_VIOLATION at KernelBase.dll+0x10 (writing 0xdead)");
        assert_eq!(cause(&info, true), "Ducky's app process crashed: ACCESS_VIOLATION in KernelBase.dll+0x10.");
        assert_eq!((code_word(&info).as_str(), code_word(&parse(b"MDMP")).as_str()), ("xc0000005", ""));
        let oom = parse(&dump(0xE000_0008, &[3 * 1024 * 1024]));
        assert_eq!(cause(&oom, false), "The chat window ran out of memory (KernelBase.dll process).");
        assert!(summary(&oom).ends_with("(3 MB allocation failed)"));
        assert_eq!(summary(&parse(b"MDMP")), "unreadable dump (truncated)");
        assert_eq!(summary(&parse(&[0u8; 40])), "unreadable dump (not a minidump)");
    }
}
