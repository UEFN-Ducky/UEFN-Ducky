//! The glow around the monitor while an agent has the person's screen or mouse (the backend's
//! `screen_glow` event, `tools/panel/takeover.rs`): four strips along the monitor's edges and a
//! small sign at the top that says what is going on.
//!
//! Every click goes through them, they never take the keyboard, and screenshots and recordings
//! leave them out, so an agent never sees its own glow. Each holder names itself and says how
//! long; a holder that stops saying it is forgotten, so no glow is ever left behind. A child of
//! `ui`, on its thread.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::core::{w, BOOL};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::spotlight::Canvas;

/// How far the glow reaches in from the edge at 100 %.
pub(super) const REACH: f64 = 30.0;
const TICK_MS: u32 = 40;
const TIMER: usize = 1;
/// One breath, from bright to soft and back.
const BREATH: Duration = Duration::from_millis(2600);
const SOFTEST: f64 = 0.62;
const SIGN_TEXT: [u8; 3] = [240, 242, 246];
const SIGN_BG: [u8; 3] = [28, 31, 38];
const SIGN_EDGE: [u8; 3] = [76, 141, 255];

// ------------------------------------------------------------------ who holds it

struct Holder {
    by: String,
    until: Instant,
    hwnd: isize,
    text: String,
}

/// Take in one event: `ms` 0 lets go. True when somebody holds the glow after it.
fn note(holders: &mut Vec<Holder>, data: &Value, now: Instant) -> bool {
    let by = data["by"].as_str().unwrap_or_default();
    holders.retain(|h| h.by != by && h.until > now);
    let ms = data["ms"].as_u64().unwrap_or(0).min(120_000);
    if ms > 0 {
        holders.push(Holder {
            by: by.into(),
            until: now + Duration::from_millis(ms),
            hwnd: data["hwnd"].as_i64().unwrap_or(0) as isize,
            text: data["text"].as_str().unwrap_or_default().chars().take(60).collect(),
        });
    }
    !holders.is_empty()
}

// ------------------------------------------------------------------ shapes

/// The four strips (x, y, w, h) along the inside of `screen` (left, top, right, bottom).
fn strips(screen: [i32; 4], reach: i32) -> [[i32; 4]; 4] {
    let [l, t, r, b] = screen;
    let (w, h) = (r - l, b - t);
    let reach = reach.min(w / 2).min(h / 2).max(1);
    let inner = (h - 2 * reach).max(1);
    [[l, t, w, reach], [l, b - reach, w, reach], [l, t + reach, reach, inner], [r - reach, t + reach, reach, inner]]
}

/// How bright the glow is now: a slow breath.
fn breath(elapsed: Duration, still: bool) -> u8 {
    let part = elapsed.as_secs_f64() / BREATH.as_secs_f64();
    let wave = if still { 1.0 } else { 0.5 + 0.5 * (part * std::f64::consts::TAU).cos() };
    (255.0 * (SOFTEST + (1.0 - SOFTEST) * wave)).round() as u8
}

// ------------------------------------------------------------------ the windows

struct Live {
    windows: Vec<HWND>,
    screen: [i32; 4],
    text: String,
    started: Instant,
    still: bool,
    ticks: u32,
}

thread_local! {
    static HOLDERS: RefCell<Vec<Holder>> = const { RefCell::new(Vec::new()) };
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

/// The backend's `screen_glow` event. `main`: Ducky's own window, for an event that names none.
pub(super) fn hear(data: &Value, main: HWND) {
    HOLDERS.with(|h| note(&mut h.borrow_mut(), data, Instant::now()));
    settle(main);
}

/// Put up, move or take down the glow, as the holders say now.
fn settle(main: HWND) {
    let now = Instant::now();
    let wanted = HOLDERS.with(|h| {
        let mut holders = h.borrow_mut();
        holders.retain(|h| h.until > now);
        holders.last().map(|h| (h.hwnd, h.text.clone()))
    });
    let Some((hwnd, text)) = wanted else { return close() };
    let Some((screen, scale)) = monitor_of(if hwnd != 0 { HWND(hwnd as _) } else { front_or(main) }) else { return close() };
    if LIVE.with(|l| l.borrow().as_ref().is_some_and(|live| live.screen == screen && live.text == text)) {
        return;
    }
    close();
    open(screen, scale, text);
}

/// One of Ducky's windows when it is in front (a popped-out one glows on its own monitor).
fn front_or(main: HWND) -> HWND {
    let front = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(front, Some(&mut pid)) };
    if pid == std::process::id() && !front.is_invalid() { front } else { main }
}

