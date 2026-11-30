//! Win32 for the window tools: windows by process, their pixels, real input, the clipboard
//! (`uefn_modal._user32`, `window_view`'s input half, `win_clipboard`). Every call blocks:
//! run them in `spawn_blocking`.
//!
//! ponytail: user32 / gdi32 / kernel32 are bound by hand, as `tools/core/window.rs` does:
//! the crate's `windows-sys` lacks the features (Cargo.toml is not this lane's). Swap to
//! windows-sys once `Win32_UI_WindowsAndMessaging`, `Win32_UI_Input_KeyboardAndMouse`,
//! `Win32_Graphics_Gdi`, `Win32_Storage_Xps`, `Win32_System_DataExchange`,
//! `Win32_System_Memory` and `Win32_System_Diagnostics_ToolHelp` are on.
#![allow(non_snake_case, clippy::upper_case_acronyms, clippy::disallowed_methods)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::sandbox::capture::Picture;

pub type Hwnd = isize;
type Hdc = *mut c_void;
type Hgdi = *mut c_void;
type Handle = *mut c_void;
type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    data: u32,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyInput {
    vk: u16,
    scan: u16,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
union InputUnion {
    mi: MouseInput,
    ki: KeyInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Input {
    kind: u32,
    u: InputUnion,
}

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_ppm: i32,
    y_ppm: i32,
    clr_used: u32,
    clr_important: u32,
    colors: [u32; 1],
}

#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    ppid: u32,
    priority: i32,
    flags: u32,
    exe: [u16; 260],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(each: EnumProc, param: isize) -> i32;
    fn EnumChildWindows(parent: Hwnd, each: EnumProc, param: isize) -> i32;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn IsWindowEnabled(hwnd: Hwnd) -> i32;
    fn IsIconic(hwnd: Hwnd) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn GetClassNameW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn GetWindow(hwnd: Hwnd, cmd: u32) -> Hwnd;
    fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
    fn GetForegroundWindow() -> Hwnd;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn BringWindowToTop(hwnd: Hwnd) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, ini: u32) -> i32;
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    fn MapVirtualKeyW(code: u32, map: u32) -> u32;
    fn VkKeyScanW(ch: u16) -> i16;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn AttachThreadInput(from: u32, to: u32, attach: i32) -> i32;
    fn SendMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    fn OpenClipboard(owner: Hwnd) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> Handle;
    fn SetClipboardData(format: u32, data: Handle) -> Handle;
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn GetWindowDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn PrintWindow(hwnd: Hwnd, hdc: Hdc, flags: u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn CreateCompatibleBitmap(hdc: Hdc, width: i32, height: i32) -> Hgdi;
    fn SelectObject(hdc: Hdc, object: Hgdi) -> Hgdi;
    fn DeleteObject(object: Hgdi) -> i32;
    fn DeleteDC(hdc: Hdc) -> i32;
    fn BitBlt(dst: Hdc, x: i32, y: i32, w: i32, h: i32, src: Hdc, sx: i32, sy: i32, rop: u32) -> i32;
    fn GetDIBits(hdc: Hdc, bitmap: Hgdi, start: u32, lines: u32, bits: *mut c_void, info: *mut BitmapInfo, usage: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
    fn GlobalLock(mem: Handle) -> *mut c_void;
    fn GlobalUnlock(mem: Handle) -> i32;
    fn GlobalFree(mem: Handle) -> Handle;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snap: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snap: Handle, entry: *mut ProcessEntry) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(process: Handle, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
}

const GW_OWNER: u32 = 4;
const GWL_STYLE: i32 = -16;
const SW_RESTORE: i32 = 9;
const BM_CLICK: u32 = 0x00F5;
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const VK_RETURN: u16 = 0x0D;
const KEYEVENTF_KEYUP: u32 = 2;
const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 2;
/// MOVE | ABSOLUTE | VIRTUALDESK: a click at a pixel without SetCursorPos.
const ABS: u32 = 0x0001 | 0x8000 | 0x4000;
const RAISE_COOLDOWN: Duration = Duration::from_secs(15);

// ------------------------------------------------------------------ windows

unsafe extern "system" fn collect(hwnd: Hwnd, found: isize) -> i32 {
    // SAFETY: `found` is the `&mut Vec` the enumerating caller passed, alive for the call.
    unsafe { (*(found as *mut Vec<Hwnd>)).push(hwnd) };
    1
}

/// Every top-level window, in Z order.
pub fn top_windows() -> Vec<Hwnd> {
    let mut found: Vec<Hwnd> = Vec::new();
    // SAFETY: EnumWindows calls `collect` synchronously, before it returns.
    unsafe { EnumWindows(collect, &mut found as *mut Vec<Hwnd> as isize) };
    found
}

/// Every child window of `parent` (all levels).
pub fn children(parent: Hwnd) -> Vec<Hwnd> {
    let mut found: Vec<Hwnd> = Vec::new();
    // SAFETY: as in `top_windows`.
    unsafe { EnumChildWindows(parent, collect, &mut found as *mut Vec<Hwnd> as isize) };
    found
}

pub fn text(hwnd: Hwnd) -> String {
    // SAFETY: a buffer of n + 1 u16s for a title of n.
    unsafe {
        let n = GetWindowTextLengthW(hwnd);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), n + 1).max(0) as usize;
        String::from_utf16_lossy(&buf[..got.min(n as usize)])
    }
}

