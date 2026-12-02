//! A sandbox program's windows and their pictures (`backend/sandbox/capture.py`), and the PNG
//! a picture is saved as in the chat (`save_chat_screenshot`).
//!
//! Windows: `PrintWindow` draws the window into memory even when it is covered; a window that
//! draws nothing that way (some GPU apps) is copied off the screen inside its DWM frame.
//! Nothing is raised, focused or moved.
//!
//! ponytail: other systems list no windows (Linux needs X11/XComposite, macOS
//! CGWindowList); a capture there says the program shows no window.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::api::Api;

/// One visible top-level window.
#[derive(Debug, Clone)]
pub struct Window {
    pub hwnd: i64,
    pub pid: i64,
    pub title: String,
    pub rect: (i32, i32, i32, i32),
}

impl Window {
    pub fn row(&self) -> Value {
        let (left, top, right, bottom) = self.rect;
        json!({"hwnd": self.hwnd, "pid": self.pid, "title": self.title, "rect": {"left": left, "top": top, "right": right, "bottom": bottom}})
    }
}

/// RGB pixels, top row first.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// A PNG of `picture` (8-bit RGB, no filtering).
pub fn png(picture: &Picture) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc.sum().to_be_bytes());
    }
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&picture.width.to_be_bytes());
    header.extend_from_slice(&picture.height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let row = picture.width as usize * 3;
    let mut zipped = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for line in picture.rgb.chunks(row.max(1)) {
        let _ = zipped.write_all(&[0]);
        let _ = zipped.write_all(line);
    }
    let data = zipped.finish().unwrap_or_default();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &data);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// `model_picture.MODEL_SIDE` / `MAX_BYTES`: what a tool sends the model.
pub const MODEL_SIDE: u32 = 1280;
pub const MODEL_MAX_BYTES: usize = 3_500_000;

/// One of [`png`]'s own files read back (8-bit RGB, filter 0 rows); None for any other PNG.
pub fn read_own_png(bytes: &[u8]) -> Option<Picture> {
    use std::io::Read;
    let mut at = 8;
    let (mut width, mut height, mut data) = (0u32, 0u32, Vec::new());
    if bytes.get(..8)? != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    while at + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[at..at + 4].try_into().ok()?) as usize;
        let kind = &bytes[at + 4..at + 8];
        let body = bytes.get(at + 8..at + 8 + len)?;
        match kind {
            b"IHDR" if body.len() == 13 && body[8..] == [8, 2, 0, 0, 0] => {
                width = u32::from_be_bytes(body[0..4].try_into().ok()?);
                height = u32::from_be_bytes(body[4..8].try_into().ok()?);
            }
            b"IHDR" => return None,
            b"IDAT" => data.extend_from_slice(body),
            _ => {}
        }
        at += 12 + len;
    }
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&data[..]).read_to_end(&mut raw).ok()?;
    let row = width as usize * 3;
    if width == 0 || raw.len() != (row + 1) * height as usize {
        return None;
    }
    let mut rgb = Vec::with_capacity(row * height as usize);
    for line in raw.chunks(row + 1) {
        if line[0] != 0 {
            return None;
        }
        rgb.extend_from_slice(&line[1..]);
    }
    Some(Picture { width, height, rgb })
}

/// `picture` scaled down (area average) so its longer side is at most `side`.
pub fn shrink(picture: &Picture, side: u32) -> Picture {
    let longer = picture.width.max(picture.height);
    if longer <= side || side == 0 {
        return Picture { width: picture.width, height: picture.height, rgb: picture.rgb.clone() };
    }
    let scale = f64::from(longer) / f64::from(side);
    let width = ((f64::from(picture.width) / scale).round() as u32).max(1);
    let height = ((f64::from(picture.height) / scale).round() as u32).max(1);
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        let (y0, y1) = ((f64::from(y) * scale) as u32, (((f64::from(y + 1) * scale) as u32).min(picture.height)).max((f64::from(y) * scale) as u32 + 1));
        for x in 0..width {
            let (x0, x1) = ((f64::from(x) * scale) as u32, (((f64::from(x + 1) * scale) as u32).min(picture.width)).max((f64::from(x) * scale) as u32 + 1));
            let mut sum = [0u64; 3];
            let mut n = 0u64;
            for sy in y0..y1.min(picture.height) {
                for sx in x0..x1.min(picture.width) {
                    let at = (sy as usize * picture.width as usize + sx as usize) * 3;
                    for (c, total) in sum.iter_mut().enumerate() {
                        *total += u64::from(picture.rgb[at + c]);
                    }
                    n += 1;
                }
            }
            rgb.extend(sum.iter().map(|total| (total / n.max(1)) as u8));
        }
    }
    Picture { width, height, rgb }
}

