//! A PDF from the web, read apart from Ducky: this program starts itself once per PDF
//! (`read-pdf`: the file on stdin, one JSON line on stdout). A prepared file can unpack to
//! many GB or nest until the stack ends, and neither can be caught in the same process: here
//! it only ends the reader, never the backend and the agents in it.
//!
//! The reader limits itself before it takes the first byte: [`MEMORY`] by the system (a job on
//! Windows, `RLIMIT_DATA` on Linux) and by its own guard, which also ends it after [`TIME`],
//! so none is left when Ducky goes. No port, no database, no file.
#![allow(clippy::disallowed_methods)] // the reader's own process: blocking stdin and exits by design

use std::io::{Read, Write};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::reader::{plain_lines, Line};
use super::text::sanitize;

/// The backend's word for the reader (`cli::COMMANDS`).
pub const WORD: &str = "read-pdf";
pub const TOO_MUCH: &str = "This PDF is too big or too deep to read safely.";
const UNREADABLE: &str = "this PDF could not be read";
pub const MAX_PAGES: usize = 300;
/// Letters taken from one PDF.
const MAX_LETTERS: usize = 8_000_000;
/// What one of its streams may unpack to. Nesting ends at lopdf's own 100 levels.
const MAX_STREAM: usize = 64 * 1024 * 1024;
const MEMORY: usize = 512 * 1024 * 1024;
/// The guard ends the reader here, before the system's harder stop.
const MEMORY_GUARD: usize = 400 * 1024 * 1024;
const TIME: Duration = Duration::from_secs(30);
/// No further page is begun after this: what was read by then is the answer.
const PAGES_TIME: Duration = Duration::from_secs(20);
const STACK: usize = 16 * 1024 * 1024;
/// The reader's exit code when its guard ended it.
const EXIT_TOO_MUCH: i32 = 3;
/// Readers at once.
static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// What a PDF says.
#[derive(Debug, Default, PartialEq)]
pub struct Pdf {
    pub title: String,
    pub lines: Vec<Line>,
    /// Pages in the file, and how many of them were read.
    pub pages: usize,
    pub read: usize,
}

/// `pdf_lines`: a PDF's text line by line with the page number. Only for the reader's process.
fn parse(body: &[u8]) -> Result<Pdf, String> {
    let started = Instant::now();
    let over = |e: &lopdf::Error| matches!(e, lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded { .. }));
    let mut doc = lopdf::Document::load_mem_with_options(body, lopdf::LoadOptions::with_max_decompressed_size(MAX_STREAM))
        .map_err(|e| if over(&e) { TOO_MUCH } else { UNREADABLE }.to_string())?;
    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err("this PDF is password protected".to_string());
    }
    let numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
    let mut out = Pdf { pages: numbers.len(), ..Pdf::default() };
    let mut letters = 0;
    for number in numbers.iter().take(MAX_PAGES) {
        let text = match doc.extract_text_with_limit(&[*number], MAX_STREAM) {
            Ok(text) => text,
            Err(e) if over(&e) => return Err(TOO_MUCH.into()),
            Err(_) => String::new(), // a page that can't be read is left out, as before
        };
        letters += text.len();
        out.read += 1;
        let page = out.read;
        out.lines.extend(plain_lines(&text).into_iter().map(|l| Line { page, ..l }));
        if letters > MAX_LETTERS || started.elapsed() > PAGES_TIME {
            break;
        }
    }
    out.title = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|info| doc.dereference(info).ok())
        .and_then(|(_, info)| info.as_dict().ok())
        .and_then(|info| info.get(b"Title").ok())
        .and_then(|title| lopdf::decode_text_string(title).ok())
        .map(|title| sanitize(&title))
        .unwrap_or_default();
    Ok(out)
}

fn to_line(read: &Result<Pdf, String>) -> String {
    match read {
        Ok(pdf) => json!({"title": pdf.title, "pages": pdf.pages, "read": pdf.read, "lines": pdf.lines.iter().map(|l| json!([l.page, l.text])).collect::<Vec<_>>()}),
        Err(why) => json!({"error": why}),
    }
    .to_string()
}