pub fn class(hwnd: Hwnd) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: a 256-u16 buffer, as asked.
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), 256) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// `GetWindowRect` as is: `[left, top, right, bottom]`.
pub fn raw_rect(hwnd: Hwnd) -> [i32; 4] {
    let mut r = Rect::default();
    // SAFETY: `r` outlives the call; a stale handle leaves it zero.
    unsafe { GetWindowRect(hwnd, &mut r) };
    [r.left, r.top, r.right, r.bottom]
}

/// `window_view._window_box`: the rect of a shown, not minimized window.
pub fn window_box(hwnd: Hwnd) -> Option<[i32; 4]> {
    // SAFETY: plain queries on a window handle.
    let shown = unsafe { IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 };
    let mut r = Rect::default();
    // SAFETY: as above.
    (shown && unsafe { GetWindowRect(hwnd, &mut r) } != 0).then_some([r.left, r.top, r.right, r.bottom])
}

pub fn is_window(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query.
    unsafe { IsWindow(hwnd) != 0 }
}

pub fn visible(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query.
    unsafe { IsWindowVisible(hwnd) != 0 }
}

pub fn enabled(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query.
    unsafe { IsWindowEnabled(hwnd) != 0 }
}

pub fn owner(hwnd: Hwnd) -> Hwnd {
    // SAFETY: a plain query.
    unsafe { GetWindow(hwnd, GW_OWNER) }
}

pub fn style(hwnd: Hwnd) -> u32 {
    // SAFETY: a plain query.
    unsafe { GetWindowLongW(hwnd, GWL_STYLE) as u32 }
}

