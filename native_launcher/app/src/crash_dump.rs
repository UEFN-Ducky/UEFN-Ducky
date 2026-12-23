//! A crash dump when Ducky's own program crashes: the window and the backend are this one EXE.
//!
//! At start [`install`] sets a top-level exception filter (`SetUnhandledExceptionFilter`).
//! When an exception nobody handles ends the process, the filter writes a small minidump to
//! `<app data>/crash/ducky-<window|backend>-<unix seconds>.dmp`, with the flags the Python app
//! used (`frontend/native_crash.py`), and then lets Windows end the process as before
//! (EXCEPTION_CONTINUE_SEARCH). The next start's crash report reads it
//! (`backend::api::reports::minidump`, which keeps the three newest); the file never leaves the PC.
//!
//! The filter allocates nothing (the heap may be what broke): the folder's name is made at
//! install and the time is written into a buffer on the stack. `dbghelp.dll` is loaded from
//! System32 at install. Not covered: a `panic = "abort"` build ends with `__fastfail`, which
//! skips every filter; WebView2's processes have their own Crashpad dumps.

use std::path::PathBuf;

pub const PREFIX: &str = "ducky-";
pub const SUFFIX: &str = ".dmp";
/// MiniDumpWithThreadInfo | MiniDumpWithIndirectlyReferencedMemory (`native_crash._DUMP_FLAGS`).
pub const DUMP_FLAGS: u32 = 0x1000 | 0x40;

/// `<app data>/crash`, where the backend's crash report looks for `ducky-*.dmp`.
pub fn folder() -> PathBuf {
    backend::app_data_dir().join("crash")
}

/// `ducky-backend-1797993612.dmp`.
pub fn file_name(role: &str, unix_secs: u64) -> String {
    format!("{PREFIX}{role}-{unix_secs}{SUFFIX}")
}

