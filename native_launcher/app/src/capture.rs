//! Watching and driving other windows, and the region snipper: page calls the launcher
//! answers itself (was `window_view.py`'s `window_box` / `handle_stream_message` /
//! `shield_capture_list`, `native_capture.py` + `ui_web/native_capture_bridge.py`, and
//! `ui_web/snip_overlay.py`'s Windows path).
//!
//! Native capture streams a window, a display or the whole desktop into the main page: per
//! view a 2-slot BGRA WebView2 SharedBuffer (posted again when the size changes, with
//! `{view, w, h, slots}`), a capture thread grabbing each frame into slot `seq % 2`, then a
//! `{type: "native-frame", ..}` web message. One frame per view waits for the UI thread at
//! most; a frame due while one waits is skipped and the rate adapts (`Capturer`).
//!
//! ponytail: GDI BitBlt only, no DXGI Desktop Duplication (~20 ms a 1080p frame, under
//! 50 fps); add DXGI when a phone stream needs more.
//! Not here yet: the pointer Python drew where the phone's finger is (`trackpad_cursor.nudge`),
//! so a phone driving this PC by touch sees no pointer follow it. And a snip with no chat id
//! is not saved as a file (Python fell back to the active chat, which the launcher does not
//! know): the picture still reaches the composer, but no copy lands in a chat's attachments.
//! Win32 is bound by hand, as `tools_window/win.rs` does: more `windows` features would
//! rebuild that crate for one module.
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2Environment12, ICoreWebView2SharedBuffer, ICoreWebView2_17, ICoreWebView2_2,
    COREWEBVIEW2_SHARED_BUFFER_ACCESS_READ_ONLY,
};
use windows::core::{Interface, HSTRING};

use super::panes::{arg_bool, arg_f64, arg_str};

/// The page methods answered here (never sent to a backend).
pub(super) const METHODS: &[&str] =
    &["window_box", "window_input", "capture_list_shield", "native_capture_start", "native_capture_stop", "snip_screen"];

const TEXT_CAP: usize = 2000;
const RAISE_COOLDOWN: Duration = Duration::from_secs(15);
const SHIELD_MAX: Duration = Duration::from_secs(60);
const START_FPS: u32 = 30;
const MIN_FPS: u32 = 10;
const RATE_WINDOW: Duration = Duration::from_secs(1);
const BUFFER_WAIT: Duration = Duration::from_secs(5);
const SNIP_WAIT: Duration = Duration::from_secs(120);
const SNIP_START_GRACE: Duration = Duration::from_secs(6);
const ONE_LIST_PROJECT: &str = "_no_project";

// --- views, sizes, keys and the frame rate, free of Win32 -----------------------------------

/// "desktop" or "monitor:N" (else a window handle).
pub(super) fn is_screen_view(view: &str) -> bool {
    let s = view.trim();
    s == "desktop" || s.starts_with("monitor:")
}

/// A window handle written as digits ("-5" too), else 0.
pub(super) fn as_hwnd(view: &str) -> isize {
    let s = view.trim();
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    s.parse().unwrap_or(0)
}

/// (left, top, right, bottom) of "desktop" or "monitor:N"; `desktop` and `monitors` are
/// (left, top, width, height), primary monitor first.
pub(super) fn view_rect(view: &str, desktop: [i32; 4], monitors: &[[i32; 4]]) -> Option<[i32; 4]> {
    let rect = |[l, t, w, h]: [i32; 4]| [l, t, l + w, t + h];
    if view == "desktop" {
        return Some(rect(desktop));
    }
    let i: usize = view.strip_prefix("monitor:")?.parse().ok()?;
    monitors.get(i).map(|m| rect(*m))
}

/// (left, top, w, h) with even, non-zero w and h: H.264 needs even sizes.
pub(super) fn even_rect([l, t, r, b]: [i32; 4]) -> (i32, i32, i32, i32) {
    (l, t, ((r - l) & !1).max(2), ((b - t) & !1).max(2))
}

/// A 0..1 point of the box in screen pixels.
pub(super) fn map_norm([l, t, r, b]: [i32; 4], nx: f64, ny: f64) -> (i32, i32) {
    let (w, h) = ((r - l).max(1), (b - t).max(1));
    (l + (nx.clamp(0.0, 1.0) * f64::from(w - 1)) as i32, t + (ny.clamp(0.0, 1.0) * f64::from(h - 1)) as i32)
}

/// Viewer pixels to a window size: at least 400x300, scaled down to fit the work area with
/// the viewer's aspect (a portrait phone must not push the window off-screen).
pub(super) fn window_fit_size(width: i64, height: i64, max_w: i64, max_h: i64) -> (i64, i64) {
    let (mut w, mut h) = (width.max(400), height.max(300));
    let (max_w, max_h) = (max_w.max(400), max_h.max(300));
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    if scale < 1.0 {
        w = ((w as f64 * scale) as i64).max(400);
        h = ((h as f64 * scale) as i64).max(300);
    }
    (w.min(max_w), h.min(max_h))
}

/// UTF-16 units to type: newlines dropped (a paste never presses Enter), at most 2000 chars.
pub(super) fn text_units(text: &str) -> Vec<u16> {
    text.chars().filter(|c| *c != '\r' && *c != '\n').take(TEXT_CAP).collect::<String>().encode_utf16().collect()
}

/// The virtual key of a named key or F1..F24 (a single character is the keyboard's).
pub(super) fn named_vk(key: &str) -> Option<u16> {
    let vk = match key {
        "Enter" => 0x0D,
        "Tab" => 0x09,
        "Backspace" => 0x08,
        "Escape" | "Esc" => 0x1B,
        " " | "Space" => 0x20,
        "ArrowLeft" => 0x25,
        "ArrowUp" => 0x26,
        "ArrowRight" => 0x27,
        "ArrowDown" => 0x28,
        "Delete" => 0x2E,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "Shift" => 0x10,
        "Control" => 0x11,
        "Alt" => 0x12,
        "Meta" => 0x5B,
        "CapsLock" => 0x14,
        _ => {
            let n: u16 = key.strip_prefix('F').filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse().ok())?;
            return (1..=24).contains(&n).then_some(0x70 + n - 1);
        }
    };
    Some(vk)
}

/// The capture rate (`native_capture.Capturer`): starts at min(30, fps) and adapts once a
/// second: over-budget grabs or a consumer that skips over a quarter of the frames (or ran
/// over two frames late) lower it by a third, never under 10; a clean second adds 10, up to
/// the asked fps.
pub(super) struct Rate {
    pub max: u32,
    pub fps: u32,
    due: u32,
    bad: u32,
    start: Instant,
    lag: f64,
}

impl Rate {
    pub fn new(fps: i64, now: Instant) -> Rate {
        let max = fps.clamp(1, 60) as u32;
        Rate { max, fps: START_FPS.min(max), due: 0, bad: 0, start: now, lag: 0.0 }
    }

    /// The consumer ran this many seconds after a frame was handed to it.
    pub fn lag(&mut self, seconds: f64) {
        self.lag = self.lag.max(seconds);
    }

    pub fn adapt(&mut self, over: bool, now: Instant) {
        self.due += 1;
        self.bad += u32::from(over);
        if now.duration_since(self.start) < RATE_WINDOW {
            return;
        }
        if self.lag > 2.0 / f64::from(self.fps) || self.bad * 4 > self.due {
            self.fps = MIN_FPS.max(self.fps * 2 / 3);
        } else if self.bad == 0 && self.fps < self.max {
            self.fps = self.max.min(self.fps + 10);
        }
        (self.due, self.bad, self.start, self.lag) = (0, 0, now, 0.0);
    }
}

/// Nested holds on our window titles (`shield_capture_list`): the first hold blanks them,
/// the last release gives them back.
#[derive(Default)]
pub(super) struct Shield {
    holds: u32,
    titles: HashMap<isize, String>,
    gen: u64,
}

