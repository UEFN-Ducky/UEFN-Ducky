//! Names instead of port numbers: `<service>.<project>.localhost`.
//!
//! One small forwarder on 127.0.0.1 reads a request's Host header and hands the connection to the
//! published port of that service. Browsers send every `*.localhost` name to this PC by
//! themselves; other programs may not, so the port number stays and keeps working. No hosts file
//! and no admin rights. A host Ducky did not name is refused, so a website that points its own
//! name at 127.0.0.1 (DNS rebinding) reaches nothing.
//!
//! On a Mac, Safari asks the system for the name, and macOS knows `*.localhost` from version 26 on:
//! before that the link comes with a sentence ([`browser_hint`]).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, TcpStream as StdStream};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::inventory;
use super::panel::unsupported;
use super::resource_control::Service;
use crate::api::Api;

type Fields = Map<String, Value>;

/// The browser's own port, else this one, which the link then shows. Linux and macOS give the first
/// one on 127.0.0.1 to an administrator only; it is never taken on every address instead.
const PORTS: [u16; 2] = [80, 7680];
const MAX_HEAD: usize = 64 * 1024;
const HEAD_WAIT: Duration = Duration::from_secs(15);
/// Connections at once: a page opens a handful, a stuck one ends with its service.
const MAX_OPEN: usize = 512;

/// The `ducky-<chat>-` Ducky puts before a stack's or container's name (`plainName.ts`).
static OWNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ducky-(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{8})-(.+)$").expect("owner"));

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The name its chat gave it, as one part of a host name.
fn part(name: &str) -> String {
    let plain = OWNER.captures(name).and_then(|found| found.get(1)).map_or(name, |found| found.as_str());
    let dashed: String = plain.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let words: Vec<&str> = dashed.split('-').filter(|word| !word.is_empty()).collect();
    words.join("-").chars().take(40).collect::<String>().trim_matches('-').to_string()
}

// ---------------------------------------------------------------- who has which name

/// A service as its owner knows it: chat, project, service.
type Who = (String, String, String);

/// Every name given out in this run. A name stays with its service when that stops, so a link
/// never opens another chat's service of the same name.
/// ponytail: in memory only; after a restart two chats' same names can trade their numbers.
#[derive(Default)]
struct Book(HashMap<String, Who>);

impl Book {
    /// `web.shop.localhost`; `web-2.shop.localhost` when another project has that one.
    fn name(&mut self, who: &Who) -> Option<String> {
        if let Some((host, _)) = self.0.iter().find(|(_, other)| *other == who) {
            return Some(host.clone());
        }
        let (project, service) = (part(&who.1), part(&who.2));
        if service.is_empty() {
            return None;
        }
        // A container on its own has no project: `web.localhost`.
        let end = if project.is_empty() { ".localhost".to_string() } else { format!(".{project}.localhost") };
        let host = (1..1000).map(|n| if n == 1 { format!("{service}{end}") } else { format!("{service}-{n}{end}") }).find(|host| !self.0.contains_key(host))?;
        self.0.insert(host.clone(), who.clone());
        Some(host)
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Mutex::default);

/// The published port of `who` now; None while it doesn't run.
fn port_of(services: &[Service], who: &Who) -> Option<u16> {
    services.iter().find(|s| s.running && s.owner == who.0 && s.project == who.1 && s.service == who.2).and_then(|s| s.ports.first().copied())
}

/// The port behind a Host header, for names Ducky gave out only.
fn target(book: &Book, services: &[Service], host: &str) -> Option<u16> {
    let host = host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(name, _)| name);
    port_of(services, book.0.get(&host.trim_end_matches('.').to_lowercase())?)
}

// ---------------------------------------------------------------- the forwarder

type Lookup = Arc<dyn Fn(&str) -> Option<u16> + Send + Sync>;

/// Whether a program already answers on 127.0.0.1:`port`. Windows lets a second program take the
/// address of one that listens on every address, which would cut the person's own server off.
fn answered(port: u16) -> bool {
    StdStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_millis(300)).is_ok()
}

