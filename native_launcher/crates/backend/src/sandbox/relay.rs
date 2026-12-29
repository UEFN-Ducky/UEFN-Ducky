//! Ducky's way into a sandbox's own servers (S3.6).
//!
//! With the sandbox's loopback closed nothing outside the walls can connect to a walled
//! server, Ducky included. [`reach`] answers the port itself when the loopback is open (walls
//! off; macOS and Linux native walls), else [`ensure`]: one listener on `127.0.0.1:0` per
//! (chat, port), each connection pumped through the sandbox's [`Spawner`]. A VM box relays
//! with [`connect_args`] in `ducky-<chat>`. Linux native walls (bubblewrap in
//! its own network, loopback closed) relay with [`Namespace`]: each connection is made inside
//! the listening program's network namespace. Windows native walls have no relay
//! yet (S1.6: a walled relay is its own container and can't reach the server either, 10013):
//! they answer [`NO_NATIVE_RELAY`], naming the fix: the person's Allow local servers
//! (`local_servers.rs`, S3.13), which opens that sandbox's loopback (`Native { loopback_open:
//! true }`, reached directly), or a VM sandbox.
//!
//! Which walls a chat has is the walls' answer: `wall-link` connects it with
//! [`connect_walls`]; until then no walled port is reached (it fails closed).

use std::collections::HashMap;
use std::future::Future;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

/// Forwards one chat may hold at once.
pub const MAX_PER_CHAT: usize = 16;
/// A forward with no connection for this long closes.
pub const IDLE: Duration = Duration::from_secs(600);
/// Connections open at once through one forward (S3.12); past it a connection is closed at
/// once and no relay starts. A cap on open connections, never on new ones a second.
pub const MAX_LIVE_PER_FORWARD: usize = 64;
/// Connections open at once through all of one chat's forwards.
pub const MAX_LIVE_PER_CHAT: usize = 256;
/// What `http` answers when its call met the cap.
pub const AT_CAP: &str = "This sandbox port already has 64 connections open through Ducky: close some, or look for a client that reconnects in a loop.";
/// At most one refusal line per forward this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// How every "no relay through these native walls yet" answer starts (S3.6b), on any OS.
pub const NO_RELAY_YET: &str = "This sandbox's servers can't be reached from outside its walls";
/// Windows native walls: nothing relays through them yet (S3.6b).
pub const NO_NATIVE_RELAY: &str = "This sandbox's servers can't be reached from outside its walls on Windows. Allow local servers for this sandbox in the Sandbox tab (weaker walls), or use a VM sandbox.";

pub fn not_owned(port: u16) -> String {
    format!("Port {port} isn't one this chat's sandbox programs use.")
}

/// A chat's walls, as the relay needs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walls {
    /// No walls: the sandbox's loopback is the PC's.
    Off,
    /// Native walls; `loopback_open` = the host reaches its servers directly.
    Native { loopback_open: bool },
    /// The sandbox runs in Ducky's Linux VM.
    Vm,
}

/// How a chat's port is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Way {
    /// Connect to the port itself.
    Direct,
    /// Forward through the VM box's relay.
    Vm,
    /// Forward into the listening program's own network namespace (Linux native walls).
    Namespace,
}

/// The pure choice: `windows` = this PC is Windows. Off Windows a closed native loopback is
/// Linux's (macOS walls open it): [`Way::Namespace`].
pub fn way(walls: Walls, windows: bool) -> Result<Way, String> {
    match walls {
        Walls::Off | Walls::Native { loopback_open: true } => Ok(Way::Direct),
        Walls::Native { loopback_open: false } if windows => Err(NO_NATIVE_RELAY.to_string()),
        Walls::Native { loopback_open: false } => Ok(Way::Namespace),
        Walls::Vm => Ok(Way::Vm),
    }
}

/// Reads a chat's walls (`wall-link` connects it).
pub type WallsOf = fn(conv_id: &str) -> Result<Walls, String>;

static WALLS: OnceLock<WallsOf> = OnceLock::new();

/// `wall-link` connects the walls' answer here once at startup.
pub fn connect_walls(walls: WallsOf) {
    let _ = WALLS.set(walls);
}

pub(super) fn walls_of(conv_id: &str) -> Result<Walls, String> {
    walls_from(WALLS.get().copied(), conv_id)
}

/// Not connected = refused: an unknown sandbox is never treated as one with no walls.
fn walls_from(hook: Option<WallsOf>, conv_id: &str) -> Result<Walls, String> {
    hook.map_or_else(|| Err(super::walls::wrapper::NO_RULES.to_string()), |walls| walls(conv_id))
}

/// One relay's byte streams, and what keeps it alive.
pub struct Pipe {
    pub read: Box<dyn AsyncRead + Send + Unpin>,
    pub write: Box<dyn AsyncWrite + Send + Unpin>,
    pub keep: Option<tokio::process::Child>,
}

pub type Opening = Pin<Box<dyn Future<Output = std::io::Result<Pipe>> + Send>>;

/// Opens one byte-stream pair to the sandbox's `port` per accepted connection.
pub trait Spawner: Send + Sync {
    fn open(&self, port: u16) -> Opening;
}