impl Shield {
    /// One more hold; the windows (of `ours`) whose titles to blank now.
    pub fn hold(&mut self, ours: Vec<(isize, String)>) -> Vec<isize> {
        self.holds += 1;
        self.gen += 1;
        let mut blank = Vec::new();
        for (hwnd, title) in ours {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.titles.entry(hwnd) {
                slot.insert(title);
                blank.push(hwnd);
            }
        }
        blank
    }

    /// One hold fewer; the titles to put back once none is left.
    pub fn release(&mut self) -> Vec<(isize, String)> {
        self.holds = self.holds.saturating_sub(1);
        if self.holds > 0 {
            return Vec::new();
        }
        self.gen += 1;
        self.titles.drain().collect()
    }
}

/// A clipboard DIB (BITMAPINFOHEADER + pixels, 24 or 32 bpp) as (w, h, RGB rows top-down).
pub(super) fn dib_rgb(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let u32_at = |o: usize| dib.get(o..o + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes);
    let header = u32_at(0)? as usize;
    let (w, h) = (u32_at(4)? as i32, u32_at(8)? as i32);
    let bpp = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?) as usize;
    let compression = u32_at(16)?;
    if header < 40 || w <= 0 || h == 0 || !(bpp == 24 || bpp == 32) || !(compression == 0 || compression == 3) {
        return None;
    }
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let start = header + masks + u32_at(32)? as usize * 4;
    let (w, rows) = (w as usize, h.unsigned_abs() as usize);
    let stride = (w * bpp).div_ceil(32) * 4;
    let pixels = dib.get(start..start + stride * rows)?;
    let mut rgb = Vec::with_capacity(w * rows * 3);
    for y in 0..rows {
        let row = &pixels[(if h > 0 { rows - 1 - y } else { y }) * stride..];
        for x in 0..w {
            let p = &row[x * bpp / 8..];
            rgb.extend_from_slice(&[p[2], p[1], p[0]]);
        }
    }
    Some((w as u32, rows as u32, rgb))
}

/// RGB rows as a PNG.
pub(super) fn rgb_png(w: u32, h: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgb).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// A PNG's (width, height), from its IHDR.
pub(super) fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    let be = |o: usize| png.get(o..o + 4).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
    (png.starts_with(b"\x89PNG\r\n\x1a\n") && png.get(12..16) == Some(b"IHDR")).then_some((be(16)?, be(20)?))
}

/// The chat's attachments folder (the one list's), for a chat id that is a plain name.
pub(super) fn chat_attachments(data: &Path, conv_id: &str) -> Option<PathBuf> {
    let ok = !conv_id.is_empty() && conv_id.len() <= 128 && conv_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then(|| data.join("chats").join("projects").join(ONE_LIST_PROJECT).join("conversations").join(conv_id).join("attachments"))
}

/// `build_chat_attachment_url`'s port: the pinned panel port, else panel_port.json's, else 4200, less one.
fn panel_port(data: &Path) -> i64 {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|p| p.trim().parse::<i64>().ok()).filter(|p| *p != 0);
    let saved = || {
        let file: Value = serde_json::from_slice(&std::fs::read(data.join("panel_port.json")).ok()?).ok()?;
        file["port"].as_i64().filter(|p| (1026..65535).contains(p))
    };
    pinned.or_else(saved).unwrap_or(4200) - 1
}

// --- the page's calls --------------------------------------------------------------------

/// A method here: answered (now or once its work is done) and true; else false.
pub(super) fn call(id: &str, name: &str, args: &[Value]) -> bool {
    if !METHODS.contains(&name) {
        return false;
    }
    WAKE.store(super::wake_hwnd(), Ordering::Relaxed);
    let out = match name {
        "window_box" => window_box(&arg_str(args, 0)),
        "window_input" => {
            input(arg_str(args, 0), event_of(args.get(1)));
            Value::Null
        }
        "capture_list_shield" => shield(arg_bool(args, 0, true)).into(),
        "native_capture_start" => {
            let fps = arg_f64(args, 1) as i64;
            start(&arg_str(args, 0), if fps == 0 { 30 } else { fps })
        }
        "native_capture_stop" => stop(arg_str(args, 0).trim()).into(),
        _ => {
            snip(id.to_string(), arg_str(args, 0), super::app_data());
            return true;
        }
    };
    super::answer(id, Ok(out));
    true
}

/// `window_input`'s event: an object, or JSON text of one.
fn event_of(arg: Option<&Value>) -> Value {
    match arg {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => json!({}),
    }
}

// --- the UI thread's queue ---------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;
static QUEUE: Mutex<Vec<Job>> = Mutex::new(Vec::new());
static WAKE: AtomicIsize = AtomicIsize::new(0);

/// Run `job` on the UI thread (the launcher's message window wakes it).
fn on_ui(job: impl FnOnce() + Send + 'static) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(job));
    // SAFETY: posting a message to a window handle; a stale handle is refused.
    unsafe { PostMessageW(WAKE.load(Ordering::Relaxed), super::WM_WAKE, 0, 0) };
}

/// [`on_ui`] from a thread the UI thread started: `wake` is its `wake_hwnd()`, read there
/// (the window is the UI thread's to look up).
pub(super) fn on_ui_from(wake: isize, job: impl FnOnce() + Send + 'static) {
    WAKE.store(wake, Ordering::Relaxed);
    on_ui(job);
}

/// The UI thread: the jobs other threads queued.
pub(super) fn run_queued() {
    let jobs = std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|e| e.into_inner()));
    for job in jobs {
        job();
    }
}

fn main_page() -> Option<ICoreWebView2> {
    super::window_of("main").and_then(|(_, page)| page)
}

// --- Win32 -------------------------------------------------------------------------------

type Hwnd = isize;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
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
#[derive(Default)]
struct BitmapInfoHeader {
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
}

#[repr(C)]
#[derive(Default)]
struct PointerInfo {
    kind: u32,
    id: u32,
    frame: u32,
    flags: u32,
    device: isize,
    target: isize,
    pixel: Point,
    himetric: Point,
    pixel_raw: Point,
    himetric_raw: Point,
    time: u32,
    history: u32,
    input_data: i32,
    key_states: u32,
    performance_count: u64,
    button_change: i32,
}

#[repr(C)]
#[derive(Default)]
struct PointerTouchInfo {
    info: PointerInfo,
    touch_flags: u32,
    touch_mask: u32,
    contact: Rect,
    contact_raw: Rect,
    orientation: u32,
    pressure: u32,
}

type EnumWindowsProc = unsafe extern "system" fn(Hwnd, isize) -> i32;
type EnumMonitorsProc = unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32;
type InitTouchFn = unsafe extern "system" fn(u32, u32) -> i32;
type InjectTouchFn = unsafe extern "system" fn(u32, *const PointerTouchInfo) -> i32;

