//! Remote View's stream (`/__window_stream?id=<hwnd|desktop|monitor:N>`, Python's
//! `panel_httpd._serve_window_stream`): the viewer's WebRTC signaling and its input. The
//! video itself goes peer to peer; this socket carries the SDP/ICE both ways and the
//! viewer's mouse, keys and text, in order, to the input lane.
//!
//! One viewer at a time ([`remote::Auth::add_viewer`] kicks the others). While it watches
//! a window, that window is pinned on top, so the screen capture always sees it.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};

use crate::{header, local_secret, query_value, remote, respond, secret_protocol_echo, Gate, SECRET_HEADER};

/// The launcher's input lane (`window_input(view, event)`): set once at start.
pub type Input = fn(String, Value);

static INPUT: OnceLock<Input> = OnceLock::new();
/// Session id → the viewer's socket, for [`signal`].
static SESSIONS: LazyLock<Mutex<HashMap<String, TcpStream>>> = LazyLock::new(Mutex::default);
/// A viewer's frame bigger than this closes its stream (signaling and input are small).
const MAX_FRAME: u64 = 1 << 20;

/// Where a viewer's input goes. Until it is set, input is dropped (signaling still works).
pub fn set_input(input: Input) {
    let _ = INPUT.set(input);
}

/// A window id, the whole desktop, or one monitor.
pub(crate) fn valid_view(view: &str) -> bool {
    view == "desktop" || view.starts_with("monitor:") || view.parse::<u64>().is_ok_and(|n| n > 0)
}

/// The websocket handshake, then the viewer's frames until it leaves or is kicked.
pub(crate) fn serve(client: &mut TcpStream, raw: &[u8], auth: &remote::Auth, rust: &Gate) -> io::Result<()> {
    let view = query_value(raw, "id").unwrap_or_default().trim().to_string();
    let key = header(raw, "sec-websocket-key").unwrap_or_default().trim().to_string();
    if !valid_view(&view) || key.is_empty() {
        return respond(client, 400, "text/plain", b"bad request", false);
    }
    let accept = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(format!("{key}258EAFA5-E914-47A3-95CA-C5AB0DC85B11")));
    let echo = secret_protocol_echo(raw);
    client.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{echo}\r\n").as_bytes())?;
    let viewer = auth.add_viewer(client.try_clone()?);
    let hwnd = view.parse::<isize>().unwrap_or(0);
    pin(hwnd, true);
    ask_raise(hwnd, &view, INPUT.get().copied());
    let session = session_id();
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).insert(session.clone(), client.try_clone()?);
    let _ = frames(client, &view, &session, rust);
    auth.forget_viewer(viewer);
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).remove(&session);
    pin(hwnd, false);
    publish(rust, &session, &view, json!({"type": "rtc", "kind": "close"}));
    let _ = client.shutdown(Shutdown::Both);
    Ok(())
}

fn frames(client: &mut TcpStream, view: &str, session: &str, rust: &Gate) -> io::Result<()> {
    loop {
        let (opcode, payload) = read_frame(client)?;
        match opcode {
            0x8 => return Ok(()),
            0x9 => client.write_all(&frame(0x8A, &payload))?,
            0x1 => {
                let Ok(event) = serde_json::from_slice::<Value>(&payload) else { continue };
                if event["type"] == "rtc" {
                    publish(rust, session, view, event);
                } else if let Some(input) = INPUT.get().filter(|_| event.is_object()) {
                    input(view.to_string(), event);
                }
            }
            _ => {}
        }
    }
}

/// `rtc_signal(session_id, payload)`: a text frame to that viewer (a string as is, anything
/// else as JSON). False when there is no such viewer or the send failed.
pub(crate) fn signal(session: &str, payload: &Value) -> bool {
    let sock = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).get(session.trim()).and_then(|s| s.try_clone().ok());
    let text = match payload {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    sock.is_some_and(|mut sock| sock.write_all(&remote::ws_text(text.as_bytes())).is_ok())
}

/// `publish_window_rtc`: the window's page hears the viewer through the Rust backend's
/// event stream.
fn publish(rust: &Gate, session: &str, view: &str, payload: Value) {
    let Some(addr) = rust.now() else { return };
    let body = json!({"type": "window_rtc", "session_id": session, "hwnd": view, "payload": payload}).to_string();
    let Ok(mut sock) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else { return };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
    let head = publish_head(body.len(), local_secret());
    if sock.write_all(head.as_bytes()).and_then(|()| sock.write_all(body.as_bytes())).is_ok() {
        let _ = sock.read_to_end(&mut Vec::new());
    }
}

