//! Lets the person's own tools use Ducky's engine (off until turned on).
//!
//! `docker`, editors and test libraries speak Docker's API to one address of this user only: a
//! named pipe (Windows) or a socket file (Linux, Mac), never a network port ([`local`]). Whoever
//! reaches the engine itself owns Ducky's VM, so nothing is passed on as it came: each request
//! is read, checked against a list of what is allowed ([`decide`]) and written anew. A path, a
//! key or a value the list doesn't know is refused, in any spelling (the engine reads JSON
//! keys and query names without case).
//!
//! What is made here carries [`LABEL`] and the owner [`OWNER`], so the tab lists it as rows of
//! its own; tools see and change only what carries it, never a chat's containers or data.
//!
//! One request per connection: the reply says `Connection: close`, so nothing a client sends
//! after a checked request reaches the engine, unless the engine itself switched that
//! connection to a stream (attach, exec).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};

use super::panel::{refusal, unsupported};
use crate::api::Api;

type Fields = Map<String, Value>;

/// On everything made through the door.
pub const LABEL: &str = "ducky.from";
pub const LABEL_VALUE: &str = "tools";
/// The owner its rows show in the tab.
pub const OWNER: &str = "from-your-tools";
/// The door's name: never `docker_engine`, which is Docker Desktop's (`vm::docker_name`).
pub const NAME: &str = "ducky-engine";

const MAX_HEAD: usize = 64 * 1024;
const MAX_JSON: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;
const PIDS: u64 = 2048;

// ---------------------------------------------------------------- the local address

/// A listener only this user of the PC reaches, never a program inside a sandbox. The command
/// line (`sandbox::cli`) and the editors' door (`sandbox::ssh_door`) use it too.
pub mod local {
    use super::*;
    use std::io;

    pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
    impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
    pub type Stream = Box<dyn Duplex>;

    /// Who connected, as the OS says; None = the OS did not say.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Peer {
        pub same_user: Option<bool>,
        pub walled: Option<bool>,
    }

    /// Only this user, and only outside the walls. What the OS does not say is a no.
    pub fn allowed(peer: Peer) -> Result<(), &'static str> {
        if peer.same_user != Some(true) {
            return Err("Only the user who runs Ducky may connect.");
        }
        if peer.walled != Some(false) {
            return Err("A program inside a sandbox may not connect.");
        }
        Ok(())
    }

    fn refused(why: &str) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, why.to_string())
    }

    /// Accepts until dropped; dropping it ends the open connections too.
    pub struct Serving(tokio::task::JoinHandle<()>);

    impl Drop for Serving {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    impl Serving {
        pub fn alive(&self) -> bool {
            !self.0.is_finished()
        }
    }

    /// Serve `name`, one task per connection. Err: the address is taken or could not be made.
    pub fn serve<F, Fut>(name: &str, handle: F) -> io::Result<Serving>
    where
        F: Fn(Stream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut listener = Listener::bind(name)?;
        Ok(Serving(tokio::spawn(async move {
            // Dropped with this task: every connection ends with the door.
            let mut open = tokio::task::JoinSet::new();
            loop {
                while open.try_join_next().is_some() {}
                if open.len() >= MAX_CONNECTIONS {
                    open.join_next().await;
                    continue;
                }
                match listener.accept().await {
                    Ok(stream) => drop(open.spawn(handle(stream))),
                    // Refused, or gone before it was served; a listener that is broken must not spin.
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })))
    }

    #[cfg(windows)]
    pub use pipe::{address, connect, Listener};
    #[cfg(unix)]
    pub use socket::{address, connect, Listener};
    #[cfg(all(test, target_os = "macos"))]
    pub use socket::walled;

    #[cfg(windows)]
    mod pipe {
        use super::*;
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
        use windows_sys::Win32::Security::{EqualSid, GetTokenInformation, TokenIsAppContainer, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER};
        use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};

        // Not in the windows-sys features this crate has on.
        #[link(name = "advapi32")]
        extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(text: *const u16, revision: u32, out: *mut *mut c_void, size: *mut u32) -> i32;
        }

        /// Docker's way to write the address.
        pub fn address(name: &str) -> String {
            format!("npipe:////./pipe/{name}")
        }

        fn path(name: &str) -> String {
            format!(r"\\.\pipe\{name}")
        }

        /// Full access for this user's SID and nobody else: an AppContainer (the walls) needs a
        /// grant of its own and has none here.
        pub(super) fn sddl(sid: &str) -> String {
            format!("D:P(A;;GA;;;{sid})")
        }

        fn make(name: &str, first: bool) -> io::Result<NamedPipeServer> {
            let sid = crate::sandbox::paths::user_sid().ok_or_else(|| refused("Windows did not say who runs Ducky."))?;
            let text: Vec<u16> = sddl(sid).encode_utf16().chain([0]).collect();
            let mut descriptor: *mut c_void = std::ptr::null_mut();
            // SAFETY: `text` ends in a zero; the call allocates `descriptor`, freed below.
            if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), 1, &mut descriptor, std::ptr::null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut attributes = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
            // SAFETY: `attributes` and its descriptor outlive the call, which copies them.
            let pipe = unsafe {
                ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create_with_security_attributes_raw(path(name), std::ptr::addr_of_mut!(attributes).cast())
            };
            // SAFETY: allocated by the conversion above, used by nobody any more.
            unsafe { LocalFree(descriptor) };
            pipe
        }

        struct Owned(HANDLE);
        impl Drop for Owned {
            fn drop(&mut self) {
                // SAFETY: a handle this module opened, closed once.
                unsafe { CloseHandle(self.0) };
            }
        }

        fn token(process: HANDLE) -> Option<Owned> {
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: `process` is a valid process handle of the caller.
            (unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } != 0).then_some(Owned(token))
        }

        /// A token's user, in a buffer aligned for `TOKEN_USER`.
        fn user(token: &Owned) -> Option<Vec<u64>> {
            let mut buffer = vec![0u64; 32];
            let mut size = 0;
            // SAFETY: the buffer is writable for the length given.
            let ok = unsafe { GetTokenInformation(token.0, TokenUser, buffer.as_mut_ptr().cast(), (buffer.len() * 8) as u32, &mut size) };
            (ok != 0).then_some(buffer)
        }

        fn who(pid: u32) -> Peer {
            // SAFETY: plain calls; the handles are closed by `Owned` (the pseudo handle needs none).
            unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if process.is_null() {
                    return Peer { same_user: None, walled: None };
                }
                let process = Owned(process);
                let (theirs, mine) = (token(process.0), token(GetCurrentProcess()));
                let same_user = match (theirs.as_ref().and_then(user), mine.as_ref().and_then(user)) {
                    (Some(a), Some(b)) => Some(EqualSid((*a.as_ptr().cast::<TOKEN_USER>()).User.Sid, (*b.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0),
                    _ => None,
                };
                let walled = theirs.and_then(|t| {
                    let (mut inside, mut size) = (0u32, 0u32);
                    let ok = GetTokenInformation(t.0, TokenIsAppContainer, std::ptr::addr_of_mut!(inside).cast(), 4, &mut size);
                    (ok != 0).then_some(inside != 0)
                });
                Peer { same_user, walled }
            }
        }

        pub struct Listener {
            name: String,
            next: NamedPipeServer,
        }

        impl Listener {
            /// The first of its name, so another program's pipe is never joined.
            pub fn bind(name: &str) -> io::Result<Self> {
                Ok(Self { name: name.into(), next: make(name, true)? })
            }

            pub async fn accept(&mut self) -> io::Result<Stream> {
                let connected = self.next.connect().await;
                let ready = std::mem::replace(&mut self.next, make(&self.name, false)?);
                connected?;
                let mut pid = 0;
                // SAFETY: the pipe handle is open for as long as `ready` lives.
                if unsafe { GetNamedPipeClientProcessId(ready.as_raw_handle() as HANDLE, &mut pid) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                allowed(who(pid)).map_err(refused)?;
                Ok(Box::new(ready))
            }
        }

        /// Connect to this user's own Ducky; a pipe another user made under the name is refused.
        pub async fn connect(name: &str) -> io::Result<Stream> {
            const PIPE_BUSY: i32 = 231;
            for _ in 0..50 {
                match ClientOptions::new().open(path(name)) {
                    Ok(pipe) => {
                        let mut pid = 0;
                        // SAFETY: the pipe handle is open for as long as `pipe` lives.
                        let known = unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } != 0;
                        if !known || who(pid).same_user != Some(true) {
                            return Err(refused("Another user holds Ducky's address."));
                        }
                        return Ok(Box::new(pipe));
                    }
                    Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(100)).await,
                    Err(e) => return Err(e),
                }
            }
            Err(io::Error::new(io::ErrorKind::TimedOut, "Ducky is busy."))
        }
    }

    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // a few small calls on Ducky's own folder when a door opens
    mod socket {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use tokio::net::{UnixListener, UnixStream};

        fn folder() -> PathBuf {
            if cfg!(test) { std::env::temp_dir().join(format!("ducky-doors-{}", std::process::id())) } else { crate::app_data_dir().join("doors") }
        }

        fn path(name: &str) -> PathBuf {
            folder().join(format!("{name}.sock"))
        }

        /// Docker's way to write the address.
        pub fn address(name: &str) -> String {
            format!("unix://{}", path(name).display())
        }

        fn who(stream: &UnixStream) -> Peer {
            let Ok(cred) = stream.peer_cred() else { return Peer { same_user: None, walled: None } };
            // SAFETY: geteuid has no preconditions.
            let same_user = Some(cred.uid() == unsafe { libc::geteuid() });
            Peer { same_user, walled: cred.pid().and_then(walled) }
        }

        /// The Linux walls (bubblewrap) always make a user namespace; ours has none of its own.
        #[cfg(not(target_os = "macos"))]
        fn walled(pid: libc::pid_t) -> Option<bool> {
            let space = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/user")).ok();
            Some(space(&pid.to_string())? != space("self")?)
        }

        /// Does a Seatbelt profile hold `pid`? The Mac's walls are one. `sandbox_check` without an
        /// operation asks just that; Apple has no header for it, so it is looked up, and a macOS
        /// without it says nothing, which is a no.
        #[cfg(target_os = "macos")]
        pub fn walled(pid: libc::pid_t) -> Option<bool> {
            type Check = unsafe extern "C" fn(libc::pid_t, *const libc::c_char, libc::c_int, ...) -> libc::c_int;
            // SAFETY: a lookup by a NUL-terminated name.
            let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_check".as_ptr()) };
            if found.is_null() {
                return None;
            }
            // SAFETY: the symbol is libsystem_sandbox's function of this shape; no operation, no filter.
            match unsafe { std::mem::transmute::<*mut libc::c_void, Check>(found)(pid, std::ptr::null(), 0) } {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        }

        pub struct Listener {
            path: PathBuf,
            inner: UnixListener,
        }

        impl Listener {
            pub fn bind(name: &str) -> io::Result<Self> {
                let path = path(name);
                std::fs::create_dir_all(folder())?;
                std::fs::set_permissions(folder(), std::fs::Permissions::from_mode(0o700))?;
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    return Err(io::Error::new(io::ErrorKind::AddrInUse, "Another Ducky serves this address."));
                }
                // A file a crash left behind: nobody answers on it.
                let _ = std::fs::remove_file(&path);
                let inner = UnixListener::bind(&path)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                Ok(Self { path, inner })
            }

            pub async fn accept(&mut self) -> io::Result<Stream> {
                let (stream, _) = self.inner.accept().await?;
                allowed(who(&stream)).map_err(refused)?;
                Ok(Box::new(stream))
            }
        }

        impl Drop for Listener {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.path);
            }
        }

        /// Connect to this user's own Ducky.
        pub async fn connect(name: &str) -> io::Result<Stream> {
            let stream = UnixStream::connect(path(name)).await?;
            if who(&stream).same_user != Some(true) {
                return Err(refused("Another user holds Ducky's address."));
            }
            Ok(Box::new(stream))
        }
    }
}