#[link(name = "user32")]
unsafe extern "system" {
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn IsIconic(hwnd: Hwnd) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn GetForegroundWindow() -> Hwnd;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn BringWindowToTop(hwnd: Hwnd) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, ini: u32) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn EnumDisplayMonitors(hdc: isize, clip: *const Rect, each: EnumMonitorsProc, param: isize) -> i32;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    fn EnumWindows(each: EnumWindowsProc, param: isize) -> i32;
    fn InternalGetWindowText(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn SendMessageTimeoutW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize, flags: u32, timeout: u32, result: *mut usize) -> isize;
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    fn VkKeyScanW(ch: u16) -> i16;
    fn PostMessageW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> i32;
    fn OpenClipboard(owner: Hwnd) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn GetDC(hwnd: Hwnd) -> isize;
    fn ReleaseDC(hwnd: Hwnd, hdc: isize) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn CreateDIBSection(hdc: isize, info: *const BitmapInfoHeader, usage: u32, bits: *mut *mut c_void, section: isize, offset: u32) -> isize;
    fn SelectObject(hdc: isize, object: isize) -> isize;
    fn DeleteObject(object: isize) -> i32;
    fn DeleteDC(hdc: isize) -> i32;
    fn BitBlt(dst: isize, x: i32, y: i32, w: i32, h: i32, src: isize, sx: i32, sy: i32, rop: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalLock(mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(mem: *mut c_void) -> i32;
    fn GlobalSize(mem: *mut c_void) -> usize;
    fn GetCurrentProcessId() -> u32;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn GetProcAddress(module: isize, name: *const u8) -> Option<unsafe extern "system" fn() -> isize>;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The rect of a shown, not minimized window.
fn window_rect(hwnd: Hwnd) -> Option<[i32; 4]> {
    let mut r = Rect::default();
    // SAFETY: plain queries on a window handle; `r` outlives them.
    let ok = unsafe { IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 && GetWindowRect(hwnd, &mut r) != 0 };
    ok.then_some([r.left, r.top, r.right, r.bottom])
}

/// The window's process is this one (the launcher owns Ducky's windows).
fn is_ours(hwnd: Hwnd) -> bool {
    let mut pid = 0u32;
    // SAFETY: plain queries; `pid` outlives the call.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid == GetCurrentProcessId()
    }
}

fn foreground() -> Hwnd {
    // SAFETY: no arguments.
    unsafe { GetForegroundWindow() }
}

/// (virtual left, top, width, height, primary width, height).
fn screen_metrics() -> [i32; 6] {
    // SAFETY: plain metric reads.
    let m = |i: i32| unsafe { GetSystemMetrics(i) };
    let or = |v: i32, d: i32| if v == 0 { d } else { v };
    [m(76), m(77), or(m(78), 1920), or(m(79), 1080), or(m(0), 1920), or(m(1), 1080)]
}

unsafe extern "system" fn monitor_row(monitor: isize, _hdc: isize, _clip: *mut Rect, param: isize) -> i32 {
    // SAFETY: `param` is the Vec `monitors` lends for the length of EnumDisplayMonitors.
    let found = unsafe { &mut *(param as *mut Vec<(u8, [i32; 4])>) };
    let mut info = MonitorInfo { size: std::mem::size_of::<MonitorInfo>() as u32, ..Default::default() };
    // SAFETY: `info` is sized and outlives the call.
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        let r = info.monitor;
        found.push((u8::from(info.flags & 1 == 0), [r.left, r.top, r.right - r.left, r.bottom - r.top]));
    }
    1
}

/// (left, top, width, height) per display, the primary first, then left to right.
fn monitors() -> Vec<[i32; 4]> {
    let mut found: Vec<(u8, [i32; 4])> = Vec::new();
    // SAFETY: the callback only touches `found`, which outlives the call.
    unsafe { EnumDisplayMonitors(0, std::ptr::null(), monitor_row, &mut found as *mut _ as isize) };
    found.sort_by_key(|(primary, m)| (*primary, m[0], m[1]));
    let out: Vec<_> = found.into_iter().map(|(_, m)| m).collect();
    if out.is_empty() { vec![[0, 0, 1920, 1080]] } else { out }
}

fn screen_view_rect(view: &str) -> Option<[i32; 4]> {
    let [l, t, w, h, ..] = screen_metrics();
    view_rect(view.trim(), [l, t, w, h], &monitors())
}

/// What a view shows: a window's rect, or a display's / the desktop's.
fn view_box(view: &str) -> Option<[i32; 4]> {
    if is_screen_view(view) { screen_view_rect(view) } else { Some(as_hwnd(view)).filter(|h| *h > 0).and_then(window_rect) }
}

/// `window_box(hwnd)`: the view's on-screen rect plus the virtual and primary screen sizes.
fn window_box(view: &str) -> Value {
    let Some([left, top, right, bottom]) = view_box(view) else { return json!({}) };
    let [sl, st, sw, sh, pw, ph] = screen_metrics();
    json!({
        "left": left, "top": top, "right": right, "bottom": bottom,
        "screen_left": sl, "screen_top": st, "screen_w": sw, "screen_h": sh, "primary_w": pw, "primary_h": ph,
    })
}

// --- real input --------------------------------------------------------------------------

const KEYUP: u32 = 0x0002;
const UNICODE: u32 = 0x0004;
const MOUSE_MOVE: u32 = 0x0001;
const MOUSE_WHEEL: u32 = 0x0800;
/// MOVE | ABSOLUTE | VIRTUALDESK: click at a pixel without SetCursorPos.
const MOUSE_ABS: u32 = 0x0001 | 0x8000 | 0x4000;

fn send(inputs: &[Input]) {
    if inputs.is_empty() {
        return;
    }
    // SAFETY: a slice of initialized INPUTs with their size.
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<Input>() as i32) };
}

fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> Input {
    Input { kind: 0, u: InputUnion { mi: MouseInput { dx, dy, data, flags, time: 0, extra: 0 } } }
}

fn key_input(vk: u16, scan: u16, flags: u32) -> Input {
    Input { kind: 1, u: InputUnion { ki: KeyInput { vk, scan, flags, time: 0, extra: 0 } } }
}

fn send_key(vk: u16, down: bool) {
    send(&[key_input(vk, 0, if down { 0 } else { KEYUP })]);
}

fn send_text(text: &str) {
    let inputs: Vec<Input> = text_units(text).into_iter().flat_map(|u| [key_input(0, u, UNICODE), key_input(0, u, UNICODE | KEYUP)]).collect();
    send(&inputs);
}

fn vk_for_key(key: &str) -> u16 {
    if let Some(vk) = named_vk(key) {
        return vk;
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if (c as u32) <= 0xFFFF => {
            // SAFETY: a plain keyboard-layout lookup.
            let scan = unsafe { VkKeyScanW(c as u16) };
            if scan == -1 { 0 } else { (scan as u16) & 0xFF }
        }
        _ => 0,
    }
}

fn abs_xy(x: i32, y: i32) -> (i32, i32) {
    let [sl, st, sw, sh, ..] = screen_metrics();
    let scale = |v: i32, origin: i32, size: i32| (f64::from(v - origin) * 65535.0 / f64::from((size - 1).max(1))) as i32;
    (scale(x, sl, sw), scale(y, st, sh))
}

/// A viewer that reconnects in a loop must not steal focus on every attempt.
fn raise_allowed(hwnd: Hwnd) -> bool {
    static LAST: OnceLock<Mutex<HashMap<Hwnd, Instant>>> = OnceLock::new();
    let mut last = LAST.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if last.get(&hwnd).is_some_and(|at| now.duration_since(*at) < RAISE_COOLDOWN) {
        return false;
    }
    last.insert(hwnd, now);
    true
}

/// Above every window and, when no Ducky window has the focus, focused (`_raise_window`:
/// never AttachThreadInput, never take the focus from our own window).
fn raise_window(hwnd: Hwnd) -> bool {
    const FLAGS: u32 = 0x0001 | 0x0002 | 0x0010; // NOSIZE | NOMOVE | NOACTIVATE
    // SAFETY: window calls on a handle; `prev` outlives the reads.
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, 9);
        }
        SetWindowPos(hwnd, -1, 0, 0, 0, 0, FLAGS);
        SetWindowPos(hwnd, -2, 0, 0, 0, 0, FLAGS);
        let fg = GetForegroundWindow();
        if fg != 0 && is_ours(fg) {
            return true;
        }
        let mut prev = 0u32;
        let got = SystemParametersInfoW(0x2000, 0, &mut prev as *mut u32 as *mut c_void, 0) != 0;
        SystemParametersInfoW(0x2001, 0, std::ptr::null_mut(), 0);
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

fn bring_to_front(hwnd: Hwnd) -> bool {
    if hwnd <= 0 || is_ours(hwnd) {
        return false;
    }
    foreground() == hwnd || (raise_allowed(hwnd) && raise_window(hwnd))
}

