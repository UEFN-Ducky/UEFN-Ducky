//! Remote browser sign-in (`frontend/ui_web/panel_httpd.py`): one-time login codes, the
//! `ducky_remote` cookie, the sessions it opened, the check every request from another
//! Host passes, and the Remote View viewers (`/__window_stream`), one at a time.
//!
//! The launcher's UI port owns all of it once [`crate::Server::own_remote_auth`] is called:
//! then it signs remote browsers in itself and refuses the ones it did not, before any
//! backend sees them. Until then the Python backend keeps its own copy (one owner, never two).
//!
//! An error never authorizes: an unreadable or unwritable secret, a bad cookie, a clock
//! before 1970 each answer "no".

use std::collections::HashMap;
use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const COOKIE_NAME: &str = "ducky_remote";
/// A cookie lives this long (and its browser keeps it this long).
pub const COOKIE_IDLE_S: u64 = 12 * 3600;
/// A one-time login code is good for this long, once.
pub const LOGIN_TTL_S: f64 = 120.0;
/// The desktop's own bridges: never reachable from another Host, cookie or not.
const LOCAL_BRIDGE_PATHS: [&str; 6] = ["/__panel_event", "/__panel_run", "/__panel_open_files", "/__panel_rpc", "/__panel_shared_mcp", crate::LOCAL_SECRET_PATH];
const SECRET_FILE: &str = "remote_cookie_secret";

#[derive(Default)]
struct State {
    /// Login code → when it expires.
    one_time: HashMap<String, f64>,
    /// Session id → when its cookie expires.
    sessions: HashMap<String, f64>,
    secret: Option<Vec<u8>>,
}

/// The sign-in state of one UI port.
pub struct Auth {
    dir: PathBuf,
    state: Mutex<State>,
    /// Seconds added to the clock (tests: a code or cookie that expired).
    skew: AtomicU64,
    viewers: Mutex<Vec<(u64, TcpStream)>>,
    next_viewer: AtomicU64,
}

impl Auth {
    /// `dir`: Ducky's data folder, which keeps the cookie secret across restarts.
    pub fn new(dir: impl Into<PathBuf>) -> Auth {
        Auth { dir: dir.into(), state: Mutex::default(), skew: AtomicU64::new(0), viewers: Mutex::default(), next_viewer: AtomicU64::new(1) }
    }

