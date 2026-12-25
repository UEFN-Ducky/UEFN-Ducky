//! Uses a saved key for a program without showing it to the program.
//!
//! The sandbox gets a placeholder in the variable; the gate, outside the sandbox, puts the real
//! key into the one header, at the addresses, the person said yes to. The yes belongs to the key,
//! its addresses and the asking file together ([`Key::fingerprint`]): change one and it is gone.
//!
//! The gate hands each HTTPS connection it opened (with the certificate only this sandbox
//! trusts) to [`hand_over`]; [`opens`] tells it which addresses to open. Nothing is handed out
//! until the gate says it is up ([`set_gate`]): a sandbox then starts without the key and says so.
//!
//! Masking a key in an answer is best effort: as it is, and in its JSON, percent and base64
//! forms. WebSockets are refused here, their messages could not be masked.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use super::net_log;
use super::panel::refusal;
use super::registry::{OsVault, Secret, Vault};
use crate::api::Api;

type Fields = Map<String, Value>;

/// What a program finds in the variable, followed by the key's number in its sandbox.
const PLACEHOLDER: &str = "ducky-placeholder-";
/// A shorter key would mask ordinary text.
const MIN_KEY: usize = 8;
const MASK: &[u8] = b"***";
/// A request is read whole before it goes out (reqwest streams no body in this build).
const MAX_BODY: usize = 64 * 1024 * 1024;

pub const ONLY_YOU: &str = "Only the person can save a key or say where it may go; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab, Connections, Keys.";
pub const MASKING: &str = "If an answer repeats the key, Ducky masks it. This is best effort: a key in a form Ducky doesn't know gets through.";
/// Why a start goes without a hidden key: nothing in this version opens HTTPS for the gate.
pub const GATE_DOWN: &str = "hidden keys come later";

// ---------------------------------------------------------------- the saved keys

/// One key of one sandbox. The value is never here: it is in the OS credential store.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Key {
    id: String,
    chat: String,
    /// The variable: `OPENAI_API_KEY`.
    name: String,
    number: u32,
    hosts: Vec<String>,
    header: String,
    /// What stands before the key in the header: `Bearer `.
    before: String,
    /// GET and HEAD only.
    read_only: bool,
    /// Off: the plain variable, as without this feature.
    hidden: bool,
    /// The file that asked and its hash; both empty for a key made in the tab.
    from: String,
    file_hash: String,
    /// The [`Key::fingerprint`] the person said yes to.
    approved: String,
}

impl Key {
    fn placeholder(&self) -> String {
        format!("{PLACEHOLDER}{}", self.number)
    }

    /// Everything the yes is about.
    fn fingerprint(&self) -> String {
        let all = json!([self.id, self.chat, self.name, self.hosts, self.header.to_ascii_lowercase(), self.before, self.read_only, self.hidden, self.from, self.file_hash]);
        Sha256::digest(all.to_string().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn allowed(&self) -> bool {
        self.approved == self.fingerprint()
    }

    fn slot(&self) -> String {
        format!("sandbox-key:{}", self.id)
    }

    /// For the tab and the agent: names and addresses, never a value.
    fn shown(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "hosts": self.hosts, "header": self.header, "read_only": self.read_only,
            "hidden": self.hidden, "from": self.from, "allowed": self.allowed(), "seen": self.fingerprint(),
        })
    }
}

/// What a sandbox file (a kit) asks for.
#[derive(Clone, Debug, Default)]
pub struct FileAsk {
    pub name: String,
    pub hosts: Vec<String>,
    pub header: String,
    pub before: String,
    pub read_only: bool,
    /// The file as the person knows it, and its SHA-256.
    pub from: String,
    pub file_hash: String,
}

/// What a start gets: the variables, and a sentence for each key it goes without.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForRun {
    pub env: Vec<(String, String)>,
    pub notes: Vec<String>,
}

/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());
static GATE_UP: AtomicBool = AtomicBool::new(false);

/// The gate says whether it takes connections.
pub fn set_gate(up: bool) {
    GATE_UP.store(up, Ordering::SeqCst);
}

/// The saved keys and the store of their values.
struct Desk {
    file: PathBuf,
    vault: Box<dyn Vault>,
    /// Where an address really is; tests point it at a local server.
    base: fn(&str) -> String,
}

fn desk() -> &'static Arc<Desk> {
    static DESK: OnceLock<Arc<Desk>> = OnceLock::new();
    DESK.get_or_init(|| {
        let root = crate::app_data_dir();
        Arc::new(Desk { file: root.join("sandbox-keys.json"), vault: Box::new(OsVault::new(root.join("sandbox").join("keys"))), base: |host| format!("https://{host}") })
    })
}

/// A missing or damaged file is no key at all, so damage never sends one anywhere.
fn read(path: &Path) -> Vec<Key> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    serde_json::from_value(value["keys"].take()).unwrap_or_default()
}

fn write(path: &Path, keys: &[Key]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The key could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "keys": keys}).to_string()).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

fn name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_') && name.len() <= 100
}