/// The first of `ports` that is free, on loopback only.
fn listen(ports: &[u16]) -> Option<(std::net::TcpListener, u16)> {
    ports.iter().filter(|port| **port == 0 || !answered(**port)).find_map(|port| {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).ok()?;
        listener.set_nonblocking(true).ok()?;
        let at = listener.local_addr().ok()?.port();
        Some((listener, at))
    })
}

/// The forwarder's port, started at the first name asked for. None: no port was free (looked at
/// again at the next ask) or no runtime runs here.
fn started() -> Option<u16> {
    static PORT: Mutex<Option<u16>> = Mutex::new(None);
    let mut port = locked(&PORT);
    if port.is_none() {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (listener, at) = listen(&PORTS)?;
        let _in = runtime.enter();
        let listener = TcpListener::from_std(listener).ok()?;
        runtime.spawn(serve(listener, Arc::new(|host: &str| target(&locked(&BOOK), &inventory::services(), host))));
        *port = Some(at);
    }
    *port
}

async fn serve(listener: TcpListener, lookup: Lookup) {
    let room = Arc::new(tokio::sync::Semaphore::new(MAX_OPEN));
    loop {
        let Ok(place) = room.clone().acquire_owned().await else { return };
        match listener.accept().await {
            Ok((stream, _)) => {
                let lookup = lookup.clone();
                tokio::spawn(async move {
                    let _place = place;
                    let _ = forward(stream, lookup).await;
                });
            }
            // Out of handles for a moment: not a reason to spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// The one Host of a request's head. None: none, or two that could be read differently.
fn host_of(head: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(head).ok()?;
    let mut hosts = text.split("\r\n").skip(1).filter_map(|line| line.split_once(':')).filter(|(name, _)| name.trim().eq_ignore_ascii_case("host")).map(|(_, value)| value.trim());
    let host = hosts.next()?;
    hosts.next().is_none().then(|| host.to_string())
}

/// Reads one request's head, then passes everything both ways as it is: later requests of the
/// connection and WebSockets need nothing more (a browser keeps one connection per name).
async fn forward(mut from: TcpStream, lookup: Lookup) -> std::io::Result<()> {
    let mut head = Vec::new();
    let read = async {
        let mut chunk = [0u8; 4096];
        loop {
            let n = from.read(&mut chunk).await?;
            head.extend_from_slice(&chunk[..n]);
            if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok::<_, std::io::Error>(Some(end));
            }
            if n == 0 || head.len() > MAX_HEAD {
                return Ok(None);
            }
        }
    };
    let Ok(Some(end)) = tokio::time::timeout(HEAD_WAIT, read).await.map_err(std::io::Error::other)? else { return Ok(()) };
    let Some(host) = host_of(&head[..end]) else { return say(from, "400 Bad Request", "This request names no host.").await };
    // The cached listing is behind a lock: off the async threads.
    #[allow(clippy::disallowed_methods)] // a short cache read
    let port = tokio::task::spawn_blocking(move || lookup(&host)).await.ok().flatten();
    let Some(port) = port else { return say(from, "403 Forbidden", "No running service of UEFN Ducky has this name.").await };
    let Ok(mut to) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else { return say(from, "502 Bad Gateway", "The service does not answer yet.").await };
    to.write_all(&head).await?;
    tokio::io::copy_bidirectional(&mut from, &mut to).await.map(drop)
}

async fn say(mut to: TcpStream, status: &str, words: &str) -> std::io::Result<()> {
    to.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{words}", words.len()).as_bytes()).await?;
    to.shutdown().await
}

// ---------------------------------------------------------------- the links

fn link(host: &str, port: u16) -> String {
    if port == 80 { format!("http://{host}") } else { format!("http://{host}:{port}") }
}

/// The link by name to a published service; None = it has none (not published, not running, or
/// no port for the forwarder). The port number beside it works either way.
pub fn name_for(chat: &str, project: &str, service: &str) -> Option<String> {
    // A caller may have the plain names or the engine's: both mean the same service.
    let services = inventory::services();
    let found = services.iter().find(|s| s.owner == chat && part(&s.project) == part(project) && part(&s.service) == part(service))?;
    let who = (found.owner.clone(), found.project.clone(), found.service.clone());
    port_of(&services, &who)?;
    let port = started()?;
    let host = locked(&BOOK).name(&who)?;
    Some(link(&host, port))
}

#[cfg(any(target_os = "macos", test))]
const NOT_IN_SAFARI: &str = "Safari opens this name from macOS 26 on. On this Mac use Chrome or Firefox, or 127.0.0.1 with the port number.";

/// What `sw_vers -productVersion` says about names in Safari: None from macOS 26 on, and when the
/// version can't be read.
#[cfg(any(target_os = "macos", test))]
fn hint_for(version: &str) -> Option<&'static str> {
    let major: u32 = version.trim().split('.').next()?.parse().ok()?;
    (major < 26).then_some(NOT_IN_SAFARI)
}

/// The sentence beside a link by name where this PC's own browser can't open it. Asked once; it may
/// start a program, so call it from sync code.
pub fn browser_hint() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        static HINT: LazyLock<Option<&'static str>> = LazyLock::new(|| {
            #[allow(clippy::disallowed_methods)] // sync code only, once
            let said = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").stdin(std::process::Stdio::null()).output().ok()?;
            hint_for(&String::from_utf8_lossy(&said.stdout))
        });
        *HINT
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Every running, published service with its link; `chat` "" = every chat's.
fn listed(chat: &str) -> Value {
    let rows: Vec<Value> = inventory::services()
        .iter()
        .filter(|s| s.running && !s.ports.is_empty() && (chat.is_empty() || s.owner == chat))
        .map(|s| json!({"chat_id": s.owner, "project": s.project, "service": s.service, "ports": s.ports, "url": name_for(&s.owner, &s.project, &s.service)}))
        .collect();
    let mut out = json!({"ok": true, "names": rows});
    if let Some(hint) = browser_hint().filter(|_| !rows.is_empty()) {
        out["note"] = hint.into();
    }
    out
}