fn monitor_of(hwnd: HWND) -> Option<([i32; 4], f64)> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let r = info.rcMonitor;
        Some(([r.left, r.top, r.right, r.bottom], f64::from(dx.max(96)) / 96.0))
    }
}

/// Windows' "Animation effects" is off: the glow stands still.
fn stands_still() -> bool {
    let mut on = BOOL(1);
    let asked = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&mut on as *mut BOOL).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
    asked.is_ok() && !on.as_bool()
}

fn close() {
    let Some(live) = LIVE.with(|l| l.borrow_mut().take()) else { return };
    for hwnd in live.windows {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER);
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn open(screen: [i32; 4], scale: f64, text: String) {
    let still = stands_still();
    let first = breath(Duration::ZERO, still);
    let reach = (REACH * scale).round() as i32;
    let mut windows = Vec::new();
    for strip in strips(screen, reach) {
        let (x, y) = (strip[0] - screen[0], strip[1] - screen[1]);
        let whole = (screen[2] - screen[0], screen[3] - screen[1]);
        windows.extend(layered(strip, first, |canvas, _| canvas.edge_glow(whole, (x, y), scale)));
    }
    if !text.is_empty() {
        windows.extend(sign(screen, scale, &text, first));
    }
    let Some(timer) = windows.first().copied() else { return };
    unsafe { SetTimer(Some(timer), TIMER, TICK_MS, None) };
    LIVE.with(|l| *l.borrow_mut() = Some(Live { windows, screen, text, started: Instant::now(), still, ticks: 0 }));
}

fn tick() {
    let Some((windows, bright, raise)) = LIVE.with(|l| {
        l.borrow_mut().as_mut().map(|live| {
            live.ticks = live.ticks.wrapping_add(1);
            (live.windows.clone(), breath(live.started.elapsed(), live.still), live.ticks.is_multiple_of(25))
        })
    }) else {
        return;
    };
    for hwnd in windows {
        brightness(hwnd, bright);
        if raise {
            unsafe {
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            }
        }
    }
    let now = Instant::now();
    if HOLDERS.with(|h| h.borrow().iter().any(|h| h.until <= now)) {
        settle(super::with(|u| u.main).flatten().unwrap_or_default());
    }
}

unsafe extern "system" fn glow_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == TIMER => {
            tick();
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn blend(alpha: u8) -> BLENDFUNCTION {
    BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 }
}

/// The picture stays, only how bright it is changes.
fn brightness(hwnd: HWND, alpha: u8) {
    let blend = blend(alpha);
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&blend as *const BLENDFUNCTION), ULW_ALPHA);
    }
}

/// A click-through window at `at` (x, y, w, h) with what `draw` paints; None when Windows gives none.
fn layered(at: [i32; 4], alpha: u8, draw: impl FnOnce(&mut Canvas, HDC)) -> Option<HWND> {
    let [x, y, w, h] = at;
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let class = w!("DuckyScreenGlow");
        let wc = WNDCLASSW { lpfnWndProc: Some(glow_proc), hInstance: instance, lpszClassName: class, ..Default::default() };
        // A second registration fails harmlessly: the class is there.
        RegisterClassW(&wc);
        let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(ex, class, w!("Ducky glow"), WS_POPUP, x, y, w, h, None, None, Some(instance), None).ok()?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let screen_dc = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen_dc));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let mut shown = false;
        if let Ok(bmp) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let old = SelectObject(dc, bmp.into());
                let px = std::slice::from_raw_parts_mut(bits.cast::<u8>(), w as usize * h as usize * 4);
                draw(&mut Canvas { w, h, px }, dc);
                let (pos, size, src, blend) = (POINT { x, y }, SIZE { cx: w, cy: h }, POINT::default(), blend(alpha));
                shown = UpdateLayeredWindow(hwnd, Some(screen_dc), Some(&pos), Some(&size), Some(dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA).is_ok();
                SelectObject(dc, old);
            }
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen_dc);
        if !shown {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some(hwnd)
    }
}