use local::Stream;

// ---------------------------------------------------------------- HTTP, strictly

#[derive(Clone, Debug, PartialEq, Eq)]
struct Head {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    None,
    Length(u64),
    Chunked,
}

fn bad(why: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string())
}

/// The start line and headers, `\r\n` ended, at most [`MAX_HEAD`]. None: closed before one came.
async fn read_head<R: AsyncBufRead + Unpin>(from: &mut R) -> std::io::Result<Option<(String, Vec<(String, String)>)>> {
    let mut lines: Vec<String> = Vec::new();
    let mut left = MAX_HEAD;
    loop {
        let mut line = Vec::new();
        let read = (&mut *from).take(left as u64).read_until(b'\n', &mut line).await?;
        if read == 0 && lines.is_empty() && left > 0 {
            return Ok(None);
        }
        left -= read;
        let line = line.strip_suffix(b"\r\n").ok_or_else(|| bad("a header line that does not end, or too many headers"))?;
        let line = std::str::from_utf8(line).map_err(|_| bad("a header that is not text"))?;
        if line.is_empty() {
            break;
        }
        lines.push(line.to_string());
    }
    let mut lines = lines.into_iter();
    let start = lines.next().ok_or_else(|| bad("no start line"))?;
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').ok_or_else(|| bad("a header without a colon"))?;
            let plain = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
            let clean = !value.chars().any(|c| c.is_control() && c != '\t');
            if plain && clean { Ok((name.to_string(), value.trim().to_string())) } else { Err(bad("a header that is not one")) }
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok(Some((start, headers)))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
}

/// How the body ends. Two ways at once, or one said twice, is how a second request is hidden in a first.
fn framing(headers: &[(String, String)]) -> std::io::Result<Framing> {
    match (header(headers, "transfer-encoding").as_slice(), header(headers, "content-length").as_slice()) {
        ([], []) => Ok(Framing::None),
        ([], [n]) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => n.parse().map(Framing::Length).map_err(|_| bad("a body too long")),
        ([te], []) if te.eq_ignore_ascii_case("chunked") => Ok(Framing::Chunked),
        _ => Err(bad("a body whose length is not clear")),
    }
}

fn decode(text: &str, plus: bool) -> std::io::Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let hex = bytes.get(at + 1..at + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
                out.push(hex.ok_or_else(|| bad("a broken % in the address"))?);
                at += 2;
            }
            b'+' if plus => out.push(b' '),
            b => out.push(b),
        }
        at += 1;
    }
    let text = String::from_utf8(out).map_err(|_| bad("an address that is not text"))?;
    if text.contains('\0') { Err(bad("a zero in the address")) } else { Ok(text) }
}

fn encode(text: &str, keep: &[u8]) -> String {
    text.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || keep.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        out
    })
}

fn request(start: &str, headers: Vec<(String, String)>) -> std::io::Result<Head> {
    let words: Vec<&str> = start.split(' ').collect();
    let [method, target, "HTTP/1.1" | "HTTP/1.0"] = words.as_slice() else { return Err(bad("not a request")) };
    // `docker` over a pipe writes a full address now and then: its host says nothing here.
    let target = target.strip_prefix("http://").map_or(*target, |rest| rest.find('/').map_or("/", |at| &rest[at..]));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, ""))).map(|(k, v)| Ok((decode(k, true)?, decode(v, true)?))).collect::<std::io::Result<Vec<_>>>()?;
    Ok(Head { method: method.to_string(), path: decode(path, false)?, query, headers })
}

/// Read a whole body, at most [`MAX_JSON`].
async fn read_body<R: AsyncBufRead + Unpin>(from: &mut R, how: Framing) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    match how {
        Framing::None => {}
        Framing::Length(n) if n <= MAX_JSON as u64 => {
            out.resize(n as usize, 0);
            from.read_exact(&mut out).await?;
        }
        Framing::Length(_) => return Err(bad("a body too long")),
        Framing::Chunked => copy_chunks(from, &mut out, Some(MAX_JSON), false).await?,
    }
    Ok(out)
}

/// A chunked body, each piece checked and written (`framed`: as a chunk of its own). Trailers are dropped.
async fn copy_chunks<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(from: &mut R, to: &mut W, cap: Option<usize>, framed: bool) -> std::io::Result<()> {
    let mut total = 0usize;
    loop {
        let mut line = Vec::new();
        (&mut *from).take(256).read_until(b'\n', &mut line).await?;
        let line = line.strip_suffix(b"\r\n").and_then(|l| std::str::from_utf8(l).ok()).ok_or_else(|| bad("a broken chunk"))?;
        let size = line.split(';').next().unwrap_or_default().trim();
        if size.is_empty() || size.len() > 8 || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad("a broken chunk"));
        }
        let size = usize::from_str_radix(size, 16).map_err(|_| bad("a broken chunk"))?;
        if size == 0 {
            break;
        }
        total = total.saturating_add(size);
        if cap.is_some_and(|cap| total > cap) {
            return Err(bad("a body too long"));
        }
        if framed {
            to.write_all(format!("{size:x}\r\n").as_bytes()).await?;
        }
        copy_exact(from, to, size as u64).await?;
        let mut end = [0u8; 2];
        from.read_exact(&mut end).await?;
        if end != *b"\r\n" {
            return Err(bad("a broken chunk"));
        }
        if framed {
            to.write_all(b"\r\n").await?;
        }
        to.flush().await?;
    }
    loop {
        let mut line = Vec::new();
        (&mut *from).take(MAX_HEAD as u64).read_until(b'\n', &mut line).await?;
        if line == b"\r\n" {
            break;
        }
        if !line.ends_with(b"\r\n") {
            return Err(bad("a broken chunk"));
        }
    }
    if framed {
        to.write_all(b"0\r\n\r\n").await?;
        to.flush().await?;
    }
    Ok(())
}

async fn copy_exact<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(from: &mut R, to: &mut W, mut left: u64) -> std::io::Result<()> {
    let mut buffer = vec![0u8; 16 * 1024];
    while left > 0 {
        let want = buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let read = from.read(&mut buffer[..want]).await?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        to.write_all(&buffer[..read]).await?;
        to.flush().await?;
        left -= read as u64;
    }
    Ok(())
}

/// Copy what comes as it comes, to the end.
async fn copy_all<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(from: &mut R, to: &mut W) -> std::io::Result<()> {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(&buffer[..read]).await?;
        to.flush().await?;
    }
}

// ---------------------------------------------------------------- the engine behind

type Later<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The engine: a fresh connection to its API. A trait so tests hand in their own.
trait Behind: Send + Sync {
    fn dial(&self) -> Later<'_, Result<Stream, String>>;
}

/// One small question of Ducky's own, over its own connection.
async fn ask(engine: &dyn Behind, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    let work = async {
        let mut stream = engine.dial().await?;
        let body = body.map(Value::to_string).unwrap_or_default();
        let head = format!("{method} {path} HTTP/1.1\r\nHost: ducky\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        stream.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;
        let mut from = BufReader::new(stream);
        let (start, headers) = read_head(&mut from).await.map_err(|e| e.to_string())?.ok_or("the engine closed the connection")?;
        let code = status_of(&start).ok_or("the engine answered no status")?;
        let how = framing(&headers).map_err(|e| e.to_string())?;
        let bytes = read_body(&mut from, how).await.map_err(|e| e.to_string())?;
        Ok::<_, String>((code, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    };
    tokio::time::timeout(Duration::from_secs(60), work).await.unwrap_or_else(|_| Err("the engine did not answer".into()))
}

fn status_of(start: &str) -> Option<u16> {
    start.strip_prefix("HTTP/1.")?.split(' ').nth(1)?.parse().ok()
}

/// Ducky's VM, reached as Podman's own client does: `podman system dial-stdio` joins its
/// standard input and output to the engine's API, on every OS.
struct Vm;

struct Piped {
    input: Option<tokio::process::ChildStdin>,
    output: tokio::process::ChildStdout,
    _child: tokio::process::Child,
    /// The VM stays up while a tool is connected.
    _up: Option<Box<dyn std::any::Any + Send>>,
}

impl AsyncRead for Piped {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.output).poll_read(cx, buf)
    }
}

impl AsyncWrite for Piped {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match &mut self.input {
            Some(input) => Pin::new(input).poll_write(cx, buf),
            None => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.input.as_mut().map_or(Poll::Ready(Ok(())), |input| Pin::new(input).poll_flush(cx))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.input = None; // the end of input is the closed pipe
        Poll::Ready(Ok(()))
    }
}

/// `args` of Podman's client with its input and output as one stream; `up` is held with it.
pub(super) fn piped(podman: &super::vm::engine::EngineCmd, args: &[String], up: Option<Box<dyn std::any::Any + Send>>) -> Result<Stream, String> {
    use std::process::Stdio;
    let mut command = tokio::process::Command::from(podman.command(args));
    let child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().map_err(|e| format!("Podman's client did not start: {e}"))?;
    joined(child, up)
}

/// A started program's input and output as one stream; `up` is held with it.
fn joined(mut child: tokio::process::Child, up: Option<Box<dyn std::any::Any + Send>>) -> Result<Stream, String> {
    let (input, output) = (child.stdin.take(), child.stdout.take().ok_or("no output")?);
    Ok(Box::new(Piped { input, output, _child: child, _up: up }))
}

/// The client's arguments where it runs beside the engine in the Linux VM: it is told its
/// socket (`podman info`). Windows goes through `windows::api_stdio`.
#[allow(clippy::disallowed_methods)] // spawn_blocking
fn dial_args() -> Result<Vec<String>, String> {
    let words = |w: &[&str]| w.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let info = super::vm::podman_quiet_output(&super::vm::Machine::Shared, &words(&["info", "--format", "json"]))?;
    let socket = super::vm::compose::host_from_info(&String::from_utf8_lossy(&info))?;
    Ok(words(&["--url", &socket, "system", "dial-stdio"]))
}

impl Behind for Vm {
    fn dial(&self) -> Later<'_, Result<Stream, String>> {
        Box::pin(async {
            let (client, up) = tokio::task::spawn_blocking(|| {
                // The person's own tools have no chat: what they start is in the shared machine.
                let engine = super::vm::production().ok_or(super::containers::NO_ENGINE)?;
                engine.wake().map_err(|e| e.to_string())?;
                let up = engine.hold();
                let client = if cfg!(windows) { None } else { Some((super::vm::box_podman("")?, dial_args()?)) };
                Ok::<_, String>((client, up))
            })
            .await
            .map_err(|e| e.to_string())??;
            match client {
                Some((podman, args)) => piped(&podman, &args, up),
                None => joined(super::vm::windows::api_stdio().await?, up),
            }
        })
    }
}

