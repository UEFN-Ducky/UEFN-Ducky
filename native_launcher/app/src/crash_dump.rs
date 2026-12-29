//! A crash dump when Ducky's own program crashes: the window and the backend are this one EXE.
//!
//! At start [`install`] sets a top-level exception filter (`SetUnhandledExceptionFilter`).
//! When an exception nobody handles ends the process, the filter starts this EXE once more as
//! `--write-crash-dump` ([`write_for`]), waits for it at most 10 s, and then lets Windows end the
//! process as before (EXCEPTION_CONTINUE_SEARCH). The second process writes a small minidump of
//! the first to `<app data>/crash/ducky-<window|backend>-<unix seconds>.dmp`, with the flags the
//! Python app used (`frontend/native_crash.py`). The next start's crash report reads it
//! (`backend::api::reports::minidump`, which keeps the three newest); the file never leaves the PC.
//!
//! The crashed process never writes its own dump: MiniDumpWriteDump freezes the other threads of
//! the process it reads, and one frozen while it held the heap's lock left the process hanging
//! instead of ending (Dec 23 2026, in these tests).
//!
//! Its other threads run on while the dump is written. One that loads or unloads a DLL in that
//! moment makes MiniDumpWriteDump fail with ERROR_BAD_LENGTH (40 of 150 dumps of a process that
//! did so all the time, Dec 29 2026), so a failed dump is tried again.
//!
//! The filter allocates nothing (the heap may be what broke): the folder's name and the command's
//! start are made at install, the rest is written into fixed buffers. Not covered: a
//! `panic = "abort"` build ends with `__fastfail`, which skips every filter; WebView2's processes
//! have their own Crashpad dumps.

use std::path::PathBuf;

pub const PREFIX: &str = "ducky-";
pub const SUFFIX: &str = ".dmp";
/// MiniDumpWithThreadInfo | MiniDumpWithIndirectlyReferencedMemory (`native_crash._DUMP_FLAGS`).
pub const DUMP_FLAGS: u32 = 0x1000 | 0x40;
/// The second process: `<EXE> --write-crash-dump <pid> <thread> <exception's address> <file>`.
pub const WRITE_FLAG: &str = "--write-crash-dump";

/// `<app data>/crash`, where the backend's crash report looks for `ducky-*.dmp`.
pub fn folder() -> PathBuf {
    backend::app_data_dir().join("crash")
}

/// `ducky-backend-1797993612.dmp`.
pub fn file_name(role: &str, unix_secs: u64) -> String {
    format!("{PREFIX}{role}-{unix_secs}{SUFFIX}")
}

/// UTF-16 words one after another in a fixed buffer, with no allocation.
#[cfg(any(windows, test))]
struct Line<'a> {
    buf: &'a mut [u16],
    /// The units so far; more than the buffer holds once something didn't fit.
    len: usize,
}

#[cfg(any(windows, test))]
impl<'a> Line<'a> {
    fn new(buf: &'a mut [u16]) -> Self {
        Line { buf, len: 0 }
    }

    fn unit(mut self, unit: u16) -> Self {
        if let Some(slot) = self.buf.get_mut(self.len) {
            *slot = unit;
        }
        self.len += 1;
        self
    }

    fn units(self, units: &[u16]) -> Self {
        units.iter().fold(self, |line, unit| line.unit(*unit))
    }

    /// ASCII only.
    fn text(self, text: &str) -> Self {
        text.bytes().fold(self, |line, byte| line.unit(u16::from(byte)))
    }

    fn number(mut self, number: u64) -> Self {
        let mut place = 1u64;
        while number / place >= 10 {
            place *= 10;
        }
        while place > 0 {
            self = self.unit(u16::from(b'0') + (number / place % 10) as u16);
            place /= 10;
        }
        self
    }

    /// Closed with a NUL: the units with it, or None when they didn't fit.
    fn end(self) -> Option<usize> {
        let line = self.unit(0);
        (line.len <= line.buf.len()).then_some(line.len)
    }
}

/// The dump's path: `stem`, the seconds, `.dmp`.
#[cfg(any(windows, test))]
fn compose(buf: &mut [u16], stem: &[u16], unix_secs: u64) -> Option<usize> {
    Line::new(buf).units(stem).number(unix_secs).text(SUFFIX).end()
}