fn from_line(line: &[u8]) -> Result<Pdf, String> {
    let said: Value = serde_json::from_slice(line).map_err(|_| UNREADABLE.to_string())?;
    if let Some(why) = said["error"].as_str() {
        return Err(why.to_string());
    }
    let count = |key: &str| said[key].as_u64().unwrap_or(0) as usize;
    let lines = said["lines"].as_array().into_iter().flatten().map(|row| Line { page: row[0].as_u64().unwrap_or(0) as usize, text: row[1].as_str().unwrap_or_default().to_string(), ..Line::default() }).collect();
    Ok(Pdf { title: said["title"].as_str().unwrap_or_default().to_string(), lines, pages: count("pages"), read: count("read") })
}

/// `read-pdf`: the reader's whole life. Its limits stand before it reads stdin.
pub fn child() -> u8 {
    limits::set(MEMORY);
    let started = Instant::now();
    std::thread::spawn(move || loop {
        if limits::used() > MEMORY_GUARD || started.elapsed() > TIME {
            std::process::exit(EXIT_TOO_MUCH);
        }
        std::thread::sleep(Duration::from_millis(10));
    });
    let work = std::thread::Builder::new().stack_size(STACK).spawn(|| {
        let mut body = Vec::new();
        let read = match std::io::stdin().lock().read_to_end(&mut body) {
            Ok(_) => parse(&body),
            Err(e) => Err(if e.kind() == std::io::ErrorKind::OutOfMemory { TOO_MUCH } else { UNREADABLE }.to_string()),
        };
        writeln!(std::io::stdout().lock(), "{}", to_line(&read)).is_ok()
    });
    let done = match work.map(std::thread::JoinHandle::join) {
        Ok(Ok(done)) => done,
        _ => writeln!(std::io::stdout().lock(), "{}", to_line(&Err(UNREADABLE.to_string()))).is_ok(),
    };
    u8::from(!done)
}

/// `read_pdf`: `body` read by a process of its own. The error is safe to show.
pub async fn read(body: Vec<u8>) -> Result<Pdf, String> {
    let failed = |_| UNREADABLE.to_string();
    let _turn = READERS.acquire().await;
    let mut command = tokio::process::Command::new(std::env::current_exe().map_err(failed)?);
    command.arg(WORD).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000 | 0x0000_4000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    let mut child = command.spawn().map_err(failed)?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let talk = async {
        if let Some(mut stdin) = stdin {
            // A reader that has ended takes no more: its exit says why.
            let _ = stdin.write_all(&body).await;
            drop(stdin);
        }
        drop(body);
        let mut said = Vec::new();
        if let Some(stdout) = stdout {
            // The letters of the text, a page number and quotes for each line, and some escapes.
            let _ = stdout.take(8 * MAX_LETTERS as u64).read_to_end(&mut said).await;
        }
        (said, child.wait().await)
    };
    // The reader ends itself at TIME; this is for one that can't even do that.
    match tokio::time::timeout(TIME + Duration::from_secs(3), talk).await {
        Ok((said, Ok(status))) if status.success() => from_line(&said),
        _ => Err(TOO_MUCH.into()),
    }
}

#[cfg(unix)]
pub(crate) mod limits {
    /// No more than `memory` bytes of its own, and no core file of what it read.
    pub fn set(memory: usize) {
        let to = |bytes: usize| libc::rlimit { rlim_cur: bytes as libc::rlim_t, rlim_max: bytes as libc::rlim_t };
        // SAFETY: both structs live through the calls. macOS doesn't hold RLIMIT_DATA: there
        // the guard's own look at `used` is the limit.
        unsafe {
            libc::setrlimit(libc::RLIMIT_CORE, &to(0));
            libc::setrlimit(libc::RLIMIT_DATA, &to(memory));
        }
    }