/// Size the window for the viewer, on the primary work area (`fit_window`).
fn fit_window(hwnd: Hwnd, width: i64, height: i64) -> bool {
    if hwnd <= 0 || is_ours(hwnd) {
        return false;
    }
    let Some([l, t, r, b]) = window_rect(hwnd) else { return false };
    let mut work = Rect::default();
    // SAFETY: SPI_GETWORKAREA into `work`.
    let (ox, oy, aw, ah) = if unsafe { SystemParametersInfoW(0x0030, 0, &mut work as *mut Rect as *mut c_void, 0) } != 0 {
        (work.left, work.top, (work.right - work.left).max(400), (work.bottom - work.top).max(300))
    } else {
        (0, 0, 1920, 1080)
    };
    let (w, h) = window_fit_size(width, height, i64::from(aw), i64::from(ah));
    let near = |a: i64, b: i64| (a - b).abs() < 8;
    if near(i64::from(r - l), w) && near(i64::from(b - t), h) && near(i64::from(l), i64::from(ox)) && near(i64::from(t), i64::from(oy)) {
        return false;
    }
    // SAFETY: NOZORDER | NOACTIVATE resize of a window handle.
    unsafe { SetWindowPos(hwnd, 0, ox, oy, w as i32, h as i32, 0x0014) };
    if foreground() != hwnd {
        raise_window(hwnd);
    }
    true
}

/// One pointer event of the stream.
#[derive(Clone, Copy)]
struct Press<'a> {
    kind: &'a str,
    nx: f64,
    ny: f64,
    button: i64,
    delta: i64,
    rel: Option<(i64, i64)>,
    touch: bool,
}

const TOUCH_DOWN: u32 = 0x0001_0000 | 0x2 | 0x4; // DOWN | INRANGE | INCONTACT
const TOUCH_MOVE: u32 = 0x0002_0000 | 0x2 | 0x4; // UPDATE | INRANGE | INCONTACT
const TOUCH_UP: u32 = 0x0004_0000;

/// (touch works on this PC, where the finger is down).
type Finger = (Option<bool>, Option<(i32, i32)>);

thread_local! {
    /// The input thread's finger.
    static TOUCH: RefCell<Finger> = const { RefCell::new((None, None)) };
}

type AnyFn = unsafe extern "system" fn() -> isize;

fn touch_fns() -> Option<(InitTouchFn, InjectTouchFn)> {
    static FNS: OnceLock<Option<(InitTouchFn, InjectTouchFn)>> = OnceLock::new();
    *FNS.get_or_init(|| {
        // SAFETY: user32 is loaded (linked); each symbol is cast to its documented signature.
        unsafe {
            let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
            let init = GetProcAddress(user32, c"InitializeTouchInjection".as_ptr().cast())?;
            let inject = GetProcAddress(user32, c"InjectTouchInput".as_ptr().cast())?;
            Some((std::mem::transmute::<AnyFn, InitTouchFn>(init), std::mem::transmute::<AnyFn, InjectTouchFn>(inject)))
        }
    })
}

fn touch_available() -> bool {
    TOUCH.with_borrow_mut(|(ready, _)| {
        // SAFETY: InitializeTouchInjection(1 contact, TOUCH_FEEDBACK_NONE).
        *ready.get_or_insert_with(|| touch_fns().is_some_and(|(init, _)| unsafe { init(1, 0x3) } != 0))
    })
}

fn inject_touch(x: i32, y: i32, flags: u32) -> bool {
    let Some((_, inject)) = touch_fns() else { return false };
    let mut info = PointerTouchInfo::default();
    info.info.kind = 2; // PT_TOUCH
    info.info.flags = flags;
    info.info.pixel = Point { x, y };
    info.touch_mask = 0x1 | 0x2 | 0x4;
    info.contact = Rect { left: x - 2, top: y - 2, right: x + 2, bottom: y + 2 };
    info.orientation = 90;
    info.pressure = 32000;
    // SAFETY: one initialized POINTER_TOUCH_INFO.
    unsafe { inject(1, &info) != 0 }
}

/// A finger down, moved, lifted or double-tapped; false when this PC takes no touch.
fn touch_on_box(rect: [i32; 4], kind: &str, nx: f64, ny: f64) -> bool {
    if !touch_available() {
        return false;
    }
    let (x, y) = map_norm(rect, nx, ny);
    let at = TOUCH.with_borrow(|(_, at)| *at);
    let set = |v: Option<(i32, i32)>| TOUCH.with_borrow_mut(|(_, at)| *at = v);
    let refuse = || TOUCH.with_borrow_mut(|(ready, _)| *ready = Some(false));
    match kind {
        "down" => {
            if let Some((ax, ay)) = at {
                inject_touch(ax, ay, TOUCH_UP);
            }
            if inject_touch(x, y, TOUCH_DOWN) {
                set(Some((x, y)));
                return true;
            }
            // Refused: the mouse takes over for the rest of the session, so its up lands too.
            set(None);
            refuse();
            false
        }
        "move" => {
            if at.is_some() {
                set(Some((x, y)));
                inject_touch(x, y, TOUCH_MOVE);
            }
            true
        }
        "up" => {
            if at.is_some() {
                set(None);
                inject_touch(x, y, TOUCH_UP);
            }
            true
        }
        "dblclick" => {
            for i in 0..2 {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(40));
                }
                if !inject_touch(x, y, TOUCH_DOWN) {
                    refuse();
                    return i > 0;
                }
                inject_touch(x, y, TOUCH_UP);
            }
            true
        }
        _ => false,
    }
}

fn pointer_on_box(rect: Option<[i32; 4]>, p: Press) {
    if let ("move", Some((dx, dy))) = (p.kind, p.rel) {
        return send(&[mouse(dx as i32, dy as i32, 0, MOUSE_MOVE)]);
    }
    if p.touch && matches!(p.kind, "down" | "move" | "up" | "dblclick") && rect.is_some_and(|r| touch_on_box(r, p.kind, p.nx, p.ny)) {
        return;
    }
    let (down, up) = match p.button {
        1 => (0x0020, 0x0040),
        2 => (0x0008, 0x0010),
        _ => (0x0002, 0x0004),
    };
    let wheel = (p.delta * 120) as i32 as u32;
    let Some(rect) = rect else {
        match p.kind {
            "down" => send(&[mouse(0, 0, 0, down)]),
            "up" => send(&[mouse(0, 0, 0, up)]),
            "wheel" => send(&[mouse(0, 0, wheel, MOUSE_WHEEL)]),
            _ => {}
        }
        return;
    };
    let (x, y) = map_norm(rect, p.nx, p.ny);
    let (ax, ay) = abs_xy(x, y);
    match p.kind {
        "move" => send(&[mouse(ax, ay, 0, MOUSE_ABS)]),
        "wheel" => send(&[mouse(ax, ay, 0, MOUSE_ABS), mouse(0, 0, wheel, MOUSE_WHEEL)]),
        "dblclick" => send(&[mouse(ax, ay, 0, MOUSE_ABS | down), mouse(ax, ay, 0, MOUSE_ABS | up), mouse(ax, ay, 0, MOUSE_ABS | down), mouse(ax, ay, 0, MOUSE_ABS | up)]),
        "down" => send(&[mouse(ax, ay, 0, MOUSE_ABS | down)]),
        "up" => send(&[mouse(ax, ay, 0, MOUSE_ABS | up)]),
        _ => {}
    }
}

fn inject_pointer(hwnd: Hwnd, p: Press, xy: bool) {
    if hwnd <= 0 || is_ours(hwnd) {
        return;
    }
    if p.kind == "move" && p.rel.is_some() {
        return pointer_on_box(None, p);
    }
    if !xy && matches!(p.kind, "down" | "up") {
        // Button only: no jump, no raise (look around / a stuck button let go).
        return pointer_on_box(None, Press { nx: 0.0, ny: 0.0, ..p });
    }
    let Some(rect) = window_rect(hwnd) else { return };
    // Raise before a new press, never between down and up or the two clicks of a double.
    if !matches!(p.kind, "move" | "up") {
        bring_to_front(hwnd);
    }
    pointer_on_box(Some(rect), p);
}