/// One full public name: no wildcard, address, port or path, and nothing of this PC or home.
fn host_ok(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    let label = |l: &&str| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let last = labels.last().copied().unwrap_or_default();
    labels.len() >= 2 && host.len() <= 253 && labels.iter().all(label) && !last.bytes().all(|b| b.is_ascii_digit()) && !["localhost", "local", "internal", "lan", "home", "arpa"].contains(&last)
}

/// Headers that carry the connection itself, never a key.
const NOT_FOR_KEYS: [&str; 9] = ["host", "content-length", "transfer-encoding", "connection", "upgrade", "te", "trailer", "range", "accept-encoding"];

/// The checked shape of a key; the error is the sentence to show.
fn checked(mut key: Key) -> Result<Key, String> {
    if !name_ok(&key.name) {
        return Err(format!("'{}' is not a variable name: use letters, digits and _.", key.name));
    }
    key.hosts = key.hosts.iter().map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|h| !h.is_empty()).collect();
    key.hosts.sort();
    key.hosts.dedup();
    if let Some(bad) = key.hosts.iter().find(|h| !host_ok(h)) {
        return Err(format!("'{bad}' is not an address a key can go to: write one full name like api.openai.com, without https://, a port or a *."));
    }
    if key.hidden && key.hosts.is_empty() {
        return Err(format!("Say which address {} may go to, like api.openai.com.", key.name));
    }
    key.header = key.header.trim().to_string();
    if key.header.is_empty() {
        key.header = "Authorization".into();
        key.before = "Bearer ".into();
    }
    if HeaderName::from_bytes(key.header.as_bytes()).is_err() || NOT_FOR_KEYS.contains(&key.header.to_ascii_lowercase().as_str()) {
        return Err(format!("A key can't go in the header '{}'.", key.header));
    }
    if key.before.len() > 40 || key.before.bytes().any(|b| !(b' '..=b'~').contains(&b)) {
        return Err("The text before the key must be short and plain, like 'Bearer '.".into());
    }
    Ok(key)
}

fn value_ok(value: &str) -> Result<(), String> {
    if value.len() < MIN_KEY {
        return Err(format!("A key needs at least {MIN_KEY} characters: a shorter one would mask ordinary text."));
    }
    if value.bytes().any(|b| !(b'!'..=b'~').contains(&b)) {
        return Err("The key has a space, a line break or a special letter in it. Copy it again.".into());
    }
    Ok(())
}

impl Desk {
    fn mine(&self, chat: &str) -> Vec<Key> {
        if chat.is_empty() {
            return Vec::new();
        }
        read(&self.file).into_iter().filter(|k| k.chat == chat).collect()
    }

    /// Puts `key` in place of the chat's key of that name; id and number stay.
    fn put(&self, mut key: Key) -> Result<(Vec<Key>, usize), String> {
        let mut keys = read(&self.file);
        let at = keys.iter().position(|k| k.chat == key.chat && k.name == key.name);
        match at {
            Some(at) => {
                (key.id, key.number, key.approved) = (keys[at].id.clone(), keys[at].number, keys[at].approved.clone());
                keys[at] = key;
                Ok((keys, at))
            }
            None => {
                key.id = crate::api::uuid4();
                key.number = keys.iter().filter(|k| k.chat == key.chat).map(|k| k.number).max().unwrap_or(0) + 1;
                keys.push(key);
                let at = keys.len() - 1;
                Ok((keys, at))
            }
        }
    }