// ---------------------------------------------------------------- the rules

/// What the rules need besides the request.
struct Door {
    engine: Arc<dyn Behind>,
    /// A PC folder as the VM sees it, when it may be mounted.
    folder: fn(&str) -> Option<String>,
    /// The memory cap in MB; None: this VM can't hold a cap per container (`CapsLevel::Watched`).
    memory_mb: fn() -> Option<u64>,
}

/// A refusal: the status and Docker's `message`.
type No = (u16, String);

fn no(why: impl Into<String>) -> No {
    (403, format!("Ducky: {}", why.into()))
}

/// What happens to the request's own body.
#[derive(Clone, Debug, PartialEq)]
enum Payload {
    /// None is sent; one that came is dropped.
    Nothing,
    Json(Value),
    /// Passed as it comes (a build's files, a copied archive).
    Stream,
}

#[derive(Clone, Debug, PartialEq)]
struct Pass {
    path: String,
    query: Vec<(String, String)>,
    body: Payload,
}

/// Null, false, 0, "", or a list or object of only such: what a client sends for "not set".
fn unset(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Bool(true) => false,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(list) => list.iter().all(unset),
        Value::Object(map) => map.values().all(unset),
    }
}

/// The allowed keys of `from`, spelled exactly; `ignored` ones are dropped, any other that is
/// set is refused by name.
fn keep(from: &Value, allowed: &[&str], ignored: &[&str], at: &str) -> Result<Map<String, Value>, No> {
    let mut out = Map::new();
    let Some(map) = from.as_object() else {
        return if from.is_null() { Ok(out) } else { Err(no(format!("{at} is not an object."))) };
    };
    for (key, value) in map {
        if allowed.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        } else if !ignored.contains(&key.as_str()) && !unset(value) {
            return Err(no(format!("{at}.{key} is not allowed for your own tools.")));
        }
    }
    Ok(out)
}

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 255 && id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// A name of the person's own: Ducky's are `ducky…`.
fn own_name(name: &str) -> Result<(), No> {
    if !id_ok(name) {
        return Err((400, format!("Ducky: not a name: {name}")));
    }
    if name.to_ascii_lowercase().starts_with("ducky") { Err(no(format!("names that start with 'ducky' are Ducky's own: {name}"))) } else { Ok(()) }
}

fn labelled(labels: &Value) -> bool {
    labels[LABEL] == LABEL_VALUE
}

/// The client's labels with ours; one in Ducky's or kind's own name is refused.
fn labels(given: Option<&Value>) -> Result<Value, No> {
    let mut out = Map::new();
    for (key, value) in given.and_then(Value::as_object).into_iter().flatten() {
        let low = key.to_ascii_lowercase();
        if low.starts_with("ducky.") || low.starts_with("io.x-k8s.kind") || low.starts_with("io.podman.") {
            return Err(no(format!("the label {key} is Ducky's own.")));
        }
        out.insert(key.clone(), json!(value.as_str().unwrap_or_default()));
    }
    out.insert(LABEL.into(), json!(LABEL_VALUE));
    out.insert("ducky.chat".into(), json!(OWNER));
    Ok(Value::Object(out))
}

/// Only these query names, spelled exactly and once each (`many` may repeat).
fn query(from: &[(String, String)], allowed: &[&str], many: &[&str]) -> Result<Vec<(String, String)>, No> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, value) in from {
        if !allowed.contains(&key.as_str()) && !many.contains(&key.as_str()) {
            if matches!(value.as_str(), "" | "0" | "false" | "null" | "[]" | "{}") {
                continue;
            }
            return Err(no(format!("the option {key} is not allowed for your own tools.")));
        }
        if !many.contains(&key.as_str()) && out.iter().any(|(k, _)| k == key) {
            return Err((400, format!("Ducky: {key} is given twice.")));
        }
        out.push((key.clone(), value.clone()));
    }
    Ok(out)
}

/// `filters` with our label added. `alone`: a prune, where a second label may widen what goes.
fn only_ours(from: &[(String, String)], allowed: &[&str], alone: bool) -> Result<Vec<(String, String)>, No> {
    let mut names = allowed.to_vec();
    names.push("filters");
    let mut out = query(from, &names, &[])?;
    let given = out.iter().position(|(k, _)| k == "filters").map(|at| out.remove(at).1).filter(|f| !f.is_empty());
    let mut filters: Map<String, Value> = match given {
        Some(text) => serde_json::from_str(&text).map_err(|_| (400, "Ducky: filters can't be read.".to_string()))?,
        None => Map::new(),
    };
    if filters.keys().any(|k| k != "label" && k.eq_ignore_ascii_case("label")) {
        return Err(no("a filter in an odd spelling."));
    }
    let mut wanted: Vec<Value> = match filters.remove("label") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => list,
        Some(Value::Object(map)) => map.into_iter().filter(|(_, on)| on != &json!(false)).map(|(k, _)| json!(k)).collect(),
        Some(_) => return Err((400, "Ducky: filters can't be read.".into())),
    };
    if alone && !wanted.is_empty() {
        return Err(no("a cleanup by label isn't possible here; without one it cleans what your tools made."));
    }
    wanted.push(json!(format!("{LABEL}={LABEL_VALUE}")));
    filters.insert("label".into(), Value::Array(wanted));
    out.push(("filters".into(), Value::Object(filters).to_string()));
    Ok(out)
}

const SOCKET_HELP: &str = "The engine's own address is never given to a container. For Testcontainers set TESTCONTAINERS_RYUK_DISABLED=true.";

impl Door {
    async fn look(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), No> {
        ask(self.engine.as_ref(), method, path, body).await.map_err(|why| (503, format!("Ducky: {why}")))
    }

    /// The full id of a container made through this door.
    async fn mine(&self, id: &str) -> Result<String, No> {
        if !id_ok(id) {
            return Err((400, format!("Ducky: not a container: {id}")));
        }
        let (code, found) = self.look("GET", &format!("/containers/{id}/json"), None).await?;
        match found["Id"].as_str().filter(|id| code == 200 && id_ok(id)) {
            // Not ours reads as not there: a chat's containers are not the tools' business.
            Some(full) if labelled(&found["Config"]["Labels"]) => Ok(full.to_string()),
            _ => Err((404, format!("No such container: {id}"))),
        }
    }

    /// A network a container may join: the engine's own default one, or one made here.
    async fn network(&self, name: &str) -> Result<(), No> {
        if matches!(name, "" | "default" | "bridge" | "none") {
            return Ok(());
        }
        if name.eq_ignore_ascii_case("host") {
            return Err(no("the VM's own network is never shared with a container."));
        }
        if !id_ok(name) {
            return Err(no(format!("not a network your tools can use: {name}")));
        }
        let (code, found) = self.look("GET", &format!("/networks/{name}"), None).await?;
        match code {
            200 if labelled(&found["Labels"]) => Ok(()),
            404 => Err((404, format!("network {name} not found"))),
            _ => Err(no(format!("the network {name} was not made by your tools."))),
        }
    }

    /// A named volume made here; a new name is made now, with our label (the engine would make it without).
    async fn volume(&self, name: &str) -> Result<(), No> {
        own_name(name)?;
        let (code, found) = self.look("GET", &format!("/volumes/{name}"), None).await?;
        if code == 404 {
            let (code, _) = self.look("POST", "/volumes/create", Some(&json!({"Name": name, "Labels": labels(None)?}))).await?;
            return if (200..300).contains(&code) { Ok(()) } else { Err((500, format!("Ducky: the volume {name} was not made."))) };
        }
        if code == 200 && labelled(&found["Labels"]) { Ok(()) } else { Err(no(format!("the volume {name} was not made by your tools."))) }
    }