/// The second process' command line: `start` (the EXE and its flag), then what [`write_for`] reads.
#[cfg(any(windows, test))]
fn command(buf: &mut [u16], start: &[u16], pid: u32, thread: u32, pointers: u64, file: &[u16]) -> Option<usize> {
    let line = Line::new(buf).units(start).number(pid.into()).text(" ").number(thread.into()).text(" ").number(pointers);
    line.text(" \"").units(file).text("\"").end()
}

#[cfg(windows)]
pub use win::{install, write_for};

/// Mac and Linux: no minidumps from here.
#[cfg(not(windows))]
pub fn install(_folder: &std::path::Path, _role: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn write_for(_args: &[std::ffi::OsString]) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
mod win {
    use super::{command, compose, DUMP_FLAGS, PREFIX, WRITE_FLAG};
    use std::cell::UnsafeCell;
    use std::ffi::{c_void, OsString};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    type Handle = *mut c_void;
    type Filter = unsafe extern "system" fn(*mut c_void) -> i32;
    type WriteDump =
        unsafe extern "system" fn(Handle, u32, Handle, u32, *const ExceptionInfo, *const c_void, *const c_void) -> i32;

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_ALWAYS: u32 = 2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// PROCESS_VM_READ | PROCESS_DUP_HANDLE | PROCESS_QUERY_INFORMATION.
    const READ_PROCESS: u32 = 0x0010 | 0x0040 | 0x0400;
    /// How long a crashed process waits for its dump before it ends without one.
    const WRITE_LIMIT_MS: u32 = 10_000;
    /// How long a dump that failed is tried again, well inside [`WRITE_LIMIT_MS`].
    const RETRY_FOR: Duration = Duration::from_secs(3);
    const RETRY_PAUSE: Duration = Duration::from_millis(20);
    /// The longest path the filter builds; a deeper folder gets no dump.
    const PATH_UNITS: usize = 1024;
    const COMMAND_UNITS: usize = 4096;

    /// MINIDUMP_EXCEPTION_INFORMATION (dbghelp.h packs it to 4).
    #[repr(C, packed(4))]
    pub struct ExceptionInfo {
        thread_id: u32,
        pointers: *mut c_void,
        client_pointers: i32,
    }

    /// STARTUPINFOW; only its size is set.
    #[repr(C)]
    struct StartupInfo {
        size: u32,
        names: [*mut u16; 3],
        numbers: [u32; 8],
        words: [u16; 2],
        reserved: *mut u8,
        handles: [Handle; 3],
    }

    #[repr(C)]
    struct ProcessInfo {
        process: Handle,
        thread: Handle,
        ids: [u32; 2],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
        fn CreateFileW(name: *const u16, access: u32, share: u32, security: *const c_void, disposition: u32, flags: u32, template: Handle) -> Handle;
        fn CreateDirectoryW(name: *const u16, security: *const c_void) -> i32;
        fn CreateProcessW(
            exe: *const u16, command: *mut u16, process_security: *const c_void, thread_security: *const c_void, inherit: i32, flags: u32,
            environment: *const c_void, folder: *const u16, startup: *const StartupInfo, made: *mut ProcessInfo,
        ) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCurrentProcessId() -> u32;
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
        // As `capture.rs` declares it: one EXE, one signature.
        fn GetProcAddress(module: isize, name: *const u8) -> Option<unsafe extern "system" fn() -> isize>;
    }

    /// Made at install: the folder (NUL-ended), the name's start `<folder>\ducky-<role>-` and the
    /// second process' start `"<EXE>" --write-crash-dump `.
    struct Target {
        folder: Vec<u16>,
        stem: Vec<u16>,
        command: Vec<u16>,
    }

    /// The dump's path and the command line. Static: a stack overflow leaves the filter little stack.
    struct Buffers(UnsafeCell<([u16; PATH_UNITS], [u16; COMMAND_UNITS])>);
    // SAFETY: only the thread that turned BUSY on touches them, once.
    unsafe impl Sync for Buffers {}

    static TARGET: OnceLock<Target> = OnceLock::new();
    static BUFFERS: Buffers = Buffers(UnsafeCell::new(([0; PATH_UNITS], [0; COMMAND_UNITS])));
    static BUSY: AtomicBool = AtomicBool::new(false);

    /// Set the filter for this process (`role`: `window` or `backend`). True when it is set.
    /// The first call's folder and role stay; a later call only sets the filter again.
    pub fn install(folder: &Path, role: &str) -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let mut command: Vec<u16> = "\"".encode_utf16().chain(exe.as_os_str().encode_wide()).collect();
        command.extend(format!("\" {WRITE_FLAG} ").encode_utf16());
        install_as(folder, role, command)
    }

    /// [`install`] with the second process' start as given (the tests are not Ducky's EXE).
    pub(super) fn install_as(folder: &Path, role: &str, command: Vec<u16>) -> bool {
        let mut stem: Vec<u16> = folder.as_os_str().encode_wide().collect();
        let mut dir = stem.clone();
        dir.push(0);
        stem.push(u16::from(b'\\'));
        stem.extend(format!("{PREFIX}{role}-").encode_utf16());
        if stem.len() + 32 > PATH_UNITS || command.len() + PATH_UNITS + 64 > COMMAND_UNITS {
            return false;
        }
        let _ = std::fs::create_dir_all(folder);
        let _ = TARGET.set(Target { folder: dir, stem, command });
        // SAFETY: `on_crash` is a plain function that lives as long as the program.
        unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
        true
    }

    unsafe extern "system" fn on_crash(pointers: *mut c_void) -> i32 {
        // One dump per process: a second fault (or one inside this) goes straight on to Windows.
        if BUSY.swap(true, Ordering::AcqRel) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let Some(target) = TARGET.get() else { return EXCEPTION_CONTINUE_SEARCH };
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // SAFETY: BUSY let this thread in alone, once. NUL-ended names; the folder may have been
        // deleted since install. The handles are closed once.
        unsafe {
            let (path, line) = &mut *BUFFERS.0.get();
            let Some(len) = compose(path, &target.stem, secs) else { return EXCEPTION_CONTINUE_SEARCH };
            if command(line, &target.command, GetCurrentProcessId(), GetCurrentThreadId(), pointers as u64, &path[..len - 1]).is_none() {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            CreateDirectoryW(target.folder.as_ptr(), null());
            let mut startup: StartupInfo = std::mem::zeroed();
            startup.size = std::mem::size_of::<StartupInfo>() as u32;
            let mut made: ProcessInfo = std::mem::zeroed();
            // No handle goes along: the supervisor reads this process' end off its pipes.
            if CreateProcessW(null(), line.as_mut_ptr(), null(), null(), 0, CREATE_NO_WINDOW, null(), null(), &startup, &mut made) != 0 {
                WaitForSingleObject(made.process, WRITE_LIMIT_MS);
                CloseHandle(made.thread);
                CloseHandle(made.process);
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    fn mini_dump_write_dump() -> Option<WriteDump> {
        let name: Vec<u16> = "dbghelp.dll\0".encode_utf16().collect();
        // SAFETY: NUL-ended names; System32 only, so no dbghelp.dll beside the EXE is taken. The
        // address GetProcAddress gave is MiniDumpWriteDump's.
        unsafe {
            let module = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if module.is_null() {
                return None;
            }
            let found = GetProcAddress(module as isize, c"MiniDumpWriteDump".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, WriteDump>(found))
        }
    }

    /// The second process: `args` are the crashed process' id, its crashing thread, where its
    /// exception lies (0: a dump with none) and the file. An error is what Windows said last.
    pub fn write_for(args: &[OsString]) -> io::Result<()> {
        let number = |at: usize| args.get(at)?.to_str()?.parse::<u64>().ok();
        let (Some(pid), Some(thread), Some(pointers), Some(path)) = (number(0), number(1), number(2), args.get(3)) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let write = mini_dump_write_dump().ok_or_else(io::Error::last_os_error)?;
        let name: Vec<u16> = path.encode_wide().chain([0]).collect();
        let info = ExceptionInfo { thread_id: thread as u32, pointers: pointers as *mut c_void, client_pointers: 1 };
        let info: *const ExceptionInfo = if pointers == 0 { null() } else { &info };
        // SAFETY: a plain Win32 call; the handle is closed once, below.
        let process = unsafe { OpenProcess(READ_PROCESS, 0, pid as u32) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain Win32 calls on handles this function owns; `pointers` is only read in the
        // other process (client_pointers).
        let once = || unsafe {
            let file = CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, null(), CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, null_mut());
            if file.is_null() || file as isize == -1 {
                return Err(io::Error::last_os_error());
            }
            let done = write(process, pid as u32, file, DUMP_FLAGS, info, null(), null()) != 0;
            let said = io::Error::last_os_error(); // before CloseHandle leaves its own
            CloseHandle(file);
            if done { Ok(()) } else { Err(said) }
        };
        let began = Instant::now();
        let mut written = once();
        while written.is_err() && began.elapsed() < RETRY_FOR {
            std::thread::sleep(RETRY_PAUSE);
            written = once();
        }
        // SAFETY: opened above, not used after this.
        unsafe { CloseHandle(process) };
        if written.is_err() {
            let _ = std::fs::remove_file(path); // half a dump reads as a broken one
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_writes_its_words_without_allocating() {
        assert_eq!(file_name("backend", 1_797_993_612), "ducky-backend-1797993612.dmp");
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        let text = |buf: &[u16], len: usize| {
            assert_eq!(buf[len - 1], 0);
            String::from_utf16(&buf[..len - 1]).unwrap()
        };
        let stem = units(r"C:\d\ducky-window-");
        let mut buf = [0u16; 128];
        let len = compose(&mut buf, &stem, 1_797_993_612).unwrap();
        assert_eq!(text(&buf, len), r"C:\d\ducky-window-1797993612.dmp");
        let len = compose(&mut buf, &stem, 0).unwrap();
        assert_eq!(text(&buf, len), r"C:\d\ducky-window-0.dmp");
        assert_eq!(compose(&mut [0u16; 20], &stem, 1), None, "too long for the buffer");
        let start = units(r#""C:\a b\UEFN-Ducky.exe" --write-crash-dump "#);
        let len = command(&mut buf, &start, 42, 7, u64::MAX, &units(r"C:\d\x.dmp")).unwrap();
        assert_eq!(text(&buf, len), r#""C:\a b\UEFN-Ducky.exe" --write-crash-dump 42 7 18446744073709551615 "C:\d\x.dmp""#);
        assert!(folder().ends_with("crash"));
    }

    #[cfg(windows)]
    mod windows {
        use super::super::win::install_as;
        use super::super::*;
        use backend::api::reports::minidump;
        use std::ffi::OsString;
        use std::io::Read;
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const CHILD_ENV: &str = "DUCKY_TEST_CRASH_DUMP_DIR";
        const ACCESS_VIOLATION: u32 = 0xC000_0005;

        #[link(name = "kernel32")]
        extern "system" {
            fn SetErrorMode(mode: u32) -> u32;
            fn RaiseException(code: u32, flags: u32, count: u32, args: *const usize);
            fn LoadLibraryW(name: *const u16) -> isize;
            fn FreeLibrary(module: isize) -> i32;
        }

        fn scratch(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("ducky-crash-dump-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn dumps(dir: &Path) -> Vec<PathBuf> {
            minidump::dumps_in(dir, PREFIX, SUFFIX).into_iter().map(|(_, p)| p).collect()
        }

        /// This test EXE again, running only `test`.
        fn only(test: &str) -> [String; 4] {
            ["--exact".into(), format!("crash_dump::tests::windows::{test}"), "--nocapture".into(), "--test-threads=1".into()]
        }

        /// Not a real test: `--write-crash-dump` as the app runs it, for the two tests below.
        #[test]
        fn write_child() {
            if std::env::var_os(CHILD_ENV).is_none() {
                return;
            }
            let args: Vec<OsString> = std::env::args_os().collect();
            write_for(&args[args.len() - 4..]).unwrap_or_else(|e| panic!("{e}: {args:?}"));
        }

        /// Not a real test: loads and unloads a DLL until its input ends, for
        /// `a_process_that_loads_and_unloads_a_dll_still_gets_its_dump`.
        #[test]
        fn library_child() {
            if std::env::var_os(CHILD_ENV).is_none() {
                return;
            }
            let name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
            std::thread::spawn(move || loop {
                unsafe { FreeLibrary(LoadLibraryW(name.as_ptr())) };
            });
            let _ = std::io::stdin().read(&mut [0u8]);
        }

        /// Not a real test: crashes on purpose when `a_crash_leaves_a_dump_the_crash_report_reads` starts it.
        #[test]
        fn crash_child() {
            let Some(dir) = std::env::var_os(CHILD_ENV) else { return };
            // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX: no 'stopped working' window on the screen.
            unsafe { SetErrorMode(0x0001 | 0x0002) };
            let start = format!("\"{}\" {} ", std::env::current_exe().unwrap().display(), only("write_child").join(" "));
            assert!(install_as(Path::new(&dir), "test", start.encode_utf16().collect()));
            // Like the app's: at any moment one of them holds the heap's lock.
            for _ in 0..8 {
                std::thread::spawn(|| loop {
                    std::hint::black_box(vec![0u8; 100_000]);
                });
            }
            std::thread::sleep(Duration::from_millis(50));
            // An access violation writing 0xdead, as a bad pointer would raise it.
            unsafe { RaiseException(ACCESS_VIOLATION, 0, 2, [1usize, 0xdead].as_ptr()) };
            unreachable!("the exception ends the process");
        }

        #[test]
        fn a_crash_leaves_a_dump_the_crash_report_reads() {
            let dir = scratch("crash");
            let mut crashing = Command::new(std::env::current_exe().unwrap());
            let mut crashed = crashing.args(only("crash_child")).env(CHILD_ENV, &dir).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let started = Instant::now();
            let status = loop {
                if let Some(status) = crashed.try_wait().unwrap() {
                    break status;
                }
                if started.elapsed() > Duration::from_secs(60) {
                    let _ = crashed.kill();
                    panic!("the crash left the process hanging");
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            assert_eq!(status.code(), Some(ACCESS_VIOLATION as i32), "Windows still ends the process with the exception");
            let found = dumps(&dir);
            assert_eq!(found.len(), 1, "{found:?}");
            let name = found[0].file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with("ducky-test-") && name.ends_with(".dmp"), "{name}");
            let data = std::fs::read(&found[0]).unwrap();
            assert_eq!(&data[..4], b"MDMP");
            let info = minidump::read(&found[0]);
            assert_eq!((info.unreadable.clone(), info.code), (None, Some(u64::from(ACCESS_VIOLATION))), "{info:?}");
            assert!(info.main_module.to_ascii_lowercase().ends_with(".exe"), "{info:?}");
            let summary = minidump::summary(&info);
            assert!(summary.contains(": ACCESS_VIOLATION at ") && summary.ends_with("(writing 0xdead)"), "{summary}");
            assert!(minidump::cause(&info, true).starts_with("Ducky's app process crashed: ACCESS_VIOLATION in "), "{info:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_dump_without_a_crash_says_so() {
            let dir = scratch("plain");
            let path = dir.join(file_name("test", 1));
            let me = std::process::id().to_string();
            let mut second = Command::new(std::env::current_exe().unwrap());
            let done = second.args(only("write_child")).args([me.as_str(), "0", "0"]).arg(&path).env(CHILD_ENV, &dir).output().unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stdout));
            let info = minidump::read(&path);
            assert_eq!((info.unreadable.clone(), info.code), (None, None), "{info:?}");
            assert!(minidump::summary(&info).ends_with(": no exception recorded"));
            // A process that is gone leaves no half-written file.
            assert!(write_for(&["0".into(), "0".into(), "0".into(), dir.join("none.dmp").into()]).is_err() && !dir.join("none.dmp").exists());
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Tried once each, about one in four of these dumps failed with ERROR_BAD_LENGTH.
        #[test]
        fn a_process_that_loads_and_unloads_a_dll_still_gets_its_dump() {
            let dir = scratch("library");
            let path = dir.join(file_name("test", 1));
            let mut busy = Command::new(std::env::current_exe().unwrap());
            let mut busy = busy.args(only("library_child")).env(CHILD_ENV, &dir).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            std::thread::sleep(Duration::from_millis(500)); // its test harness starts first
            let pid = busy.id().to_string();
            let failed: Vec<String> = (0..25)
                .filter_map(|_| write_for(&[pid.as_str().into(), "0".into(), "0".into(), path.clone().into()]).err())
                .map(|e| e.to_string())
                .collect();
            let still_runs = busy.try_wait().unwrap().is_none();
            drop(busy.stdin.take());
            let _ = busy.wait();
            assert!(still_runs, "the busy process ended too early");
            assert!(failed.is_empty(), "{} of 25: {failed:?}", failed.len());
            assert_eq!(minidump::read(&path).unreadable, None);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
