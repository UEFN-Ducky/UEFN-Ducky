#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::process::ExitCode;

use ducky_launcher::argv::{self, Command};
use ducky_launcher::crash_dump;

fn main() -> ExitCode {
    match argv::parse(std::env::args_os()) {
        Command::Version => {
            ducky_launcher::console::print_line(ducky_launcher::APP_VERSION);
            ExitCode::SUCCESS
        }
        Command::Launch(args) => {
            crash_dump::install(&crash_dump::folder(), "window");
            ExitCode::from(ducky_launcher::run(args))
        }
        Command::Smoke(args) => ExitCode::from(ducky_launcher::smoke::run(&args)),
        Command::CrashDump(args) => ExitCode::from(u8::from(crash_dump::write_for(&args).is_err())),
        Command::Backend(args) => {
            crash_dump::install(&crash_dump::folder(), "backend");
            give_back_freed_memory();
            backend::cli::run(args)
        }
    }
}

/// Every few seconds the process heap hands its freed blocks back to Windows. Without it a
/// burst of small allocations (a long chat's tool traffic) stays in the backend's private
/// bytes after it is freed: 611 -> 1,008 MB in ten minutes on Dec 10.
// ponytail: a timer thread; trigger it after a burst instead if the call ever shows in a profile.
fn give_back_freed_memory() {
    #[cfg(windows)]
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(5));
        #[link(name = "kernel32")]
        extern "system" {
            fn HeapSetInformation(heap: *mut std::ffi::c_void, class: i32, info: *const std::ffi::c_void, len: usize) -> i32;
        }
        /// `HeapOptimizeResources` and `HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: 1, Flags: 0 }`.
        const HEAP_OPTIMIZE_RESOURCES: i32 = 3;
        let info: [u32; 2] = [1, 0];
        // No heap named: every heap of the process. A failure only means nothing was decommitted.
        unsafe { HeapSetInformation(std::ptr::null_mut(), HEAP_OPTIMIZE_RESOURCES, info.as_ptr().cast(), std::mem::size_of_val(&info)) };
    });
}