fn inject_key(hwnd: Hwnd, key: &str, down: bool) {
    if hwnd <= 0 || is_ours(hwnd) {
        return;
    }
    let vk = vk_for_key(key);
    if vk == 0 {
        return;
    }
    if down {
        bring_to_front(hwnd);
    }
    send_key(vk, down);
}

/// Keys and mouse buttons a stream holds down on this PC. A phone whose stream drops (or a
/// tab hidden mid-drag) never sends the matching up: `release` lets them all go, so `W` in
/// UEFN doesn't fly the camera on forever.
#[derive(Default)]
struct Held {
    keys: std::collections::BTreeSet<u16>,
    buttons: std::collections::BTreeSet<i64>,
}

impl Held {
    fn key(&mut self, vk: u16, down: bool) {
        if down {
            self.keys.insert(vk);
        } else {
            self.keys.remove(&vk);
        }
    }

    fn button(&mut self, button: i64, down: bool) {
        if down {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
    }

    /// Everything still down, emptied: (keys, buttons).
    fn take(&mut self) -> (Vec<u16>, Vec<i64>) {
        (std::mem::take(&mut self.keys).into_iter().collect(), std::mem::take(&mut self.buttons).into_iter().collect())
    }
}

thread_local! {
    /// The input thread's held keys and buttons (one lane: no lock).
    static HELD: RefCell<Held> = RefCell::default();
}

/// Let go of every key, button and finger a stream still holds.
fn release_held() {
    let (keys, buttons) = HELD.with_borrow_mut(Held::take);
    for vk in keys {
        send_key(vk, false);
    }
    for button in buttons {
        let up = match button {
            1 => 0x0040,
            2 => 0x0010,
            _ => 0x0004,
        };
        send(&[mouse(0, 0, 0, up)]);
    }
    if let Some((x, y)) = TOUCH.with_borrow_mut(|(_, at)| at.take()) {
        inject_touch(x, y, TOUCH_UP);
    }
}

/// One stream event (`handle_stream_message`).
fn handle_event(view: &str, ev: &Value) {
    let num = |k: &str| ev.get(k).and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))).unwrap_or(0.0);
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let (hwnd, screen) = (as_hwnd(view), is_screen_view(view));
    match kind {
        "release" => release_held(),
        "size" if hwnd != 0 => {
            fit_window(hwnd, num("w") as i64, num("h") as i64);
        }
        "down" | "up" | "move" | "wheel" | "dblclick" => {
            let has_xy = ev.get("x").is_some();
            let button = num("button") as i64;
            let truthy = ev.get("touch").is_some_and(|t| !matches!(t, Value::Null | Value::Bool(false)) && t.as_f64() != Some(0.0));
            let p = Press {
                kind,
                nx: num("x"),
                ny: num("y"),
                button,
                delta: num("delta") as i64,
                rel: ev.get("dx").is_some().then(|| (num("dx") as i64, num("dy") as i64)),
                // A phone finger: touch, so the PC's mouse pointer stays where it is, hidden.
                touch: truthy && has_xy && button == 0,
            };
            if matches!(kind, "down" | "up") && !p.touch {
                HELD.with_borrow_mut(|held| held.button(button, kind == "down"));
            }
            if !screen {
                return inject_pointer(hwnd, p, has_xy);
            }
            if !has_xy && matches!(kind, "down" | "up" | "wheel") {
                return pointer_on_box(None, Press { nx: 0.0, ny: 0.0, ..p });
            }
            pointer_on_box(screen_view_rect(view), p);
        }
        "text" => {
            if !screen && hwnd != 0 {
                bring_to_front(hwnd);
            }
            send_text(ev.get("text").and_then(Value::as_str).unwrap_or(""));
        }
        "key" | "keydown" | "keyup" => {
            let key = ev.get("key").and_then(Value::as_str).unwrap_or("");
            let down = kind != "keyup";
            let vk = vk_for_key(key);
            if vk != 0 {
                HELD.with_borrow_mut(|held| held.key(vk, down));
            }
            if !screen {
                return inject_key(hwnd, key, down);
            }
            let vk = vk_for_key(key);
            if vk != 0 {
                send_key(vk, down);
            }
        }
        // A viewer started watching this window (`window_stream` pins it first): bring it
        // forward, as Python's `set_window_topmost` did.
        "raise" if hwnd != 0 && !screen => {
            bring_to_front(hwnd);
        }
        _ => {}
    }
}

/// `window_input(hwnd, event)`: in order, on one input thread (a raise or a double tap waits).
pub(crate) fn input(view: String, event: Value) {
    static LANE: OnceLock<Mutex<mpsc::Sender<(String, Value)>>> = OnceLock::new();
    let lane = LANE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, Value)>();
        std::thread::spawn(move || {
            for (view, event) in rx {
                handle_event(&view, &event);
            }
        });
        Mutex::new(tx)
    });
    let _ = lane.lock().unwrap_or_else(|e| e.into_inner()).send((view, event));
}

// --- the capture-list shield -------------------------------------------------------------
// getDisplayMedia lists every titled window and thumbnails each with PrintWindow; on ours
// that deadlocks the WebView2 UI thread (Oct 2026). WebRTC never lists an untitled window,
// so our titles are blank while a capture starts.

thread_local! {
    static SHIELD: RefCell<Shield> = RefCell::default();
}

fn window_title(hwnd: Hwnd) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: InternalGetWindowText (never WM_GETTEXT into our own UI thread) into `buf`.
    let n = unsafe { InternalGetWindowText(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.clamp(0, 512) as usize])
}

/// WM_SETTEXT with a timeout, so a hung window can't hang the caller.
fn set_title(hwnd: Hwnd, text: &str) -> bool {
    let text = wide(text);
    let mut result = 0usize;
    // SAFETY: `text` and `result` outlive the call (SMTO_ABORTIFHUNG, 2 s).
    unsafe { SendMessageTimeoutW(hwnd, 0x000C, 0, text.as_ptr() as isize, 0x0002, 2000, &mut result) != 0 && result != 0 }
}

unsafe extern "system" fn our_titled_row(hwnd: Hwnd, param: isize) -> i32 {
    // SAFETY: `param` is the Vec `our_titled_windows` lends for the length of EnumWindows.
    let out = unsafe { &mut *(param as *mut Vec<(Hwnd, String)>) };
    // SAFETY: a plain visibility query.
    if unsafe { IsWindowVisible(hwnd) } != 0 && is_ours(hwnd) {
        let title = window_title(hwnd);
        if !title.is_empty() {
            out.push((hwnd, title));
        }
    }
    1
}

fn our_titled_windows() -> Vec<(Hwnd, String)> {
    let mut out: Vec<(Hwnd, String)> = Vec::new();
    // SAFETY: the callback only touches `out`, which outlives the call.
    unsafe { EnumWindows(our_titled_row, &mut out as *mut _ as isize) };
    out
}

fn restore_titles(titles: Vec<(Hwnd, String)>) {
    for (hwnd, title) in titles {
        // A title the window set in the meantime wins.
        if window_title(hwnd).is_empty() {
            set_title(hwnd, &title);
        }
    }
}

/// `capture_list_shield(on)`: blank (on) or give back (off) our titles. Holds nest; the
/// titles come back on their own a minute after the last on.
fn shield(on: bool) -> bool {
    if !on {
        restore_titles(SHIELD.with_borrow_mut(Shield::release));
        return true;
    }
    let ours = our_titled_windows();
    let (blank, gen) = SHIELD.with_borrow_mut(|s| (s.hold(ours), s.gen));
    let failed: Vec<Hwnd> = blank.into_iter().filter(|hwnd| !set_title(*hwnd, "")).collect();
    SHIELD.with_borrow_mut(|s| failed.iter().for_each(|hwnd| drop(s.titles.remove(hwnd))));
    std::thread::spawn(move || {
        std::thread::sleep(SHIELD_MAX);
        on_ui(move || {
            let titles = SHIELD.with_borrow_mut(|s| {
                if s.gen != gen {
                    return Vec::new();
                }
                s.holds = 1;
                s.release()
            });
            restore_titles(titles);
        });
    });
    true
}