    /// A tag a build or a removal may touch: not Ducky's, and not an image others use.
    async fn tag(&self, tag: &str, must_be_there: bool) -> Result<(), No> {
        let plain = !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || "_.-/:@".contains(c)) && !tag.contains("..") && !tag.starts_with(['/', '-', '.']);
        if !plain {
            return Err((400, format!("Ducky: not an image name: {tag}")));
        }
        if tag.to_ascii_lowercase().contains("ducky") {
            return Err(no(format!("{tag} is one of Ducky's own names.")));
        }
        let (code, found) = self.look("GET", &format!("/images/{tag}/json"), None).await?;
        match code {
            200 if labelled(&found["Config"]["Labels"]) => Ok(()),
            404 if !must_be_there => Ok(()),
            404 => Err((404, format!("No such image: {tag}"))),
            _ => Err(no(format!("{tag} was not built by your tools. Remove or change it on Ducky's Images page."))),
        }
    }

    fn mountable(&self, source: &str) -> Result<String, No> {
        if source.contains("docker.sock") || source.contains("podman.sock") || source.contains("docker_engine") {
            return Err(no(SOCKET_HELP));
        }
        (self.folder)(source).ok_or_else(|| no(format!("only a sandbox's work or downloads folder can be mounted, not {source}")))
    }

    /// `source:target[:options]`, the source a PC folder or a volume's name.
    async fn bind(&self, text: &str) -> Result<String, No> {
        let drive = text.len() > 2 && text.as_bytes()[0].is_ascii_alphabetic() && text.as_bytes()[1] == b':' && matches!(text.as_bytes()[2], b'\\' | b'/');
        let skip = if drive { 2 } else { 0 };
        let at = text[skip..].find(':').map(|at| at + skip).ok_or_else(|| (400, format!("Ducky: not a mount: {text}")))?;
        let (source, rest) = (&text[..at], &text[at + 1..]);
        let (target, options) = rest.split_once(':').unwrap_or((rest, ""));
        target_ok(target)?;
        let mut kept = Vec::new();
        for option in options.split(',').filter(|o| !o.is_empty()) {
            match option {
                "ro" | "rw" | "nocopy" => kept.push(option),
                "z" | "Z" | "cached" | "delegated" | "consistent" | "rprivate" => {}
                other => return Err(no(format!("the mount option {other} is not allowed for your own tools."))),
            }
        }
        let source = if drive || source.starts_with(['/', '\\', '.', '~']) {
            self.mountable(source)?
        } else {
            self.volume(source).await?;
            source.to_string()
        };
        let tail = if kept.is_empty() { String::new() } else { format!(":{}", kept.join(",")) };
        Ok(format!("{source}:{target}{tail}"))
    }

    async fn mount(&self, mount: &Value) -> Result<Value, No> {
        let m = keep(mount, &["Type", "Source", "Target", "ReadOnly", "TmpfsOptions", "VolumeOptions"], &["Consistency", "BindOptions"], "Mounts")?;
        let get = |key: &str| m.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let (kind, source, target) = (get("Type"), get("Source"), get("Target"));
        target_ok(&target)?;
        let mut out = json!({"Type": kind, "Target": target, "ReadOnly": m.get("ReadOnly") == Some(&json!(true))});
        match kind.as_str() {
            "bind" => out["Source"] = json!(self.mountable(&source)?),
            "volume" => {
                // A driver's options can mount any folder of the VM.
                keep(m.get("VolumeOptions").unwrap_or(&Value::Null), &["NoCopy"], &["Labels"], "Mounts.VolumeOptions")?;
                if !source.is_empty() {
                    self.volume(&source).await?;
                    out["Source"] = json!(source);
                }
            }
            "tmpfs" => {
                let options = keep(m.get("TmpfsOptions").unwrap_or(&Value::Null), &["SizeBytes", "Mode"], &[], "Mounts.TmpfsOptions")?;
                if !options.is_empty() {
                    out["TmpfsOptions"] = Value::Object(options);
                }
            }
            other => return Err(no(format!("mounts of the type {other} are not allowed for your own tools."))),
        }
        Ok(out)
    }

    async fn endpoints(&self, given: &Value) -> Result<Value, No> {
        let mut out = Map::new();
        for (name, settings) in given.as_object().into_iter().flatten() {
            self.network(name).await?;
            let aliases = settings.as_object().and_then(|s| s.get("Aliases")).filter(|a| a.is_array());
            out.insert(name.clone(), aliases.map_or(json!({}), |a| json!({"Aliases": a})));
        }
        Ok(Value::Object(out))
    }

    async fn host_config(&self, given: &Value, exposed: &Value) -> Result<Value, No> {
        const LIMITS: [&str; 9] = ["Memory", "MemorySwap", "MemoryReservation", "NanoCpus", "CpuShares", "CpuPeriod", "CpuQuota", "CpusetCpus", "PidsLimit"];
        const PLAIN: [&str; 14] =
            ["Binds", "Mounts", "PortBindings", "PublishAllPorts", "NetworkMode", "RestartPolicy", "AutoRemove", "ShmSize", "Tmpfs", "ReadonlyRootfs", "Init", "CapDrop", "Dns", "DnsSearch"];
        const CHECKED: [&str; 8] = ["VolumesFrom", "SecurityOpt", "ExtraHosts", "Ulimits", "IpcMode", "CgroupnsMode", "Isolation", "GroupAdd"];
        let allowed: Vec<&str> = LIMITS.into_iter().chain(PLAIN).chain(CHECKED).collect();
        // Never sent on, whatever they hold: a log driver, a size of the terminal, swap habits.
        let mut out = keep(given, &allowed, &["LogConfig", "ConsoleSize", "MemorySwappiness"], "HostConfig")?;
        let text = |out: &Map<String, Value>, key: &str| out.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let list = |out: &Map<String, Value>, key: &str| out.get(key).and_then(Value::as_array).cloned().unwrap_or_default();

        for (key, fine) in [("IpcMode", &["", "private", "none", "shareable"][..]), ("CgroupnsMode", &["", "private"][..]), ("Isolation", &["", "default"][..])] {
            let value = text(&out, key);
            if !fine.contains(&value.as_str()) {
                return Err(no(format!("HostConfig.{key} {value} is not allowed for your own tools.")));
            }
        }
        out.remove("CgroupnsMode");
        out.remove("Isolation");
        for option in list(&out, "SecurityOpt") {
            if !matches!(option.as_str(), Some("no-new-privileges" | "no-new-privileges:true" | "no-new-privileges=true")) {
                return Err(no(format!("HostConfig.SecurityOpt {option} is not allowed: the container's protection stays on.")));
            }
        }
        out.insert("SecurityOpt".into(), json!(["no-new-privileges"]));
        for host in list(&out, "ExtraHosts") {
            if host.as_str().is_none_or(|h| h.contains("host-gateway")) {
                return Err(no("a container never gets this PC's own address (host-gateway)."));
            }
        }

        let mode = text(&out, "NetworkMode");
        if let Some(other) = mode.strip_prefix("container:") {
            let id = self.mine(other).await?;
            out.insert("NetworkMode".into(), json!(format!("container:{id}")));
        } else {
            self.network(&mode).await?;
        }
        let policy = keep(out.get("RestartPolicy").unwrap_or(&Value::Null), &["Name", "MaximumRetryCount"], &[], "HostConfig.RestartPolicy")?;
        if !matches!(text(&policy, "Name").as_str(), "" | "no" | "on-failure") {
            return Err(no("a restart rule can be 'no' or 'on-failure' for your own tools."));
        }

        let mut binds = Vec::new();
        for bind in list(&out, "Binds") {
            binds.push(self.bind(bind.as_str().unwrap_or_default()).await?);
        }
        out.insert("Binds".into(), json!(binds));
        let mut mounts = Vec::new();
        for mount in list(&out, "Mounts") {
            mounts.push(self.mount(&mount).await?);
        }
        out.insert("Mounts".into(), json!(mounts));
        let mut from = Vec::new();
        for other in list(&out, "VolumesFrom") {
            let other = other.as_str().unwrap_or_default();
            let (id, how) = other.split_once(':').unwrap_or((other, "rw"));
            if !matches!(how, "ro" | "rw") {
                return Err(no(format!("not a way to share volumes: {other}")));
            }
            from.push(format!("{}:{how}", self.mine(id).await?));
        }
        out.insert("VolumesFrom".into(), json!(from));

        let all = out.remove("PublishAllPorts") == Some(json!(true));
        let ports = ports(out.get("PortBindings").unwrap_or(&Value::Null), if all { Some(exposed) } else { None })?;
        out.insert("PortBindings".into(), ports);

        // The same caps as Ducky's own containers: none where the VM can't hold them, else at
        // most the containers budget.
        match (self.memory_mb)() {
            None => LIMITS.iter().for_each(|key| drop(out.remove(*key))),
            Some(cap) => {
                let cap = cap.saturating_mul(1024 * 1024);
                let asked = out.get("Memory").and_then(Value::as_u64).filter(|m| *m > 0);
                if asked.is_none_or(|m| m > cap) {
                    out.insert("Memory".into(), json!(cap));
                    out.remove("MemorySwap");
                    out.remove("MemoryReservation");
                }
                let pids = out.get("PidsLimit").and_then(Value::as_i64).filter(|p| *p > 0 && *p <= PIDS as i64);
                out.insert("PidsLimit".into(), json!(pids.unwrap_or(PIDS as i64)));
            }
        }
        Ok(Value::Object(out))
    }

    async fn create(&self, body: &Value) -> Result<Value, No> {
        const CONFIG: [&str; 23] = [
            "Image", "Cmd", "Entrypoint", "Env", "User", "WorkingDir", "Labels", "ExposedPorts", "Volumes", "Hostname", "Domainname", "Tty", "OpenStdin", "StdinOnce", "AttachStdin", "AttachStdout",
            "AttachStderr", "StopSignal", "StopTimeout", "Healthcheck", "Shell", "HostConfig", "NetworkingConfig",
        ];
        let mut out = keep(body, &CONFIG, &["ArgsEscaped", "OnBuild", "MacAddress", "NetworkDisabled"], "Config")?;
        let image = out.get("Image").and_then(Value::as_str).unwrap_or_default();
        if image.to_ascii_lowercase().contains("ducky-") {
            return Err(no(format!("{image} is an image of one of Ducky's chats.")));
        }
        for path in out.get("Volumes").and_then(Value::as_object).into_iter().flat_map(|v| v.keys()) {
            target_ok(path)?;
        }
        out.insert("Labels".into(), labels(body.get("Labels"))?);
        let exposed = body.get("ExposedPorts").cloned().unwrap_or(Value::Null);
        let host = self.host_config(body.get("HostConfig").unwrap_or(&Value::Null), &exposed).await?;
        out.insert("HostConfig".into(), host);
        let networking = keep(body.get("NetworkingConfig").unwrap_or(&Value::Null), &["EndpointsConfig"], &[], "NetworkingConfig")?;
        out.remove("NetworkingConfig");
        if let Some(endpoints) = networking.get("EndpointsConfig") {
            out.insert("NetworkingConfig".into(), json!({"EndpointsConfig": self.endpoints(endpoints).await?}));
        }
        Ok(Value::Object(out))
    }

    fn network_create(&self, body: &Value) -> Result<Value, No> {
        let mut out = keep(body, &["Name", "CheckDuplicate", "Driver", "Internal", "Attachable", "Labels", "IPAM"], &["Scope"], "Network")?;
        own_name(out.get("Name").and_then(Value::as_str).unwrap_or_default())?;
        if !matches!(out.get("Driver").and_then(Value::as_str).unwrap_or_default(), "" | "bridge" | "default") {
            return Err(no("only bridge networks are allowed for your own tools."));
        }
        // An address range of the tool's own could cover the home network.
        keep(&out.remove("IPAM").unwrap_or(Value::Null), &["Driver"], &[], "Network.IPAM")?;
        out.insert("Labels".into(), labels(body.get("Labels"))?);
        Ok(Value::Object(out))
    }

    async fn build(&self, given: &[(String, String)]) -> Result<Vec<(String, String)>, No> {
        const ALLOWED: [&str; 20] = [
            "dockerfile", "q", "nocache", "pull", "rm", "forcerm", "buildargs", "labels", "target", "platform", "networkmode", "version", "cachefrom", "memory", "memswap", "cpushares", "cpusetcpus", "cpuperiod",
            "cpuquota", "shmsize",
        ];
        let mut out = query(given, &ALLOWED, &["t"])?;
        for (key, value) in &out {
            match key.as_str() {
                "t" => self.tag(value, false).await?,
                "networkmode" if !matches!(value.as_str(), "" | "default" | "bridge" | "none") => return Err(no(format!("a build can't use the network {value}."))),
                "version" if value == "2" => return Err(no("BuildKit isn't part of this engine: set DOCKER_BUILDKIT=0.")),
                _ => {}
            }
        }
        let at = out.iter().position(|(k, _)| k == "labels");
        let given: Value = at.map(|at| out.remove(at).1).filter(|l| !l.is_empty()).map_or(Ok(Value::Null), |l| serde_json::from_str(&l)).map_err(|_| (400, "Ducky: labels can't be read.".to_string()))?;
        out.push(("labels".into(), labels(Some(&given))?.to_string()));
        Ok(out)
    }
}

