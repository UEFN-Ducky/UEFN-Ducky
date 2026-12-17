//! Only the terminal's handles pass into the walls (S2.10). A walled program can use any
//! handle it inherits, whatever its rules say, so the helper's `exec_main` calls
//! [`only_stdio`] before it reads its rules: every handle Ducky (or a library in it) left
//! inheritable stops being inherited. stdin, stdout and stderr (the terminal's pty, the
//! app's log pipes) are never touched. Handles opened after the call (MXC's own) are not
//! touched either.

/// Stop every handle but stdin, stdout and stderr from passing to a child. Safe to call twice.
pub fn only_stdio() {
    imp::only_stdio();
}

#[cfg(windows)]
mod imp {
    pub type Handle = isize;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        pub fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetProcessMitigationPolicy(process: Handle, policy: i32, buffer: *mut u32, length: usize) -> i32;
        #[cfg(test)]
        pub fn GetHandleInformation(handle: Handle, flags: *mut u32) -> i32;
    }

    pub const HANDLE_FLAG_INHERIT: u32 = 1;
    /// Handle values are multiples of 4; this covers every table a process really fills.
    const LAST: Handle = 65_536;

    /// stdin, stdout and stderr as this process sees them.
    pub fn stdio() -> [Handle; 3] {
        // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE (-10, -11, -12).
        unsafe { [GetStdHandle(-10i32 as u32), GetStdHandle(-11i32 as u32), GetStdHandle(-12i32 as u32)] }
    }

    /// Clear the inherit flag on each handle value in `first..=last` (step 4) but stdio.
    /// A value that is no handle just fails.
    pub fn sweep(first: Handle, last: Handle) {
        let keep = stdio();
        for h in (first..=last).step_by(4) {
            if !keep.contains(&h) {
                unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }

    /// `ProcessStrictHandleCheckPolicy` (3): a reference to a value that is no handle raises
    /// 0xC0000008 and ends the process. False when Windows can't say.
    pub fn strict() -> bool {
        let mut flags = 0u32;
        let ok = unsafe { GetProcessMitigationPolicy(GetCurrentProcess(), 3, &mut flags, size_of::<u32>()) } != 0;
        ok && flags & 1 != 0
    }

    pub fn only_stdio() {
        // The sweep tries every value; under strict handle checks the first that is no handle
        // would end this process. Such a process was itself started with only what was handed
        // to it, so there is nothing of Ducky's to sweep.
        if strict() {
            return;
        }
        sweep(4, LAST);
    }
}

#[cfg(unix)]
mod imp {
    use std::os::raw::c_int;

    unsafe extern "C" {
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        #[cfg(target_os = "linux")]
        fn syscall(number: std::os::raw::c_long, ...) -> std::os::raw::c_long;
    }

    pub const F_GETFD: c_int = 1;
    const F_SETFD: c_int = 2;
    pub const FD_CLOEXEC: c_int = 1;

    #[allow(clippy::disallowed_methods)] // sync: the walls helper's first step, before anything async
    pub fn only_stdio() {
        // ponytail: raw syscall, not glibc's close_range() (2.34+), so older distros link.
        // 436 is close_range on every Linux arch; CLOSE_RANGE_CLOEXEC = 1 << 2 (kernel 5.11+).
        #[cfg(target_os = "linux")]
        if unsafe { syscall(436, 3u32, u32::MAX, 1u32 << 2) } == 0 {
            return;
        }
        // Older kernels and macOS: each open descriptor from 3 up. Collect first: the
        // listing holds its own descriptor while it is open.
        let fds: Vec<c_int> = std::fs::read_dir("/dev/fd")
            .map(|dir| dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect())
            .unwrap_or_default();
        for fd in fds.into_iter().filter(|&fd| fd > 2) {
            unsafe {
                let flags = fcntl(fd, F_GETFD);
                if flags >= 0 {
                    fcntl(fd, F_SETFD, flags | FD_CLOEXEC);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    mod win {
        use super::super::imp::*;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateEventW(attributes: *const Security, manual: i32, initial: i32, name: *const u16) -> Handle;
            fn CloseHandle(handle: Handle) -> i32;
        }

        #[repr(C)]
        pub struct Security {
            length: u32,
            descriptor: *mut std::ffi::c_void,
            inherit: i32,
        }

        pub fn inheritable_event() -> Handle {
            let sa = Security { length: size_of::<Security>() as u32, descriptor: std::ptr::null_mut(), inherit: 1 };
            let h = unsafe { CreateEventW(&sa, 1, 0, std::ptr::null()) };
            assert!(h != 0, "CreateEventW failed");
            h
        }

        pub fn inherits(h: Handle) -> bool {
            let mut flags = 0u32;
            assert!(unsafe { GetHandleInformation(h, &mut flags) } != 0, "not a handle: {h}");
            flags & HANDLE_FLAG_INHERIT != 0
        }

        pub fn close(h: Handle) {
            unsafe { CloseHandle(h) };
        }
    }

    // Windows tests sweep only the handle under test: the full 4..65,536 sweep would also
    // un-inherit pipes other tests are about to hand to a child, racing them.
    #[cfg(windows)]
    #[test]
    fn an_inheritable_handle_is_no_longer_inheritable() {
        let h = win::inheritable_event();
        assert!(win::inherits(h));
        imp::sweep(h, h);
        assert!(!win::inherits(h), "the event still passes to children");
        win::close(h);
    }

    #[cfg(windows)]
    #[test]
    fn stdio_is_left_alone() {
        for h in imp::stdio().into_iter().filter(|&h| h != 0 && h != -1) {
            let mut flags = 0u32;
            if unsafe { imp::GetHandleInformation(h, &mut flags) } == 0 {
                continue; // a console pseudo-handle or none: nothing to keep
            }
            imp::sweep(h, h);
            let mut after = 0u32;
            unsafe { imp::GetHandleInformation(h, &mut after) };
            assert_eq!(after, flags, "stdio handle {h} was changed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_ordinary_process_has_no_strict_handle_checks_so_it_sweeps() {
        // The policy read works and says "off" for an ordinary process: `only_stdio` sweeps.
        assert!(!imp::strict());
    }

    #[cfg(windows)]
    #[test]
    fn calling_it_twice_is_harmless() {
        let h = win::inheritable_event();
        imp::sweep(h, h);
        imp::sweep(h, h);
        assert!(!win::inherits(h));
        win::close(h);
    }

    #[cfg(unix)]
    fn pipe() -> [i32; 2] {
        unsafe extern "C" {
            fn pipe(fds: *mut i32) -> i32;
        }
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        fds
    }

    #[cfg(unix)]
    fn cloexec(fd: i32) -> bool {
        let flags = unsafe { imp::fcntl(fd, imp::F_GETFD) };
        assert!(flags >= 0, "fd {fd} is not open");
        flags & imp::FD_CLOEXEC != 0
    }

    #[cfg(unix)]
    #[test]
    fn a_descriptor_above_two_is_close_on_exec() {
        let [r, w] = pipe();
        assert!(!cloexec(r) && !cloexec(w), "pipe() sets no flag");
        only_stdio();
        assert!(cloexec(r) && cloexec(w), "the pipe still passes to children");
    }

    #[cfg(unix)]
    #[test]
    fn stdio_is_left_alone() {
        let before: Vec<i32> = (0..3).map(|fd| unsafe { imp::fcntl(fd, imp::F_GETFD) }).collect();
        only_stdio();
        let after: Vec<i32> = (0..3).map(|fd| unsafe { imp::fcntl(fd, imp::F_GETFD) }).collect();
        assert_eq!(before, after);
    }

    #[cfg(unix)]
    #[test]
    fn calling_it_twice_is_harmless() {
        let [r, _w] = pipe();
        only_stdio();
        only_stdio();
        assert!(cloexec(r));
    }
}