// --- native capture ----------------------------------------------------------------------

/// What the capture thread and the UI thread share for one view.
struct Live {
    /// Stopped: no more frame posts.
    closed: AtomicBool,
    /// A native-frame post waits for the UI thread.
    inflight: AtomicBool,
    /// The longest wait of a post since the thread last looked, in microseconds.
    lag_us: AtomicU64,
}

struct Cap {
    gen: u64,
    /// Dropped to stop the thread.
    _stop: mpsc::Sender<()>,
    live: Arc<Live>,
}

thread_local! {
    static CAPS: RefCell<HashMap<String, Cap>> = RefCell::default();
    /// Each view's buffer, by (view, capture generation).
    static BUFFERS: RefCell<HashMap<(String, u64), ICoreWebView2SharedBuffer>> = RefCell::default();
}

static NEXT_GEN: AtomicU64 = AtomicU64::new(1);

/// `native_capture_start(view, fps)`: stream an hwnd, "monitor:N" or "desktop" into the page.
fn start(view: &str, fps: i64) -> Value {
    let view = view.trim().to_string();
    if view.is_empty() {
        return json!({"ok": false, "error": "no view"});
    }
    if main_page().is_none() {
        return json!({"ok": false, "error": "no main WebView2"});
    }
    stop(&view);
    if view_box(&view).is_none() {
        return json!({"ok": false, "error": "view not on screen"});
    }
    let gen = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    let live = Arc::new(Live { closed: AtomicBool::new(false), inflight: AtomicBool::new(false), lag_us: AtomicU64::new(0) });
    let (v, l) = (view.clone(), live.clone());
    std::thread::spawn(move || capture_thread(v, gen, fps, rx, l));
    CAPS.with_borrow_mut(|caps| caps.insert(view.clone(), Cap { gen, _stop: tx, live }));
    json!({"ok": true, "view": view})
}

/// `native_capture_stop(view)`: true when it was streaming. Its buffer goes once the
/// capture thread is out of it.
fn stop(view: &str) -> bool {
    // After the stream's own events, on the input lane: whatever it still holds goes up.
    input(view.to_string(), serde_json::json!({"type": "release"}));
    CAPS.with_borrow_mut(|caps| caps.remove(view)).map(|cap| cap.live.closed.store(true, Ordering::Relaxed)).is_some()
}

/// UI thread: a new 2-slot buffer for `view` posted to the page; its memory's address.
fn make_buffer(view: &str, gen: u64, w: i32, h: i32) -> Option<usize> {
    if CAPS.with_borrow(|caps| caps.get(view).map(|c| c.gen)) != Some(gen) {
        return None;
    }
    let page = main_page()?;
    let meta = HSTRING::from(json!({"view": view, "w": w, "h": h, "slots": 2}).to_string());
    // SAFETY: COM calls on the UI thread that owns the page.
    let (buf, ptr) = unsafe {
        let env: ICoreWebView2Environment12 = page.cast::<ICoreWebView2_2>().ok()?.Environment().ok()?.cast().ok()?;
        let buf = env.CreateSharedBuffer(2 * w as u64 * h as u64 * 4).ok()?;
        page.cast::<ICoreWebView2_17>().ok()?.PostSharedBufferToScript(&buf, COREWEBVIEW2_SHARED_BUFFER_ACCESS_READ_ONLY, &meta).ok()?;
        let mut ptr = std::ptr::null_mut();
        buf.Buffer(&mut ptr).ok()?;
        (buf, ptr as usize)
    };
    if let Some(old) = BUFFERS.with_borrow_mut(|b| b.insert((view.to_string(), gen), buf)) {
        // SAFETY: the capture thread waits for this answer, so nothing writes into the old one.
        let _ = unsafe { old.Close() };
    }
    Some(ptr)
}

/// One screen DC and a DIB section kept between grabs of the same size.
struct Grabber {
    screen: isize,
    mem: isize,
    bitmap: isize,
    old: isize,
    bits: *mut c_void,
    size: (i32, i32),
}

impl Grabber {
    fn new() -> Grabber {
        // SAFETY: the screen DC and a memory DC for it.
        let (screen, mem) = unsafe {
            let screen = GetDC(0);
            (screen, CreateCompatibleDC(screen))
        };
        Grabber { screen, mem, bitmap: 0, old: 0, bits: std::ptr::null_mut(), size: (0, 0) }
    }

    fn drop_bitmap(&mut self) {
        if self.bitmap != 0 {
            // SAFETY: the bitmap this grabber selected into its own DC.
            unsafe {
                SelectObject(self.mem, self.old);
                DeleteObject(self.bitmap);
            }
            self.bitmap = 0;
        }
    }

    /// The rect into `dst` (w * h * 4 bytes, BGRA top-down).
    fn grab_into(&mut self, (left, top, w, h): (i32, i32, i32, i32), dst: usize) -> bool {
        if self.size != (w, h) {
            self.drop_bitmap();
            self.size = (0, 0);
            // 32 bpp, a negative height: rows top-down.
            let header = BitmapInfoHeader { size: 40, width: w, height: -h, planes: 1, bit_count: 32, ..Default::default() };
            // SAFETY: a DIB section for this grabber's DC; `bits` receives its memory.
            self.bitmap = unsafe { CreateDIBSection(self.mem, &header, 0, &mut self.bits, 0, 0) };
            if self.bitmap == 0 || self.bits.is_null() {
                return false;
            }
            // SAFETY: selecting our own bitmap into our own DC.
            self.old = unsafe { SelectObject(self.mem, self.bitmap) };
            self.size = (w, h);
        }
        // SAFETY: SRCCOPY | CAPTUREBLT into our bitmap, then a copy of exactly its bytes into
        // the slot the caller owns.
        unsafe {
            if BitBlt(self.mem, 0, 0, w, h, self.screen, left, top, 0x00CC_0020 | 0x4000_0000) == 0 {
                return false;
            }
            std::ptr::copy_nonoverlapping(self.bits as *const u8, dst as *mut u8, w as usize * h as usize * 4);
        }
        true
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.drop_bitmap();
        // SAFETY: the DCs `new` made.
        unsafe {
            DeleteDC(self.mem);
            ReleaseDC(0, self.screen);
        }
    }
}

/// The capture thread of one view: grab, hand over, adapt, wait for the next frame.
fn capture_thread(view: String, gen: u64, fps: i64, stop: Receiver<()>, live: Arc<Live>) {
    let mut grabber = Grabber::new();
    let mut rate = Rate::new(fps, Instant::now());
    let (mut size, mut base, mut seq) = ((0, 0), 0usize, 0u64);
    let mut due = Instant::now();
    loop {
        let over = 'tick: {
            let Some(rect) = view_box(&view) else { break 'tick false };
            let (left, top, w, h) = even_rect(rect);
            if live.inflight.load(Ordering::Acquire) {
                break 'tick true;
            }
            if (w, h) != size {
                let (tx, rx) = mpsc::channel();
                let v = view.clone();
                on_ui(move || {
                    let _ = tx.send(make_buffer(&v, gen, w, h));
                });
                match rx.recv_timeout(BUFFER_WAIT) {
                    Ok(Some(ptr)) => (size, base) = ((w, h), ptr),
                    _ => {
                        // A late buffer replaces the old one: never write into the old one again.
                        (size, base) = ((0, 0), 0);
                        break 'tick false;
                    }
                }
            }
            let t0 = Instant::now();
            let slot = seq % 2;
            if !grabber.grab_into((left, top, w, h), base + slot as usize * w as usize * h as usize * 4) {
                break 'tick false; // ponytail: a failed grab (secure desktop, mid-resize) skips one frame
            }
            let msg = HSTRING::from(json!({"type": "native-frame", "view": view, "seq": seq, "slot": slot, "w": w, "h": h, "fps": rate.fps}).to_string());
            live.inflight.store(true, Ordering::Release);
            seq += 1;
            let (l, queued) = (live.clone(), Instant::now());
            on_ui(move || {
                l.lag_us.fetch_max(queued.elapsed().as_micros() as u64, Ordering::Relaxed);
                if !l.closed.load(Ordering::Relaxed) {
                    if let Some(page) = main_page() {
                        // SAFETY: posting to the page on its UI thread.
                        let _ = unsafe { page.PostWebMessageAsJson(&msg) };
                    }
                }
                l.inflight.store(false, Ordering::Release);
            });
            t0.elapsed().as_secs_f64() > 0.5 / f64::from(rate.fps)
        };
        rate.lag(live.lag_us.swap(0, Ordering::Relaxed) as f64 / 1e6);
        let now = Instant::now();
        rate.adapt(over, now);
        due += Duration::from_secs_f64(1.0 / f64::from(rate.fps));
        if due < now {
            due = now; // behind: drop the missed frames
        }
        if !matches!(stop.recv_timeout(due - now), Err(RecvTimeoutError::Timeout)) {
            break;
        }
    }
    drop(grabber);
    on_ui(move || {
        if let Some(buf) = BUFFERS.with_borrow_mut(|b| b.remove(&(view, gen))) {
            // SAFETY: the capture thread that wrote into it has ended.
            let _ = unsafe { buf.Close() };
        }
    });
}