/// The `/__panel_event` request head: the backend wants the local secret from this PC's callers.
fn publish_head(len: usize, secret: &str) -> String {
    format!("POST /__panel_event HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {len}\r\n{SECRET_HEADER}: {secret}\r\nConnection: close\r\n\r\n")
}

fn session_id() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::getrandom(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One frame from the browser (masked), its payload unmasked. Fragments come as their
/// own frames, as Python's reader gave them.
fn read_frame(sock: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut two = [0u8; 2];
    sock.read_exact(&mut two)?;
    let mut len = u64::from(two[1] & 0x7F);
    if len == 126 {
        let mut ext = [0u8; 2];
        sock.read_exact(&mut ext)?;
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        sock.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext);
    }
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut mask = [0u8; 4];
    if two[1] & 0x80 != 0 {
        sock.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; len as usize];
    sock.read_exact(&mut payload)?;
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i % 4];
    }
    Ok((two[0] & 0x0F, payload))
}

/// One unmasked frame with its first byte (FIN and opcode).
fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = remote::ws_text(payload);
    out[0] = first;
    out
}

/// Once pinned, the watched window is also brought forward, as Python's `set_window_topmost`
/// did, through the launcher's input lane: it raises only a window that isn't Ducky's own, isn't
/// in front already and wasn't raised in the last few seconds.
fn ask_raise(hwnd: isize, view: &str, input: Option<Input>) {
    if let Some(input) = input.filter(|_| hwnd > 0) {
        input(view.to_string(), json!({"type": "raise"}));
    }
}

/// `set_window_topmost`: pin (or unpin) the watched window above all others, never one of
/// Ducky's own.
#[cfg(windows)]
fn pin(hwnd: isize, on: bool) {
    #[link(name = "user32")]
    extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> u32;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    }
    if hwnd <= 0 {
        return;
    }
    let mut pid = 0u32;
    // SAFETY: plain window queries on a handle (a stale one fails), `pid` outlives the call.
    unsafe {
        if IsWindow(hwnd) == 0 || GetWindowThreadProcessId(hwnd, &mut pid) == 0 || pid == std::process::id() {
            return;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, 9); // SW_RESTORE
        }
        // HWND_TOPMOST / HWND_NOTOPMOST; SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE.
        SetWindowPos(hwnd, if on { -1 } else { -2 }, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010);
    }
}

#[cfg(not(windows))]
fn pin(_hwnd: isize, _on: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_is_a_window_the_desktop_or_a_monitor() {
        assert!(valid_view("1234") && valid_view("desktop") && valid_view("monitor:1"));
        assert!(!valid_view("0") && !valid_view("") && !valid_view("-5") && !valid_view("abc"));
    }

    #[test]
    fn a_masked_frame_reads_back_unmasked() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut out = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut inn, _) = listener.accept().unwrap();
        let mask = [1u8, 2, 3, 4];
        let masked: Vec<u8> = b"hi!".iter().enumerate().map(|(i, b)| b ^ mask[i % 4]).collect();
        out.write_all(&[0x81, 0x83]).unwrap();
        out.write_all(&mask).unwrap();
        out.write_all(&masked).unwrap();
        assert_eq!(read_frame(&mut inn).unwrap(), (0x1, b"hi!".to_vec()));
        assert_eq!(frame(0x8A, b"p"), vec![0x8A, 1, b'p']);
    }

    static ASKED: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

    fn record(view: String, event: Value) {
        ASKED.lock().unwrap_or_else(|e| e.into_inner()).push((view, event));
    }

    #[test]
    fn a_pinned_window_is_brought_forward() {
        ask_raise(4242, "4242", Some(record as Input));
        // The desktop, a monitor, or no launcher lane yet: nothing to raise.
        ask_raise(0, "desktop", Some(record as Input));
        ask_raise(4242, "4242", None);
        let asked = ASKED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(asked, vec![("4242".to_string(), json!({"type": "raise"}))]);
        let source = include_str!("window_stream.rs");
        let serve = &source[source.find("pub(crate) fn serve(").expect("serve")..];
        assert!(serve.contains("pin(hwnd, true);\n    ask_raise(hwnd, &view, INPUT.get().copied());"), "the stream asks once it pins");
    }

    #[test]
    fn a_published_event_carries_the_local_secret() {
        let head = publish_head(12, "ab12");
        assert!(crate::carries_secret(head.as_bytes(), "ab12"), "{head}");
        assert!(head.starts_with("POST /__panel_event HTTP/1.1\r\n") && head.ends_with("\r\n\r\n"));
    }
}