/// `stem` + the seconds + `.dmp` + NUL into `buf`, with no allocation; None when it doesn't fit.
fn compose(buf: &mut [u16], stem: &[u16], unix_secs: u64) -> Option<usize> {
    let mut digits = [0u16; 20];
    let (mut n, mut count) = (unix_secs, 0);
    loop {
        digits[count] = u16::from(b'0') + (n % 10) as u16;
        count += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let total = stem.len() + count + SUFFIX.len() + 1;
    if total > buf.len() {
        return None;
    }
    buf[..stem.len()].copy_from_slice(stem);
    for (i, d) in digits[..count].iter().rev().enumerate() {
        buf[stem.len() + i] = *d;
    }
    for (i, b) in SUFFIX.bytes().enumerate() {
        buf[stem.len() + count + i] = u16::from(b);
    }
    buf[total - 1] = 0;
    Some(total)
}

#[cfg(windows)]
pub use win::{install, write_dump};

/// Mac and Linux: no minidumps from here.
#[cfg(not(windows))]
pub fn install(_folder: &std::path::Path, _role: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn write_dump(_path: &std::path::Path) -> bool {
    false
}

#[cfg(windows)]
mod win {
    use super::{compose, DUMP_FLAGS, PREFIX};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    type Handle = *mut c_void;
    type Filter = unsafe extern "system" fn(*mut c_void) -> i32;
    type WriteDump =
        unsafe extern "system" fn(Handle, u32, Handle, u32, *const ExceptionInfo, *const c_void, *const c_void) -> i32;

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_ALWAYS: u32 = 2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    /// The longest path the filter builds; a deeper folder gets no dump.
    const MAX_PATH_UNITS: usize = 1024;

    /// MINIDUMP_EXCEPTION_INFORMATION (dbghelp.h packs it to 4).
    #[repr(C, packed(4))]
    pub struct ExceptionInfo {
        thread_id: u32,
        pointers: *mut c_void,
        client_pointers: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
        fn CreateFileW(name: *const u16, access: u32, share: u32, security: *const c_void, disposition: u32, flags: u32, template: Handle) -> Handle;
        fn CreateDirectoryW(name: *const u16, security: *const c_void) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetCurrentProcessId() -> u32;
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
        // As `capture.rs` declares it: one EXE, one signature.
        fn GetProcAddress(module: isize, name: *const u8) -> Option<unsafe extern "system" fn() -> isize>;
    }

    /// Made at install: the folder (NUL-ended) and the name's start `<folder>\ducky-<role>-`.
    struct Target {
        folder: Vec<u16>,
        stem: Vec<u16>,
    }

    static TARGET: OnceLock<Target> = OnceLock::new();
    static WRITE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
    static BUSY: AtomicBool = AtomicBool::new(false);

    fn load_dbghelp() -> bool {
        if !WRITE.load(Ordering::Acquire).is_null() {
            return true;
        }
        let name: Vec<u16> = "dbghelp.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-ended name; System32 only, so no dbghelp.dll beside the EXE is taken.
        let module = unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return false;
        }
        // SAFETY: a loaded module and a NUL-ended name.
        let write = unsafe { GetProcAddress(module as isize, c"MiniDumpWriteDump".as_ptr().cast()) };
        let write = write.map_or(null_mut(), |f| f as *mut c_void);
        WRITE.store(write, Ordering::Release);
        !write.is_null()
    }

    /// Set the filter for this process (`role`: `window` or `backend`). True when it is set.
    /// The first call's folder and role stay; a later call only sets the filter again.
    pub fn install(folder: &Path, role: &str) -> bool {
        if !load_dbghelp() {
            return false;
        }
        let mut stem: Vec<u16> = folder.as_os_str().encode_wide().collect();
        let mut dir = stem.clone();
        dir.push(0);
        stem.push(u16::from(b'\\'));
        stem.extend(format!("{PREFIX}{role}-").encode_utf16());
        if stem.len() + 32 > MAX_PATH_UNITS {
            return false;
        }
        let _ = std::fs::create_dir_all(folder);
        let _ = TARGET.set(Target { folder: dir, stem });
        // SAFETY: `on_crash` is a plain function that lives as long as the program.
        unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
        true
    }

    /// A dump of this process now, with no exception in it (tests, a hang report).
    pub fn write_dump(path: &Path) -> bool {
        let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
        name.push(0);
        // SAFETY: a NUL-ended path; no exception pointers.
        load_dbghelp() && unsafe { write_to(name.as_ptr(), null_mut()) }
    }

    /// # Safety
    /// `name` is NUL-ended; `pointers` is null or the filter's EXCEPTION_POINTERS.
    unsafe fn write_to(name: *const u16, pointers: *mut c_void) -> bool {
        let write = WRITE.load(Ordering::Acquire);
        if write.is_null() {
            return false;
        }
        // SAFETY: the address GetProcAddress gave for MiniDumpWriteDump.
        let write = unsafe { std::mem::transmute::<*mut c_void, WriteDump>(write) };
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let file = CreateFileW(name, GENERIC_WRITE, 0, null(), CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, null_mut());
            if file.is_null() || file as isize == -1 {
                return false;
            }
            let info = ExceptionInfo { thread_id: GetCurrentThreadId(), pointers, client_pointers: 0 };
            let info: *const ExceptionInfo = if pointers.is_null() { null() } else { &info };
            let ok = write(GetCurrentProcess(), GetCurrentProcessId(), file, DUMP_FLAGS, info, null(), null()) != 0;
            CloseHandle(file);
            ok
        }
    }

    unsafe extern "system" fn on_crash(pointers: *mut c_void) -> i32 {
        // One dump per process: a second fault (or one inside this) goes straight on to Windows.
        if BUSY.swap(true, Ordering::AcqRel) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let Some(target) = TARGET.get() else { return EXCEPTION_CONTINUE_SEARCH };
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut name = [0u16; MAX_PATH_UNITS];
        if compose(&mut name, &target.stem, secs).is_some() {
            // SAFETY: NUL-ended names; the folder may have been deleted since install.
            unsafe {
                CreateDirectoryW(target.folder.as_ptr(), null());
                write_to(name.as_ptr(), pointers);
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_builds_the_same_name_without_allocating() {
        assert_eq!(file_name("backend", 1_797_993_612), "ducky-backend-1797993612.dmp");
        let stem: Vec<u16> = r"C:\d\ducky-window-".encode_utf16().collect();
        let mut buf = [0u16; 64];
        let len = compose(&mut buf, &stem, 1_797_993_612).unwrap();
        assert_eq!(String::from_utf16(&buf[..len - 1]).unwrap(), r"C:\d\ducky-window-1797993612.dmp");
        assert_eq!(buf[len - 1], 0);
        let len = compose(&mut buf, &stem, 0).unwrap();
        assert_eq!(String::from_utf16(&buf[..len - 1]).unwrap(), r"C:\d\ducky-window-0.dmp");
        assert_eq!(compose(&mut [0u16; 20], &stem, 1), None, "too long for the buffer");
        assert!(folder().ends_with("crash"));
    }

    #[cfg(windows)]
    mod windows {
        use super::super::*;
        use backend::api::reports::minidump;
        use std::path::Path;
        use std::process::Command;

        const CHILD_ENV: &str = "DUCKY_TEST_CRASH_DUMP_DIR";
        const ACCESS_VIOLATION: u32 = 0xC000_0005;

        #[link(name = "kernel32")]
        extern "system" {
            fn SetErrorMode(mode: u32) -> u32;
            fn RaiseException(code: u32, flags: u32, count: u32, args: *const usize);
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

        /// Not a real test: crashes on purpose when `a_crash_leaves_a_dump_the_crash_report_reads` starts it.
        #[test]
        fn crash_child() {
            let Some(dir) = std::env::var_os(CHILD_ENV) else { return };
            // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX: no 'stopped working' window on the screen.
            unsafe { SetErrorMode(0x0001 | 0x0002) };
            assert!(install(Path::new(&dir), "test"));
            // An access violation writing 0xdead, as a bad pointer would raise it.
            unsafe { RaiseException(ACCESS_VIOLATION, 0, 2, [1usize, 0xdead].as_ptr()) };
            unreachable!("the exception ends the process");
        }

        #[test]
        fn a_crash_leaves_a_dump_the_crash_report_reads() {
            let dir = scratch("crash");
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "crash_dump::tests::windows::crash_child", "--nocapture", "--test-threads=1"])
                .env(CHILD_ENV, &dir)
                .output()
                .unwrap()
                .status;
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
            assert!(write_dump(&path));
            let info = minidump::read(&path);
            assert_eq!((info.unreadable.clone(), info.code), (None, None), "{info:?}");
            assert!(minidump::summary(&info).ends_with(": no exception recorded"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