/// `model_picture`: an MCP image of a saved picture, scaled to [`MODEL_SIDE`] when it is
/// bigger. None when it can't be read or is still over [`MODEL_MAX_BYTES`].
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn model_picture(path: &std::path::Path) -> Option<Value> {
    use base64::Engine;
    let raw = std::fs::read(path).ok()?;
    let bytes = match read_own_png(&raw) {
        Some(picture) if picture.width.max(picture.height) > MODEL_SIDE => png(&shrink(&picture, MODEL_SIDE)),
        _ => raw,
    };
    (bytes.len() <= MODEL_MAX_BYTES).then(|| json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(&bytes), "mimeType": "image/png"}))
}

/// The chat's attachments folder (the one list's, where every chat lives now).
fn attachments(api: &Api, conv_id: &str) -> PathBuf {
    api.repos.data_dir().join("chats").join("projects").join(crate::store::plans::ONE_LIST_PROJECT).join("conversations").join(conv_id).join("attachments")
}

/// The file name `save_chat_screenshot` gives a picture.
pub fn picture_name(prefix: &str, now_s: i64, hex8: &str) -> String {
    let safe: String = regex::Regex::new(r"[^A-Za-z0-9_-]+").map(|re| re.replace_all(prefix.trim(), "_").into_owned()).unwrap_or_default().chars().take(40).collect();
    format!("{}_{now_s}_{hex8}.png", if safe.is_empty() { "capture" } else { &safe })
}

/// Save PNG bytes in the chat's attachments (`save_chat_screenshot`).
pub async fn save_png(api: &Arc<Api>, conv_id: &str, prefix: &str, raw: Vec<u8>) -> Value {
    if raw.is_empty() {
        return json!({"ok": false, "error": "Screenshot was empty."});
    }
    let folder = attachments(api, conv_id);
    let name = picture_name(prefix, super::paths::now() as i64, &crate::api::uuid4().replace('-', "")[..8]);
    let path = folder.join(&name);
    let (at, bytes) = (path.clone(), raw.len());
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let wrote = tokio::task::spawn_blocking(move || std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&at, raw))).await;
    if let Err(error) = wrote.map_err(|e| e.to_string()).and_then(|done| done.map_err(|e| e.to_string())) {
        return json!({"ok": false, "error": error});
    }
    let path_text = path.to_string_lossy().into_owned();
    json!({
        "ok": true, "path": path_text, "filename": name, "conv_id": conv_id, "media_url": super::attachment_url(conv_id, &path_text),
        "bytes": bytes, "format": "png", "capture_path": path_text,
    })
}

/// Visible top-level windows of `pids`, at least 40×40. Call from `spawn_blocking`.
pub fn windows_of(pids: &[i64]) -> Vec<Window> {
    #[cfg(windows)]
    {
        win::windows_of(pids)
    }
    #[cfg(not(windows))]
    {
        let _ = pids;
        Vec::new()
    }
}