/// `podman <args>` in `machine` as one connection's byte streams: Ducky's own Podman, or the one on
/// PATH while no engine is connected. It ends with the connection.
pub(super) fn podman_pipe(machine: &super::vm::Machine, args: &[String]) -> std::io::Result<Pipe> {
    let command = match super::vm::podman_of(machine) {
        Some(podman) => podman.command(args),
        None => {
            let mut command = std::process::Command::new("podman");
            super::vm::engine::no_window(command.args(args));
            command
        }
    };
    let mut command = tokio::process::Command::from(command);
    command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn()?;
    let (Some(write), Some(read)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(std::io::Error::other("the sandbox relay has no pipes"));
    };
    Ok(Pipe { read: Box::new(read), write: Box::new(write), keep: Some(child) })
}

/// One connection to the port `$0` inside a box: what comes in goes there, what it says comes
/// out, and either side ending ends it. Not `nc`: Debian's and Ubuntu's stays as long as its own
/// input is open, also after the server closed, so a client that reads to the end waited for good.
/// Not `wait -n`: it misses a side that ended before it began to wait, and then waits for the
/// other one. A `wait` for a named process knows how it ended, whenever that was. So the script
/// waits for the server's side, and the client's side ends that one when it is over first.
/// The trap doesn't wait for its `cat`: one that missed the signal ends with the relay's input.
const CONNECT: &str = r#"exec 3<>"/dev/tcp/127.0.0.1/$0" 4<&0 || exit 1
cat <&3 & back=$!
{ trap 'kill $! 2>/dev/null; exit' TERM; cat <&4 >&3 & wait $!; kill $back 2>/dev/null; } & out=$!
wait $back
kill $out 2>/dev/null
wait $out
exit 0"#;

/// The `podman` words for [`CONNECT`] in `container`, one made from a box image (each has bash).
pub(super) fn connect_args(container: &str, port: u16) -> Vec<String> {
    ["exec", "-i", container, "bash", "-c", CONNECT, port.to_string().as_str()].map(str::to_string).to_vec()
}

/// A VM box's relay.
pub struct Vm {
    pub conv_id: String,
}

impl Vm {
    pub fn args(&self, port: u16) -> Vec<String> {
        connect_args(&super::vm::guest::box_name(&self.conv_id), port)
    }
}

impl Spawner for Vm {
    fn open(&self, port: u16) -> Opening {
        let (machine, args) = (super::vm::machine_of(&self.conv_id), self.args(port));
        Box::pin(async move { podman_pipe(&machine, &args) })
    }
}

/// Native walls with their own network (Linux bubblewrap): each connection is made inside the
/// network namespace of the chat's program that listens on the port ([`netns::connect`]),
/// looked up again per connection, so a restarted server is found. Ducky to the program
/// only: the program reaches nothing new.
pub struct Namespace {
    pub conv_id: String,
}

impl Spawner for Namespace {
    fn open(&self, port: u16) -> Opening {
        let conv_id = self.conv_id.clone();
        Box::pin(async move {
            let found = tokio::task::spawn_blocking(move || {
                let pid = super::listener_of(&conv_id, port).ok_or_else(|| std::io::Error::other(not_owned(port)))?;
                netns::connect(pid, port)
            });
            let stream = found.await.map_err(std::io::Error::other)??;
            stream.set_nonblocking(true)?;
            let (read, write) = tokio::net::TcpStream::from_std(stream)?.into_split();
            Ok(Pipe { read: Box::new(read), write: Box::new(write), keep: None })
        })
    }
}