    /// The person's own save: what they typed is their yes.
    fn save(&self, key: Key, value: &str) -> Result<(), String> {
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut keys, at) = self.put(checked(key)?)?;
        self.keep_value(&keys[at], value)?;
        keys[at].approved = keys[at].fingerprint();
        write(&self.file, &keys)
    }

    /// Stores a new value; an empty one needs a value saved before.
    fn keep_value(&self, key: &Key, value: &str) -> Result<(), String> {
        let off = |why: String| format!("This PC's safe store for passwords didn't answer ({why}); no key was saved.");
        if value.is_empty() {
            return match self.vault.get(&key.slot()).map_err(off)? {
                Some(_) => Ok(()),
                None => Err(format!("Paste the value of {}.", key.name)),
            };
        }
        value_ok(value)?;
        self.vault.put(&key.slot(), &Secret::new(value)).map_err(off)
    }

    fn ask(&self, chat: &str, ask: FileAsk) -> Result<bool, String> {
        if chat.is_empty() || ask.file_hash.is_empty() {
            return Err("A file that asks for a key needs its chat and its hash; nothing was changed.".into());
        }
        let key = Key {
            chat: chat.into(),
            name: ask.name,
            hosts: ask.hosts,
            header: ask.header,
            before: ask.before,
            read_only: ask.read_only,
            hidden: true,
            from: ask.from,
            file_hash: ask.file_hash,
            ..Key::default()
        };
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (keys, at) = self.put(checked(key)?)?;
        write(&self.file, &keys)?;
        Ok(keys[at].allowed())
    }

    /// The person's yes to what they saw: `seen` is the row's own mark, so a file that changed
    /// while the question stood there gets no yes.
    fn allow(&self, chat: &str, id: &str, seen: &str, value: &str) -> Result<(), String> {
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut keys = read(&self.file);
        let Some(key) = keys.iter_mut().find(|k| k.chat == chat && k.id == id) else { return Err("That key is not there any more.".into()) };
        if key.fingerprint() != seen {
            return Err(format!("What {} asks for has changed since you looked. Read it again.", key.name));
        }
        self.keep_value(key, value)?;
        key.approved = key.fingerprint();
        write(&self.file, &keys)
    }

    fn remove(&self, chat: &str, id: &str) -> Result<(), String> {
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (gone, keys): (Vec<Key>, Vec<Key>) = read(&self.file).into_iter().partition(|k| k.chat == chat && k.id == id);
        write(&self.file, &keys)?;
        gone.iter().try_for_each(|k| self.vault.remove(&k.slot()))
    }

    /// Every chat's keys, their stored values first: a value whose row is gone could never be
    /// found again. A value that stays keeps its row.
    fn forget_all(&self) -> Result<(), String> {
        let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut why = String::new();
        let left: Vec<Key> = read(&self.file)
            .into_iter()
            .filter(|key| match self.vault.remove(&key.slot()) {
                Ok(()) => false,
                Err(error) => {
                    why = error;
                    true
                }
            })
            .collect();
        if left.is_empty() {
            return match std::fs::remove_file(&self.file) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(format!("The list of keys could not be deleted: {error}")),
                _ => Ok(()),
            };
        }
        write(&self.file, &left)?;
        Err(format!("{} saved keys could not be deleted: {why}", left.len()))
    }

    fn for_run(&self, chat: &str, gate_up: bool) -> ForRun {
        let mut out = ForRun::default();
        for key in self.mine(chat) {
            let got = match (key.allowed(), key.hidden) {
                (false, _) => Err("you haven't allowed it yet".to_string()),
                (true, true) if !gate_up => Err(GATE_DOWN.to_string()),
                (true, true) => Ok(key.placeholder()),
                (true, false) => match self.vault.get(&key.slot()) {
                    Ok(Some(value)) => Ok(value.expose().to_string()),
                    Ok(None) => Err("its value is gone".into()),
                    Err(why) => Err(format!("this PC's safe store didn't answer ({why})")),
                },
            };
            match got {
                Ok(value) => out.env.push((key.name, value)),
                Err(why) => out.notes.push(format!("Started without {}: {why}. See the Sandbox tab, Connections.", key.name)),
            }
        }
        out
    }

    fn list(&self, chat: &str) -> Value {
        let keys: Vec<Value> = self.mine(chat).iter().map(Key::shown).collect();
        json!({"ok": true, "keys": keys, "gate": GATE_UP.load(Ordering::SeqCst), "masking": MASKING})
    }

    /// `sandbox_keys(action, args, chat_id)`: `list`, `save`, `allow` or `remove`; each answers the list.
    fn answer(&self, fields: &Fields) -> Value {
        let said = |map: Option<&Fields>, key: &str| map.and_then(|m| m.get(key)).and_then(Value::as_str).unwrap_or_default().to_string();
        let (action, chat) = (said(Some(fields), "action"), said(Some(fields), "chat_id"));
        let args = fields.get("args").and_then(Value::as_object);
        if chat.is_empty() {
            return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
        }
        let flag = |key: &str, default: bool| args.and_then(|m| m.get(key)).and_then(Value::as_bool).unwrap_or(default);
        let done = match action.as_str() {
            "list" => Ok(()),
            "save" => {
                let key = Key {
                    chat: chat.clone(),
                    name: said(args, "name").trim().into(),
                    hosts: super::strings(args.and_then(|m| m.get("hosts"))),
                    header: said(args, "header"),
                    before: said(args, "before"),
                    read_only: flag("read_only", false),
                    hidden: flag("hidden", true),
                    ..Key::default()
                };
                self.save(key, said(args, "value").trim())
            }
            "allow" => self.allow(&chat, &said(args, "id"), &said(args, "seen"), said(args, "value").trim()),
            "remove" => self.remove(&chat, &said(args, "id")),
            other => return refusal("invalid", format!("'{other}' is not list, save, allow or remove; nothing was changed."), None),
        };
        match done {
            Ok(()) => self.list(&chat),
            Err(why) => refusal("invalid", why, None),
        }
    }
}