// --- the snipper -------------------------------------------------------------------------

static SNIPPING: AtomicBool = AtomicBool::new(false);

/// `snip_screen(conv_id)`: Windows' own region snipper (Win+Shift+S), its PNG from the
/// clipboard, saved in the chat's attachments. Answered when the snip is done.
fn snip(id: String, conv_id: String, data: PathBuf) {
    if SNIPPING.swap(true, Ordering::AcqRel) {
        return super::answer(&id, Ok(json!({"ok": false, "reason": "busy"})));
    }
    std::thread::spawn(move || {
        let mut out = match snip_png() {
            Ok(png) => snip_result(&png),
            Err(fail) => fail,
        };
        SNIPPING.store(false, Ordering::Release);
        save_snip(&mut out, &data, conv_id.trim());
        on_ui(move || super::answer(&id, Ok(out)));
    });
}

fn snip_result(png: &[u8]) -> Value {
    let (w, h) = png_size(png).unwrap_or((0, 0));
    json!({"ok": true, "data_base64": base64::engine::general_purpose::STANDARD.encode(png), "mime": "image/png", "width": w, "height": h})
}

/// The snip as a chat attachment; best effort (the composer has the picture either way).
fn save_snip(out: &mut Value, data: &Path, conv_id: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    out["name"] = json!(format!("snip-{}.png", now.as_millis()));
    let (Some(png), Some(folder)) = (out["data_base64"].as_str(), chat_attachments(data, conv_id)) else { return };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(png) else { return };
    let name = format!("snip_{}_{:08x}.png", now.as_secs(), now.subsec_nanos() ^ std::process::id());
    let path = folder.join(&name);
    if std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&path, raw)).is_err() {
        return;
    }
    let text = path.to_string_lossy().into_owned();
    out["name"] = json!(name);
    out["media_url"] = json!(snip_url(panel_port(data), conv_id, &name, server::read_secret(data).as_deref()));
    out["path"] = json!(text);
    out["capture_path"] = json!(text);
}

/// `/chat-attachments/<conv>/<name>` on the page's port, signed as the UI port checks it
/// (`server::media_signature`, the backend's `known::signed_path`): the macOS and Linux
/// window's `<img>` can't send the secret header. Plain with no secret file. `conv_id` and
/// `name` are plain `[A-Za-z0-9._-]` (`chat_attachments`), so their URL text is themselves.
fn snip_url(port: i64, conv_id: &str, name: &str, secret: Option<&str>) -> String {
    let file = format!("{conv_id}/{name}");
    match secret {
        Some(secret) => format!("http://127.0.0.1:{port}/chat-attachments/~{}/{file}", server::media_signature(secret, &format!("chat-attachments/{file}"))),
        None => format!("http://127.0.0.1:{port}/chat-attachments/{file}"),
    }
}

fn clear_clipboard() {
    // SAFETY: open, empty and close the clipboard.
    unsafe {
        if OpenClipboard(0) != 0 {
            EmptyClipboard();
            CloseClipboard();
        }
    }
}

/// The clipboard's picture as PNG: its "PNG" format, else its DIB.
fn clipboard_png() -> Option<Vec<u8>> {
    // SAFETY: the clipboard is open between OpenClipboard and CloseClipboard; a locked
    // global is read for its own size only, then unlocked.
    let (png, dib) = unsafe {
        if OpenClipboard(0) == 0 {
            return None;
        }
        let read = |format: u32| {
            let mem = GetClipboardData(format);
            if mem.is_null() {
                return None;
            }
            let p = GlobalLock(mem) as *const u8;
            let bytes = (!p.is_null()).then(|| std::slice::from_raw_parts(p, GlobalSize(mem)).to_vec());
            GlobalUnlock(mem);
            bytes
        };
        let png_format = RegisterClipboardFormatW(wide("PNG").as_ptr());
        let png = if png_format != 0 { read(png_format) } else { None };
        let dib = if png.is_none() { read(8) } else { None }; // CF_DIB
        CloseClipboard();
        (png, dib)
    };
    png.filter(|p| png_size(p).is_some()).or_else(|| dib.as_deref().and_then(dib_rgb).and_then(|(w, h, rgb)| rgb_png(w, h, &rgb)))
}

fn clipper_running() -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq ScreenClippingHost.exe", "/NH"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).to_lowercase().contains("screenclippinghost.exe"))
}