    /// The most memory this process ever held, in bytes.
    pub fn used() -> usize {
        // Linux hands `ru_maxrss` on from the program that started this one: a backend that ever
        // held more than the guard allows would have every PDF refused. `VmHWM` is this one's own.
        #[cfg(target_os = "linux")]
        if let Some(kb) = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| own_peak_kb(&status)) {
            return kb * 1024;
        }
        // SAFETY: getrusage fills the zeroed struct; a failed call leaves zeros.
        let most = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            usage.ru_maxrss as usize
        };
        if cfg!(target_os = "macos") { most } else { most * 1024 }
    }

    /// `VmHWM` of a `/proc/<pid>/status`, in KB.
    #[cfg(target_os = "linux")]
    fn own_peak_kb(status: &str) -> Option<usize> {
        status.lines().find_map(|line| line.strip_prefix("VmHWM:"))?.split_whitespace().next()?.parse().ok()
    }

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        #[test]
        fn the_peak_is_read_from_the_status_file() {
            assert_eq!(super::own_peak_kb("Name:\tx\nVmPeak:\t  900 kB\nVmHWM:\t    5124 kB\nVmRSS:\t 12 kB\n"), Some(5124));
            assert_eq!(super::own_peak_kb("Name:\tx\n"), None);
            assert!(super::own_peak_kb(&std::fs::read_to_string("/proc/self/status").unwrap()).unwrap() > 0);
        }
    }
}

#[cfg(windows)]
pub(crate) mod limits {
    use std::ffi::c_void;

    const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const LIMIT_PROCESS_MEMORY: u32 = 0x0100;
    /// SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX: a reader that ends shows no box.
    const NO_BOXES: u32 = 0x0001 | 0x0002;

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)] // Windows' layout: every field has its place
    struct Limits {
        per_process_user_time: i64,
        per_job_user_time: i64,
        limit_flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
        io: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    /// `PROCESS_MEMORY_COUNTERS`.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct Counters {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        pools: [usize; 4],
        committed: usize,
        peak_committed: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, length: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn SetErrorMode(mode: u32) -> u32;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, size: u32) -> i32;
    }

    /// This process in a job of its own with `memory` bytes at most. The job's handle stays
    /// open as long as the process lives.
    pub fn set(memory: usize) {
        let mut limits = Limits { process_memory_limit: memory, ..Limits::default() };
        limits.limit_flags = LIMIT_PROCESS_MEMORY;
        // SAFETY: a nameless job, the class's own struct with its size, this process's pseudo handle.
        unsafe {
            SetErrorMode(NO_BOXES);
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if !job.is_null() {
                SetInformationJobObject(job, EXTENDED_LIMIT_INFORMATION, (&limits as *const Limits).cast(), std::mem::size_of::<Limits>() as u32);
                AssignProcessToJobObject(job, GetCurrentProcess());
            }
        }
    }

    /// The memory this process has promised itself, in bytes.
    pub fn used() -> usize {
        let mut counters = Counters::default();
        let size = std::mem::size_of::<Counters>() as u32;
        counters.size = size;
        // SAFETY: the struct and its own size; a failed call leaves zeros.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        counters.committed
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_structs_have_windows_sizes() {
            assert_eq!((std::mem::size_of::<super::Limits>(), std::mem::size_of::<super::Counters>()), (144, 72));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_no_pdf_says_so() {
        assert_eq!(parse(b"%PDF-1.4 broken").unwrap_err(), UNREADABLE);
    }

    #[test]
    fn the_readers_line_comes_back_as_it_was() {
        let pdf = Pdf { title: "Siting \"q\"".into(), lines: vec![Line { text: "é\tweight 40 %".into(), page: 2, ..Line::default() }], pages: 400, read: 300 };
        let line = to_line(&Ok(Pdf { title: pdf.title.clone(), lines: pdf.lines.clone(), ..pdf }));
        assert!(!line.contains('\n'));
        assert_eq!(from_line(line.as_bytes()), Ok(pdf));
        assert_eq!(from_line(to_line(&Err(TOO_MUCH.into())).as_bytes()), Err(TOO_MUCH.to_string()));
        assert_eq!(from_line(b""), Err(UNREADABLE.to_string()));
    }

    #[test]
    fn the_guard_sees_its_own_memory() {
        let before = limits::used();
        let held = vec![1u8; 32 * 1024 * 1024];
        assert!(before > 0 && limits::used() > 0 && held[held.len() - 1] == 1);
    }

    #[test]
    fn the_word_is_a_backend_command() {
        // The launcher is the backend too: it takes the word for a launch unless it is listed.
        assert!(crate::cli::is_command(WORD));
    }
}