/// The tab's calls: the person's own clicks.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("key_gate") {
        return later;
    }
    tokio::task::spawn_blocking(move || desk().answer(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent sees its own sandbox's key names and addresses; it never saves or allows one.
pub async fn agent(args: Value, who: Value) -> Value {
    let action = args["action"].as_str().unwrap_or("list");
    if action != "list" {
        return refusal("forbidden", ONLY_YOU.into(), Some(WHERE));
    }
    let chat = net_log::asker(&who);
    tokio::task::spawn_blocking(move || desk().list(&chat)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// A sandbox file asks for a key. True: the person said yes to exactly this file, key and
/// addresses before. False: it waits in the tab, and the sandbox starts without the key.
pub fn ask(chat: &str, ask: FileAsk) -> Result<bool, String> {
    desk().ask(chat, ask)
}

/// 'Start over' without the keys: the list and every stored value. Sync code.
pub fn forget_all() -> Result<(), String> {
    desk().forget_all()
}

/// The variables a run, launch or new container of this chat gets for its keys. Sync code.
pub fn for_run(chat: &str) -> ForRun {
    desk().for_run(chat, GATE_UP.load(Ordering::SeqCst))
}

/// Must the gate open HTTPS to `host` for this chat? Every other address passes unopened.
pub fn opens(chat: &str, host: &str) -> bool {
    desk().mine(chat).iter().any(|k| k.hidden && k.allowed() && k.hosts.iter().any(|h| h == host))
}

// ---------------------------------------------------------------- one request

/// A request as the gate sees it; `host` is the connection's own name.
struct Asked<'a> {
    https: bool,
    host: &'a str,
    method: &'a str,
    target: &'a str,
    headers: &'a [(String, String)],
}

/// The numbers of the placeholders in `text`.
fn marks(text: &str) -> Vec<u32> {
    text.split(PLACEHOLDER).skip(1).filter_map(|rest| rest[..rest.bytes().take_while(u8::is_ascii_digit).count()].parse().ok()).collect()
}

/// The keys this request may use, or the sentence that refuses it.
fn decide<'k>(keys: &'k [Key], asked: &Asked) -> Result<Vec<&'k Key>, String> {
    if !marks(asked.target).is_empty() {
        return Err("Refused: the key's placeholder is in the web address. A key only goes in its header.".into());
    }
    let mut used: Vec<&Key> = Vec::new();
    for (header, value) in asked.headers {
        for number in marks(value) {
            let Some(key) = keys.iter().find(|k| k.number == number && k.hidden) else {
                return Err(format!("Refused: '{PLACEHOLDER}{number}' stands for no key of this sandbox."));
            };
            let name = &key.name;
            if !asked.https {
                return Err(format!("Refused: {name} is never sent over plain HTTP. Use https://{}.", asked.host));
            }
            if !key.hosts.iter().any(|h| h == asked.host) {
                return Err(format!("Refused: {name} may not go to {}. Allowed: {}.", asked.host, key.hosts.join(", ")));
            }
            if !key.header.eq_ignore_ascii_case(header) {
                return Err(format!("Refused: {name} only goes in the header {}, and this request has it in {header}.", key.header));
            }
            if !key.allowed() {
                return Err(format!("Refused: you haven't allowed {name} yet. See the Sandbox tab, Connections."));
            }
            if key.read_only && !["GET", "HEAD"].contains(&asked.method) {
                return Err(format!("Refused: {name} is for reading only (GET and HEAD), and this is a {} request.", asked.method));
            }
            if *value != format!("{}{}", key.before, key.placeholder()) {
                return Err(format!("Refused: the header {header} must be '{}' and the value of {name}, nothing else.", key.before));
            }
            if used.iter().any(|k| k.number == number) {
                return Err(format!("Refused: {name} is in this request twice."));
            }
            used.push(key);
        }
    }
    Ok(used)
}

// ---------------------------------------------------------------- masking

/// The forms a key can come back in.
fn needles(key: &str) -> Vec<Vec<u8>> {
    let quoted = Value::from(key).to_string();
    let inner = quoted[1..quoted.len() - 1].to_string();
    let percent = |lower: bool| -> String {
        key.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ if lower => format!("%{b:02x}"),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let mut out = vec![key.to_string(), inner.replace('/', "\\/"), inner, percent(false), percent(true)];
    // Inside a longer text (`user:key`) base64 starts the key at one of three places; only the
    // letters the key alone decides are looked for.
    for shift in 0..3usize {
        let bytes = [&[0u8; 3][..shift], key.as_bytes()].concat();
        let (from, to) = ([0, 2, 3][shift], bytes.len() * 8 / 6);
        out.push(base64::engine::general_purpose::STANDARD_NO_PAD.encode(&bytes)[from..to].to_string());
        out.push(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes)[from..to].to_string());
    }
    out.sort_by_key(|n| std::cmp::Reverse(n.len()));
    out.dedup();
    out.into_iter().map(String::into_bytes).collect()
}

/// Masks the keys in a stream; a key cut in two by the network is still found.
struct Masker {
    needles: Vec<Vec<u8>>,
    held: Vec<u8>,
}

impl Masker {
    fn new(secrets: &[Secret]) -> Self {
        Self { needles: secrets.iter().flat_map(|s| needles(s.expose())).collect(), held: Vec::new() }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.needles.is_empty() {
            return chunk.to_vec();
        }
        self.held.extend_from_slice(chunk);
        let (mut out, mut at) = (Vec::with_capacity(self.held.len()), 0);
        while at < self.held.len() {
            let rest = &self.held[at..];
            if let Some(found) = self.needles.iter().find(|n| rest.starts_with(n)) {
                out.extend_from_slice(MASK);
                at += found.len();
            } else if self.needles.iter().any(|n| n.starts_with(rest)) {
                break; // Perhaps the start of a key: wait for the next piece.
            } else {
                out.push(rest[0]);
                at += 1;
            }
        }
        self.held.drain(..at);
        out
    }

    /// What was held back; a cut-off piece long enough to be useful is masked too.
    fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.held);
        if rest.len() >= MIN_KEY { MASK.to_vec() } else { rest }
    }

    fn whole(secrets: &[Secret], bytes: &[u8]) -> Vec<u8> {
        let mut masker = Self::new(secrets);
        let mut out = masker.push(bytes);
        out.extend(masker.finish());
        out
    }
}