/// A TCP connection to `127.0.0.1:<port>` in `pid`'s network namespace.
///
/// Ducky can't enter that namespace itself: joining a network namespace needs
/// `CAP_SYS_ADMIN` in the caller's own user namespace too, and a threaded process may not
/// join a user namespace. So a forked child joins the program's user namespace (Ducky's uid
/// owns the walls' one, which gives it every capability there, with no root), then its
/// network namespace, connects, and hands the connected socket back over a Unix socket
/// (`SCM_RIGHTS`). A socket stays in the namespace it was made in, so Ducky then uses it
/// from its own. The child only makes system calls: everything it touches is made before
/// the fork.
#[cfg(target_os = "linux")]
pub(super) mod netns {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    #[allow(clippy::disallowed_methods)] // called in spawn_blocking
    pub fn connect(pid: i64, port: u16) -> io::Result<std::net::TcpStream> {
        let link = |who: &str, kind: &str| std::fs::read_link(format!("/proc/{who}/ns/{kind}")).ok();
        let open = |kind: &str| std::fs::File::open(format!("/proc/{pid}/ns/{kind}"));
        let net_link = link(&pid.to_string(), "net").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("process {pid} is gone")))?;
        if Some(net_link) == link("self", "net") {
            // Ducky's own network (walls without one): setns would still need CAP_SYS_ADMIN.
            return std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port));
        }
        // Joining the user namespace one is already in fails (EINVAL): only a different one.
        let user = if link("self", "user") == link(&pid.to_string(), "user") { None } else { Some(open("user")?) };
        let net = open("net")?;
        let mut pair = [0 as libc::c_int; 2];
        // SAFETY: `pair` has room for the two descriptors socketpair writes.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just made and are owned here only.
        let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr { s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be() },
            sin_zero: [0; 8],
        };
        let user_fd = user.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        // SAFETY: the child runs `in_child` only (system calls, no allocation, no lock) and ends
        // with `_exit`.
        let child = unsafe { libc::fork() };
        if child < 0 {
            return Err(io::Error::last_os_error());
        }
        if child == 0 {
            // SAFETY: the descriptors and `addr` were made before the fork and stay valid here.
            unsafe { libc::_exit(in_child(user_fd, net.as_raw_fd(), theirs.as_raw_fd(), &addr)) }
        }
        drop(theirs); // the child's copy is the only one left: its exit ends the answer
        let got = receive(ours.as_raw_fd());
        let mut status = 0;
        // SAFETY: `child` is this call's own child.
        unsafe { libc::waitpid(child, &mut status, 0) };
        got
    }

    /// The child: join, connect, send the socket back; on a failed step its errno instead.
    unsafe fn in_child(user: RawFd, net: RawFd, back: RawFd, addr: &libc::sockaddr_in) -> libc::c_int {
        let failed = || {
            let errno = *libc::__errno_location();
            libc::write(back, std::ptr::from_ref(&errno).cast(), std::mem::size_of::<libc::c_int>());
            1
        };
        if user >= 0 && libc::setns(user, libc::CLONE_NEWUSER) != 0 {
            return failed();
        }
        if libc::setns(net, libc::CLONE_NEWNET) != 0 {
            return failed();
        }
        let socket = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if socket < 0 {
            return failed();
        }
        let size = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        if libc::connect(socket, std::ptr::from_ref(addr).cast(), size) != 0 {
            return failed();
        }
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
        let mut space = [0u64; 4];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = space.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), socket);
        if libc::sendmsg(back, &msg, 0) < 0 {
            return failed();
        }
        0
    }

    /// The child's answer: the connected socket, or the errno of the step that failed.
    fn receive(from: RawFd) -> io::Result<std::net::TcpStream> {
        let mut data = [0u8; 4];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut space = [0u64; 4];
        // SAFETY: a zeroed msghdr is valid; every pointer set below outlives the call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = space.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&space) as _;
        // SAFETY: `msg` points at buffers owned by this frame.
        let n = unsafe { libc::recvmsg(from, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the control buffer was filled by recvmsg; a descriptor in it is ours now.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if !cmsg.is_null() && (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>());
                return Ok(std::net::TcpStream::from_raw_fd(fd));
            }
        }
        if n == 4 {
            return Err(io::Error::from_raw_os_error(i32::from_ne_bytes(data)));
        }
        Err(io::Error::other("the relay's helper ended without a connection"))
    }
}

/// No namespaces to enter here (macOS walls open the loopback: reached directly).
#[cfg(not(target_os = "linux"))]
pub(super) mod netns {
    pub fn connect(_pid: i64, _port: u16) -> std::io::Result<std::net::TcpStream> {
        Err(std::io::Error::other(format!("{}.", super::NO_RELAY_YET)))
    }
}

struct Forward {
    local: u16,
    task: tokio::task::AbortHandle,
}

type Key = (String, u16);

/// Refusals at the cap on one forward, and when the last line was written.
#[derive(Default)]
struct Refusals {
    count: u64,
    logged: Option<Instant>,
}

/// Every open forward, by (chat, sandbox port).
pub struct Relays {
    forwards: Mutex<HashMap<Key, Forward>>,
    idle: Duration,
    /// (per forward, per chat) live connection caps.
    caps: (usize, usize),
    /// Live connections per chat, across its forwards.
    live: Mutex<HashMap<String, usize>>,
    refusals: Mutex<HashMap<Key, Refusals>>,
}

/// One live connection's place under the caps; freed when either side closes (dropped).
struct Place {
    relays: Arc<Relays>,
    conv_id: String,
    active: Arc<AtomicUsize>,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        let mut live = self.relays.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = live.get_mut(&self.conv_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                live.remove(&self.conv_id);
            }
        }
    }
}

static RELAYS: LazyLock<Arc<Relays>> = LazyLock::new(|| Relays::new(IDLE));

impl Relays {
    pub fn new(idle: Duration) -> Arc<Relays> {
        Relays::with_caps(idle, MAX_LIVE_PER_FORWARD, MAX_LIVE_PER_CHAT)
    }

    /// Tests use small caps; Ducky always runs [`new`](Relays::new)'s constants.
    pub fn with_caps(idle: Duration, per_forward: usize, per_chat: usize) -> Arc<Relays> {
        Arc::new(Relays { forwards: Mutex::default(), idle, caps: (per_forward, per_chat), live: Mutex::default(), refusals: Mutex::default() })
    }

    /// A place for one more live connection on `key`'s forward, or None at either cap.
    fn take_place(self: &Arc<Self>, conv_id: &str, active: &Arc<AtomicUsize>) -> Option<Place> {
        let mut live = self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let chat = live.entry(conv_id.to_string()).or_default();
        if active.load(Ordering::SeqCst) >= self.caps.0 || *chat >= self.caps.1 {
            return None;
        }
        *chat += 1;
        active.fetch_add(1, Ordering::SeqCst);
        Some(Place { relays: Arc::clone(self), conv_id: conv_id.to_string(), active: Arc::clone(active) })
    }

    /// Count one refusal on `key`'s forward; the line to log when none was this minute.
    fn refuse(&self, key: &Key, now: Instant) -> Option<String> {
        let mut refusals = self.refusals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let r = refusals.entry(key.clone()).or_default();
        r.count += 1;
        if r.logged.is_some_and(|at| now.saturating_duration_since(at) < LOG_EVERY) {
            return None;
        }
        r.logged = Some(now);
        Some(format!("relay: {} connections refused on the forward for port {}", r.count, key.1))
    }