pub fn pid(hwnd: Hwnd) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` outlives the call.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

/// The file name of `pid`'s program (`""` when it can't be read).
pub fn exe_name(pid: u32) -> String {
    let mut buf = vec![0u16; 32768];
    let mut size = buf.len() as u32;
    // SAFETY: a handle we close, and a buffer of `size` u16s.
    let image = unsafe {
        let handle = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
        if handle.is_null() {
            return String::new();
        }
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0;
        CloseHandle(handle);
        if ok { String::from_utf16_lossy(&buf[..size as usize]) } else { String::new() }
    };
    image.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string()
}

/// Every process: `(pid, parent pid, exe file name)`.
pub fn processes() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    // SAFETY: a snapshot we close; `entry` carries its own size, as Process32* require.
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x2, 0); // TH32CS_SNAPPROCESS
        if snap.is_null() || snap as isize == -1 {
            return out;
        }
        let mut entry: ProcessEntry = std::mem::zeroed();
        entry.size = std::mem::size_of::<ProcessEntry>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let end = entry.exe.iter().position(|c| *c == 0).unwrap_or(entry.exe.len());
            out.push((entry.pid, entry.ppid, String::from_utf16_lossy(&entry.exe[..end])));
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
    }
    out
}

/// This backend and the launcher it runs under (`_our_pids` with `UEFN_DUCKY_NATIVE_CHILD`):
/// their windows are the panel's.
pub fn our_pids() -> [u32; 2] {
    static OURS: LazyLock<[u32; 2]> = LazyLock::new(|| {
        // SAFETY: a plain query.
        let me = unsafe { GetCurrentProcessId() };
        let parent = processes().into_iter().find(|(pid, _, _)| *pid == me).map_or(0, |(_, ppid, _)| ppid);
        [me, parent]
    });
    *OURS
}

pub fn is_ours(hwnd: Hwnd) -> bool {
    our_pids().contains(&pid(hwnd))
}

// ------------------------------------------------------------------ pixels

/// `width`×`height` RGB from `draw` painting a memory bitmap; None when it fails.
fn painted(width: i32, height: i32, draw: impl FnOnce(Hdc) -> bool) -> Option<Picture> {
    if width <= 0 || height <= 0 {
        return None;
    }
    // SAFETY: every handle made here is released before return; `px` holds exactly the
    // width*height 32-bit pixels `info` asks for.
    unsafe {
        let screen = GetDC(0);
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old = SelectObject(memory, bitmap);
        let mut px = vec![0u8; width as usize * height as usize * 4];
        let mut info = BitmapInfo { size: 40, width, height: -height, planes: 1, bit_count: 32, compression: 0, size_image: 0, x_ppm: 0, y_ppm: 0, clr_used: 0, clr_important: 0, colors: [0] };
        let ok = draw(memory) && GetDIBits(memory, bitmap, 0, height as u32, px.as_mut_ptr().cast(), &mut info, 0) == height;
        SelectObject(memory, old);
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(0, screen);
        ok.then(|| Picture { width: width as u32, height: height as u32, rgb: px.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect() })
    }
}

/// The screen's pixels inside `[left, top, right, bottom]` (`ImageGrab.grab(bbox, all_screens)`).
pub fn grab_screen(rect: [i32; 4]) -> Option<Picture> {
    let [left, top, right, bottom] = rect;
    // SAFETY: a copy off the screen DC into the memory DC `painted` made.
    painted(right - left, bottom - top, |hdc| unsafe {
        let screen = GetDC(0);
        let done = BitBlt(hdc, 0, 0, right - left, bottom - top, screen, left, top, 0x00CC_0020 | 0x4000_0000) != 0;
        ReleaseDC(0, screen);
        done
    })
}

/// `_print_window`: the window's own pixels (PrintWindow, full content) even where another
/// window covers it; None when nothing was drawn (all one shade).
pub fn print_window(hwnd: Hwnd, width: i32, height: i32) -> Option<Picture> {
    // SAFETY: the window DC is released; PrintWindow draws into `painted`'s memory DC.
    let picture = unsafe {
        let src = GetWindowDC(hwnd);
        if src.is_null() {
            return None;
        }
        ReleaseDC(hwnd, src);
        painted(width, height, |hdc| PrintWindow(hwnd, hdc, 2) != 0)
    }?;
    let (lo, hi) = super::images::luma_extrema(&picture);
    (hi - lo > 24).then_some(picture)
}

// ------------------------------------------------------------------ input

fn send(inputs: &[Input]) {
    if inputs.is_empty() {
        return;
    }
    // SAFETY: `inputs` is a live slice of INPUTs of the size passed.
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<Input>() as i32) };
}

fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> Input {
    Input { kind: 0, u: InputUnion { mi: MouseInput { dx, dy, data, flags, time: 0, extra: 0 } } }
}

pub fn send_key(vk: u16, down: bool) {
    send(&[Input { kind: 1, u: InputUnion { ki: KeyInput { vk, scan: 0, flags: if down { 0 } else { KEYEVENTF_KEYUP }, time: 0, extra: 0 } } }]);
}

/// `_vk_for_key`: a named key, F1..F24, or one character through the keyboard layout.
/// One key down or up by its scan code (games read scan codes, not virtual keys).
// ponytail: `tools_ext::fortnite_client` still has its own copy; it drops it for this.
#[allow(dead_code)]
pub fn send_key_scancode(vk: u8, up: bool) -> Result<(), String> {
    const KEYEVENTF_SCANCODE: u32 = 8;
    // SAFETY: a plain query.
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), 0) } as u16;
    let flags = KEYEVENTF_SCANCODE | if up { KEYEVENTF_KEYUP } else { 0 };
    let input = Input { kind: 1, u: InputUnion { ki: KeyInput { vk: 0, scan, flags, time: 0, extra: 0 } } };
    // SAFETY: one live INPUT of the size passed.
    let sent = unsafe { SendInput(1, &input, std::mem::size_of::<Input>() as i32) };
    if sent == 1 { Ok(()) } else { Err("Windows rejected the keyboard input".into()) }
}

pub fn vk_for_key(key: &str) -> u16 {
    if let Some(vk) = super::named_vk(key) {
        return vk;
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => {
            let mut units = [0u16; 2];
            if ch.encode_utf16(&mut units).len() != 1 {
                return 0;
            }
            // SAFETY: a plain query.
            let scan = unsafe { VkKeyScanW(units[0]) };
            if scan == -1 { 0 } else { (scan as u16) & 0xFF }
        }
        _ => 0,
    }
}

/// `_abs_xy`: a screen pixel as SendInput's 0..65535 over the virtual desktop.
fn abs_xy(x: i32, y: i32) -> (i32, i32) {
    // SAFETY: plain queries.
    let (sl, st, sw, sh) = unsafe { (GetSystemMetrics(76), GetSystemMetrics(77), GetSystemMetrics(78), GetSystemMetrics(79)) };
    let (sw, sh) = (if sw == 0 { 1920 } else { sw }, if sh == 0 { 1080 } else { sh });
    (((x - sl) as i64 * 65535 / (sw - 1).max(1) as i64) as i32, ((y - st) as i64 * 65535 / (sh - 1).max(1) as i64) as i32)
}

fn raise_allowed(hwnd: Hwnd) -> bool {
    static LAST: LazyLock<Mutex<HashMap<Hwnd, Instant>>> = LazyLock::new(Mutex::default);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if last.get(&hwnd).is_some_and(|at| now.duration_since(*at) < RAISE_COOLDOWN) {
        return false;
    }
    last.insert(hwnd, now);
    true
}

/// `_raise_window`: above every other window; the keyboard too unless one of ours has it.
fn raise_window(hwnd: Hwnd) -> bool {
    // SAFETY: plain calls on window handles; the lock timeout is put back as it was.
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        let flags = 0x0001 | 0x0002 | 0x0010; // NOSIZE | NOMOVE | NOACTIVATE
        SetWindowPos(hwnd, -1, 0, 0, 0, 0, flags);
        SetWindowPos(hwnd, -2, 0, 0, 0, 0, flags);
        let fg = GetForegroundWindow();
        if fg != 0 && is_ours(fg) {
            return true;
        }
        let mut prev: u32 = 0;
        let got = SystemParametersInfoW(0x2000, 0, (&mut prev as *mut u32).cast(), 0) != 0;
        SystemParametersInfoW(0x2001, 0, std::ptr::null_mut(), 0);
        // An ALT tap lets a background caller's SetForegroundWindow through.
        send_key(0x12, true);
        send_key(0x12, false);
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if got {
            SystemParametersInfoW(0x2001, 0, prev as usize as *mut c_void, 0);
        }
    }
    true
}

/// `bring_to_front`, at most once per window per 15 s.
pub fn bring_to_front(hwnd: Hwnd) -> bool {
    if hwnd <= 0 || is_ours(hwnd) {
        return false;
    }
    if foreground() == hwnd {
        return true;
    }
    raise_allowed(hwnd) && raise_window(hwnd)
}

/// `inject_pointer` for a down, up or double click at `nx, ny` (0..1) of the window.
pub fn pointer(hwnd: Hwnd, kind: &str, nx: f64, ny: f64, button: i64) {
    if hwnd <= 0 || is_ours(hwnd) {
        return;
    }
    let Some(rect) = window_box(hwnd) else { return };
    if kind != "up" {
        bring_to_front(hwnd);
    }
    let (down, up) = match button {
        1 => (0x0020, 0x0040),
        2 => (0x0008, 0x0010),
        _ => (0x0002, 0x0004),
    };
    let (x, y) = super::map_norm_to_screen(rect, nx, ny);
    let (ax, ay) = abs_xy(x, y);
    match kind {
        "dblclick" => send(&[mouse(ax, ay, 0, ABS | down), mouse(ax, ay, 0, ABS | up), mouse(ax, ay, 0, ABS | down), mouse(ax, ay, 0, ABS | up)]),
        "down" => send(&[mouse(ax, ay, 0, ABS | down)]),
        "up" => send(&[mouse(ax, ay, 0, ABS | up)]),
        _ => {}
    }
}

/// `inject_key`: one key down or up, the window raised before a down.
pub fn key(hwnd: Hwnd, name: &str, down: bool) {
    if hwnd <= 0 || is_ours(hwnd) {
        return;
    }
    let vk = vk_for_key(name);
    if vk == 0 {
        return;
    }
    if down {
        bring_to_front(hwnd);
    }
    send_key(vk, down);
}

pub fn foreground() -> Hwnd {
    // SAFETY: a plain query.
    unsafe { GetForegroundWindow() }
}

/// `_force_foreground`: `hwnd` in front, input briefly attached to the foreground thread.
pub fn force_foreground(hwnd: Hwnd, restore: bool) -> bool {
    // SAFETY: plain calls; the attach is undone before return.
    unsafe {
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
        let our_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && our_tid != 0 && fg_tid != our_tid && AttachThreadInput(our_tid, fg_tid, 1) != 0;
        if restore {
            ShowWindow(hwnd, SW_RESTORE);
        }
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(our_tid, fg_tid, 0);
        }
        GetForegroundWindow() == hwnd
    }
}

/// `give_foreground_back`: after a press, the window the person had gets the keyboard back.
pub fn give_foreground_back(prev: Hwnd, popup: Hwnd) -> bool {
    if prev == 0 || prev == popup || !is_window(prev) || !visible(prev) {
        return false;
    }
    foreground() == prev || force_foreground(prev, false)
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = Point::default();
    // SAFETY: `p` outlives the call.
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

pub fn set_cursor_pos(pos: Option<(i32, i32)>) {
    if let Some((x, y)) = pos {
        // SAFETY: a plain call.
        unsafe { SetCursorPos(x, y) };
    }
}

/// BM_CLICK on a Button control: no pointer move, no focus change.
pub fn bm_click(button: Hwnd) {
    // SAFETY: a message to a window handle.
    unsafe { SendMessageW(button, BM_CLICK, 0, 0) };
}

/// Enter posted to the window's message pump (Slate reads it without the foreground).
pub fn post_enter(hwnd: Hwnd) {
    let down: isize = 1 | (0x1C << 16);
    let up = down | (1 << 30) | (1 << 31);
    // SAFETY: posted messages to a window handle.
    unsafe {
        PostMessageW(hwnd, WM_KEYDOWN, VK_RETURN as usize, down);
        PostMessageW(hwnd, WM_KEYUP, VK_RETURN as usize, up);
    }
}

/// A real Enter keystroke (to whatever has the keyboard).
pub fn keystroke_enter() {
    // SAFETY: plain calls.
    unsafe {
        keybd_event(VK_RETURN as u8, 0, 0, 0);
        keybd_event(VK_RETURN as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

// ------------------------------------------------------------------ clipboard

fn open_clipboard() -> bool {
    for _ in 0..8 {
        // SAFETY: a plain call.
        if unsafe { OpenClipboard(0) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// `get_clipboard_text`: the clipboard's Unicode text, `""` when none.
pub fn clipboard_text() -> String {
    if !open_clipboard() {
        return String::new();
    }
    // SAFETY: the clipboard is open; the locked memory is a NUL-ended UTF-16 string
    // (CF_UNICODETEXT), read up to its NUL and unlocked before the clipboard closes.
    unsafe {
        let mut out = String::new();
        let handle = GetClipboardData(CF_UNICODETEXT);
        if !handle.is_null() {
            let locked = GlobalLock(handle) as *const u16;
            if !locked.is_null() {
                let mut n = 0;
                while *locked.add(n) != 0 {
                    n += 1;
                }
                out = String::from_utf16_lossy(std::slice::from_raw_parts(locked, n));
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        out
    }
}

/// `set_clipboard_text`.
pub fn set_clipboard_text(text: &str) -> bool {
    let payload: Vec<u16> = text.encode_utf16().chain([0]).collect();
    if !open_clipboard() {
        return false;
    }
    // SAFETY: the clipboard is open; the moveable block holds exactly `payload`, and the
    // system owns it once SetClipboardData takes it (freed here only when it does not).
    unsafe {
        EmptyClipboard();
        let bytes = payload.len() * 2;
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        let mut ok = false;
        if !handle.is_null() {
            let locked = GlobalLock(handle) as *mut u16;
            if locked.is_null() {
                GlobalFree(handle);
            } else {
                std::ptr::copy_nonoverlapping(payload.as_ptr(), locked, payload.len());
                GlobalUnlock(handle);
                ok = !SetClipboardData(CF_UNICODETEXT, handle).is_null();
                if !ok {
                    GlobalFree(handle);
                }
            }
        }
        CloseClipboard();
        ok
    }
}