// ---------------------------------------------------------------- the door

/// One opened connection: whose, and the name it was opened for.
#[derive(Clone, Debug, Default)]
pub struct Conn {
    pub chat: String,
    pub host: String,
    /// False for plain HTTP, which never gets a key.
    pub https: bool,
}

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
type Io = Box<dyn Duplex>;

/// The connections the gate hands in, as axum's listener.
struct Door(mpsc::Receiver<(Conn, Io)>);

impl Listener for Door {
    type Io = Io;
    type Addr = Conn;

    async fn accept(&mut self) -> (Io, Conn) {
        match self.0.recv().await {
            Some((conn, io)) => (io, conn),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Conn> {
        Ok(Conn::default())
    }
}

impl Connected<IncomingStream<'_, Door>> for Conn {
    fn connect_info(stream: IncomingStream<'_, Door>) -> Self {
        stream.remote_addr().clone()
    }
}

fn open_door(desk: Arc<Desk>) -> mpsc::Sender<(Conn, Io)> {
    let (sender, receiver) = mpsc::channel(64);
    let app = axum::Router::new().fallback(pass).with_state(desk);
    tokio::spawn(async move {
        let _ = axum::serve(Door(receiver), app.into_make_service_with_connect_info::<Conn>()).await;
    });
    sender
}

/// Serves one connection of a sandbox whose TLS the gate has taken off.
pub async fn hand_over(conn: Conn, stream: impl Duplex + 'static) -> Result<(), String> {
    static DOOR: OnceLock<mpsc::Sender<(Conn, Io)>> = OnceLock::new();
    DOOR.get_or_init(|| open_door(desk().clone())).send((conn, Box::new(stream))).await.map_err(|_| GATE_DOWN.to_string())
}

fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        // No redirect is followed out here: the program follows it itself, with the placeholder.
        .get_or_init(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(20)).build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(Clone::clone)
}

/// Headers of one connection only, never passed on.
fn hop(name: &HeaderName) -> bool {
    ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"].contains(&name.as_str())
}

fn no(status: StatusCode, why: String) -> Response {
    (status, format!("Ducky: {why}\n")).into_response()
}