/// The sign at the top middle: a dot and the words.
fn sign(screen: [i32; 4], s: f64, text: &str, alpha: u8) -> Option<HWND> {
    let px = |v: f64| (v * s).round() as i32;
    let mut words: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let font = CreateFontW(-px(13.0), 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
        let screen_dc = GetDC(None);
        let old = SelectObject(screen_dc, font.into());
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(screen_dc, &words, &mut size);
        SelectObject(screen_dc, old);
        ReleaseDC(None, screen_dc);
        let (pad, dot, gap) = (px(14.0), px(8.0), px(8.0));
        let (w, h) = (pad + dot + gap + size.cx + pad, size.cy + px(14.0));
        let at = [(screen[0] + screen[2] - w) / 2, screen[1] + px(12.0), w, h];
        let made = layered(at, alpha, |canvas, dc| {
            let round = f64::from(h) / 2.0;
            canvas.rounded([0, 0, w, h], round, SIGN_BG, Some((SIGN_EDGE, 1.5 * s)));
            canvas.dot([pad, (h - dot) / 2, dot, dot], SIGN_EDGE);
            let old = SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(u32::from(SIGN_TEXT[0]) | (u32::from(SIGN_TEXT[1]) << 8) | (u32::from(SIGN_TEXT[2]) << 16)));
            let left = pad + dot + gap;
            let mut r = RECT { left, top: 0, right: left + size.cx + 2, bottom: h };
            DrawTextW(dc, &mut words, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            let _ = GdiFlush();
            SelectObject(dc, old);
            canvas.opaque([0, 0, w, h], round);
        });
        let _ = DeleteObject(font.into());
        made
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_strips_run_along_the_edges_and_never_overlap() {
        let all = strips([1920, 0, 4480, 1440], 30);
        assert_eq!(all, [[1920, 0, 2560, 30], [1920, 1410, 2560, 30], [1920, 30, 30, 1380], [4450, 30, 30, 1380]]);
        let area: i32 = all.iter().map(|s| s[2] * s[3]).sum();
        assert_eq!(area, 2560 * 1440 - 2500 * 1380, "the frame and nothing twice");
        // A monitor left of the first one, and one smaller than the glow.
        assert_eq!(strips([-1920, -200, 0, 880], 30)[0], [-1920, -200, 1920, 30]);
        assert!(strips([0, 0, 20, 20], 30).iter().all(|s| s[2] > 0 && s[3] > 0));
    }

    #[test]
    fn it_breathes_between_soft_and_full_or_stands_still() {
        assert_eq!(breath(Duration::ZERO, false), 255);
        assert_eq!(breath(BREATH / 2, false), (255.0 * SOFTEST).round() as u8);
        assert_eq!(breath(BREATH / 2, true), 255);
    }

    #[test]
    fn a_holder_lets_go_or_is_forgotten() {
        let (mut holders, now) = (Vec::new(), Instant::now());
        assert!(note(&mut holders, &json!({"by": "page", "ms": 10_000, "text": "Showing"}), now));
        assert!(note(&mut holders, &json!({"by": "mouse", "ms": 3_000, "hwnd": 7, "text": "Mouse"}), now));
        assert_eq!((holders.len(), holders.last().unwrap().hwnd), (2, 7), "the newest is the one drawn");
        assert!(note(&mut holders, &json!({"by": "page", "ms": 10_000}), now), "said again is still one holder");
        assert_eq!(holders.len(), 2);
        assert!(note(&mut holders, &json!({"by": "page", "ms": 0}), now), "the mouse still has it");
        assert!(!note(&mut holders, &json!({"by": "page", "ms": 0}), now + Duration::from_secs(4)), "and is forgotten when its time is up");
    }
}