fn target_ok(target: &str) -> Result<(), No> {
    if target.starts_with('/') && target != "/" && !target.contains([':', ',']) && !target.split('/').any(|p| p == "..") { Ok(()) } else { Err((400, format!("Ducky: not a place in a container: {target}"))) }
}

/// Every published port on this PC's own loopback; with `exposed` (publish all) those too, on a free one.
fn ports(given: &Value, exposed: Option<&Value>) -> Result<Value, No> {
    let mut out = Map::new();
    for (port, hosts) in given.as_object().into_iter().flatten() {
        let mut kept = Vec::new();
        for host in hosts.as_array().into_iter().flatten() {
            let h = keep(host, &["HostIp", "HostPort"], &[], "PortBindings")?;
            let ip = h.get("HostIp").and_then(Value::as_str).unwrap_or_default();
            if !matches!(ip, "" | "0.0.0.0" | "::" | "127.0.0.1" | "localhost") {
                return Err(no(format!("a port opens on this PC only, not at {ip}.")));
            }
            kept.push(json!({"HostIp": "127.0.0.1", "HostPort": h.get("HostPort").and_then(Value::as_str).unwrap_or_default()}));
        }
        if kept.is_empty() {
            kept.push(json!({"HostIp": "127.0.0.1", "HostPort": ""}));
        }
        out.insert(port.clone(), json!(kept));
    }
    if let Some(exposed) = exposed {
        let Some(exposed) = exposed.as_object().filter(|e| !e.is_empty()) else {
            return Err(no("publishing every port needs them named (ExposedPorts); publish single ports instead."));
        };
        for port in exposed.keys() {
            out.entry(port.clone()).or_insert_with(|| json!([{"HostIp": "127.0.0.1", "HostPort": ""}]));
        }
    }
    Ok(Value::Object(out))
}

/// The request as it may go on, or the refusal. `body` is there for the calls [`wants_json`] names.
async fn decide(door: &Door, head: &Head, body: &Value) -> Result<Pass, No> {
    let (version, path) = split_version(&head.path);
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let pass = |path: String, query: Vec<(String, String)>, body: Payload| Ok(Pass { path: format!("{version}{path}"), query, body });
    let plain = || head.query.clone();
    match (head.method.as_str(), parts.as_slice()) {
        ("GET" | "HEAD", ["_ping"]) => pass("/_ping".into(), vec![], Payload::Nothing),
        ("GET", ["version" | "info"]) => pass(path.into(), vec![], Payload::Nothing),
        ("GET", ["events"]) => pass(path.into(), only_ours(&head.query, &["since", "until"], false)?, Payload::Nothing),
        ("POST", ["auth"]) => {
            let kept = keep(body, &["username", "password", "email", "serveraddress", "identitytoken", "auth"], &[], "Auth")?;
            pass(path.into(), vec![], Payload::Json(Value::Object(kept)))
        }

        ("GET", ["containers", "json"]) => pass(path.into(), only_ours(&head.query, &["all", "limit", "size"], false)?, Payload::Nothing),
        ("POST", ["containers" | "networks" | "volumes", "prune"]) => pass(path.into(), only_ours(&head.query, &[], true)?, Payload::Nothing),
        ("POST", ["containers", "create"]) => {
            let query = query(&head.query, &["name", "platform"], &[])?;
            if let Some((_, name)) = query.iter().find(|(k, v)| k == "name" && !v.is_empty()) {
                own_name(name.trim_start_matches('/'))?;
            }
            pass(path.into(), query, Payload::Json(door.create(body).await?))
        }
        ("DELETE", ["containers", id]) => pass(format!("/containers/{}", door.mine(id).await?), plain(), Payload::Nothing),
        ("POST", ["containers", id, "exec"]) => {
            let kept = keep(body, &["AttachStdin", "AttachStdout", "AttachStderr", "Tty", "Cmd", "Env", "User", "WorkingDir", "DetachKeys"], &["ConsoleSize"], "Exec")?;
            pass(format!("/containers/{}/exec", door.mine(id).await?), vec![], Payload::Json(Value::Object(kept)))
        }
        ("POST", ["containers", id, "rename"]) => {
            let query = query(&head.query, &["name"], &[])?;
            own_name(query.first().map_or("", |(_, name)| name))?;
            pass(format!("/containers/{}/rename", door.mine(id).await?), query, Payload::Nothing)
        }
        ("GET", ["containers", id, what @ ("json" | "top" | "logs" | "stats" | "changes" | "export" | "archive")])
        | ("HEAD", ["containers", id, what @ "archive"])
        | ("POST", ["containers", id, what @ ("start" | "stop" | "restart" | "kill" | "wait" | "resize" | "pause" | "unpause" | "attach")]) => {
            pass(format!("/containers/{}/{what}", door.mine(id).await?), plain(), Payload::Nothing)
        }
        ("PUT", ["containers", id, "archive"]) => pass(format!("/containers/{}/archive", door.mine(id).await?), plain(), Payload::Stream),
        ("GET" | "POST", ["exec", id, what @ ("start" | "resize" | "json")]) => {
            if !id_ok(id) {
                return Err((400, format!("Ducky: not an exec: {id}")));
            }
            let (code, found) = door.look("GET", &format!("/exec/{id}/json"), None).await?;
            if code != 200 {
                return Err((404, format!("No such exec instance: {id}")));
            }
            door.mine(found["ContainerID"].as_str().unwrap_or_default()).await?;
            let send = if *what == "start" { Payload::Json(Value::Object(keep(body, &["Detach", "Tty"], &["ConsoleSize"], "Exec")?)) } else { Payload::Nothing };
            pass(format!("/exec/{id}/{what}"), plain(), send)
        }

        ("GET", ["images", "json" | "search"]) => pass(path.into(), plain(), Payload::Nothing),
        ("POST", ["images", "create"]) => {
            let query = query(&head.query, &["fromImage", "tag", "platform"], &[])?;
            if !query.iter().any(|(k, v)| k == "fromImage" && !v.is_empty()) {
                return Err(no("an image comes from a registry or a build here."));
            }
            pass(path.into(), query, Payload::Nothing)
        }
        ("GET", ["images", name @ .., what @ ("json" | "history")]) if !name.is_empty() => {
            let name = name.join("/");
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-/:@".contains(c)) || name.contains("..") {
                return Err((400, format!("Ducky: not an image name: {name}")));
            }
            pass(format!("/images/{name}/{what}"), plain(), Payload::Nothing)
        }
        ("DELETE", ["images", name @ ..]) if !name.is_empty() => {
            let name = name.join("/");
            door.tag(&name, true).await?;
            pass(format!("/images/{name}"), query(&head.query, &["noprune", "force"], &[])?, Payload::Nothing)
        }
        ("POST", ["build"]) => pass(path.into(), door.build(&head.query).await?, Payload::Stream),

        ("GET", ["networks"]) => pass(path.into(), plain(), Payload::Nothing),
        ("POST", ["networks", "create"]) => pass(path.into(), vec![], Payload::Json(door.network_create(body)?)),
        ("GET", ["networks", id]) if id_ok(id) => pass(path.into(), vec![], Payload::Nothing),
        ("DELETE", ["networks", id]) => {
            own_network(door, id).await?;
            pass(path.into(), vec![], Payload::Nothing)
        }
        ("POST", ["networks", id, what @ ("connect" | "disconnect")]) => {
            own_network(door, id).await?;
            let kept = keep(body, &["Container", "EndpointConfig", "Force"], &[], "Network")?;
            let container = door.mine(kept.get("Container").and_then(Value::as_str).unwrap_or_default()).await?;
            let mut send = json!({"Container": container});
            if *what == "disconnect" {
                send["Force"] = json!(kept.get("Force") == Some(&json!(true)));
            } else if let Some(aliases) = kept.get("EndpointConfig").and_then(|e| e.get("Aliases")).filter(|a| a.is_array()) {
                send["EndpointConfig"] = json!({"Aliases": aliases});
            }
            pass(path.into(), vec![], Payload::Json(send))
        }

        ("GET", ["volumes"]) => pass(path.into(), only_ours(&head.query, &[], false)?, Payload::Nothing),
        ("POST", ["volumes", "create"]) => {
            let mut kept = keep(body, &["Name", "Driver", "Labels"], &[], "Volume")?;
            if !matches!(kept.get("Driver").and_then(Value::as_str).unwrap_or_default(), "" | "local") {
                return Err(no("only plain volumes are allowed for your own tools."));
            }
            match kept.get("Name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                // Made with our label when new; one of a chat is refused, not joined.
                Some(name) => door.volume(name).await?,
                None => drop(kept.remove("Name")),
            }
            kept.insert("Labels".into(), labels(body.get("Labels"))?);
            pass(path.into(), vec![], Payload::Json(Value::Object(kept)))
        }
        ("GET" | "DELETE", ["volumes", name]) => {
            if !id_ok(name) {
                return Err((400, format!("Ducky: not a volume: {name}")));
            }
            let (code, found) = door.look("GET", &format!("/volumes/{name}"), None).await?;
            if code != 200 || !labelled(&found["Labels"]) {
                return Err((404, format!("get {name}: no such volume")));
            }
            pass(path.into(), query(&head.query, &["force"], &[])?, Payload::Nothing)
        }
        (_, ["session" | "grpc", ..]) => Err(no("BuildKit isn't part of this engine: set DOCKER_BUILDKIT=0.")),
        (method, _) => Err(no(format!("{method} {path} is not open to your own tools."))),
    }
}