    /// Connections refused at the cap on `conv_id`'s forward for `port`, ever.
    pub fn refused(&self, conv_id: &str, port: u16) -> u64 {
        let refusals = self.refusals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        refusals.get(&(conv_id.to_string(), port)).map_or(0, |r| r.count)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Forward>> {
        self.forwards.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The local port forwarding to `conv_id`'s `port`: reused when open, else a new one
    /// whose connections each open a relay with `spawner`. `owned` = the sandbox's ports.
    pub async fn open(self: &Arc<Self>, conv_id: &str, port: u16, owned: &[i64], spawner: Arc<dyn Spawner>) -> Result<u16, String> {
        if !owned.contains(&i64::from(port)) {
            return Err(not_owned(port));
        }
        self.open_at(conv_id, port, 0, spawner).await
    }

    /// [`open`](Relays::open) without the owner check, on this PC's port `want` when nothing
    /// else has it (0 = any). `conv_id` is whatever holds the forwards: a chat or a container.
    pub(super) async fn open_at(self: &Arc<Self>, conv_id: &str, port: u16, want: u16, spawner: Arc<dyn Spawner>) -> Result<u16, String> {
        let key = (conv_id.to_string(), port);
        if let Some(local) = self.lock().get(&key).filter(|f| !f.task.is_finished()).map(|f| f.local) {
            return Ok(local);
        }
        let wanted = if want == 0 || answered(Ipv4Addr::LOCALHOST, want).await { None } else { TcpListener::bind((Ipv4Addr::LOCALHOST, want)).await.ok() };
        let listener = match wanted {
            Some(listener) => listener,
            None => TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|e| format!("no local port for the relay: {e}"))?,
        };
        let local = listener.local_addr().map_err(|e| e.to_string())?.port();
        let mut forwards = self.lock();
        forwards.retain(|_, f| !f.task.is_finished());
        if let Some(forward) = forwards.get(&key) {
            return Ok(forward.local); // another call opened it meanwhile
        }
        if forwards.keys().filter(|(chat, _)| chat == conv_id).count() >= MAX_PER_CHAT {
            return Err(format!("This chat already has {MAX_PER_CHAT} forwards open; one closes after {} idle minutes.", self.idle.as_secs() / 60));
        }
        let task = tokio::spawn(Arc::clone(self).serve(key.clone(), local, listener, spawner)).abort_handle();
        forwards.insert(key, Forward { local, task });
        Ok(local)
    }

    async fn serve(self: Arc<Self>, key: Key, local: u16, listener: TcpListener, spawner: Arc<dyn Spawner>) {
        let active = Arc::new(AtomicUsize::new(0));
        let last = Arc::new(Mutex::new(Instant::now()));
        let quiet = |last: &Mutex<Instant>| last.lock().map(|t| t.elapsed()).unwrap_or_default();
        loop {
            let wait = self.idle.saturating_sub(quiet(&last)).max(Duration::from_millis(10));
            match tokio::time::timeout(wait, listener.accept()).await {
                Ok(Ok((socket, _))) => {
                    let Some(place) = self.take_place(&key.0, &active) else {
                        drop(socket); // closed at once: no relay starts for it
                        if let Some(line) = self.refuse(&key, Instant::now()) {
                            eprintln!("{line}");
                        }
                        continue;
                    };
                    let (spawner, last) = (Arc::clone(&spawner), Arc::clone(&last));
                    let port = key.1;
                    tokio::spawn(async move {
                        if let Ok(Pipe { mut read, mut write, keep }) = spawner.open(port).await {
                            let (mut down, mut up) = socket.into_split();
                            // Either way ending ends the connection, and its relay with it.
                            tokio::select! {
                                _ = tokio::io::copy(&mut down, &mut write) => {}
                                _ = tokio::io::copy(&mut read, &mut up) => {}
                            }
                            drop(keep);
                        }
                        if let Ok(mut t) = last.lock() {
                            *t = Instant::now();
                        }
                        drop(place);
                    });
                }
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) if active.load(Ordering::SeqCst) == 0 && quiet(&last) >= self.idle => {
                    let mut forwards = self.lock();
                    if forwards.get(&key).is_some_and(|f| f.local == local) {
                        forwards.remove(&key);
                    }
                    return;
                }
                Err(_) => {}
            }
        }
    }

    /// Close `conv_id`'s forwards; `""` closes every chat's.
    pub fn close(&self, conv_id: &str) -> usize {
        let mut forwards = self.lock();
        let before = forwards.len();
        forwards.retain(|(chat, _), f| {
            let keep = !conv_id.is_empty() && chat != conv_id;
            if !keep {
                f.task.abort();
            }
            keep
        });
        before - forwards.len()
    }

    /// Close one forward; false = there was none.
    pub(super) fn close_port(&self, conv_id: &str, port: u16) -> bool {
        self.lock().remove(&(conv_id.to_string(), port)).inspect(|f| f.task.abort()).is_some()
    }