/// Win+Shift+S, then the clipboard until a picture lands or the snipper closes.
fn snip_png() -> Result<Vec<u8>, Value> {
    const WIN: u16 = 0x5B;
    const SHIFT: u16 = 0x10;
    const S: u16 = 0x53;
    clear_clipboard();
    let keys = [key_input(WIN, 0, 0), key_input(SHIFT, 0, 0), key_input(S, 0, 0), key_input(S, 0, KEYUP), key_input(SHIFT, 0, KEYUP), key_input(WIN, 0, KEYUP)];
    // SAFETY: six initialized keyboard INPUTs.
    if unsafe { SendInput(6, keys.as_ptr(), std::mem::size_of::<Input>() as i32) } != 6 {
        return Err(json!({"ok": false, "reason": "error", "error": "SendInput Win+Shift+S failed"}));
    }
    let started = Instant::now();
    let mut saw_host = false;
    while started.elapsed() < SNIP_WAIT {
        std::thread::sleep(Duration::from_millis(120));
        if let Some(png) = clipboard_png() {
            return Ok(png);
        }
        if clipper_running() {
            saw_host = true;
            continue;
        }
        if saw_host {
            for _ in 0..15 {
                std::thread::sleep(Duration::from_millis(100));
                if let Some(png) = clipboard_png() {
                    return Ok(png);
                }
            }
            break;
        }
        if started.elapsed() >= SNIP_START_GRACE {
            // The hotkey never started the clip overlay (policy, or turned off).
            return Err(json!({"ok": false, "reason": "error", "error": "Screen clip overlay did not start — is Win+Shift+S enabled?"}));
        }
    }
    Err(json!({"ok": false, "reason": "cancelled"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_parse_like_window_view() {
        assert!(is_screen_view(" desktop ") && is_screen_view("monitor:1") && !is_screen_view("1234"));
        assert_eq!(as_hwnd("1234"), 1234);
        assert_eq!(as_hwnd("-5"), -5);
        assert_eq!(as_hwnd("+5"), 0);
        assert_eq!(as_hwnd("12a"), 0);
        let monitors = [[0, 0, 1920, 1080], [-1280, 0, 1280, 1024]];
        assert_eq!(view_rect("desktop", [-1280, 0, 3200, 1080], &monitors), Some([-1280, 0, 1920, 1080]));
        // A display left of the primary ends at right == 0.
        assert_eq!(view_rect("monitor:1", [0; 4], &monitors), Some([-1280, 0, 0, 1024]));
        assert_eq!(view_rect("monitor:2", [0; 4], &monitors), None);
        assert_eq!(view_rect("monitor:x", [0; 4], &monitors), None);
    }

    #[test]
    fn sizes_are_even_points_clamp_and_windows_fit_the_work_area() {
        assert_eq!(even_rect([10, 20, 1931, 1101]), (10, 20, 1920, 1080));
        assert_eq!(even_rect([0, 0, 1, 0]), (0, 0, 2, 2));
        assert_eq!(map_norm([100, 100, 300, 200], 0.5, 2.0), (199, 199));
        assert_eq!(map_norm([100, 100, 300, 200], -1.0, 0.0), (100, 100));
        // A portrait phone keeps its aspect inside a 1920x1040 work area.
        assert_eq!(window_fit_size(1080, 2340, 1920, 1040), (480, 1040));
        assert_eq!(window_fit_size(0, 0, 1920, 1040), (400, 300));
    }

    #[test]
    fn held_keys_and_buttons_are_let_go_once() {
        let mut held = super::Held::default();
        held.key(0x57, true); // W
        held.key(0x10, true); // Shift
        held.key(0x10, false);
        held.button(0, true);
        held.button(2, true);
        held.button(2, false);
        assert_eq!(held.take(), (vec![0x57], vec![0]));
        assert_eq!(held.take(), (vec![], vec![]), "released once");
    }

    #[test]
    fn text_drops_newlines_and_keys_have_their_codes() {
        assert_eq!(text_units("a\r\nb"), vec![u16::from(b'a'), u16::from(b'b')]);
        assert_eq!(text_units("😀").len(), 2);
        assert_eq!(text_units(&"x".repeat(3000)).len(), 2000);
        assert_eq!(named_vk("Enter"), Some(0x0D));
        assert_eq!(named_vk("F12"), Some(0x7B));
        assert_eq!(named_vk("F25"), None);
        assert_eq!(named_vk("a"), None);
    }

    #[test]
    fn the_rate_drops_on_lag_and_climbs_when_clean() {
        let t0 = Instant::now();
        let mut rate = Rate::new(60, t0);
        assert_eq!((rate.max, rate.fps), (60, 30));
        rate.adapt(false, t0 + Duration::from_millis(1100));
        assert_eq!(rate.fps, 40);
        rate.lag(0.5);
        rate.adapt(false, t0 + Duration::from_millis(2200));
        assert_eq!(rate.fps, 26);
        for _ in 0..3 {
            rate.adapt(true, t0 + Duration::from_millis(2300));
        }
        rate.adapt(true, t0 + Duration::from_millis(3300));
        assert_eq!(rate.fps, 17);
        assert_eq!(Rate::new(5, t0).fps, 5);
    }

    #[test]
    fn shield_holds_nest_and_the_last_release_gives_titles_back() {
        let mut s = Shield::default();
        assert_eq!(s.hold(vec![(1, "UEFN Ducky".into())]), vec![1]);
        assert!(s.hold(vec![]).is_empty());
        assert!(s.release().is_empty());
        assert_eq!(s.release(), vec![(1, "UEFN Ducky".to_string())]);
        assert!(s.release().is_empty());
    }

    fn dib(w: i32, h: i32, bpp: u16, compression: u32, rows: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [40u32, w as u32, h as u32] {
            out.extend(v.to_le_bytes());
        }
        out.extend(1u16.to_le_bytes());
        out.extend(bpp.to_le_bytes());
        out.extend(compression.to_le_bytes());
        out.extend([0u8; 20]);
        if compression == 3 {
            out.extend([0u8; 12]);
        }
        for row in rows {
            out.extend(*row);
        }
        out
    }

    #[test]
    fn clipboard_dibs_become_png() {
        // 24 bpp, bottom-up, rows padded to 4 bytes: blue then red on the bottom row.
        let bottom: &[u8] = &[255, 0, 0, 0, 0, 255, 0, 0];
        let top: &[u8] = &[0, 255, 0, 255, 255, 255, 0, 0];
        let (w, h, rgb) = dib_rgb(&dib(2, 2, 24, 0, &[bottom, top])).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgb, vec![0, 255, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0]);
        // 32 bpp bitfields, top-down.
        let (_, _, rgb) = dib_rgb(&dib(1, -1, 32, 3, &[&[1, 2, 3, 0]])).unwrap();
        assert_eq!(rgb, vec![3, 2, 1]);
        assert!(dib_rgb(&dib(1, 1, 8, 0, &[&[0, 0, 0, 0]])).is_none());
        assert!(dib_rgb(&[0; 10]).is_none());
        let png = rgb_png(2, 2, &[0; 12]).unwrap();
        assert_eq!(png_size(&png), Some((2, 2)));
        assert_eq!(png_size(b"not a png"), None);
    }

    #[test]
    fn snips_land_in_the_chat_attachments_with_a_media_url() {
        let data = std::env::temp_dir().join(format!("ducky-snip-{}", std::process::id()));
        assert!(chat_attachments(&data, "../evil").is_none() && chat_attachments(&data, "").is_none());
        let mut out = snip_result(&rgb_png(1, 1, &[1, 2, 3]).unwrap());
        assert_eq!((out["width"].clone(), out["mime"].clone()), (json!(1), json!("image/png")));
        save_snip(&mut out, &data, "");
        assert!(out["name"].as_str().unwrap().starts_with("snip-") && out.get("path").is_none());
        save_snip(&mut out, &data, "abc-123");
        let path = PathBuf::from(out["path"].as_str().unwrap());
        assert!(path.starts_with(data.join("chats").join("projects").join("_no_project").join("conversations").join("abc-123").join("attachments")));
        assert!(path.is_file());
        assert!(out["media_url"].as_str().unwrap().ends_with(&format!("/chat-attachments/abc-123/{}", out["name"].as_str().unwrap())));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_apps_capture_link_carries_the_servers_signature() {
        // The pinned vector of `server` `the_signature_matches_the_backends`.
        assert_eq!(server::media_signature("s3cret", "project-media/art%2Fpic%20one.png"), "27db0706f8d542a4cc232c61565e7ec1");
        let sig = server::media_signature("s3cret", "chat-attachments/abc-123/snip_1_ab.png");
        assert_eq!(snip_url(4199, "abc-123", "snip_1_ab.png", Some("s3cret")), format!("http://127.0.0.1:4199/chat-attachments/~{sig}/abc-123/snip_1_ab.png"));
        assert_eq!(snip_url(4199, "abc-123", "snip_1_ab.png", None), "http://127.0.0.1:4199/chat-attachments/abc-123/snip_1_ab.png");
    }

    #[test]
    fn events_are_objects_or_json_text() {
        assert_eq!(event_of(Some(&json!("{\"type\":\"key\"}")))["type"], "key");
        assert_eq!(event_of(Some(&json!({"type": "text"})))["type"], "text");
        assert_eq!(event_of(None), json!({}));
        assert_eq!(event_of(Some(&json!("not json"))), Value::Null);
    }

    #[test]
    fn a_watched_window_is_brought_forward_when_the_stream_asks() {
        let source = include_str!("capture.rs");
        let events = &source[source.find("fn handle_event(").expect("the events")..];
        let events = &events[..events.find("\n}\n").expect("their end")];
        let arm = &events[events.find("\"raise\" if hwnd != 0 && !screen =>").expect("the raise arm")..];
        assert!(arm[..arm.find('}').expect("its end")].contains("bring_to_front(hwnd)"), "{arm}");
    }

    #[test]
    fn every_method_is_one_the_page_calls() {
        let system = include_str!("../../../ducky_app/frontend/ui_web/web/src/types/panel/api/system.ts");
        let library = include_str!("../../../ducky_app/frontend/ui_web/web/src/types/panel/api/library.ts");
        for name in METHODS {
            assert!(system.contains(name) || library.contains(name), "{name}");
        }
    }
}