async fn own_network(door: &Door, id: &str) -> Result<(), No> {
    if matches!(id, "bridge" | "default" | "none" | "podman" | "") {
        return Err(no("the engine's own network stays as it is."));
    }
    door.network(id).await
}

/// `/v1.41/x` as (`/v1.41`, `/x`).
fn split_version(path: &str) -> (&str, &str) {
    if let Some(rest) = path.strip_prefix("/v1.") {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && digits < 4 && rest[digits..].starts_with('/') {
            return path.split_at(4 + digits);
        }
    }
    ("", path)
}

/// The calls whose body is JSON to read before deciding; a build's or an archive's is passed.
fn streamed(head: &Head) -> bool {
    let (_, path) = split_version(&head.path);
    (head.method == "POST" && path == "/build") || (head.method == "PUT" && path.starts_with("/containers/") && path.ends_with("/archive"))
}

/// The headers that go on: a registry login and the body's type; everything else is ours.
fn write_request(head: &Head, pass: &Pass, how: Framing, upgrade: bool) -> String {
    let query = pass.query.iter().map(|(k, v)| format!("{}={}", encode(k, b""), encode(v, b""))).collect::<Vec<_>>().join("&");
    let mut out = format!("{} {}{}{query} HTTP/1.1\r\nHost: ducky\r\n", head.method, encode(&pass.path, b"/:@"), if query.is_empty() { "" } else { "?" });
    for name in ["X-Registry-Auth", "X-Registry-Config", "User-Agent"] {
        if let [value] = header(&head.headers, name).as_slice() {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    match (&pass.body, how) {
        (Payload::Json(value), _) => out.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", value.to_string().len())),
        (Payload::Stream, Framing::Length(n)) => out.push_str(&format!("Content-Type: application/x-tar\r\nContent-Length: {n}\r\n")),
        (Payload::Stream, Framing::Chunked) => out.push_str("Content-Type: application/x-tar\r\nTransfer-Encoding: chunked\r\n"),
        _ if head.method == "GET" || head.method == "HEAD" => {}
        _ => out.push_str("Content-Length: 0\r\n"),
    }
    out.push_str(if upgrade { "Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n" } else { "Connection: close\r\n\r\n" });
    if let Payload::Json(value) = &pass.body {
        out.push_str(&value.to_string());
    }
    out
}

/// The engine's reply to the client, ended with the connection. `switched` hears a switch to a stream.
async fn relay_reply<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(from: &mut R, to: &mut W, head_only: bool, switched: tokio::sync::oneshot::Sender<()>) -> std::io::Result<()> {
    // Nothing went to the client yet: it is told, never left with a closed connection.
    let Ok(Some((start, headers))) = read_head(from).await else { return say_no(to, gone()).await };
    let code = status_of(&start).ok_or_else(|| bad("the engine answered no status"))?;
    let stream = code == 101;
    let mut out = format!("{start}\r\n");
    for (name, value) in headers.iter().filter(|(n, _)| stream || !n.eq_ignore_ascii_case("connection")) {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(if stream { "\r\n" } else { "Connection: close\r\n\r\n" });
    to.write_all(out.as_bytes()).await?;
    to.flush().await?;
    if stream {
        let _ = switched.send(());
        return copy_all(from, to).await;
    }
    drop(switched);
    if head_only || code == 204 || code == 304 {
        return Ok(());
    }
    match framing(&headers)? {
        Framing::Length(n) => copy_exact(from, to, n).await,
        Framing::Chunked => copy_chunks(from, to, None, true).await,
        Framing::None => copy_all(from, to).await,
    }
}

/// The engine ended its connection with no answer.
fn gone() -> No {
    (502, "Ducky: the container engine closed the connection without an answer. Try again.".into())
}

async fn say_no<W: AsyncWrite + Unpin>(to: &mut W, (code, message): No) -> std::io::Result<()> {
    let body = json!({"message": message}).to_string();
    to.write_all(format!("HTTP/1.1 {code} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    to.flush().await?;
    to.shutdown().await
}

/// One connection: one request read, decided, written anew; its reply; the end.
async fn handle(door: Arc<Door>, client: Stream) -> std::io::Result<()> {
    let (from, mut to) = tokio::io::split(client);
    let mut from = BufReader::new(from);
    let Ok(head) = tokio::time::timeout(Duration::from_secs(300), read_head(&mut from)).await else { return Ok(()) };
    let read = head.and_then(|head| head.map(|(start, headers)| framing(&headers).and_then(|how| Ok((request(&start, headers)?, how)))).transpose());
    let (head, how) = match read {
        Ok(Some(read)) => read,
        Ok(None) => return Ok(()),
        Err(e) => return say_no(&mut to, (400, format!("Ducky: {e}"))).await,
    };
    if !header(&head.headers, "expect").is_empty() && how != Framing::None {
        to.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        to.flush().await?;
    }
    let body = if streamed(&head) {
        Value::Null
    } else {
        match read_body(&mut from, how).await {
            Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Value::Null,
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(_) => return say_no(&mut to, (400, "Ducky: the body is not JSON.".into())).await,
            },
            Err(e) => return say_no(&mut to, (400, format!("Ducky: {e}"))).await,
        }
    };
    let pass = match decide(&door, &head, &body).await {
        Ok(pass) => pass,
        Err(refused) => return say_no(&mut to, refused).await,
    };
    let engine = match door.engine.dial().await {
        Ok(engine) => engine,
        Err(why) => return say_no(&mut to, (503, format!("Ducky: {why}"))).await,
    };
    let upgrade = !header(&head.headers, "upgrade").is_empty() && (pass.path.ends_with("/attach") || pass.path.ends_with("/start"));
    let (back, mut on) = tokio::io::split(engine);
    let mut back = BufReader::new(back);
    if on.write_all(write_request(&head, &pass, how, upgrade).as_bytes()).await.is_err() || on.flush().await.is_err() {
        return say_no(&mut to, gone()).await;
    }

    let (tell, switched) = tokio::sync::oneshot::channel();
    let up = async {
        let sent = match (&pass.body, how) {
            (Payload::Stream, Framing::Length(n)) => copy_exact(&mut from, &mut on, n).await,
            (Payload::Stream, Framing::Chunked) => copy_chunks(&mut from, &mut on, None, true).await,
            _ => Ok(()),
        };
        // A body cut short: the engine must not take what it has for the whole. One the engine
        // stopped reading still has a reply coming.
        if sent.as_ref().is_err_and(|e| matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData)) {
            return;
        }
        if switched.await.is_ok() {
            let _ = copy_all(&mut from, &mut on).await;
            let _ = on.shutdown().await;
            std::future::pending::<()>().await;
        }
        // Nothing more is read as a request; a client that went away ends the reply too.
        let mut rest = [0u8; 256];
        while from.read(&mut rest).await.is_ok_and(|n| n > 0) {}
    };
    let down = async {
        let done = relay_reply(&mut back, &mut to, head.method == "HEAD", tell).await;
        let _ = to.shutdown().await;
        done
    };
    tokio::select! {
        done = down => done,
        () = up => Ok(()),
    }
}

// ---------------------------------------------------------------- on and off

/// A folder of a sandbox's `work` or `downloads`, as the VM sees it; links are followed first.
#[allow(clippy::disallowed_methods)] // a look at one path
fn sandbox_folder(source: &str) -> Option<String> {
    use super::paths;
    let path = std::path::Path::new(source);
    if !path.is_absolute() {
        return None;
    }
    let real = paths::resolved(path);
    if paths::owner_of(&real).is_empty() {
        return None;
    }
    let below = paths::norm(&real).strip_prefix(paths::norm(&paths::root())).ok()?.to_path_buf();
    let part = below.components().nth(1)?.as_os_str().to_string_lossy().into_owned();
    matches!(part.as_str(), "work" | "downloads").then(|| super::vm::paths::machine_path(&real.to_string_lossy())).flatten()
}

fn memory_cap() -> Option<u64> {
    let held = !matches!(super::vm::caps_level(&super::vm::Machine::Shared), super::vm::caps::CapsLevel::Watched);
    held.then(|| super::resource_control::budgets().containers.memory_mb)
}

static OPEN: Mutex<Option<local::Serving>> = Mutex::new(None);

fn is_open() -> bool {
    OPEN.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(local::Serving::alive)
}

fn turn(on: bool) -> Result<(), String> {
    let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
    if !on {
        *open = None;
        return Ok(());
    }
    if open.as_ref().is_some_and(local::Serving::alive) {
        return Ok(());
    }
    let door = Arc::new(Door { engine: Arc::new(Vm), folder: sandbox_folder, memory_mb: memory_cap });
    let serving = local::serve(NAME, move |client| {
        let door = door.clone();
        async move { drop(handle(door, client).await) }
    });
    *open = Some(serving.map_err(|e| format!("The address {} could not be opened: {e}", local::address(NAME)))?);
    Ok(())
}

/// "Kept on" is a file that is there.
fn kept_file() -> std::path::PathBuf {
    crate::app_data_dir().join("sandbox-engine-door.keep")
}

async fn keep_on(on: bool) -> Result<(), String> {
    if on {
        return tokio::fs::write(kept_file(), b"on").await.map_err(|e| e.to_string());
    }
    match tokio::fs::remove_file(kept_file()).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// At Ducky's start: open only when the person chose to keep it on.
pub async fn at_start() {
    if tokio::fs::try_exists(kept_file()).await.unwrap_or(false) {
        let _ = turn(true);
    }
}

/// The person's switch in the settings: what is held back while it is off is `more_b.rs`'s.
async fn save_switch(api: &Api, on: bool) -> Result<(), String> {
    let fields = serde_json::Map::from_iter([("sandbox_engine_door".to_string(), json!(on))]);
    crate::tools::panel::settings_schema::save(api, &fields).await.map(drop).map_err(|why| format!("The choice could not be saved: {why}"))
}

async fn status() -> Value {
    let address = local::address(NAME);
    json!({
        "ok": true, "on": is_open(), "keep": tokio::fs::try_exists(kept_file()).await.unwrap_or(false), "address": address, "owner": OWNER,
        "env": [format!("DOCKER_HOST={address}"), "DOCKER_BUILDKIT=0", "TESTCONTAINERS_RYUK_DISABLED=true"],
        "example": format!("docker --host {address} ps"),
    })
}

/// The tab's calls; `name` is the panel method. Actions: `status`, `on`, `keep` (on, and again
/// at every start), `off`.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_engine_door" {
        return unsupported(name);
    }
    let done = match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "status" => Ok(()),
        // The person's switch first (`tab/more_b.rs`'s DOORS reads it): one that can't be saved
        // opens nothing.
        "on" => match save_switch(&api, true).await {
            Ok(()) => keep_on(false).await.and_then(|()| turn(true)),
            no => no,
        },
        "keep" => match turn(true) {
            Ok(()) => keep_on(true).await,
            no => no,
        },
        "off" => {
            let _ = turn(false);
            let kept = keep_on(false).await;
            save_switch(&api, false).await.and(kept)
        }
        other => return refusal("invalid", format!("'{other}' is not status, on, keep or off."), None),
    };
    match done {
        Ok(()) => status().await,
        Err(error) => refusal("unknown", error, None),
    }
}

#[cfg(test)]
mod tests {
    use super::local::{allowed, Peer};
    use super::*;

    #[tokio::test]
    async fn the_switch_is_kept_in_the_settings() {
        let dir = std::env::temp_dir().join(format!("ducky-door-switch-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        for on in [true, false] {
            save_switch(&api, on).await.unwrap();
            assert_eq!(crate::api::settings::load(&api).await.unwrap().get("sandbox_engine_door"), &json!(on));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    const MINE: &str = "aaa111";
    const CHATS: &str = "bbb222";

    /// An engine that knows two containers, two volumes, two networks and an image, and keeps
    /// every request it got.
    #[derive(Default)]
    struct Fake {
        got: Arc<Mutex<Vec<String>>>,
        /// Answers the next passed request with a switch to a stream.
        stream: bool,
        /// Reads a request and ends its connection.
        silent: bool,
    }

    fn known(start: &str) -> (u16, Value) {
        let ours = json!({LABEL: LABEL_VALUE});
        match start.split(' ').nth(1).unwrap_or_default() {
            "/containers/web/json" | "/containers/aaa111/json" => (200, json!({"Id": MINE, "Config": {"Labels": ours}})),
            "/containers/ducky-chat/json" | "/containers/bbb222/json" => (200, json!({"Id": CHATS, "Config": {"Labels": {"ducky.chat": "c1"}}})),
            "/exec/e1/json" => (200, json!({"ContainerID": MINE})),
            "/exec/e2/json" => (200, json!({"ContainerID": CHATS})),
            "/volumes/data" | "/networks/net" => (200, json!({"Labels": ours})),
            "/volumes/orders" | "/networks/shop" => (200, json!({"Labels": {"ducky.chat": "c1"}})),
            "/images/mine/json" => (200, json!({"Config": {"Labels": ours}})),
            "/images/alpine/json" => (200, json!({"Config": {"Labels": null}})),
            "/volumes/create" => (201, json!({})),
            path if path.starts_with("/containers/create") => (201, json!({"Id": MINE})),
            _ => (404, json!({"message": "no"})),
        }
    }

    impl Behind for Fake {
        fn dial(&self) -> Later<'_, Result<Stream, String>> {
            Box::pin(async {
                let (near, far) = tokio::io::duplex(64 * 1024);
                let (got, stream, silent) = (self.got.clone(), self.stream, self.silent);
                tokio::spawn(async move {
                    let mut far = BufReader::new(far);
                    let Ok(Some((start, headers))) = read_head(&mut far).await else { return };
                    if silent {
                        return;
                    }
                    let body = read_body(&mut far, framing(&headers).unwrap()).await.unwrap_or_default();
                    got.lock().unwrap().push(format!("{start}\n{}", String::from_utf8_lossy(&body)));
                    if stream && start.contains("/attach") {
                        far.write_all(b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\nhi").await.unwrap();
                        let mut said = [0u8; 4];
                        far.read_exact(&mut said).await.unwrap();
                        got.lock().unwrap().push(format!("stream {}", String::from_utf8_lossy(&said)));
                        return;
                    }
                    let (code, answer) = known(&start);
                    let answer = answer.to_string();
                    let _ = far.write_all(format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\n\r\n{answer}", answer.len()).as_bytes()).await;
                    let _ = far.flush().await;
                    // Keeps its connection open, as an engine does: the door must not wait for its end.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
                Ok(Box::new(near) as Stream)
            })
        }
    }

    fn door(fake: Fake) -> Arc<Door> {
        Arc::new(Door {
            engine: Arc::new(fake),
            folder: |source| source.replace('\\', "/").strip_prefix("C:/sandboxes/c1/work").map(|rest| format!("/ducky/data/c1/work{rest}")),
            memory_mb: || Some(1024),
        })
    }

    async fn judge(method: &str, target: &str, body: Value) -> Result<Pass, No> {
        let head = request(&format!("{method} {target} HTTP/1.1"), vec![]).unwrap();
        decide(&door(Fake::default()), &head, &body).await
    }

    async fn create(host: Value) -> Result<Value, No> {
        match judge("POST", "/v1.41/containers/create?name=web", json!({"Image": "alpine", "HostConfig": host})).await?.body {
            Payload::Json(body) => Ok(body),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn privileged_is_refused_at_the_door() {
        for host in [
            json!({"Privileged": true}),
            json!({"privileged": true}),
            json!({"PRIVILEGED": true}),
            json!({"NetworkMode": "host"}),
            json!({"NetworkMode": "HOST"}),
            json!({"NetworkMode": "ns:/proc/1/ns/net"}),
            json!({"NetworkMode": "shop"}),
            json!({"NetworkMode": "container:ducky-chat"}),
            json!({"PidMode": "host"}),
            json!({"IpcMode": "host"}),
            json!({"UsernsMode": "host"}),
            json!({"CgroupnsMode": "host"}),
            json!({"CapAdd": ["SYS_ADMIN"]}),
            json!({"SecurityOpt": ["seccomp=unconfined"]}),
            json!({"Devices": [{"PathOnHost": "/dev/kvm"}]}),
            json!({"MaskedPaths": ["x"]}),
            json!({"Annotations": {"a": "b"}}),
            json!({"Runtime": "x"}),
            json!({"ExtraHosts": ["pc:host-gateway"]}),
            json!({"VolumesFrom": ["ducky-chat"]}),
            json!({"RestartPolicy": {"Name": "always"}}),
            json!({"PortBindings": {"80/tcp": [{"HostIp": "192.168.1.5", "HostPort": "80"}]}}),
        ] {
            assert!(create(host.clone()).await.is_err(), "{host}");
        }
        // And over a real connection, in Docker's own form.
        let fake = Fake::default();
        let got = fake.got.clone();
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle(door(fake), Box::new(far)));
        let body = json!({"Image": "alpine", "HostConfig": {"Privileged": true}}).to_string();
        assert!(talk(near, &format!("POST /containers/create HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len())).await.starts_with("HTTP/1.1 403"));
        assert!(got.lock().unwrap().is_empty(), "the engine heard nothing");
    }

    async fn talk(mut near: tokio::io::DuplexStream, say: &str) -> String {
        near.write_all(say.as_bytes()).await.unwrap();
        let mut out = String::new();
        tokio::time::timeout(Duration::from_secs(10), near.read_to_string(&mut out)).await.expect("the door ends the connection").unwrap();
        out
    }

    #[test]
    fn another_user_is_refused() {
        let peer = |same_user, walled| Peer { same_user, walled };
        assert!(allowed(peer(Some(true), Some(false))).is_ok());
        assert!(allowed(peer(Some(false), Some(false))).is_err());
        assert!(allowed(peer(None, Some(false))).is_err(), "unknown is a no");
    }

    #[test]
    fn a_sandbox_can_not_open_it() {
        for walled in [Some(true), None] {
            assert!(allowed(Peer { same_user: Some(true), walled }).is_err());
        }
        assert!(!NAME.contains("docker"), "Docker Desktop's name stays free");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_in_a_seatbelt_profile_is_told_from_one_outside() {
        assert_eq!(local::walled(std::process::id() as libc::pid_t), Some(false));
        let mut inside = std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", "(version 1)(allow default)", "/bin/sleep", "30"]).spawn().unwrap();
        // The profile is on once `sandbox-exec` became the program.
        let seen = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            local::walled(inside.id() as libc::pid_t) == Some(true)
        });
        let _ = inside.kill();
        let _ = inside.wait();
        assert!(seen);
    }

    #[tokio::test]
    async fn this_user_reaches_its_own_door_and_the_name_is_held_once() {
        let name = format!("ducky-door-test-{}", std::process::id());
        let serving = local::serve(&name, |mut s| async move { drop(s.write_all(b"hello").await) }).unwrap();
        for _ in 0..2 {
            let mut said = [0u8; 5];
            local::connect(&name).await.unwrap().read_exact(&mut said).await.unwrap();
            assert_eq!(&said, b"hello");
        }
        assert!(local::serve(&name, |_| async {}).is_err(), "a second one of the name");
        drop(serving);
    }

    #[tokio::test]
    async fn a_plain_container_goes_through_labelled_and_capped() {
        // What `docker run -p 8080:80 -v …` sends, its many unset fields included.
        let body = create(json!({
            "Binds": ["C:\\sandboxes\\c1\\work\\app:/app:ro", "data:/data", "fresh:/new"], "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}]},
            "NetworkMode": "default", "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0}, "Privileged": false, "CapAdd": null, "Devices": [], "MemorySwappiness": -1,
            "LogConfig": {"Type": "", "Config": {}}, "ConsoleSize": [40, 120], "MaskedPaths": null, "ReadonlyPaths": null, "UTSMode": "", "OomScoreAdj": 0,
        }))
        .await
        .unwrap();
        let host = &body["HostConfig"];
        assert_eq!(host["Binds"], json!(["/ducky/data/c1/work/app:/app:ro", "data:/data", "fresh:/new"]));
        assert_eq!(host["PortBindings"]["80/tcp"], json!([{"HostIp": "127.0.0.1", "HostPort": "8080"}]));
        assert_eq!((&host["Memory"], &host["PidsLimit"], &host["SecurityOpt"]), (&json!(1024u64 * 1024 * 1024), &json!(2048), &json!(["no-new-privileges"])));
        assert!(host.get("Privileged").is_none() && host.get("MaskedPaths").is_none(), "nothing unknown is sent on");
        assert_eq!((&body["Labels"][LABEL], &body["Labels"]["ducky.chat"]), (&json!(LABEL_VALUE), &json!(OWNER)));
    }

    #[tokio::test]
    async fn only_sandbox_folders_and_own_volumes_are_mounted() {
        for bind in ["C:\\Users\\me:/x", "/etc:/x", "/var/run/docker.sock:/var/run/docker.sock", "orders:/x", "data:/x:shared", "data:/../x", "~/x:/y"] {
            assert!(create(json!({"Binds": [bind]})).await.is_err(), "{bind}");
        }
        for mount in [
            json!({"Type": "bind", "Source": "/", "Target": "/x"}),
            json!({"Type": "npipe", "Source": "x", "Target": "/x"}),
            json!({"Type": "volume", "Source": "data", "Target": "/x", "VolumeOptions": {"DriverConfig": {"Name": "local", "Options": {"device": "/"}}}}),
        ] {
            assert!(create(json!({"Mounts": [mount]})).await.is_err(), "{mount}");
        }
        assert!(create(json!({"Mounts": [{"Type": "volume", "Source": "data", "Target": "/x"}]})).await.is_ok());
        assert!(judge("POST", "/volumes/create", json!({"Name": "v", "DriverOpts": {"type": "none", "o": "bind", "device": "/"}})).await.is_err());
        assert!(judge("POST", "/volumes/create", json!({"Name": "orders"})).await.is_err());
        assert!(create(json!({"Binds": ["/var/run/docker.sock:/s"]})).await.unwrap_err().1.contains("TESTCONTAINERS_RYUK_DISABLED"));
    }

    #[tokio::test]
    async fn a_chats_things_are_not_there_for_the_tools() {
        for (method, path) in [
            ("GET", "/containers/ducky-chat/json"),
            ("POST", "/containers/bbb222/start"),
            ("POST", "/containers/ducky-chat/exec"),
            ("DELETE", "/v1.41/containers/ducky-chat?force=1"),
            ("PUT", "/containers/ducky-chat/archive?path=/"),
            ("POST", "/exec/e2/start"),
            ("DELETE", "/volumes/orders"),
            ("DELETE", "/networks/shop"),
            ("DELETE", "/images/alpine"),
            ("POST", "/build?t=alpine"),
            ("POST", "/build?t=ducky-ab/app"),
        ] {
            assert!(judge(method, path, Value::Null).await.is_err(), "{method} {path}");
        }
        // Its own: by full id, so a name given to another container meanwhile changes nothing.
        assert_eq!(judge("POST", "/v1.41/containers/web/start", json!({"Privileged": true})).await.unwrap(), Pass { path: "/v1.41/containers/aaa111/start".into(), query: vec![], body: Payload::Nothing });
        assert!(judge("POST", "/exec/e1/start", json!({"Detach": false, "Tty": true})).await.is_ok());
        assert!(judge("POST", "/containers/web/exec", json!({"Cmd": ["sh"], "Privileged": true})).await.is_err());
    }

    #[tokio::test]
    async fn lists_and_cleanups_hold_to_what_the_tools_made() {
        let filters = |pass: Pass| serde_json::from_str::<Value>(&pass.query.iter().find(|(k, _)| k == "filters").unwrap().1).unwrap();
        let ours = json!("ducky.from=tools");
        assert_eq!(filters(judge("GET", "/containers/json?all=1", Value::Null).await.unwrap())["label"], json!([ours]));
        let both = judge("GET", "/containers/json?filters=%7B%22label%22%3A%7B%22a%3Db%22%3Atrue%7D%7D", Value::Null).await.unwrap();
        assert_eq!(filters(both)["label"], json!(["a=b", ours]));
        assert_eq!(filters(judge("POST", "/volumes/prune", Value::Null).await.unwrap())["label"], json!([ours]));
        for bad in ["/containers/prune?filters=%7B%22label%22%3A%5B%22a%22%5D%7D", "/containers/prune?FILTERS=%7B%22x%22%3A1%7D", "/containers/prune?filters=x"] {
            assert!(judge("POST", bad, Value::Null).await.is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn what_the_list_does_not_name_is_refused() {
        for (method, path) in [
            ("GET", "/libpod/info"),
            ("POST", "/v4.0.0/libpod/containers/create"),
            ("POST", "/containers/../libpod/containers/create"),
            ("POST", "/containers/%2e%2e/libpod/x"),
            ("POST", "/commit?container=web"),
            ("POST", "/images/load"),
            ("POST", "/images/mine/push"),
            ("POST", "/containers/web/update"),
            ("POST", "/swarm/init"),
            ("POST", "/session"),
            ("GET", "/system/df"),
            ("POST", "/build?networkmode=host"),
            ("POST", "/build?NetworkMode=host"),
            ("POST", "/build?remote=http://x"),
            ("POST", "/build?extrahosts=x:host-gateway"),
            ("POST", "/images/create?fromSrc=-"),
            ("POST", "/containers/create?name=ducky-chat2"),
        ] {
            assert!(judge(method, path, json!({"Image": "alpine"})).await.is_err(), "{method} {path}");
        }
        let built = judge("POST", "/build?t=mine&t=new&dockerfile=Dockerfile&networkmode=default", Value::Null).await.unwrap();
        assert_eq!(built.body, Payload::Stream);
        assert!(built.query.iter().any(|(k, v)| k == "labels" && v.contains(LABEL)));
        assert!(judge("POST", "/networks/create", json!({"Name": "n", "Driver": "macvlan"})).await.is_err());
        assert!(judge("POST", "/networks/create", json!({"Name": "n", "Driver": "bridge", "IPAM": {"Config": [{"Subnet": "192.168.1.0/24"}]}})).await.is_err());
        assert!(judge("POST", "/networks/create", json!({"Name": "n", "Driver": "bridge", "IPAM": {"Driver": "default", "Config": []}, "Options": {}})).await.is_ok());
    }

    #[tokio::test]
    async fn a_second_request_behind_the_first_never_reaches_the_engine() {
        let fake = Fake::default();
        let got = fake.got.clone();
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle(door(fake), Box::new(far)));
        let out = talk(near, "GET /containers/web/json HTTP/1.1\r\nHost: x\r\n\r\nPOST /libpod/evil HTTP/1.1\r\n\r\n").await;
        assert!(out.starts_with("HTTP/1.1 200") && out.contains("Connection: close"), "{out}");
        assert!(got.lock().unwrap().iter().all(|g| !g.contains("evil")));
        for unclear in ["Content-Length: 5\r\nTransfer-Encoding: chunked", "Content-Length: 5\r\nContent-Length: 6", "Transfer-Encoding: gzip, chunked", "Content-Length: +5", " folded: x"] {
            let fake = Fake::default();
            let got = fake.got.clone();
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(handle(door(fake), Box::new(far)));
            let out = talk(near, &format!("POST /containers/create HTTP/1.1\r\n{unclear}\r\n\r\n")).await;
            assert!(out.starts_with("HTTP/1.1 400"), "{unclear}: {out}");
            assert!(got.lock().unwrap().is_empty());
        }
    }

    /// Podman's client on Windows did not reach its machine, and `docker` only saw the pipe close.
    #[tokio::test]
    async fn an_engine_that_says_nothing_is_said() {
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle(door(Fake { silent: true, ..Fake::default() }), Box::new(far)));
        let out = talk(near, "GET /_ping HTTP/1.0\r\nHost: x\r\n\r\n").await;
        assert!(out.starts_with("HTTP/1.1 502") && out.contains("without an answer"), "{out}");
    }

    #[tokio::test]
    async fn an_attached_stream_goes_both_ways() {
        let fake = Fake { stream: true, ..Fake::default() };
        let got = fake.got.clone();
        let (mut near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle(door(fake), Box::new(far)));
        near.write_all(b"POST /containers/web/attach?stream=1 HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n").await.unwrap();
        let mut said = Vec::new();
        while !said.ends_with(b"\r\n\r\nhi") {
            said.push(near.read_u8().await.unwrap());
        }
        near.write_all(b"ls\n!").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), near.read_to_end(&mut said)).await.unwrap().unwrap();
        assert!(got.lock().unwrap().iter().any(|g| g == "stream ls\n!"));
    }

    #[tokio::test]
    async fn chunks_are_read_whole_and_a_broken_one_is_refused() {
        let read = |text: &'static [u8]| async move { read_body(&mut BufReader::new(text), Framing::Chunked).await };
        assert_eq!(read(b"3\r\nabc\r\n2;x=y\r\nde\r\n0\r\nT: 1\r\n\r\n").await.unwrap(), b"abcde");
        for broken in [&b"3\r\nabcX\r\n0\r\n\r\n"[..], b"-1\r\n", b"3\nabc\r\n0\r\n\r\n", b"fffffffff\r\n"] {
            assert!(read(broken).await.is_err());
        }
    }

    #[test]
    fn addresses_are_split_and_written_the_same() {
        assert_eq!(split_version("/v1.41/info"), ("/v1.41", "/info"));
        assert_eq!(split_version("/v1.x/info"), ("", "/v1.x/info"));
        let head = request("GET /images/a%2Fb:1/json?x=1+2&y=%26 HTTP/1.1", vec![]).unwrap();
        assert_eq!((head.path.as_str(), head.query), ("/images/a/b:1/json", vec![("x".into(), "1 2".into()), ("y".into(), "&".into())]));
        assert_eq!(encode("a b&c/d", b"/"), "a%20b%26c/d");
        assert!(request("GET /a%0 HTTP/1.1", vec![]).is_err() && request("GET /a b HTTP/1.1", vec![]).is_err());
    }
}