    /// [`close_port`](Relays::close_port), and wait until this PC's port is free: a stopped task
    /// drops its listener a moment later, and whoever opens the port again in that moment gets
    /// another number.
    pub(super) async fn free_port(&self, conv_id: &str, port: u16) -> bool {
        let Some(forward) = self.lock().remove(&(conv_id.to_string(), port)) else { return false };
        forward.task.abort();
        while !forward.task.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        true
    }

    /// The local port of an open forward.
    pub(super) fn local(&self, conv_id: &str, port: u16) -> Option<u16> {
        self.lock().get(&(conv_id.to_string(), port)).filter(|f| !f.task.is_finished()).map(|f| f.local)
    }

    pub fn count(&self, conv_id: &str) -> usize {
        self.lock().iter().filter(|((chat, _), f)| chat == conv_id && !f.task.is_finished()).count()
    }
}

/// Whether a program answers at `ip:port` now. Windows lets a second program take one address
/// of a port whose owner listens on every address, which would cut that one off.
pub(super) async fn answered(ip: Ipv4Addr, port: u16) -> bool {
    matches!(tokio::time::timeout(Duration::from_millis(300), tokio::net::TcpStream::connect((ip, port))).await, Ok(Ok(_)))
}

/// The local port that answers for `conv_id`'s sandbox `port`: the port itself when one of
/// the chat's containers publishes it (Ducky's VM forwards those to this PC's loopback, whatever
/// walls the chat's own programs have), it was opened later (`publish.rs`) or it is the PC's
/// side of a port of the chat's own cluster (`cluster_options`), else its programs' ([`program`]).
pub async fn ensure(conv_id: &str, port: u16) -> Result<u16, String> {
    if opened(conv_id, port, super::publish::open_ports, super::cluster_options::ports_of) {
        return Ok(port);
    }
    if super::published_ports(conv_id, false).await.contains(&port) {
        return Ok(port);
    }
    match program(conv_id, port).await {
        Ok(open) => Ok(open),
        // A container started a moment ago may not be listed yet: look once more before refusing.
        Err(_) if super::published_ports(conv_id, true).await.contains(&port) => Ok(port),
        Err(why) => Err(why),
    }
}

/// `port` was opened for this chat on this PC: on a container (`published`) or on its cluster
/// (`cluster`, `sandbox_k8s_port`'s rows). Both lists are asked for this chat alone.
fn opened(conv_id: &str, port: u16, published: impl Fn(&str) -> Vec<u16>, cluster: impl Fn(&str) -> Vec<serde_json::Value>) -> bool {
    published(conv_id).contains(&port) || super::cluster_ports(&cluster(conv_id)).contains(&port)
}

/// A local port forwarding to `conv_id`'s program's `port` (VM boxes), or why there is none.
async fn program(conv_id: &str, port: u16) -> Result<u16, String> {
    // The walls first: a sandbox whose loopback nothing reaches answers that fix for every port,
    // also when the port lookup misses its program (S9.9 ARM64: a vite deeper in the walled tree).
    let way = way(walls_of(conv_id)?, cfg!(windows))?;
    let owned = super::owned_ports(conv_id).await;
    if !owned.contains(&i64::from(port)) {
        return Err(not_owned(port));
    }
    match way {
        Way::Direct => Ok(port),
        Way::Vm => RELAYS.open(conv_id, port, &owned, Arc::new(Vm { conv_id: conv_id.to_string() })).await,
        Way::Namespace => RELAYS.open(conv_id, port, &owned, Arc::new(Namespace { conv_id: conv_id.to_string() })).await,
    }
}

/// Where Ducky connects for `conv_id`'s sandbox `port`: the port itself when the sandbox's
/// loopback is open, else a forward ([`ensure`]). Only ports the sandbox owns.
pub async fn reach(conv_id: &str, port: u16) -> Result<u16, String> {
    ensure(conv_id, port).await
}

/// The sandbox was cleared: its forwards and its ports to the home network close.
pub fn close_chat(conv_id: &str) -> usize {
    if conv_id.is_empty() {
        return 0;
    }
    RELAYS.close(conv_id) + super::publish::close_chat(conv_id)
}

/// Every forward and port to the home network closes with the backend.
pub fn close_all() -> usize {
    RELAYS.close("") + super::publish::close_all()
}