/// A picture of `hwnd`. Call from `spawn_blocking`.
pub fn capture(hwnd: i64) -> Result<Picture, String> {
    #[cfg(windows)]
    {
        win::capture(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err("It shows no window right now.".into())
    }
}

#[cfg(windows)]
#[allow(non_snake_case, clippy::upper_case_acronyms)]
mod win {
    use std::ffi::c_void;

    use super::{Picture, Window};

    type Hwnd = *mut c_void;
    type Hdc = *mut c_void;
    type Hgdi = *mut c_void;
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

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(each: Option<EnumProc>, param: isize) -> i32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn IsWindow(hwnd: Hwnd) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, len: i32) -> i32;
        fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn PrintWindow(hwnd: Hwnd, hdc: Hdc, flags: u32) -> i32;
        fn GetDC(hwnd: Hwnd) -> Hdc;
        fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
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

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(hwnd: Hwnd, attribute: u32, value: *mut c_void, size: u32) -> i32;
    }

    const PW_RENDERFULLCONTENT: u32 = 2;
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const SRCCOPY_CAPTUREBLT: u32 = 0x00CC_0020 | 0x4000_0000;

    struct Found {
        pids: Vec<u32>,
        out: Vec<Window>,
    }

    unsafe extern "system" fn each(hwnd: Hwnd, param: isize) -> i32 {
        // SAFETY: `param` is the `&mut Found` `windows_of` passed, alive for the whole enumeration.
        let found = unsafe { &mut *(param as *mut Found) };
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if !found.pids.contains(&pid) {
                return 1;
            }
            let mut rect = Rect::default();
            if GetWindowRect(hwnd, &mut rect) == 0 || rect.right - rect.left < 40 || rect.bottom - rect.top < 40 {
                return 1;
            }
            let mut buf = [0u16; 512];
            let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
            let title: String = String::from_utf16_lossy(&buf[..len]).chars().take(200).collect();
            found.out.push(Window { hwnd: hwnd as i64, pid: i64::from(pid), title, rect: (rect.left, rect.top, rect.right, rect.bottom) });
        }
        1
    }

    pub fn windows_of(pids: &[i64]) -> Vec<Window> {
        let mut found = Found { pids: pids.iter().filter_map(|pid| u32::try_from(*pid).ok()).collect(), out: Vec::new() };
        if found.pids.is_empty() {
            return Vec::new();
        }
        // SAFETY: the callback only reads window facts and writes into `found`, which outlives the call.
        unsafe { EnumWindows(Some(each), &mut found as *mut Found as isize) };
        found.out
    }

    /// BGRA pixels of `bitmap` (top-down), `width`×`height`.
    unsafe fn bits(hdc: Hdc, bitmap: Hgdi, width: i32, height: i32) -> Option<Vec<u8>> {
        let mut info = BitmapInfo { size: 40, width, height: -height, planes: 1, bit_count: 32, compression: 0, size_image: 0, x_ppm: 0, y_ppm: 0, clr_used: 0, clr_important: 0, colors: [0] };
        let mut out = vec![0u8; width as usize * height as usize * 4];
        // SAFETY: `out` holds exactly width*height 32-bit pixels, as `info` asks for.
        let lines = unsafe { GetDIBits(hdc, bitmap, 0, height as u32, out.as_mut_ptr().cast(), &mut info, 0) };
        (lines == height).then_some(out)
    }

    /// `draw` paints into a memory bitmap of `width`×`height`; its BGRA pixels.
    fn painted(width: i32, height: i32, draw: impl FnOnce(Hdc) -> bool) -> Option<Vec<u8>> {
        // SAFETY: every handle made here is released before return.
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let memory = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let old = SelectObject(memory, bitmap);
            let out = if draw(memory) { bits(memory, bitmap, width, height) } else { None };
            SelectObject(memory, old);
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(std::ptr::null_mut(), screen);
            out
        }
    }

    fn rgb(bgra: &[u8]) -> Vec<u8> {
        bgra.as_chunks::<4>().0.iter().flat_map(|px| [px[2], px[1], px[0]]).collect()
    }

    pub fn capture(hwnd: i64) -> Result<Picture, String> {
        let handle = hwnd as Hwnd;
        let mut rect = Rect::default();
        // SAFETY: plain queries on a window handle; a stale handle just fails.
        if unsafe { IsWindow(handle) == 0 || GetWindowRect(handle, &mut rect) == 0 } {
            return Err("It shows no window right now.".into());
        }
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if width <= 0 || height <= 0 {
            return Err("That window has no size on screen (minimized?).".into());
        }
        let mut frame = rect;
        // SAFETY: `frame` is a RECT, the size the attribute writes.
        let framed = unsafe { DwmGetWindowAttribute(handle, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut frame as *mut Rect).cast(), 16) } == 0;
        if !framed || frame.right <= frame.left || frame.bottom <= frame.top {
            frame = rect;
        }
        // SAFETY: PrintWindow draws into the memory DC `painted` made.
        let printed = painted(width, height, |hdc| unsafe { PrintWindow(handle, hdc, PW_RENDERFULLCONTENT) != 0 });
        let blank = |px: &Vec<u8>| px.as_chunks::<4>().0.iter().all(|p| p[..3] == px[..3]);
        let (fw, fh) = (frame.right - frame.left, frame.bottom - frame.top);
        match printed.filter(|px| !blank(px)) {
            Some(px) => {
                // Crop to the visible frame (the invisible resize borders go).
                let (dx, dy) = ((frame.left - rect.left).clamp(0, width - 1), (frame.top - rect.top).clamp(0, height - 1));
                let (cw, ch) = (fw.min(width - dx), fh.min(height - dy));
                let mut out = Vec::with_capacity(cw as usize * ch as usize * 4);
                for y in dy..dy + ch {
                    let at = (y as usize * width as usize + dx as usize) * 4;
                    out.extend_from_slice(&px[at..at + cw as usize * 4]);
                }
                Ok(Picture { width: cw as u32, height: ch as u32, rgb: rgb(&out) })
            }
            None => {
                // SAFETY: a copy off the screen DC into the memory DC `painted` made.
                let grabbed = painted(fw, fh, |hdc| unsafe {
                    let screen = GetDC(std::ptr::null_mut());
                    let done = BitBlt(hdc, 0, 0, fw, fh, screen, frame.left, frame.top, SRCCOPY_CAPTUREBLT) != 0;
                    ReleaseDC(std::ptr::null_mut(), screen);
                    done
                });
                let px = grabbed.ok_or("The window could not be captured.")?;
                Ok(Picture { width: fw as u32, height: fh as u32, rgb: rgb(&px) })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_png_has_its_signature_size_and_checksums() {
        let out = png(&Picture { width: 2, height: 1, rgb: vec![255, 0, 0, 0, 255, 0] });
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&out[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(out[16..20].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(out[20..24].try_into().unwrap()), 1);
        let mut crc = flate2::Crc::new();
        crc.update(&out[12..29]);
        assert_eq!(u32::from_be_bytes(out[29..33].try_into().unwrap()), crc.sum());
        assert!(out.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
    }

    #[test]
    fn a_saved_picture_reads_back_and_shrinks_for_the_model() {
        let rgb: Vec<u8> = (0..4 * 2).flat_map(|i| [i as u8 * 10, 0, 255]).collect();
        let picture = super::Picture { width: 4, height: 2, rgb: rgb.clone() };
        let back = super::read_own_png(&super::png(&picture)).expect("our own png");
        assert_eq!((back.width, back.height, back.rgb), (4, 2, rgb));
        let small = super::shrink(&picture, 2);
        assert_eq!((small.width, small.height), (2, 1));
        assert_eq!(&small.rgb[..3], &[25, 0, 255]);
        assert!(super::read_own_png(b"not a png").is_none());
        let big = super::Picture { width: 3000, height: 1500, rgb: vec![7; 3000 * 1500 * 3] };
        let model = super::shrink(&big, super::MODEL_SIDE);
        assert_eq!((model.width, model.height), (1280, 640));
        assert!(model.rgb.iter().all(|&c| c == 7));
    }

    #[test]
    fn picture_names_are_plain() {
        assert_eq!(picture_name("sandbox window!", 12, "abcd1234"), "sandbox_window__12_abcd1234.png");
        assert_eq!(picture_name("", 1, "x"), "capture_1_x.png");
    }

    #[test]
    fn no_pid_has_no_window() {
        assert!(windows_of(&[]).is_empty());
    }
}