async fn list(chat: String) -> Value {
    #[allow(clippy::disallowed_methods)] // a short cache read
    tokio::task::spawn_blocking(move || listed(&chat)).await.unwrap_or_else(|error| super::panel::refusal("unknown", error.to_string(), None))
}

fn chat_in(value: &Value) -> String {
    value.as_str().or_else(|| ["conv_id", "chat_id", "chat"].iter().find_map(|key| value[*key].as_str())).unwrap_or_default().to_string()
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("names") {
        return later;
    }
    match args.get("action").and_then(Value::as_str).unwrap_or("list") {
        "list" => list(chat_in(&Value::Object(args))).await,
        _ => unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. Its own services only.
pub async fn agent(_args: Value, who: Value) -> Value {
    if let Some(later) = super::platform_notice::later_here("names") {
        return later;
    }
    match chat_in(&who) {
        chat if chat.is_empty() => super::panel::refusal("invalid", "Which chat asks is not known, so no names are listed.".into(), None),
        chat => list(chat).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(chat: &str, project: &str, service: &str) -> Who {
        (chat.into(), project.into(), service.into())
    }

    /// Answers each connection with `answer` after its head, then echoes what follows.
    async fn service(answer: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = [0u8; 4096];
                    let _ = stream.read(&mut head).await;
                    let _ = stream.write_all(answer.as_bytes()).await;
                    while let Ok(n @ 1..) = stream.read(&mut head).await {
                        let _ = stream.write_all(&head[..n]).await;
                    }
                });
            }
        });
        port
    }

    async fn forwarder(names: Vec<(&'static str, u16)>) -> u16 {
        let (listener, port) = listen(&[0]).unwrap();
        tokio::spawn(serve(TcpListener::from_std(listener).unwrap(), Arc::new(move |host: &str| names.iter().find(|(name, _)| *name == host).map(|(_, port)| *port))));
        port
    }

    async fn ask(port: u16, host: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await.unwrap();
        let mut said = vec![0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut said)).await.unwrap().unwrap();
        String::from_utf8_lossy(&said[..n]).into_owned()
    }

    #[tokio::test]
    async fn a_name_reaches_its_service() {
        let (web, api) = (service("HTTP/1.1 200 OK\r\n\r\nweb").await, service("HTTP/1.1 200 OK\r\n\r\napi").await);
        let port = forwarder(vec![("web.shop.localhost", web), ("api.shop.localhost", api)]).await;
        assert!(ask(port, "web.shop.localhost").await.ends_with("web"));
        assert!(ask(port, "api.shop.localhost").await.ends_with("api"));
    }

    #[tokio::test]
    async fn an_unknown_host_is_refused() {
        let port = forwarder(vec![("web.shop.localhost", service("HTTP/1.1 200 OK\r\n\r\nweb").await)]).await;
        for host in ["evil.example", "127.0.0.1", "localhost", "web.shop.localhost.evil.example"] {
            assert!(ask(port, host).await.starts_with("HTTP/1.1 403"), "{host}");
        }
        assert_eq!(host_of(b"GET / HTTP/1.1\r\nHost: a.localhost\r\nhost: b"), None, "two hosts");
        assert_eq!(host_of(b"GET / HTTP/1.1\r\nAccept: */*"), None);
    }

    #[test]
    fn an_older_mac_is_told_that_safari_cant_open_a_name() {
        for old in ["15.7.1\n", "14.4", "13"] {
            assert!(hint_for(old).unwrap().contains("port number"), "{old}");
        }
        for fine in ["26.0\n", "27.1", "", "unknown"] {
            assert_eq!(hint_for(fine), None, "{fine}");
        }
        if !cfg!(target_os = "macos") {
            assert_eq!(browser_hint(), None);
        }
    }

    #[test]
    fn two_projects_with_the_same_service_stay_apart() {
        let mut book = Book::default();
        let (a, b, c) = (who("chat-a", "shop", "web"), who("chat-b", "shop", "web"), who("chat-a", "blog", "web"));
        assert_eq!(book.name(&a).unwrap(), "web.shop.localhost");
        assert_eq!(book.name(&b).unwrap(), "web-2.shop.localhost");
        assert_eq!(book.name(&c).unwrap(), "web.blog.localhost");
        assert_eq!(book.name(&a).unwrap(), "web.shop.localhost", "a name stays");
        assert_eq!(book.name(&who("chat-a", "", "ducky-0123abcd-My_App")).unwrap(), "my-app.localhost");
        assert_eq!(book.name(&who("chat-a", "ducky-0123abcd-shop", "db")).unwrap(), "db.shop.localhost");
        assert_eq!(book.name(&who("chat-a", "shop", "__")), None);
    }

    #[tokio::test]
    async fn a_websocket_passes() {
        let web = service("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await;
        let port = forwarder(vec![("web.shop.localhost", web)]).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(b"GET /ws HTTP/1.1\r\nHost: web.shop.localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
        let mut said = [0u8; 512];
        let n = stream.read(&mut said).await.unwrap();
        assert!(said[..n].starts_with(b"HTTP/1.1 101"));
        for frame in [&[0x81u8, 0x02, b'h', b'i'][..], &[0x82, 0x01, 0xFF]] {
            stream.write_all(frame).await.unwrap();
            let mut back = vec![0u8; frame.len()];
            tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut back)).await.unwrap().unwrap();
            assert_eq!(back, frame);
        }
    }

    #[test]
    fn a_taken_port_80_falls_back() {
        // Stands in for port 80: a server of the person's own.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = taken.local_addr().unwrap().port();
        let (_listener, port) = listen(&[busy, 0]).unwrap();
        assert_ne!(port, busy);
        assert!(listen(&[busy]).is_none());
        assert_eq!(link("web.shop.localhost", 80), "http://web.shop.localhost");
        assert_eq!(link("web.shop.localhost", PORTS[1]), "http://web.shop.localhost:7680");
    }
}