/// Connections refused at the cap on `conv_id`'s forward for `port`.
pub fn refused(conv_id: &str, port: u16) -> u64 {
    RELAYS.refused(conv_id, port)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The sandbox's own server: answers `echo:<bytes>`.
    async fn echo_server() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 || socket.write_all(&[b"echo:", &buf[..n]].concat()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    /// A made-up spawner: the "relay" is a straight connection to the port.
    struct Straight;
    impl Spawner for Straight {
        fn open(&self, port: u16) -> Opening {
            Box::pin(async move {
                let (read, write) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?.into_split();
                Ok(Pipe { read: Box::new(read), write: Box::new(write), keep: None })
            })
        }
    }

    pub(in crate::sandbox) fn straight() -> Arc<dyn Spawner> {
        Arc::new(Straight)
    }

    async fn round_trip(local: u16, text: &[u8]) -> Vec<u8> {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        socket.write_all(text).await.unwrap();
        let mut buf = vec![0u8; 5 + text.len()];
        tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut buf)).await.unwrap().unwrap();
        buf
    }

    /// The script itself, with no box around it.
    #[cfg(target_os = "linux")]
    struct Here;
    #[cfg(target_os = "linux")]
    impl Spawner for Here {
        fn open(&self, port: u16) -> Opening {
            Box::pin(async move {
                let mut command = tokio::process::Command::new("bash");
                command.args(["-c", CONNECT, &port.to_string()]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true);
                let mut child = command.spawn()?;
                let (write, read) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
                Ok(Pipe { read: Box::new(read), write: Box::new(write), keep: Some(child) })
            })
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_connection_ends_with_its_server_though_the_client_holds_on() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut asked = [0; 4];
            socket.read_exact(&mut asked).await.unwrap();
            socket.write_all(b"the page").await.unwrap();
        });
        let relays = Relays::new(Duration::from_secs(60));
        let local = relays.open("c1", port, &[i64::from(port)], Arc::new(Here)).await.unwrap();
        let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, local)).await.unwrap();
        client.write_all(b"GET ").await.unwrap();
        // Read to the end with its own half still open, as an HTTP/1.0 client does.
        let mut page = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), client.read_to_end(&mut page)).await.expect("the answer ends").unwrap();
        assert_eq!(page, b"the page");
        relays.close("");
    }

    /// [`CONNECT`] to a server that closes at once (`closes`) or never, in a process group of its own.
    /// With `late` the script begins to wait only after a moment, as on a busy PC.
    #[cfg(target_os = "linux")]
    async fn connected(closes: bool, late: bool) -> (tokio::process::Child, tokio::task::JoinHandle<()>) {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = server.local_addr().unwrap().port();
        let serving = tokio::spawn(async move {
            let (_socket, _) = server.accept().await.unwrap();
            if !closes {
                std::future::pending::<()>().await;
            }
        });
        let script = if late { CONNECT.replacen("\nwait ", "\nsleep 0.3\nwait ", 1) } else { CONNECT.to_string() };
        assert_eq!(script != CONNECT, late, "the script has a wait of its own line");
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", &script, &port.to_string()]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        (command.process_group(0).kill_on_drop(true).spawn().unwrap(), serving)
    }

    /// The script is over, and so is every process it started.
    #[cfg(target_os = "linux")]
    async fn ends_and_leaves_nothing(mut child: tokio::process::Child) {
        let group = child.id().unwrap() as i32;
        let ended = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
        let mut left = true;
        for _ in 0..200 {
            // SAFETY: signal 0 only asks whether the group still has a process.
            left = unsafe { libc::kill(-group, 0) } == 0;
            if ended.is_err() || !left {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if left {
            // SAFETY: the group is this test's own (`process_group(0)`) and still has a process.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        assert!(ended.is_ok(), "the script never ended");
        assert!(!left, "a process of the script stayed behind");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_server_that_ended_before_the_script_waits_is_not_missed() {
        for late in [true, false] {
            let (mut child, _serving) = connected(true, late).await;
            let _held_open = child.stdin.take().unwrap();
            ends_and_leaves_nothing(child).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_client_that_ends_first_leaves_no_process_behind() {
        for late in [true, false] {
            let (mut child, serving) = connected(false, late).await;
            drop(child.stdin.take());
            ends_and_leaves_nothing(child).await;
            serving.abort();
        }
    }

    #[tokio::test]
    async fn bytes_go_both_ways_through_a_forward() {
        let server = echo_server().await;
        let relays = Relays::new(IDLE);
        let local = relays.open("chat", server, &[i64::from(server)], straight()).await.unwrap();
        assert_ne!(local, server);
        assert_eq!(round_trip(local, b"hello").await, b"echo:hello");
        assert_eq!(round_trip(local, b"again").await, b"echo:again", "every connection gets its own relay");
    }

    #[tokio::test]
    async fn a_port_the_sandbox_does_not_own_is_refused() {
        let relays = Relays::new(IDLE);
        let err = relays.open("chat", 5173, &[3000], straight()).await.unwrap_err();
        assert_eq!(err, "Port 5173 isn't one this chat's sandbox programs use.");
        assert_eq!(relays.count("chat"), 0);
    }

    #[tokio::test]
    async fn one_forward_per_chat_and_port_is_reused() {
        let server = echo_server().await;
        let relays = Relays::new(IDLE);
        let owned = [i64::from(server)];
        let first = relays.open("chat", server, &owned, straight()).await.unwrap();
        assert_eq!(relays.open("chat", server, &owned, straight()).await.unwrap(), first);
        let other = relays.open("other", server, &owned, straight()).await.unwrap();
        assert_ne!(other, first, "another chat gets its own forward");
        assert_eq!((relays.count("chat"), relays.count("other")), (1, 1));
    }

    #[tokio::test]
    async fn a_freed_port_opens_again_on_the_same_number() {
        let (relays, inside) = (Relays::new(IDLE), echo_server().await);
        let local = relays.open_at("box", inside, 0, straight()).await.unwrap();
        assert!(relays.free_port("box", inside).await && !relays.free_port("box", inside).await);
        assert_eq!(relays.open_at("box made again", inside, local, straight()).await, Ok(local));
    }

    #[tokio::test]
    async fn a_forward_closes_with_its_sandbox_and_when_idle() {
        let server = echo_server().await;
        let owned = [i64::from(server)];
        let relays = Relays::new(IDLE);
        let local = relays.open("chat", server, &owned, straight()).await.unwrap();
        relays.open("other", server, &owned, straight()).await.unwrap();
        assert_eq!(relays.close("chat"), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", local)).await.is_err(), "the cleared chat's listener is gone");
        assert_eq!(relays.count("other"), 1, "other chats keep theirs");
        assert_eq!(relays.close(""), 1, "shutdown closes the rest");

        let quick = Relays::new(Duration::from_millis(100));
        let local = quick.open("chat", server, &owned, straight()).await.unwrap();
        assert_eq!(round_trip(local, b"x").await, b"echo:x");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(quick.count("chat"), 0, "an idle forward closes itself");
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", local)).await.is_err());
    }

    #[tokio::test]
    async fn the_seventeenth_forward_of_a_chat_is_refused() {
        let relays = Relays::new(IDLE);
        let owned: Vec<i64> = (4000..4020).collect();
        for port in 4000..4016u16 {
            relays.open("chat", port, &owned, straight()).await.unwrap();
        }
        let err = relays.open("chat", 4016, &owned, straight()).await.unwrap_err();
        assert!(err.contains("already has 16 forwards"), "{err}");
        assert!(relays.open("other", 4016, &owned, straight()).await.is_ok(), "the cap is per chat");
    }

    /// [`Straight`], counting the relays it starts.
    struct Counting(Arc<AtomicUsize>);
    impl Spawner for Counting {
        fn open(&self, port: u16) -> Opening {
            self.0.fetch_add(1, Ordering::SeqCst);
            Straight.open(port)
        }
    }

    /// A connection through `local` that went through its relay, kept open.
    async fn held(local: u16) -> tokio::net::TcpStream {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        socket.write_all(b"hi").await.unwrap();
        let mut buf = [0u8; 7];
        tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut buf)).await.unwrap().unwrap();
        socket
    }

    /// A connection past the cap: closed at once, no bytes.
    async fn closed_at_once(local: u16) -> bool {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        let _ = socket.write_all(b"hi").await;
        let mut buf = [0u8; 8];
        matches!(tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf)).await, Ok(Ok(0) | Err(_)))
    }

    #[tokio::test]
    async fn the_connection_past_a_forwards_cap_is_closed_and_starts_no_relay() {
        let server = echo_server().await;
        let starts = Arc::new(AtomicUsize::new(0));
        let relays = Relays::with_caps(IDLE, 2, 10);
        let local = relays.open("chat", server, &[i64::from(server)], Arc::new(Counting(Arc::clone(&starts)))).await.unwrap();
        let _a = held(local).await;
        let _b = held(local).await;
        assert!(closed_at_once(local).await, "the third is closed");
        assert_eq!(starts.load(Ordering::SeqCst), 2, "no relay started for it");
        assert_eq!(relays.refused("chat", server), 1);
        assert_eq!((MAX_LIVE_PER_FORWARD, MAX_LIVE_PER_CHAT), (64, 256));
    }

    #[tokio::test]
    async fn a_chats_forwards_share_one_cap() {
        let (one, two) = (echo_server().await, echo_server().await);
        let owned = [i64::from(one), i64::from(two)];
        let relays = Relays::with_caps(IDLE, 5, 3);
        let a = relays.open("chat", one, &owned, straight()).await.unwrap();
        let b = relays.open("chat", two, &owned, straight()).await.unwrap();
        let _held = [held(a).await, held(a).await, held(b).await];
        assert!(closed_at_once(b).await, "the chat's fourth, on another forward, is closed");
        assert_eq!(relays.refused("chat", two), 1);
        let other = relays.open("other", two, &owned, straight()).await.unwrap();
        let _ok = held(other).await; // another chat has its own cap
    }

    #[tokio::test]
    async fn a_closed_connection_frees_its_place() {
        let server = echo_server().await;
        let relays = Relays::with_caps(IDLE, 1, 1);
        let local = relays.open("chat", server, &[i64::from(server)], straight()).await.unwrap();
        drop(held(local).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _again = held(local).await; // the place came back
        assert!(closed_at_once(local).await, "and is taken again");
        assert_eq!(relays.live.lock().unwrap().get("chat"), Some(&1));
    }

    #[test]
    fn refusals_are_logged_once_a_minute() {
        let relays = Relays::new(IDLE);
        let (key, t0) = (("chat".to_string(), 5173), Instant::now());
        assert_eq!(relays.refuse(&key, t0).as_deref(), Some("relay: 1 connections refused on the forward for port 5173"));
        assert_eq!(relays.refuse(&key, t0 + Duration::from_secs(10)), None, "once a minute");
        assert_eq!(relays.refuse(&key, t0 + Duration::from_secs(61)).as_deref(), Some("relay: 3 connections refused on the forward for port 5173"));
        assert_eq!(relays.refused("chat", 5173), 3);
        assert_eq!(relays.refused("chat", 80), 0);
    }

    #[test]
    fn an_open_loopback_port_is_reached_directly() {
        for windows in [true, false] {
            assert_eq!(way(Walls::Off, windows), Ok(Way::Direct));
            assert_eq!(way(Walls::Native { loopback_open: true }, windows), Ok(Way::Direct));
            assert_eq!(way(Walls::Vm, windows), Ok(Way::Vm));
        }
        assert_eq!(Vm { conv_id: "c1".into() }.args(80), ["exec", "-i", "ducky-c1", "bash", "-c", CONNECT, "80"]);
    }

    #[test]
    fn walls_that_never_connected_refuse_the_relay() {
        let no_rules = super::super::walls::wrapper::NO_RULES;
        assert_eq!(walls_from(None, "chat"), Err(no_rules.to_string()), "never read as no walls");
        // Refused before any way is chosen: nothing is forwarded.
        assert_eq!(walls_from(None, "chat").and_then(|walls| way(walls, cfg!(windows))), Err(no_rules.to_string()));
        // Connected: the hook's own answer, unchanged.
        assert_eq!(walls_from(Some(|_| Ok(Walls::Vm)), "chat"), Ok(Walls::Vm));
        assert_eq!(walls_from(Some(|_| Ok(Walls::Off)), "chat"), Ok(Walls::Off));
        assert_eq!(walls_from(Some(|_| Err("the fix".into())), "chat"), Err("the fix".to_string()));
    }

    /// A listener in Ducky's own network is connected to directly; a gone process is an error. The fork path into a walled program's namespace is the live
    /// case c02's (`sandbox_http` to vite under bubblewrap).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_is_made_in_the_listening_processs_namespace() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (pid, port) = (i64::from(std::process::id()), listener.local_addr().unwrap().port());
        let stream = netns::connect(pid, port).expect("connected");
        assert_eq!(stream.peer_addr().unwrap().port(), port);
        drop((stream, listener));
        assert!(netns::connect(i64::from(i32::MAX), port).is_err(), "no such process");
    }

    /// A listener in its own user and network namespace, as bubblewrap makes them: the helper
    /// joins both and its socket reaches it. Prints a skip where the PC refuses user namespaces.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_is_made_inside_another_programs_network_namespace() {
        use std::io::{BufRead, Read};
        let serve = "import socket;s=socket.socket();s.bind(('127.0.0.1',0));s.listen();print(s.getsockname()[1],flush=True);c,_=s.accept();c.sendall(b'inside')";
        let Ok(mut child) = std::process::Command::new("unshare").args(["-rn", "sh", "-c", &format!("ip link set lo up && exec python3 -c \"{serve}\"")]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn() else {
            return eprintln!("skipped: no unshare on this PC");
        };
        let mut line = String::new();
        let _ = std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line);
        let Ok(port) = line.trim().parse::<u16>() else {
            let _ = child.kill();
            return eprintln!("skipped: this PC refuses an unprivileged user namespace (or has no `ip`)");
        };
        let mut stream = netns::connect(i64::from(child.id()), port).expect("connected inside its namespace");
        let mut got = String::new();
        stream.read_to_string(&mut got).unwrap();
        assert_eq!(got, "inside");
        let _ = child.wait();
    }

    #[test]
    fn windows_native_walls_answer_no_native_relay() {
        assert_eq!(way(Walls::Native { loopback_open: false }, true), Err(NO_NATIVE_RELAY.to_string()));
        assert!(NO_NATIVE_RELAY.starts_with("This sandbox's servers can't be reached from outside its walls on Windows."));
        // The walls answer before the port lookup: a port the lookup misses still gets the fix.
        let source = include_str!("relay.rs");
        let body_of = |start: &str| {
            let body = &source[source.find(start).unwrap()..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let body = body_of("async fn program(");
        assert!(body.find("way(walls_of(conv_id)?").unwrap() < body.find("owned_ports(conv_id)").unwrap(), "{body}");
        // A container's published port never meets the programs' walls (`sandbox_http` on 18080
        // answered "can't be reached" for a stack this PC's own browser opened).
        let body = body_of("pub async fn ensure(");
        assert!(body.find("published_ports(conv_id, false)").unwrap() < body.find("program(conv_id, port)").unwrap(), "{body}");
        // Nor does a port of its cluster: `sandbox_http` can fetch what `sandbox_k8s_port` opened.
        assert!(body.find("cluster_options::ports_of").unwrap() < body.find("program(conv_id, port)").unwrap(), "{body}");
        let cluster = |chat: &str| if chat == "mine" { vec![serde_json::json!({"cluster": "ducky-mine", "port": 80, "local": 55823})] } else { Vec::new() };
        let none = |_: &str| Vec::<u16>::new();
        assert!(opened("mine", 55823, none, cluster) && !opened("other", 55823, none, cluster), "only the chat that opened it");
        assert!(!opened("mine", 80, none, cluster), "the service's own number is not this PC's");
        assert!(opened("mine", 18080, |_| vec![18080], |_| Vec::new()));
        // "No relay yet" starts the same everywhere, so a caller can tell it from a failure.
        assert!(way(Walls::Native { loopback_open: false }, true).unwrap_err().starts_with(NO_RELAY_YET));
        // Off Windows a closed loopback (Linux's own network) is relayed into the namespace.
        assert_eq!(way(Walls::Native { loopback_open: false }, false), Ok(Way::Namespace));
    }

    #[test]
    fn the_windows_refusal_names_the_fix() {
        let err = way(Walls::Native { loopback_open: false }, true).unwrap_err();
        assert!(err.ends_with(" Allow local servers for this sandbox in the Sandbox tab (weaker walls), or use a VM sandbox."), "{err}");
        assert_eq!(way(Walls::Native { loopback_open: true }, true), Ok(Way::Direct), "after the Allow: reached directly");
    }
}