    fn now(&self) -> f64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(f64::MAX);
        since + self.skew.load(Ordering::SeqCst) as f64
    }

    /// Move this Auth's clock forward (tests only: expiry without waiting).
    pub fn advance_clock_for_tests(&self, seconds: u64) {
        self.skew.fetch_add(seconds, Ordering::SeqCst);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The cookie key: kept, read from the data folder, or made (and saved) new.
    fn key(&self, st: &mut State) -> Option<Vec<u8>> {
        if let Some(key) = &st.secret {
            return Some(key.clone());
        }
        if let Ok(raw) = std::fs::read(self.dir.join(SECRET_FILE)) {
            let raw = raw.trim_ascii();
            if raw.len() >= 32 {
                let key = if raw[0] != 0 { hex_decode(raw) } else { Some(raw.to_vec()) };
                if let Some(key) = key.filter(|k| k.len() >= 16) {
                    st.secret = Some(key.clone());
                    return Some(key);
                }
            }
        }
        self.new_key(st)
    }

    /// A new cookie key: every cookie made with the old one stops working at once, even
    /// when the file can't be written (then the next start reads the old one).
    fn new_key(&self, st: &mut State) -> Option<Vec<u8>> {
        let key = random(32)?;
        st.secret = Some(key.clone());
        let _ = std::fs::create_dir_all(&self.dir);
        let _ = std::fs::write(self.dir.join(SECRET_FILE), hex(&key));
        Some(key)
    }

    /// A login code good for [`LOGIN_TTL_S`], once (`mint_remote_login_token`).
    pub fn mint_login_token(&self) -> Option<String> {
        let token = hex(&random(32)?);
        let now = self.now();
        let mut st = self.state();
        st.one_time.retain(|_, exp| *exp >= now);
        st.one_time.insert(token.clone(), now + LOGIN_TTL_S);
        Some(token)
    }

    /// True once for a code minted here and not yet expired.
    pub fn consume_login_token(&self, token: &str) -> bool {
        let got = token.trim();
        if got.is_empty() {
            return false;
        }
        let now = self.now();
        self.state().one_time.remove(got).is_some_and(|exp| exp >= now)
    }

    /// A cookie value for a browser on `host` (`issue_remote_cookie`). One remote browser
    /// at a time: a new sign-in ends every other session.
    pub fn issue_cookie(&self, host: &str) -> Option<String> {
        let sid = hex(&random(16)?);
        let exp = (self.now() + COOKIE_IDLE_S as f64) as u64;
        let mut st = self.state();
        let key = self.key(&mut st)?;
        let mac = mac(&key, &format!("{sid}.{exp}.{host}"))?;
        st.sessions.clear();
        st.sessions.insert(sid.clone(), exp as f64);
        Some(format!("{sid}.{exp}.{mac}"))
    }

    /// The `Cookie` header holds a live session of this PC for `host` (`remote_cookie_ok`).
    pub fn cookie_ok(&self, cookie_header: Option<&str>, host: &str) -> bool {
        let raw = cookie_header
            .unwrap_or_default()
            .split(';')
            .find_map(|part| {
                let (name, value) = part.trim().split_once('=').unwrap_or((part.trim(), ""));
                (name == COOKIE_NAME).then(|| value.trim())
            })
            .unwrap_or_default();
        let bits: Vec<&str> = raw.split('.').collect();
        let [sid, exp_s, got] = bits[..] else { return false };
        let mut st = self.state();
        let Some(key) = self.key(&mut st) else { return false };
        let Some(expected) = mac(&key, &format!("{sid}.{exp_s}.{host}")) else { return false };
        if !same(got.as_bytes(), expected.as_bytes()) {
            return false;
        }
        let Ok(exp) = exp_s.trim().parse::<i64>() else { return false };
        if (exp as f64) < self.now() {
            return false;
        }
        match st.sessions.get_mut(sid) {
            Some(kept) => {
                *kept = exp as f64;
                true
            }
            None => false,
        }
    }

    fn live_sessions(&self) -> Vec<f64> {
        let now = self.now();
        let mut st = self.state();
        st.sessions.retain(|_, exp| *exp >= now);
        st.sessions.values().copied().collect()
    }

    /// How many remote browsers are signed in.
    pub fn session_count(&self) -> usize {
        self.live_sessions().len()
    }

    /// `[{"n", "expires_in_s"}]` per live session (`remote_session_summaries`).
    pub fn session_summaries(&self) -> serde_json::Value {
        let now = self.now();
        let rows: Vec<serde_json::Value> = self
            .live_sessions()
            .iter()
            .enumerate()
            .map(|(i, exp)| serde_json::json!({"n": i + 1, "expires_in_s": (exp - now).max(0.0) as i64}))
            .collect();
        serde_json::Value::Array(rows)
    }

    /// End every remote session (`kick_all_remote`): codes and sessions gone, a new cookie
    /// key, and every Remote View viewer closed.
    pub fn sign_out_all(&self) {
        {
            let mut st = self.state();
            st.one_time.clear();
            st.sessions.clear();
            let _ = self.new_key(&mut st);
        }
        self.kick_viewers(None);
    }

    /// May this request through (`request_is_authorized`)? This PC always; the login page
    /// and plugin panels' files (an opaque-origin iframe sends no cookie) always; the
    /// desktop's bridges never; anything else with a live cookie for its Host.
    pub fn request_is_authorized(&self, host_header: &str, path: &str, cookie: Option<&str>) -> bool {
        let host = host_header.trim().to_lowercase();
        if crate::host_is_local(&host) || path.starts_with("/__remote_login") {
            return true;
        }
        if path.starts_with("/plugin-ui/") && !path.contains("..") {
            return true;
        }
        if LOCAL_BRIDGE_PATHS.contains(&path) {
            return false;
        }
        self.cookie_ok(cookie, &host)
    }

    /// A new Remote View viewer: every other one is told `kicked` and closed (only one
    /// streams). Returns its id for [`Auth::forget_viewer`].
    pub fn add_viewer(&self, viewer: TcpStream) -> u64 {
        let id = self.next_viewer.fetch_add(1, Ordering::SeqCst);
        self.kick_viewers(None);
        self.viewers.lock().unwrap_or_else(|e| e.into_inner()).push((id, viewer));
        id
    }

    pub fn forget_viewer(&self, id: u64) {
        self.viewers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(v, _)| *v != id);
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Close every viewer but `keep` (`kick_other_viewers`); how many were closed.
    pub fn kick_viewers(&self, keep: Option<u64>) -> usize {
        let others: Vec<(u64, TcpStream)> = {
            let mut viewers = self.viewers.lock().unwrap_or_else(|e| e.into_inner());
            let (kept, others) = viewers.drain(..).partition(|(id, _)| Some(*id) == keep);
            *viewers = kept;
            others
        };
        for (_, sock) in &others {
            let mut sock = sock;
            // ponytail: the frame may land between two of the backend's frames' bytes on a
            // busy stream, as in Python; the viewer is closed right after either way.
            let _ = sock.write_all(&ws_text(br#"{"type": "rtc", "kind": "kicked"}"#));
            let _ = sock.shutdown(Shutdown::Both);
        }
        others.len()
    }
}

/// One unmasked websocket text frame (server to browser).
pub fn ws_text(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x81];
    match payload.len() {
        n if n < 126 => frame.push(n as u8),
        n if n <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

fn random(n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).ok()?;
    Some(buf)
}

fn mac(key: &[u8], text: &str) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    mac.update(text.as_bytes());
    Some(hex(&mac.finalize().into_bytes()))
}

/// Constant time for equal lengths (`hmac.compare_digest`).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &[u8]) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn cookie(value: &str) -> String {
        format!("other=1; {COOKIE_NAME}={value}")
    }

    #[test]
    fn a_cookie_is_issued_checked_and_refused_after_sign_out_all() {
        let dir = folder("cookie");
        let auth = Auth::new(&dir);
        let value = auth.issue_cookie("pc.example.test").unwrap();
        assert!(auth.cookie_ok(Some(&cookie(&value)), "pc.example.test"));
        assert_eq!(auth.session_count(), 1);
        // Another Host, a changed MAC, a missing cookie: no.
        assert!(!auth.cookie_ok(Some(&cookie(&value)), "other.example.test"));
        let last = if value.ends_with('0') { '1' } else { '0' }; // always a different MAC
        let forged = format!("{}{last}", &value[..value.len() - 1]);
        assert!(!auth.cookie_ok(Some(&cookie(&forged)), "pc.example.test"));
        assert!(!auth.cookie_ok(None, "pc.example.test") && !auth.cookie_ok(Some("ducky_remote=a.b"), "pc.example.test"));
        // The key is saved for the next start (a restart still ends sessions, as Python's do).
        assert_eq!(std::fs::read_to_string(dir.join(SECRET_FILE)).unwrap().len(), 64);
        auth.sign_out_all();
        assert!(!auth.cookie_ok(Some(&cookie(&value)), "pc.example.test"));
        assert_eq!(auth.session_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_sign_in_ends_the_last_one_and_a_cookie_expires() {
        let dir = folder("expiry");
        let auth = Auth::new(&dir);
        let first = auth.issue_cookie("pc.example.test").unwrap();
        let second = auth.issue_cookie("pc.example.test").unwrap();
        assert!(!auth.cookie_ok(Some(&cookie(&first)), "pc.example.test"));
        assert!(auth.cookie_ok(Some(&cookie(&second)), "pc.example.test"));
        auth.advance_clock_for_tests(COOKIE_IDLE_S + 1);
        assert!(!auth.cookie_ok(Some(&cookie(&second)), "pc.example.test"));
        assert_eq!(auth.session_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_login_code_works_once_and_not_after_it_expires() {
        let auth = Auth::new(folder("codes"));
        let code = auth.mint_login_token().unwrap();
        assert!(auth.consume_login_token(&format!(" {code} ")));
        assert!(!auth.consume_login_token(&code), "a one-time code used twice");
        assert!(!auth.consume_login_token("") && !auth.consume_login_token("made-up"));
        let late = auth.mint_login_token().unwrap();
        auth.advance_clock_for_tests(LOGIN_TTL_S as u64 + 1);
        assert!(!auth.consume_login_token(&late));
        let gone = auth.mint_login_token().unwrap();
        auth.sign_out_all();
        assert!(!auth.consume_login_token(&gone));
    }

    #[test]
    fn requests_from_another_host_need_a_cookie_and_never_reach_the_bridges() {
        let dir = folder("requests");
        let auth = Auth::new(&dir);
        assert!(auth.request_is_authorized("127.0.0.1:8765", "/__panel_rpc", None));
        assert!(auth.request_is_authorized("pc.example.test", "/__remote_login", None));
        assert!(auth.request_is_authorized("pc.example.test", "/plugin-ui/kit.css", None));
        assert!(!auth.request_is_authorized("pc.example.test", "/plugin-ui/../secret", None));
        assert!(!auth.request_is_authorized("pc.example.test", "/__panel_api/get_settings", None));
        let value = auth.issue_cookie("pc.example.test").unwrap();
        let signed_in = cookie(&value);
        assert!(auth.request_is_authorized("PC.example.test ", "/__panel_api/get_settings", Some(&signed_in)));
        assert!(!auth.request_is_authorized("pc.example.test", "/__panel_rpc", Some(&signed_in)));
        assert!(!auth.request_is_authorized("pc.example.test", "/__panel_event", Some(&signed_in)));
        assert!(!auth.request_is_authorized("pc.example.test", "/__local_secret", Some(&signed_in)), "a phone never reads the local secret");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_viewer_kicks_the_first() {
        let auth = Auth::new(folder("viewers"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut first_browser = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (first, _) = listener.accept().unwrap();
        let _second_browser = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (second, _) = listener.accept().unwrap();
        let one = auth.add_viewer(first);
        let two = auth.add_viewer(second);
        assert_ne!(one, two);
        assert_eq!(auth.viewer_count(), 1);
        let mut seen = Vec::new();
        first_browser.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let _ = first_browser.read_to_end(&mut seen);
        assert_eq!(seen, ws_text(br#"{"type": "rtc", "kind": "kicked"}"#));
        auth.forget_viewer(two);
        assert_eq!(auth.viewer_count(), 0);
    }

    #[test]
    fn a_frame_carries_its_length() {
        assert_eq!(&ws_text(b"hi")[..2], &[0x81, 2]);
        assert_eq!(&ws_text(&[b'x'; 200])[..4], &[0x81, 126, 0, 200]);
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
        assert_eq!(hex_decode(b"0aff"), Some(vec![10, 255]));
        assert_eq!(hex_decode(b"0g"), None);
    }
}
