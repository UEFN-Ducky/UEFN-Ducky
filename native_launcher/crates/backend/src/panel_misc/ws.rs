//! A terminal's loopback WebSocket (`frontend/ui_web/terminal/ws_util.py` and `bridge.py`):
//! the tab's xterm connects to `ws://127.0.0.1:{port}`, gets the kept history and the
//! session's status, types into the shell, and gets its output paced by [`Pacer`]. A tab
//! that remounts reconnects; the newest client replaces the one before.
//!
//! ponytail: the framing copies `verse_editor::lsp`'s private `frame`/`send`; one shared
//! module when a third WebSocket appears.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;
use tokio::task::AbortHandle;

use super::pacer::{Frame, Pacer};
use crate::terminals::session::Session;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// A frame or request head bigger than this is no terminal tab's.
const FRAME_MAX: u64 = 16 * 1024 * 1024;
/// How often the output task looks without a wake (the session's wake can be missed
/// between two reads).
const POLL: Duration = Duration::from_millis(100);

/// `ws_accept_key`.
pub fn accept_key(key: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha1::digest(format!("{key}{WS_GUID}")))
}

/// `websocket_upgrade_response`.
pub fn upgrade_response(key: &str) -> String {
    format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", accept_key(key))
}

/// `_send_ws`'s frame: one unmasked frame (0x81 text, 0x82 binary, 0x8A pong).
pub fn encode(first: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    match data.len() {
        short @ 0..126 => out.push(short as u8),
        medium @ 126..65536 => {
            out.push(126);
            out.extend((medium as u16).to_be_bytes());
        }
        long => {
            out.push(127);
            out.extend((long as u64).to_be_bytes());
        }
    }
    out.extend(data);
    out
}

/// `send_ws_json`'s frame (UTF-8, not ASCII-escaped).
pub fn json_frame(payload: &Value) -> Vec<u8> {
    encode(0x81, payload.to_string().as_bytes())
}

/// `parse_ws_frame_ex`: `(opcode, payload unmasked)`.
async fn read_frame(from: &mut (impl AsyncRead + Unpin)) -> std::io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    from.read_exact(&mut head).await?;
    let length = match head[1] & 0x7F {
        126 => u64::from(from.read_u16().await?),
        127 => from.read_u64().await?,
        short => u64::from(short),
    };
    if length > FRAME_MAX {
        return Err(std::io::Error::other("frame too big"));
    }
    let mut mask = [0u8; 4];
    if head[1] & 0x80 != 0 {
        from.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; length as usize];
    from.read_exact(&mut payload).await?;
    for (at, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[at % 4];
    }
    Ok((head[0] & 0x0F, payload))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What the bridge's tasks share.
struct Shared {
    session: Arc<Session>,
    pacer: Mutex<Pacer>,
    /// The connected tab's end, once its handshake is done. Held while sending: frames
    /// reach the socket in order.
    client: tokio::sync::Mutex<Option<OwnedWriteHalf>>,
    /// The connected tab's reader: a newer tab ends it.
    reader: Mutex<Option<AbortHandle>>,
    started: Instant,
}

impl Shared {
    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Send JSON frames to the tab; a failed send drops it (`push_*`).
    async fn send(&self, payloads: &[Value]) {
        let mut client = self.client.lock().await;
        let Some(tab) = client.as_mut() else { return };
        for payload in payloads {
            if tab.write_all(&json_frame(payload)).await.is_err() {
                *client = None;
                return;
            }
        }
    }

    async fn send_frames(&self, frames: Vec<Frame>) {
        let payloads: Vec<Value> = frames.into_iter().map(payload).collect();
        if !payloads.is_empty() {
            self.send(&payloads).await;
        }
    }

    /// `_session_status` fields, without `ws_url` (the tab knows it).
    fn status(&self) -> Map<String, Value> {
        let mut status = self.session.to_dict().as_object().cloned().unwrap_or_default();
        status.shift_remove("ws_url");
        status
    }
}

fn payload(frame: Frame) -> Value {
    match frame {
        Frame::Output(data) => json!({"type": "output", "data": data}),
        Frame::Status(fields) => {
            let mut out = json!({"type": "status"});
            if let (Some(out), Value::Object(fields)) = (out.as_object_mut(), fields) {
                out.extend(fields);
            }
            out
        }
    }
}

/// `TerminalBridge` for one session. Dropping it (or [`Bridge::stop`]) closes the port and
/// the tab.
pub struct Bridge {
    pub port: u16,
    shared: Arc<Shared>,
    tasks: Vec<AbortHandle>,
}