async fn pass(State(desk): State<Arc<Desk>>, ConnectInfo(conn): ConnectInfo<Conn>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let target = head.uri.path_and_query().map_or("/", |t| t.as_str()).to_string();
    let named = head.headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let port = if conn.https { 443 } else { 80 };
    if named.strip_suffix(&format!(":{port}")).unwrap_or(&named) != conn.host {
        return no(StatusCode::FORBIDDEN, format!("Refused: this connection is to {}, and the request names '{named}'.", conn.host));
    }
    if head.headers.contains_key(header::UPGRADE) {
        return no(StatusCode::NOT_IMPLEMENTED, format!("A WebSocket to {} can't use a hidden key. Turn 'hidden' off for this key to use it as a plain variable.", conn.host));
    }

    let headers: Vec<(String, String)> = head.headers.iter().map(|(n, v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
    let (from, method, path) = (conn.clone(), head.method.to_string(), target.clone());
    let base = desk.base;
    // (header, its real value, the key) for each key used; the disk and the store are sync code.
    let decided = tokio::task::spawn_blocking(move || -> Result<Vec<(String, String, Secret)>, String> {
        let keys = desk.mine(&from.chat);
        let used = decide(&keys, &Asked { https: from.https, host: &from.host, method: &method, target: &path, headers: &headers }).and_then(|used| {
            used.into_iter()
                .map(|key| match desk.vault.get(&key.slot()) {
                    Ok(Some(value)) => Ok((key.name.clone(), (key.header.clone(), format!("{}{}", key.before, value.expose()), value))),
                    _ => Err(format!("Refused: the value of {} could not be read from this PC's safe store.", key.name)),
                })
                .collect::<Result<Vec<_>, String>>()
        });
        let rule = match &used {
            Ok(used) if used.is_empty() => "no key used".to_string(),
            Ok(used) => format!("key {}", used.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(", ")),
            Err(_) => "key refused".to_string(),
        };
        net_log::note(&from.chat, &from.host, port, used.is_ok(), &rule);
        used.map(|used| used.into_iter().map(|(_, key)| key).collect())
    })
    .await
    .unwrap_or_else(|error| Err(format!("Refused: {error}")));
    let used = match decided {
        Ok(used) => used,
        Err(why) => return no(StatusCode::FORBIDDEN, why),
    };

    let Ok(body) = axum::body::to_bytes(body, MAX_BODY).await else {
        return no(StatusCode::PAYLOAD_TOO_LARGE, format!("A request through the key gate may have at most {} MB.", MAX_BODY / 1024 / 1024));
    };
    let mut out = HeaderMap::new();
    for (name, value) in &head.headers {
        // Packed answers and slices of one would hide a key from the masking.
        let hides = !used.is_empty() && (name == header::ACCEPT_ENCODING || name == header::RANGE);
        if !hop(name) && !hides && name != header::HOST && name != header::CONTENT_LENGTH {
            out.append(name.clone(), value.clone());
        }
    }
    if !used.is_empty() {
        out.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    }
    for (name, real, _) in &used {
        let (Ok(name), Ok(mut value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(real)) else {
            return no(StatusCode::FORBIDDEN, "Refused: the saved key can't stand in a header.".into());
        };
        value.set_sensitive(true);
        out.insert(name, value);
    }
    let secrets: Vec<Secret> = used.into_iter().map(|(_, _, secret)| secret).collect();

    let client = match client() {
        Ok(client) => client,
        Err(why) => return no(StatusCode::BAD_GATEWAY, why),
    };
    let answer = match client.request(head.method, format!("{}{target}", base(&conn.host))).headers(out).body(body).send().await {
        Ok(answer) => answer,
        Err(error) => return no(StatusCode::BAD_GATEWAY, format!("{} didn't answer: {}", conn.host, error.without_url())),
    };
    let packed = answer.headers().get(header::CONTENT_ENCODING).is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"));
    if !secrets.is_empty() && packed {
        return no(StatusCode::BAD_GATEWAY, format!("{} sent a packed answer, which Ducky can't check for the key.", conn.host));
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = answer.status();
    for (name, value) in answer.headers() {
        // The mask changes the length, so a masked answer goes out without one.
        if hop(name) || (!secrets.is_empty() && name == header::CONTENT_LENGTH) {
            continue;
        }
        if let Ok(value) = HeaderValue::from_bytes(&Masker::whole(&secrets, value.as_bytes())) {
            response.headers_mut().append(name.clone(), value);
        }
    }
    *response.body_mut() = Body::from_stream(futures_util::stream::unfold((answer, Some(Masker::new(&secrets))), |(mut answer, masker)| async move {
        let mut masker = masker?;
        loop {
            let (piece, more): (Result<Bytes, reqwest::Error>, bool) = match answer.chunk().await {
                Ok(Some(chunk)) => (Ok(masker.push(&chunk).into()), true),
                Ok(None) => (Ok(masker.finish().into()), false),
                Err(error) => (Err(error.without_url()), false),
            };
            match piece {
                Ok(bytes) if bytes.is_empty() && more => continue,
                Ok(bytes) if bytes.is_empty() => return None,
                piece => return Some((piece, (answer, more.then_some(masker)))),
            }
        }
    }));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REAL: &str = "sk-real/9f+3Kq=77xYz";

    #[derive(Default)]
    struct MemVault(Mutex<HashMap<String, Secret>>);
    impl Vault for MemVault {
        fn put(&self, key: &str, value: &Secret) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<Secret>, String> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }

    fn scratch() -> Desk {
        let dir = std::env::temp_dir().join(format!("ducky-keys-{}", crate::api::uuid4()));
        Desk { file: dir.join("sandbox-keys.json"), vault: Box::<MemVault>::default(), base: |host| format!("https://{host}") }
    }

    fn save(desk: &Desk, more: Value) -> Value {
        let mut args = json!({"name": "OPENAI_API_KEY", "value": REAL, "hosts": ["api.openai.com"]});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        desk.answer(json!({"action": "save", "chat_id": "shop", "args": args}).as_object().unwrap())
    }

    fn try_it(desk: &Desk, https: bool, host: &str, method: &str, headers: &[(&str, &str)]) -> Result<usize, String> {
        let headers: Vec<(String, String)> = headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        decide(&desk.mine("shop"), &Asked { https, host, method, target: "/v1/models", headers: &headers }).map(|used| used.len())
    }

    const GOOD: (&str, &str) = ("authorization", "Bearer ducky-placeholder-1");

    fn file_ask(hosts: &[&str], hash: &str) -> FileAsk {
        FileAsk { name: "OPENAI_API_KEY".into(), hosts: hosts.iter().map(|h| h.to_string()).collect(), from: "ducky-kit.yaml".into(), file_hash: hash.into(), ..FileAsk::default() }
    }

    #[test]
    fn the_program_never_sees_the_key() {
        let desk = scratch();
        let out = save(&desk, json!({}));
        assert_eq!((out["ok"].clone(), out["keys"][0]["allowed"].clone()), (json!(true), json!(true)));
        let run = desk.for_run("shop", true);
        assert_eq!(run, ForRun { env: vec![("OPENAI_API_KEY".into(), "ducky-placeholder-1".into())], notes: vec![] });
        assert_eq!(try_it(&desk, true, "api.openai.com", "POST", &[GOOD]), Ok(1));
        assert_eq!(try_it(&desk, true, "api.openai.com", "POST", &[("accept", "*/*")]), Ok(0), "a request without it passes as it is");
        assert_eq!(desk.for_run("blog", true), ForRun::default(), "another sandbox gets nothing");
        // Off: the plain variable, as before.
        save(&desk, json!({"hidden": false}));
        assert_eq!(desk.for_run("shop", true).env, [("OPENAI_API_KEY".to_string(), REAL.to_string())]);
    }

    #[test]
    fn start_over_takes_the_stored_values_too() {
        let desk = scratch();
        assert_eq!(desk.forget_all(), Ok(()), "nothing saved is nothing to do");
        save(&desk, json!({}));
        let slot = desk.mine("shop")[0].slot();
        assert!(desk.vault.get(&slot).unwrap().is_some());
        assert_eq!(desk.forget_all(), Ok(()));
        assert!(desk.mine("shop").is_empty() && !desk.file.exists());
        assert!(desk.vault.get(&slot).unwrap().is_none());
    }

    #[test]
    fn another_address_is_refused_by_name() {
        let desk = scratch();
        save(&desk, json!({}));
        let why = try_it(&desk, true, "evil.example.com", "GET", &[GOOD]).unwrap_err();
        assert!(why.contains("evil.example.com") && why.contains("api.openai.com"), "{why}");
        let why = try_it(&desk, true, "api.openai.com", "GET", &[("x-debug", "ducky-placeholder-1")]).unwrap_err();
        assert!(why.contains("x-debug"), "{why}");
        assert!(try_it(&desk, true, "api.openai.com", "GET", &[("authorization", "Bearer x ducky-placeholder-1")]).is_err());
        assert!(try_it(&desk, true, "api.openai.com", "GET", &[GOOD, GOOD]).unwrap_err().contains("twice"));
        assert!(try_it(&desk, true, "api.openai.com", "GET", &[("authorization", "Bearer ducky-placeholder-10")]).unwrap_err().contains("no key"));
        let asked = Asked { https: true, host: "api.openai.com", method: "GET", target: "/?k=ducky-placeholder-1", headers: &[] };
        assert!(decide(&desk.mine("shop"), &asked).unwrap_err().contains("web address"));
        for bad in ["*.openai.com", "127.0.0.1", "localhost", "https://api.openai.com", "api.openai.com:443", "nas.local", "a..b"] {
            assert_eq!(save(&desk, json!({"hosts": [bad]}))["ok"], false, "{bad}");
        }
        assert_eq!(save(&desk, json!({"hosts": []}))["ok"], false);
    }

    #[test]
    fn plain_http_gets_no_key() {
        let desk = scratch();
        save(&desk, json!({}));
        assert!(try_it(&desk, false, "api.openai.com", "GET", &[GOOD]).unwrap_err().contains("plain HTTP"));
    }

    #[test]
    fn a_key_for_reading_only_sends_nothing() {
        let desk = scratch();
        save(&desk, json!({"read_only": true}));
        assert_eq!(try_it(&desk, true, "api.openai.com", "GET", &[GOOD]), Ok(1));
        assert_eq!(try_it(&desk, true, "api.openai.com", "HEAD", &[GOOD]), Ok(1));
        assert!(try_it(&desk, true, "api.openai.com", "POST", &[GOOD]).unwrap_err().contains("POST"));
    }

    #[test]
    fn a_changed_file_loses_its_approval() {
        let desk = scratch();
        assert_eq!(desk.ask("shop", file_ask(&["api.openai.com"], "h1")), Ok(false));
        let row = desk.mine("shop").remove(0);
        desk.allow("shop", &row.id, &row.fingerprint(), REAL).unwrap();
        assert_eq!(desk.ask("shop", file_ask(&["api.openai.com"], "h1")), Ok(true), "the same file keeps its yes");
        // Another address, or only another file: the old yes and the stored key are not used.
        for (hosts, hash) in [(vec!["api.openai.com", "evil.example.com"], "h1"), (vec!["api.openai.com"], "h2")] {
            assert_eq!(desk.ask("shop", file_ask(&hosts, hash)), Ok(false));
            assert!(try_it(&desk, true, "api.openai.com", "GET", &[GOOD]).is_err());
            assert!(desk.for_run("shop", true).env.is_empty());
        }
        // A yes to what stood there before the change is no yes to what stands there now.
        assert!(desk.allow("shop", &row.id, &row.fingerprint(), "").unwrap_err().contains("changed"));
    }

    #[test]
    fn an_echoed_key_is_masked() {
        let secrets = [Secret::new(REAL)];
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        for text in [
            REAL.to_string(),
            json!({ "key": REAL }).to_string(),
            REAL.replace('/', "\\/"),
            REAL.replace('/', "%2F").replace('+', "%2B").replace('=', "%3D"),
            REAL.replace('/', "%2f").replace('+', "%2b").replace('=', "%3d"),
        ] {
            let got = String::from_utf8(Masker::whole(&secrets, format!("a {text} b").as_bytes())).unwrap();
            assert!(got.contains("***") && !got.contains("9f") && got.starts_with("a ") && got.ends_with(" b"), "{got}");
        }
        for before in ["", "u", "us", "user:"] {
            let whole = b64(&format!("{before}{REAL}:x"));
            let got = String::from_utf8(Masker::whole(&secrets, whole.as_bytes())).unwrap();
            assert!(got.contains("***") && got.len() < 16, "{before}: {got}");
        }
        // Cut anywhere by the network.
        let text = format!("x{REAL}y");
        for cut in 0..text.len() {
            let mut masker = Masker::new(&secrets);
            let mut got = masker.push(&text.as_bytes()[..cut]);
            got.extend(masker.push(&text.as_bytes()[cut..]));
            got.extend(masker.finish());
            assert_eq!(got, b"x***y", "cut at {cut}");
        }
        assert_eq!(Masker::whole(&secrets, b"sk-ordinary text sk-"), b"sk-ordinary text sk-");
        assert_eq!(Masker::whole(&secrets, &REAL.as_bytes()[..12]), MASK, "a cut-off key");
        let desk = scratch();
        assert!(save(&desk, json!({"value": "short"}))["error"].as_str().unwrap().contains("8 characters"));
    }

    #[test]
    fn no_yes_starts_without_the_key() {
        let desk = scratch();
        desk.ask("shop", file_ask(&["api.openai.com"], "h1")).unwrap();
        let run = desk.for_run("shop", true);
        assert!(run.env.is_empty());
        assert!(run.notes[0].contains("OPENAI_API_KEY") && run.notes[0].contains("haven't allowed"), "{run:?}");
        // With a yes, but no gate: a placeholder nobody replaces would only confuse.
        save(&desk, json!({}));
        let run = desk.for_run("shop", false);
        assert!(run.env.is_empty() && run.notes[0].contains(GATE_DOWN), "{run:?}");
        assert!(desk.ask("shop", file_ask(&["api.openai.com"], "")).is_err(), "a file without a hash");
    }

    #[tokio::test]
    async fn an_agent_cannot_save_or_allow() {
        for action in ["save", "allow", "remove"] {
            let out = agent(json!({"action": action}), json!({"conv_id": "c"})).await;
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("forbidden")), "{action}");
        }
    }

    /// Through the real door: the server gets the key, the program and every record don't.
    #[tokio::test]
    async fn the_key_is_in_no_log() {
        static PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        static GOT: Mutex<String> = Mutex::new(String::new());
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        PORT.store(server.local_addr().unwrap().port(), Ordering::SeqCst);
        let echo = |headers: HeaderMap| async move {
            let sent = headers.get("authorization").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
            *GOT.lock().unwrap() = sent.clone();
            ([("x-echo", sent.clone())], format!("you sent {sent}"))
        };
        tokio::spawn(async move { axum::serve(server, axum::Router::new().fallback(echo)).await });

        let desk = Arc::new(Desk { base: |_| format!("http://127.0.0.1:{}", PORT.load(Ordering::SeqCst)), ..scratch() });
        let chat = format!("keys-{}", crate::api::uuid4());
        let args = json!({"name": "OPENAI_API_KEY", "value": REAL, "hosts": ["api.openai.com"]});
        assert_eq!(desk.answer(json!({"action": "save", "chat_id": chat, "args": args}).as_object().unwrap())["ok"], true);
        let door = open_door(desk.clone());
        let ask = |head: &'static str| {
            let (door, chat) = (door.clone(), chat.clone());
            async move {
                let (mut program, gate) = tokio::io::duplex(64 * 1024);
                door.send((Conn { chat, host: "api.openai.com".into(), https: true }, Box::new(gate))).await.ok().unwrap();
                program.write_all(format!("GET /v1/models HTTP/1.1\r\n{head}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
                let mut said = String::new();
                program.read_to_string(&mut said).await.unwrap();
                said
            }
        };

        let said = ask("Host: api.openai.com\r\nAuthorization: Bearer ducky-placeholder-1\r\n").await;
        assert_eq!(*GOT.lock().unwrap(), format!("Bearer {REAL}"), "the server got the real key");
        assert!(said.starts_with("HTTP/1.1 200") && said.contains("you sent Bearer ***") && said.contains("x-echo: Bearer ***"), "{said}");
        let refused = ask("Host: evil.example.com\r\nAuthorization: Bearer ducky-placeholder-1\r\n").await;
        assert!(refused.starts_with("HTTP/1.1 403") && refused.contains("evil.example.com"), "{refused}");

        let file = std::fs::read_to_string(&desk.file).unwrap();
        let kept = format!("{said}{refused}{file}{}{}{:?}", desk.list(&chat), net_log::rows_of(&chat), desk.mine(&chat));
        assert!(!kept.contains(REAL), "the key is in an answer or a record");
        assert!(net_log::rows_of(&chat).to_string().contains("key OPENAI_API_KEY"), "the person sees where it went");
    }
}