impl Bridge {
    /// Listen on a free loopback port; `visible` is whether a window shows the tab now.
    pub async fn start(session: Arc<Session>, visible: bool) -> std::io::Result<Bridge> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let mut pacer = Pacer::default();
        let _ = pacer.set_visible(visible, 0.0, String::new);
        let shared = Arc::new(Shared { session, pacer: Mutex::new(pacer), client: tokio::sync::Mutex::new(None), reader: Mutex::new(None), started: Instant::now() });
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&shared))).abort_handle();
        let output = tokio::spawn(output_loop(Arc::clone(&shared))).abort_handle();
        Ok(Bridge { port, shared, tasks: vec![accept, output] })
    }

    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    /// `pacer.set_visible`: a tab shown again after missed output gets the reset and replay.
    pub async fn set_visible(&self, visible: bool) {
        let shared = &self.shared;
        let frames = lock(&shared.pacer).set_visible(visible, shared.now(), || shared.session.tail(usize::MAX));
        shared.send_frames(frames).await;
    }

    /// `push_status`.
    pub async fn push_status(&self, status: &Value) {
        self.shared.send_frames(vec![Frame::Status(status.clone())]).await;
    }

    pub fn stop(&self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some(reader) = lock(&self.shared.reader).take() {
            reader.abort();
        }
        if let Ok(mut client) = self.shared.client.try_lock() {
            *client = None;
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `_accept_loop`: each tab that connects replaces the one before.
async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    while let Ok((socket, _)) = listener.accept().await {
        let task = tokio::spawn(client_loop(socket, Arc::clone(&shared))).abort_handle();
        if let Some(before) = lock(&shared.reader).replace(task) {
            before.abort();
        }
    }
}

/// `_client_loop`: handshake, history, status, then the tab's input until it leaves.
async fn client_loop(socket: tokio::net::TcpStream, shared: Arc<Shared>) {
    let me = socket.peer_addr().ok();
    let (read, mut write) = socket.into_split();
    let mut read = BufReader::new(read);
    let (mut key, mut head, mut protocol) = (String::new(), 0, None);
    loop {
        let mut line = Vec::new();
        match read.read_until(b'\n', &mut line).await {
            Ok(count) if count > 0 && (head as u64) < FRAME_MAX => head += count,
            _ => return,
        }
        let line = String::from_utf8_lossy(&line);
        if line.trim().is_empty() {
            break;
        }
        if let Some((_, value)) = line.split_once(':').filter(|(name, _)| name.trim().eq_ignore_ascii_case("sec-websocket-key")) {
            key = value.trim().to_string();
        }
        protocol = crate::offered_secret_protocol(&line).or(protocol);
    }
    // A tab without the local secret gets a 401, never the shell (any local process could drive it).
    let (answer, refused) = match crate::api::router::socket_answer(upgrade_response(&key), protocol.as_deref()) {
        Ok(answer) => (answer, false),
        Err(answer) => (answer, true),
    };
    if write.write_all(answer.as_bytes()).await.is_err() || refused {
        return;
    }
    {
        // Attach under the client lock: no paced frame goes between the history and the status.
        let mut client = shared.client.lock().await;
        let replay = shared.session.tail(usize::MAX);
        let status = shared.status();
        let mut first = Vec::new();
        if !replay.is_empty() {
            first.push(json!({"type": "output", "data": replay}));
        }
        lock(&shared.pacer).drop_pending();
        let alive = status.get("alive").and_then(Value::as_bool).unwrap_or(true);
        let code = status.get("exit_code").cloned().unwrap_or(Value::Null);
        let mut frame = json!({"type": "status"});
        if let Some(frame) = frame.as_object_mut() {
            frame.extend(status);
        }
        first.push(frame);
        if !code.is_null() && !alive {
            first.push(json!({"type": "exit", "code": code}));
        }
        for payload in &first {
            if write.write_all(&json_frame(payload)).await.is_err() {
                return;
            }
        }
        *client = Some(write);
    }
    while let Ok((opcode, data)) = read_frame(&mut read).await {
        if opcode == 8 {
            break;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&data) else { continue };
        if message["type"] == "input" {
            let text = message["data"].as_str().unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            if !shared.session.is_alive() {
                // `_user_write` on an ended shell: the tab hears it ended.
                let status = shared.status();
                shared.send(&[json!({"type": "status", "alive": false, "exit_code": status.get("exit_code")})]).await;
            } else {
                let _ = shared.session.write(text).await;
            }
        } else if message["type"] == "resize" {
            let size = |name: &str| message[name].as_u64().unwrap_or(0).min(1000) as u16;
            if size("cols") > 0 && size("rows") > 0 {
                let _ = shared.session.resize(size("cols"), size("rows"));
            }
        }
    }
    // Only this tab's end: a newer tab may already be connected.
    let mut client = shared.client.lock().await;
    if client.as_ref().and_then(|tab| tab.peer_addr().ok()) == me {
        *client = None;
    }
}

/// The session's output through the pacer to the tab; at the shell's end the rest is
/// flushed and the exit frame sent (`on_exit`).
async fn output_loop(shared: Arc<Shared>) {
    let mut mark = shared.session.output_since(usize::MAX).1;
    loop {
        let wait = lock(&shared.pacer).next_due().map_or(POLL, |due| Duration::from_secs_f64((due - shared.now()).clamp(0.0, POLL.as_secs_f64())));
        tokio::select! {
            () = shared.session.changed() => {}
            () = tokio::time::sleep(wait) => {}
        }
        let (text, next) = shared.session.output_since(mark);
        mark = next;
        let now = shared.now();
        let frames = {
            let mut pacer = lock(&shared.pacer);
            let mut frames = pacer.push(&text, now);
            frames.extend(pacer.tick(now));
            frames
        };
        shared.send_frames(frames).await;
        if !shared.session.is_alive() {
            let (text, _) = shared.session.output_since(mark);
            let frames = {
                let mut pacer = lock(&shared.pacer);
                let mut frames = pacer.push(&text, now);
                frames.extend(pacer.flush(now));
                frames
            };
            shared.send_frames(frames).await;
            let code = shared.status().get("exit_code").cloned().unwrap_or(Value::Null);
            shared.send(&[json!({"type": "exit", "code": code})]).await;
            return;
        }
    }
}

/// Bridges the parity tests started, by session id.
static PROBES: Mutex<Vec<(String, Arc<Session>, Bridge)>> = Mutex::new(Vec::new());

/// Parity probe (`POST /__rs/terminal_ws/{what}`): `accept_key {key}`, `upgrade {key}`,
/// `frame {opcode, data}` (base64 of the bytes), `start {argv, visible}` (a shell and its
/// bridge: `{session_id, ws_url}`), `visible {session_id, value}`, `stop {session_id}`.
pub async fn probe(what: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    match what {
        "accept_key" => json!(accept_key(&text("key"))),
        "upgrade" => json!(upgrade_response(&text("key"))),
        "frame" => {
            let opcode = body["opcode"].as_u64().unwrap_or(0x81) as u8;
            json!(base64::engine::general_purpose::STANDARD.encode(encode(opcode, text("data").as_bytes())))
        }
        "start" => {
            let argv: Vec<String> = body["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let cwd = std::env::temp_dir().to_string_lossy().to_string();
            let session = match Session::spawn(&argv, "probe", &cwd, "", false, true, &[]) {
                Ok(session) => session,
                Err(error) => return json!({"error": error}),
            };
            match Bridge::start(Arc::clone(&session), body["visible"].as_bool().unwrap_or(true)).await {
                Ok(bridge) => {
                    let out = json!({"session_id": session.id, "ws_url": bridge.ws_url()});
                    lock(&PROBES).push((session.id.clone(), session, bridge));
                    out
                }
                Err(error) => json!({"error": error.to_string()}),
            }
        }
        "visible" => {
            let id = text("session_id");
            let found = lock(&PROBES).iter().position(|(known, ..)| *known == id);
            let Some(at) = found else { return json!({"error": "no such bridge"}) };
            // Taken out while awaiting: the std lock is never held across one.
            let (sid, session, bridge) = lock(&PROBES).remove(at);
            bridge.set_visible(body["value"].as_bool().unwrap_or(true)).await;
            lock(&PROBES).push((sid, session, bridge));
            json!({"ok": true})
        }
        "stop" => {
            let id = text("session_id");
            let gone: Vec<_> = {
                let mut probes = lock(&PROBES);
                let (gone, kept): (Vec<_>, Vec<_>) = probes.drain(..).partition(|(known, ..)| *known == id);
                *probes = kept;
                gone
            };
            for (_, session, bridge) in &gone {
                bridge.stop();
                session.kill();
            }
            json!({"ok": !gone.is_empty()})
        }
        other => json!({"error": format!("unknown probe {other}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_and_frames_match_the_rfc() {
        // RFC 6455 §1.3's example.
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(encode(0x81, b"hi"), vec![0x81, 2, b'h', b'i']);
        assert_eq!(&encode(0x82, &[0; 300])[..4], &[0x82, 126, 1, 44]);
        assert_eq!(&encode(0x81, &vec![0; 70_000])[..2], &[0x81, 127]);
    }

    #[tokio::test]
    async fn a_masked_client_frame_is_read_back() {
        let mask = [1u8, 2, 3, 4];
        let mut raw = vec![0x81, 0x80 | 3];
        raw.extend(mask);
        raw.extend(b"abc".iter().enumerate().map(|(at, b)| b ^ mask[at % 4]));
        let (opcode, data) = read_frame(&mut raw.as_slice()).await.unwrap();
        assert_eq!((opcode, data), (1, b"abc".to_vec()));
    }
}
