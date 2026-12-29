//! Downloads and pulls through the person's proxy.
//!
//! The first that is set wins: a typed proxy (or "none"), `HTTPS_PROXY` / `HTTP_PROXY`, the
//! system's proxy, direct. Everything is read again for each use, so a VPN that changes the
//! system's proxy counts without a restart.
//!
//! Two places can differ: Ducky's own downloads ([`Place::Downloads`], `fetch.rs`) and what the
//! VM does ([`Place::Vm`]: pulls, and variables in builds and containers when switched on). The
//! VM's follows the first until it is set. `http.rs` and `mcp.rs` talk to this PC and never
//! come here.
//!
//! The password is in the OS credential store. It leaves it for the request itself and for one
//! file in the VM (0600, sent over stdin): never an argv, a log or an answer to the tab.

#![allow(clippy::disallowed_methods)] // files, programs and the credential store: only inside spawn_blocking

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::Url;
use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::registry::{OsVault, Secret, Vault};
use super::vm::Machine;
use crate::api::Api;

type Fields = Map<String, Value>;

/// The Test button's small download: a file of the host most set-up downloads come from.
const TEST_URL: &str = "https://github.com/robots.txt";
/// What the VM's one proxy setting is picked for: pulls are what it is there for.
const VM_URL: &str = "https://registry-1.docker.io/v2/";
/// How long one answer of a PAC script counts, and how long a lookup may take.
const PAC_KEPT: Duration = Duration::from_secs(60);
const PAC_WAIT: Duration = Duration::from_secs(5);
/// Never through a proxy in the VM: itself, and names only the engine knows.
const VM_ALWAYS_DIRECT: [&str; 5] = ["localhost", "127.0.0.1", "::1", ".localhost", "host.containers.internal"];

// ---------------------------------------------------------------- one proxy

#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    /// `http`, `https` or `socks5`.
    scheme: String,
    host: String,
    port: u16,
    user: String,
    password: Secret,
}

/// Never the login.
impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.address())
    }
}

impl Proxy {
    /// `proxy.firm:8080`, `http://user:pass@proxy.firm:8080`, `socks5://10.0.0.1:1080`.
    pub fn parse(text: &str) -> Result<Proxy, String> {
        let text = text.trim();
        let whole = if text.contains("://") { text.to_string() } else { format!("http://{text}") };
        // The text may hold a password: no error repeats it.
        let url = Url::parse(&whole).map_err(|_| "That is not a proxy address. Write it like proxy.firm:8080.".to_string())?;
        let scheme = match url.scheme() {
            "http" => "http",
            "https" => "https",
            "socks5" | "socks5h" | "socks" => "socks5",
            other => return Err(format!("A proxy can be http, https or socks5, not {other}.")),
        };
        let host = url.host_str().unwrap_or_default().to_lowercase();
        // Written into a settings file and shell variables in the VM: a plain host only.
        if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c)) {
            return Err("That is not a proxy address. Write it like proxy.firm:8080.".into());
        }
        let port = url.port_or_known_default().unwrap_or(1080);
        let login = |part: &str| super::fetch::percent_decode(part);
        Ok(Proxy { scheme: scheme.into(), host, port, user: login(url.username()), password: Secret::new(login(url.password().unwrap_or_default())) })
    }

    fn with_login(mut self, user: &str, password: Option<Secret>) -> Proxy {
        if !user.is_empty() {
            self.user = user.into();
            self.password = password.unwrap_or_else(|| Secret::new(""));
        }
        self
    }

    /// As the person reads it: `proxy.firm:8080`, with the scheme when it isn't http.
    pub fn shown(&self) -> String {
        if self.scheme == "http" { format!("{}:{}", self.host, self.port) } else { self.address() }
    }

    fn address(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host, self.port)
    }

    /// With the login in it: only for the VM's private file ([`vm_conf`], [`vm_test`]).
    fn address_with_login(&self) -> String {
        if self.user.is_empty() {
            return self.address();
        }
        format!("{}://{}:{}@{}:{}", self.scheme, percent_encode(&self.user), percent_encode(self.password.expose()), self.host, self.port)
    }

    /// For Ducky's own client. `by_name`: a SOCKS proxy looks the name up itself (an HTTP proxy
    /// always does).
    pub fn for_client(&self, by_name: bool) -> Result<reqwest::Proxy, String> {
        let address = if by_name && self.scheme == "socks5" { self.address().replacen("socks5:", "socks5h:", 1) } else { self.address() };
        let proxy = reqwest::Proxy::all(&address).map_err(|error| format!("the proxy {} can't be used: {error}", self.shown()))?;
        Ok(if self.user.is_empty() { proxy } else { proxy.basic_auth(&self.user, self.password.expose()) })
    }

    /// `text` without the password, plain or as a URL has it.
    fn scrub(&self, text: &str) -> String {
        let plain = self.password.expose();
        if plain.is_empty() {
            return text.to_string();
        }
        text.replace(plain, "***").replace(&percent_encode(plain), "***")
    }

    fn on_this_pc(&self) -> bool {
        is_loopback(&self.host)
    }
}

fn percent_encode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    host == "localhost" || host.ends_with(".localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

// ---------------------------------------------------------------- addresses to skip

/// Whether `host` is on the list: `firm.local`, `.firm.local` and `*.firm.local` (the name and
/// all under it), `10.*`, `10.0.0.0/8`, `<local>` (a name without a dot) and `*`.
pub fn skipped(host: &str, list: &[String]) -> bool {
    let host = host.trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    let ip = host.parse::<IpAddr>().ok();
    list.iter().any(|entry| {
        let entry = entry.trim().to_lowercase();
        let bare = entry.trim_start_matches("*.").trim_start_matches('.');
        if entry.is_empty() || bare.is_empty() {
            false
        } else if entry == "<local>" {
            ip.is_none() && !host.contains('.')
        } else if let (Some(ip), Some((net, bits))) = (ip, bare.split_once('/')) {
            in_net(ip, net, bits)
        } else if bare.contains('*') {
            wildcard(bare, &host)
        } else {
            host == bare.trim_matches(['[', ']']) || (ip.is_none() && host.ends_with(&format!(".{bare}")))
        }
    })
}

fn in_net(ip: IpAddr, net: &str, bits: &str) -> bool {
    let Ok(bits) = bits.parse::<u32>() else { return false };
    match (ip, net.parse::<IpAddr>()) {
        (IpAddr::V4(ip), Ok(IpAddr::V4(net))) if bits <= 32 => bits == 0 || u32::from(ip) >> (32 - bits) == u32::from(net) >> (32 - bits),
        (IpAddr::V6(ip), Ok(IpAddr::V6(net))) if bits <= 128 => bits == 0 || u128::from(ip) >> (128 - bits) == u128::from(net) >> (128 - bits),
        _ => false,
    }
}

fn wildcard(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((before, after)) => text.strip_prefix(before).is_some_and(|rest| (0..=rest.len()).any(|at| rest.is_char_boundary(at) && wildcard(after, &rest[at..]))),
    }
}

fn split_list(text: &str) -> Vec<String> {
    text.split([',', ';', ' ', '\n']).map(str::trim).filter(|part| !part.is_empty()).map(String::from).collect()
}

// ---------------------------------------------------------------- what is set where

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Ducky's own downloads.
    Downloads,
    /// Pulls in the VM, and variables in builds and containers.
    Vm,
}

impl Place {
    fn word(self) -> &'static str {
        match self {
            Place::Downloads => "downloads",
            Place::Vm => "vm",
        }
    }
    fn from(word: &str) -> Place {
        if word == "vm" { Place::Vm } else { Place::Downloads }
    }
    fn key(self) -> String {
        format!("proxy:{}", self.word())
    }
}

/// `proxy.json`: no password in it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Saved(Value);

impl Saved {
    /// `auto`, `typed`, `none`, and for the VM `same` (its default).
    fn mode(&self, place: Place) -> &str {
        match (place, self.0[place.word()]["mode"].as_str()) {
            (_, Some(mode @ ("auto" | "typed" | "none"))) => mode,
            (Place::Vm, _) => "same",
            (Place::Downloads, _) => "auto",
        }
    }
    fn field(&self, place: Place, name: &str) -> &str {
        self.0[place.word()][name].as_str().unwrap_or_default()
    }
    fn skip(&self) -> Vec<String> {
        self.0["skip"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
    }
    /// Builds and containers get the variables. Off until the person switches it on.
    fn containers(&self) -> bool {
        self.0["containers"] == true
    }
    /// The place whose setting counts for `place`.
    fn effective(&self, place: Place) -> Place {
        if self.mode(place) == "same" { Place::Downloads } else { place }
    }
}

/// The environment's variables, as curl reads them. Parsed at once: a login in one is never kept
/// as plain text.
#[derive(Clone, Debug, Default, PartialEq)]
struct Env {
    http: Option<Proxy>,
    https: Option<Proxy>,
    skip: Vec<String>,
}

impl Env {
    fn read(get: impl Fn(&str) -> Option<String>) -> Env {
        let named = |name: &str| [name.to_lowercase(), name.to_uppercase()].iter().find_map(|name| get(name).filter(|value| !value.trim().is_empty())).unwrap_or_default();
        let proxy = |name: &str| Proxy::parse(&named(name)).ok();
        let all = proxy("all_proxy");
        Env { http: proxy("http_proxy").or_else(|| all.clone()), https: proxy("https_proxy").or(all), skip: split_list(&named("no_proxy")) }
    }
}

/// The system's own proxy setting.
#[derive(Clone, Debug, Default, PartialEq)]
struct System {
    /// `"p:80"` or `"http=p:80;https=q:443"`.
    fixed: String,
    skip: Vec<String>,
    /// An automatic script (PAC) or "detect settings": only Windows can be asked for its answer.
    script: Option<String>,
    detect: bool,
}

impl System {
    fn fixed_for(&self, scheme: &str) -> Option<Proxy> {
        first_for(&self.fixed, scheme)
    }
}

/// The first proxy for `scheme` in a WinHTTP list (`"p:80"`, `"http=p:80;https=q:443"`, `"a:1 b:2"`).
fn first_for(list: &str, scheme: &str) -> Option<Proxy> {
    list.split([';', ' ']).map(str::trim).filter(|part| !part.is_empty()).find_map(|part| match part.split_once('=') {
        Some((key, rest)) => key.trim().eq_ignore_ascii_case(scheme).then(|| Proxy::parse(rest).ok()).flatten(),
        None => Proxy::parse(part).ok(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Typed,
    Environment,
    System,
    Direct,
}

/// The way one address goes.
#[derive(Clone, Debug)]
pub struct Pick {
    pub proxy: Option<Proxy>,
    pub source: Source,
    /// Something the person should know (a PAC script Linux and the Mac can't run).
    pub note: String,
}

impl Pick {
    fn direct() -> Pick {
        Pick { proxy: None, source: Source::Direct, note: String::new() }
    }

    fn through(proxy: Proxy, source: Source) -> Pick {
        Pick { proxy: Some(proxy), source, note: String::new() }
    }

    /// What a 407's `Proxy-Authenticate` lines ask for, in words.
    pub fn sign_in_wanted(&self, asks: &[&str]) -> String {
        let Some(proxy) = &self.proxy else { return "http 407".into() };
        let shown = proxy.shown();
        let kinds: Vec<String> = asks.iter().filter_map(|ask| ask.split_whitespace().next()).map(|kind| kind.trim_end_matches(',').to_lowercase()).collect();
        let has = |kind: &str| kinds.iter().any(|k| k == kind);
        if has("basic") || kinds.is_empty() {
            return if proxy.user.is_empty() {
                format!("The proxy {shown} asks for a user name and password. Type them in the proxy settings.")
            } else {
                format!("The proxy {shown} did not accept the user name and password.")
            };
        }
        if has("ntlm") || has("negotiate") || has("kerberos") {
            return format!("The proxy {shown} takes only the Windows sign-in (NTLM or Kerberos), which Ducky can't do yet. Ask your company for a proxy with a user name and password.");
        }
        format!("The proxy {shown} asks for a sign-in Ducky doesn't know ({}).", kinds.join(", "))
    }

    /// Why a request failed: the proxy's part in it by name, never its password.
    pub async fn explain(&self, url: &Url, said: &str) -> String {
        let Some(proxy) = &self.proxy else { return format!("download failed: {said}") };
        let said = proxy.scrub(said);
        let lower = said.to_lowercase();
        if ["certificate", "unknownissuer", "unknown issuer"].iter().any(|word| lower.contains(word)) {
            return format!("The proxy {} opens HTTPS with a certificate of its own that Ducky doesn't trust yet. Switch your company's certificate on under Certificates. ({said})", proxy.shown());
        }
        // The client drops a refused tunnel's headers: ask once more for them alone.
        if url.scheme() == "https" && proxy.scheme == "http" {
            if let Some(asks) = tunnel_asks(proxy, url).await {
                return self.sign_in_wanted(&asks.iter().map(String::as_str).collect::<Vec<_>>());
            }
        }
        format!("download failed through the proxy {}: {said}", proxy.shown())
    }

    /// `System proxy proxy.firm:8080, skips *.firm.local`.
    fn sentence(&self, skip: &[String]) -> String {
        let Some(proxy) = &self.proxy else {
            return if self.note.is_empty() { "No proxy".into() } else { format!("No proxy. {}", self.note) };
        };
        let from = match self.source {
            Source::Typed => "Typed proxy",
            Source::Environment => "Proxy from HTTPS_PROXY",
            _ => "System proxy",
        };
        let skips = if skip.is_empty() { String::new() } else { format!(", skips {}", skip.join(", ")) };
        format!("{from} {}{skips}", proxy.shown())
    }
}

/// The `Proxy-Authenticate` lines of a `CONNECT` answered with 407; None for any other answer.
async fn tunnel_asks(proxy: &Proxy, url: &Url) -> Option<Vec<String>> {
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let to = format!("{}:{}", url.host_str()?, url.port_or_known_default()?);
    let login = if proxy.user.is_empty() {
        String::new()
    } else {
        let pair = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", proxy.user, proxy.password.expose()));
        format!("Proxy-Authorization: Basic {pair}\r\n")
    };
    let ask = async {
        let mut stream = tokio::net::TcpStream::connect((proxy.host.trim_matches(['[', ']']), proxy.port)).await.ok()?;
        stream.write_all(format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n{login}\r\n").as_bytes()).await.ok()?;
        let (mut head, mut chunk) = (Vec::new(), [0u8; 2048]);
        while head.len() < 32 * 1024 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        Some(String::from_utf8_lossy(&head).into_owned())
    };
    let head = tokio::time::timeout(Duration::from_secs(10), ask).await.ok()??;
    let mut lines = head.lines();
    if lines.next()?.split_whitespace().nth(1) != Some("407") {
        return None;
    }
    Some(lines.take_while(|line| !line.is_empty()).filter_map(|line| line.split_once(':')).filter(|(name, _)| name.eq_ignore_ascii_case("proxy-authenticate")).map(|(_, value)| value.trim().to_string()).collect())
}

/// An error with what caused it: the client's own words stop at "error sending request".
pub fn whole_error(error: &dyn std::error::Error) -> String {
    let (mut said, mut cause) = (error.to_string(), error.source());
    while let Some(inner) = cause {
        said = format!("{said}: {inner}");
        cause = inner.source();
    }
    said
}

/// Everything that is set for one place, read now.
#[derive(Clone, Debug)]
pub struct Found {
    mode: String,
    typed: Option<Proxy>,
    /// The person's own list; the environment's and the system's lists count for their proxies.
    skip: Vec<String>,
    env: Env,
    system: System,
}

impl Found {
    pub async fn now(place: Place) -> Found {
        tokio::task::spawn_blocking(move || Self::read(place)).await.unwrap_or_else(|_| Self::from(&Saved::default(), place, None, Env::default(), System::default()))
    }

    fn read(place: Place) -> Found {
        let saved = load();
        let password = vault().get(&saved.effective(place).key()).ok().flatten();
        Self::from(&saved, place, password, Env::read(|name| std::env::var(name).ok()), system_now())
    }

    /// `password` is the one of the place that counts ([`Saved::effective`]).
    fn from(saved: &Saved, place: Place, password: Option<Secret>, env: Env, system: System) -> Found {
        let place = saved.effective(place);
        let mode = saved.mode(place).to_string();
        let typed = (mode == "typed").then(|| Proxy::parse(saved.field(place, "url")).ok()).flatten().map(|proxy| proxy.with_login(saved.field(place, "user"), password));
        Found { mode, typed, skip: saved.skip(), env, system }
    }

    #[cfg(test)]
    pub fn typed(address: &str, skip: &[&str]) -> Found {
        Found { mode: "typed".into(), typed: Some(Proxy::parse(address).unwrap()), skip: skip.iter().map(|s| s.to_string()).collect(), env: Env::default(), system: System::default() }
    }

    /// The way `url` goes. This PC itself never goes through a proxy.
    pub async fn pick(&self, url: &Url) -> Pick {
        let host = url.host_str().unwrap_or_default();
        if is_loopback(host) || skipped(host, &self.skip) || self.mode == "none" {
            return Pick::direct();
        }
        if self.mode == "typed" {
            return self.typed.clone().map_or_else(Pick::direct, |proxy| Pick::through(proxy, Source::Typed));
        }
        let named = if url.scheme() == "http" { &self.env.http } else { &self.env.https };
        if let Some(proxy) = named {
            return if skipped(host, &self.env.skip) { Pick::direct() } else { Pick::through(proxy.clone(), Source::Environment) };
        }
        if self.system.detect || self.system.script.is_some() {
            if cfg!(windows) {
                if let Some(proxy) = first_for(&script_answer(&self.system, url).await, url.scheme()) {
                    return Pick::through(proxy, Source::System);
                }
            } else if self.system.script.is_some() {
                return Pick { note: format!("This PC finds its proxy with an automatic script (PAC), which Ducky can't run on {}. Type the proxy instead.", if cfg!(target_os = "macos") { "a Mac" } else { "Linux" }), ..Pick::direct() };
            }
        }
        match self.system.fixed_for(url.scheme()) {
            Some(proxy) if !skipped(host, &self.system.skip) => Pick::through(proxy, Source::System),
            _ => Pick::direct(),
        }
    }

    /// The lists that count for a proxy from `source`.
    fn skips(&self, source: Source) -> Vec<String> {
        let more = match source {
            Source::Environment => &self.env.skip[..],
            Source::System => &self.system.skip[..],
            _ => &[],
        };
        let mut all = self.skip.clone();
        all.extend(more.iter().filter(|entry| !self.skip.contains(entry)).cloned());
        all
    }
}

// ---------------------------------------------------------------- the system's proxy

/// Windows' answer for `url` by its automatic script, kept a minute per host and setting.
async fn script_answer(system: &System, url: &Url) -> String {
    type Kept = HashMap<(ScriptKey, String), (Instant, String)>;
    static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);
    let key = ((system.script.clone(), system.detect), format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default()));
    if let Some((_, answer)) = KEPT.lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|(at, _)| at.elapsed() < PAC_KEPT) {
        return answer.clone();
    }
    // Only the host: a script needs no more, and it may be somebody else's.
    let (script, asked) = (system.script.clone(), format!("{}/", key.1));
    let lookup = tokio::task::spawn_blocking(move || ask_script(script.as_deref(), &asked));
    let answer = tokio::time::timeout(PAC_WAIT, lookup).await.ok().and_then(Result::ok).unwrap_or_default();
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.retain(|_, (at, _)| at.elapsed() < PAC_KEPT);
    kept.insert(key, (Instant::now(), answer.clone()));
    answer
}

/// A system setting as the script cache tells it apart: the script and "detect settings".
type ScriptKey = (Option<String>, bool);

/// A copy of a string WinHTTP allocated, which is then freed.
#[cfg(windows)]
unsafe fn take(text: *mut u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let len = (0..).take_while(|&at| *text.add(at) != 0).count();
    let copy = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
    windows_sys::Win32::Foundation::GlobalFree(text.cast());
    copy
}

/// Internet Options now (never kept: a VPN changes them while Ducky runs).
#[cfg(windows)]
fn system_now() -> System {
    use windows_sys::Win32::Networking::WinHttp::{WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG};
    unsafe {
        let mut set: WINHTTP_CURRENT_USER_IE_PROXY_CONFIG = std::mem::zeroed();
        if WinHttpGetIEProxyConfigForCurrentUser(&mut set) == 0 {
            return System::default();
        }
        let (script, fixed, skip) = (take(set.lpszAutoConfigUrl), take(set.lpszProxy), take(set.lpszProxyBypass));
        System { fixed, skip: split_list(&skip), script: Some(script).filter(|script| !script.is_empty()), detect: set.fAutoDetect != 0 }
    }
}

/// WinHTTP's proxies for `url` by the script (None: the one "detect settings" finds).
#[cfg(windows)]
fn ask_script(script: Option<&str>, url: &str) -> String {
    use std::ptr::null;

    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpGetProxyForUrl, WinHttpOpen, WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_AUTO_DETECT,
        WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A, WINHTTP_PROXY_INFO,
    };

    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (agent, url, script) = (wide("UEFN-Ducky"), wide(url), script.map(wide));
    unsafe {
        let session = WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, null(), null(), 0);
        if session.is_null() {
            return String::new();
        }
        let mut options: WINHTTP_AUTOPROXY_OPTIONS = std::mem::zeroed();
        match &script {
            Some(script) => {
                options.dwFlags = WINHTTP_AUTOPROXY_CONFIG_URL;
                options.lpszAutoConfigUrl = script.as_ptr();
            }
            None => {
                options.dwFlags = WINHTTP_AUTOPROXY_AUTO_DETECT;
                options.dwAutoDetectFlags = WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
            }
        }
        options.fAutoLogonIfChallenged = 1;
        let mut info: WINHTTP_PROXY_INFO = std::mem::zeroed();
        let found = WinHttpGetProxyForUrl(session, url.as_ptr(), &mut options, &mut info) != 0;
        WinHttpCloseHandle(session);
        if !found {
            return String::new();
        }
        let (proxy, _) = (take(info.lpszProxy), take(info.lpszProxyBypass));
        if info.dwAccessType == WINHTTP_ACCESS_TYPE_NAMED_PROXY { proxy } else { String::new() }
    }
}

#[cfg(not(windows))]
fn ask_script(_script: Option<&str>, _url: &str) -> String {
    String::new()
}

/// The Mac's network settings, or GNOME's setting (Cinnamon, Budgie and others read the same one),
/// looked at every 30 s at most.
/// ponytail: KDE keeps its own file; its users have the variables or type the proxy.
#[cfg(not(windows))]
fn system_now() -> System {
    static KEPT: Mutex<Option<(Instant, System)>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, system)) = kept.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(30)) {
        return system.clone();
    }
    let (program, args, read): (&str, &[&str], fn(&str) -> System) =
        if cfg!(target_os = "macos") { ("/usr/sbin/scutil", &["--proxy"], from_scutil) } else { ("gsettings", &["list-recursively", "org.gnome.system.proxy"], from_gsettings) };
    let listed = std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).output();
    let system = listed.map(|out| read(&String::from_utf8_lossy(&out.stdout))).unwrap_or_default();
    *kept = Some((Instant::now(), system.clone()));
    system
}

/// `scutil --proxy`: a dictionary, one `Key : value` per line, the addresses to skip in an array.
#[cfg(any(not(windows), test))]
fn from_scutil(text: &str) -> System {
    // The settings of one interface (`__SCOPED__`) come after the ones that count.
    let text = text.split("__SCOPED__").next().unwrap_or_default();
    let value = |key: &str| text.lines().filter_map(|line| line.trim().split_once(" : ")).find(|(k, _)| *k == key).map(|(_, value)| value.trim().to_string()).unwrap_or_default();
    let on = |key: &str| value(key) == "1";
    let one = |name: &str, scheme: &str| {
        let (host, port) = (value(&format!("{name}Proxy")), value(&format!("{name}Port")));
        (on(&format!("{name}Enable")) && !host.is_empty()).then(|| if port.is_empty() { format!("{scheme}{host}") } else { format!("{scheme}{host}:{port}") })
    };
    // The SOCKS one comes last: it counts for what has no proxy of its own.
    let fixed: Vec<String> = [one("HTTP", "http="), one("HTTPS", "https="), one("SOCKS", "socks5://")].into_iter().flatten().collect();
    let listed = text.split_once("ExceptionsList : <array> {").and_then(|(_, rest)| rest.split_once('}')).map(|(list, _)| list).unwrap_or_default();
    let mut skip: Vec<String> = listed.lines().filter_map(|line| line.trim().split_once(" : ")).map(|(_, host)| host.trim().to_string()).filter(|host| !host.is_empty()).collect();
    if on("ExcludeSimpleHostnames") {
        skip.push("<local>".into());
    }
    let script = Some(value("ProxyAutoConfigURLString")).filter(|script| on("ProxyAutoConfigEnable") && !script.is_empty());
    System { fixed: fixed.join(";"), skip, script, detect: false }
}

/// `gsettings list-recursively org.gnome.system.proxy`: one `schema key value` per line.
#[cfg(any(not(windows), test))]
fn from_gsettings(text: &str) -> System {
    let value = |schema: &str, key: &str| {
        text.lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(s, _)| *s == format!("org.gnome.system.proxy{schema}"))
            .filter_map(|(_, rest)| rest.split_once(' '))
            .find(|(k, _)| *k == key)
            .map(|(_, value)| value.trim().trim_matches('\'').to_string())
            .unwrap_or_default()
    };
    match value("", "mode").as_str() {
        "auto" => System { script: Some(value("", "autoconfig-url")), ..System::default() },
        "manual" => {
            let one = |scheme: &str| {
                let (host, port) = (value(&format!(".{scheme}"), "host"), value(&format!(".{scheme}"), "port"));
                (!host.is_empty() && port != "0").then(|| format!("{scheme}={host}:{port}"))
            };
            let skip = value("", "ignore-hosts").trim_matches(['[', ']']).split(',').map(|host| host.trim().trim_matches('\'').to_string()).filter(|host| !host.is_empty()).collect();
            System { fixed: ["http", "https"].iter().filter_map(|scheme| one(scheme)).collect::<Vec<_>>().join(";"), skip, ..System::default() }
        }
        _ => System::default(),
    }
}

// ---------------------------------------------------------------- where it is kept

fn folder() -> PathBuf {
    crate::app_data_dir().join("sandbox").join("proxy")
}

fn vault() -> OsVault {
    OsVault::new(folder())
}

fn load() -> Saved {
    Saved(std::fs::read(folder().join("proxy.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or(Value::Null))
}

fn store(saved: &Saved) -> Result<(), String> {
    std::fs::create_dir_all(folder()).and_then(|()| std::fs::write(folder().join("proxy.json"), saved.0.to_string())).map_err(|error| error.to_string())
}

/// `saved` with one place's change in it, and what to do with that place's password: `Some("")`
/// forgets it, None keeps it. A password never follows to another proxy or another user.
fn changed(saved: &Saved, values: &Value) -> Result<(Saved, Place, Option<String>), String> {
    let place = Place::from(values["place"].as_str().unwrap_or_default());
    let mut next = if saved.0.is_object() { saved.0.clone() } else { json!({}) };
    let mut password = values["password"].as_str().map(String::from);
    if let Some(mode) = values["mode"].as_str() {
        if !matches!(mode, "auto" | "typed" | "none") && !(mode == "same" && place == Place::Vm) {
            return Err(format!("not a proxy choice: {mode}"));
        }
        let mut entry = json!({"mode": mode, "url": saved.field(place, "url"), "user": saved.field(place, "user")});
        if mode == "typed" {
            let proxy = Proxy::parse(values["url"].as_str().unwrap_or_default())?;
            // A login pasted inside the address goes where a typed one goes.
            let user = values["user"].as_str().filter(|user| !user.is_empty()).unwrap_or(&proxy.user).to_string();
            if password.as_deref().unwrap_or_default().is_empty() && !proxy.password.expose().is_empty() {
                password = Some(proxy.password.expose().to_string());
            }
            let same = proxy.address() == saved.field(place, "url") && user == saved.field(place, "user");
            if password.is_none() && !same {
                password = Some(String::new());
            }
            entry = json!({"mode": mode, "url": proxy.address(), "user": user});
        }
        next[place.word()] = entry;
    }
    if let Some(skip) = values["skip"].as_array() {
        let list: Vec<String> = skip.iter().filter_map(Value::as_str).flat_map(split_list).collect();
        if let Some(bad) = list.iter().find(|entry| !entry.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:*/[]<>".contains(c))) {
            return Err(format!("{bad} is not an address to skip. Write a name, *.firm.local or 10.0.0.0/8."));
        }
        next["skip"] = json!(list);
    }
    if let Some(on) = values["containers"].as_bool() {
        next["containers"] = json!(on);
    }
    Ok((Saved(next), place, password))
}

// ---------------------------------------------------------------- the VM

/// What the VM is to use now.
struct Wanted {
    pick: Pick,
    skip: Vec<String>,
    containers: bool,
}

async fn wanted() -> Wanted {
    let found = Found::now(Place::Vm).await;
    let containers = tokio::task::spawn_blocking(|| load().containers()).await.unwrap_or(false);
    wanted_from(&found, containers).await
}

async fn wanted_from(found: &Found, containers: bool) -> Wanted {
    let mut pick = found.pick(&Url::parse(VM_URL).expect("a fixed address")).await;
    let skip = found.skips(pick.source);
    if let Some(proxy) = pick.proxy.take_if(|proxy| proxy.on_this_pc()) {
        pick.source = Source::Direct;
        pick.note = format!("{} runs on this PC, and the Linux VM may not reach the PC. Type another proxy for the VM.", proxy.shown());
    }
    Wanted { pick, skip, containers }
}

/// The variables most programs read. A program that ignores them goes direct.
fn variables(proxy: &Proxy, skip: &[String]) -> Vec<(String, String)> {
    let address = proxy.address_with_login();
    let mut direct: Vec<String> = VM_ALWAYS_DIRECT.iter().map(|s| s.to_string()).collect();
    // `*.x` is `.x` there; a `*` anywhere else and `<local>` have no form programs agree on.
    direct.extend(skip.iter().map(|entry| entry.trim_start_matches('*').to_string()).filter(|entry| !entry.is_empty() && !entry.contains(['*', '<'])));
    let direct = direct.join(",");
    ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"].iter().map(|name| (name.to_string(), address.clone())).chain(["NO_PROXY", "no_proxy"].iter().map(|name| (name.to_string(), direct.clone()))).collect()
}

/// Podman's settings file for it: `[engine] env` is what Podman itself (pulls) runs with, and
/// `http_proxy` hands the same variables to builds and containers. Empty for no proxy.
fn vm_conf(wanted: &Wanted) -> String {
    let Some(proxy) = &wanted.pick.proxy else { return String::new() };
    let env: Vec<String> = variables(proxy, &wanted.skip).into_iter().map(|(name, value)| json!(format!("{name}={value}")).to_string()).collect();
    format!("# Written by UEFN Ducky.\n[engine]\nenv = [{}]\n\n[containers]\nhttp_proxy = {}\n", env.join(", "), wanted.containers)
}

/// Podman's service ends its pulls and starts again with the new settings; containers go on.
pub(super) const RESTART_ENGINE: &str = "export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"; systemctl --user try-restart podman.service 2>/dev/null || true";

/// Takes the file on stdin (empty: none), private to the VM's user. Unchanged: nothing restarts.
fn conf_script() -> String {
    format!(
        "set -e; umask 077; d=\"${{XDG_CONFIG_HOME:-$HOME/.config}}/containers/containers.conf.d\"; f=\"$d/90-ducky-proxy.conf\"; mkdir -p \"$d\"; cat > \"$f.new\"; \
         if [ ! -s \"$f.new\" ]; then rm -f \"$f.new\"; [ -e \"$f\" ] || exit 0; rm -f \"$f\"; \
         elif cmp -s \"$f.new\" \"$f\"; then rm -f \"$f.new\"; exit 0; \
         else mv -f \"$f.new\" \"$f\"; fi; {RESTART_ENGINE}"
    )
}

/// The machines that are up, the shared one first (asked fresh, none woken): this PC's proxy,
/// certificates and mirrors go into each.
pub(super) fn machines_up() -> Vec<Machine> {
    use super::vm::Health as _;
    super::vm::every_vm().into_iter().filter(|(_, vm)| matches!(vm.state(), super::vm::EngineState::Ready)).map(|(machine, _)| machine).collect()
}

/// `put` into each machine that is up. Ok(false): none is, and the next start does it. One that
/// fails keeps the others from nothing; its reason is the answer.
pub(super) fn into_each(put: impl Fn(&Machine) -> Result<(), String>) -> Result<bool, String> {
    let up = machines_up();
    let failed: Vec<String> = up.iter().filter_map(|machine| put(machine).err()).collect();
    failed.into_iter().next().map_or(Ok(!up.is_empty()), Err)
}

/// A shell script in `machine` with `stdin` as its input: what may hold a secret goes there, never
/// into an argument. Blocks. Ok(stdout), or the end of what it said.
pub(super) fn vm_sh(machine: &Machine, root: bool, script: &str, stdin: Vec<u8>, limit: Duration) -> Result<String, String> {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;

    use super::vm::engine;
    let vm = engine::engine_of(machine);
    let paths = engine::Paths::of(machine);
    let mut args: Vec<String> = Vec::new();
    let cmd = if vm.os().lima() {
        args.extend(["shell".into(), vm.machine().to_string()]);
        engine::limactl(&paths)
    } else {
        args.extend(["machine".into(), "ssh".into(), vm.machine().to_string()]);
        let mut cmd = engine::podman(vm.os(), &paths, vm.machine());
        // `podman machine …` takes no connection.
        cmd.env.retain(|(name, _)| name != "CONTAINER_CONNECTION");
        cmd
    };
    if root {
        args.push("sudo".into());
    }
    // `podman machine ssh` joins its arguments into one remote line; `limactl shell` quotes them itself.
    args.extend(["sh".into(), "-c".into(), if vm.os().lima() { script.to_string() } else { super::vm::names::sh_quote(script) }]);
    let mut child = cmd.command(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|error| error.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || pipe.write_all(&stdin));
    }
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let (tell, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut text);
            }
            let _ = tell.send(String::from_utf8_lossy(&text).into_owned());
        });
        said
    };
    let out = read(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let err = read(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let started = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) => break status,
            None if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the Linux VM did not answer within {} s", limit.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    // An ssh master that stays behind can hold a pipe open: what came by then is the answer.
    let text = |said: std::sync::mpsc::Receiver<String>| said.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    let (out, err) = (text(out), text(err));
    if status.success() {
        return Ok(out);
    }
    let said = format!("{}{}", err.trim(), out.trim());
    Err(said.chars().skip(said.chars().count().saturating_sub(600)).collect())
}

/// What this run last put into each machine, so a check before each pull costs nothing.
static APPLIED: Mutex<BTreeMap<Machine, String>> = Mutex::new(BTreeMap::new());

fn in_step(machine: &Machine, conf: &str) -> bool {
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).get(machine).is_some_and(|there| there == conf)
}

fn put_conf(machine: &Machine, conf: &str) -> Result<(), String> {
    vm_sh(machine, false, &conf_script(), conf.as_bytes().to_vec(), Duration::from_secs(60))?;
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).insert(machine.clone(), conf.to_string());
    Ok(())
}

/// The proxy in `machine` as it is wanted now. Ok(false): it is off, and its next start does it.
/// Call before a pull or a build in it: a proxy that changed since (a VPN) is put in first.
pub async fn vm_in_step(machine: Machine) -> Result<bool, String> {
    let conf = vm_conf(&wanted().await);
    if in_step(&machine, &conf) {
        return Ok(true);
    }
    tokio::task::spawn_blocking(move || {
        if !super::vm::production_of(&machine).is_some_and(|engine| matches!(engine.state(), super::vm::EngineState::Ready)) {
            return Ok(false);
        }
        put_conf(&machine, &conf).map(|()| true)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// [`vm_in_step`] for every machine that is up: the settings just changed.
async fn all_in_step() -> Result<bool, String> {
    let conf = vm_conf(&wanted().await);
    tokio::task::spawn_blocking(move || into_each(|machine| if in_step(machine, &conf) { Ok(()) } else { put_conf(machine, &conf) })).await.map_err(|error| error.to_string())?
}

/// After each start of `machine`: proxy, certificates and mirrors go in (it may be a new one).
/// What did not work, in words; the machine is usable all the same.
pub async fn at_vm_start(machine: Machine) -> Vec<String> {
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).remove(&machine);
    let mut failed = Vec::new();
    let put = |put: fn(&Machine) -> Result<(), String>| {
        let machine = machine.clone();
        async move { tokio::task::spawn_blocking(move || put(&machine)).await.unwrap_or_else(|error| Err(error.to_string())) }
    };
    // Certificates first: a proxy or a mirror may need one.
    if let Err(why) = put(super::certs::put_into).await {
        failed.push(format!("Company certificates are not in the Linux VM: {why}"));
    }
    if let Err(why) = vm_in_step(machine.clone()).await {
        failed.push(format!("The proxy is not set in the Linux VM: {why}"));
    }
    if let Err(why) = put(super::mirrors::put_into).await {
        failed.push(format!("Registry mirrors are not set in the Linux VM: {why}"));
    }
    failed
}

/// Extra words for `podman run`, `create` and `build`: Podman's client on Windows asks for the
/// variables by itself, whatever the VM's file says, so "off" is said in the call too. Blocks.
pub fn podman_flags() -> Vec<String> {
    if load().containers() { Vec::new() } else { vec!["--http-proxy=false".into()] }
}

/// The Test button for the VM: `curl` in it, with the variables on stdin.
fn vm_test(machine: &Machine, wanted: &Wanted) -> Result<(), String> {
    let exports: String = wanted.pick.proxy.iter().flat_map(|proxy| variables(proxy, &wanted.skip)).map(|(name, value)| format!("export {name}={}\n", super::vm::names::sh_quote(&value))).collect();
    let script = format!("eval \"$(cat)\"; curl -sS -f -m 20 -o /dev/null {TEST_URL} 2>&1");
    vm_sh(machine, false, &script, exports.into_bytes(), Duration::from_secs(40)).map(drop)
}

// ---------------------------------------------------------------- the tab

/// `signed_in`: a password is saved. The page refuses a reply with a field named like a secret.
fn state(saved: &Saved, passwords: (bool, bool), now: (&Pick, &[String]), vm: &Wanted) -> Value {
    let place = |place: Place, has: bool| json!({"mode": saved.mode(place), "url": saved.field(place, "url"), "user": saved.field(place, "user"), "signed_in": has});
    let mut out = json!({
        "ok": true, "downloads": place(Place::Downloads, passwords.0), "vm": place(Place::Vm, passwords.1),
        "skip": saved.skip(), "containers": saved.containers(),
    });
    out["downloads"]["now"] = json!(now.0.sentence(now.1));
    out["vm"]["now"] = json!(vm.pick.sentence(&vm.skip));
    out
}

async fn answer_state() -> Value {
    let (found, vm) = (Found::now(Place::Downloads).await, wanted().await);
    let pick = found.pick(&Url::parse(TEST_URL).expect("a fixed address")).await;
    let skip = found.skips(pick.source);
    tokio::task::spawn_blocking(move || {
        let has = |place: Place| matches!(vault().get(&place.key()), Ok(Some(_)));
        state(&load(), (has(Place::Downloads), has(Place::Vm)), (&pick, &skip), &vm)
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn save(values: &Value) -> Result<(), String> {
    let (next, place, password) = changed(&load(), values)?;
    match password.as_deref() {
        None => {}
        Some("") => vault().remove(&place.key())?,
        Some(password) => vault().put(&place.key(), &Secret::new(password)).map_err(|why| format!("The password can't be saved on this PC: {why}"))?,
    }
    store(&next)
}

async fn test(place: Place) -> Value {
    let started = Instant::now();
    let (outcome, via) = match place {
        Place::Downloads => {
            let found = Found::now(place).await;
            let pick = found.pick(&Url::parse(TEST_URL).expect("a fixed address")).await;
            (super::fetch::reach(&found, TEST_URL).await.map(drop), pick.sentence(&[]))
        }
        Place::Vm => {
            let wanted = wanted().await;
            let via = wanted.pick.sentence(&[]);
            let ran = tokio::task::spawn_blocking(move || {
                // The settings are one for all machines: any that is up answers for them.
                let Some(machine) = machines_up().into_iter().next() else {
                    return Err("The Linux VM is off. Start it, then test again.".to_string());
                };
                vm_test(&machine, &wanted).map_err(|said| wanted.pick.proxy.as_ref().map_or(said.clone(), |proxy| proxy.scrub(&said)))
            });
            (ran.await.unwrap_or_else(|error| Err(error.to_string())), via)
        }
    };
    match outcome {
        Ok(()) => json!({"ok": true, "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0, "via": via}),
        Err(why) => refusal("invalid", why, None),
    }
}

/// The tab's calls; `name` is the panel method. `action`: `get`, `save` (one place's `mode`,
/// `url`, `user`, `password`; `skip`; `containers`) or `test` (`place`).
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    let values = args.get("values").cloned().unwrap_or(Value::Null);
    match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "get" => answer_state().await,
        "save" => match tokio::task::spawn_blocking(move || save(&values)).await {
            Ok(Ok(())) => {
                let applied = all_in_step().await;
                let mut out = answer_state().await;
                match applied {
                    Ok(true) => {}
                    Ok(false) => out["vm"]["note"] = json!("The Linux VM is off: it gets this at its next start."),
                    Err(why) => out["vm"]["note"] = json!(format!("Saved, but the Linux VM did not take it: {why}")),
                }
                out
            }
            Ok(Err(why)) => refusal("invalid", why, None),
            Err(error) => refusal("unknown", error.to_string(), None),
        },
        "test" => test(Place::from(values["place"].as_str().unwrap_or_default())).await,
        _ => unsupported(name),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Answers each connection with `answer`; keeps the head of what it was asked.
    pub async fn fake_proxy(answer: &'static str) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (at, asked) = (listener.local_addr().unwrap(), Arc::new(Mutex::new(Vec::new())));
        let seen = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = vec![0u8; 8192];
                let n = stream.read(&mut head).await.unwrap_or(0);
                seen.lock().unwrap().push(String::from_utf8_lossy(&head[..n]).into_owned());
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (at, asked)
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn found(saved: Value, place: Place, env: &[(&str, &str)], system: System) -> Found {
        let env = Env::read(|name| env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string()));
        Found::from(&Saved(saved), place, Some(Secret::new("pw")), env, system)
    }

    async fn way(found: &Found, to: &str) -> (Source, String) {
        let pick = found.pick(&url(to)).await;
        (pick.source, pick.proxy.map(|proxy| proxy.shown()).unwrap_or_default())
    }

    fn system() -> System {
        System { fixed: "http=sys:80;https=sys:81".into(), skip: vec!["*.sys.local".into()], ..System::default() }
    }

    #[tokio::test]
    async fn the_typed_proxy_wins() {
        let env = [("HTTPS_PROXY", "http://env:3128"), ("NO_PROXY", ".env.local")];
        let typed = json!({"downloads": {"mode": "typed", "url": "http://typed:8080"}});
        assert_eq!(way(&found(typed, Place::Downloads, &env, system()), "https://x.org/").await, (Source::Typed, "typed:8080".into()));
        assert_eq!(way(&found(json!({"downloads": {"mode": "none"}}), Place::Downloads, &env, system()), "https://x.org/").await.0, Source::Direct, "none is a choice too");
        let auto = found(Value::Null, Place::Downloads, &env, system());
        assert_eq!(way(&auto, "https://x.org/").await, (Source::Environment, "env:3128".into()));
        assert_eq!(way(&auto, "https://a.env.local/").await.0, Source::Direct);
        assert_eq!(way(&auto, "http://x.org/").await, (Source::System, "sys:80".into()), "no HTTP_PROXY: the system's");
        let sys = found(Value::Null, Place::Downloads, &[], system());
        assert_eq!(way(&sys, "https://x.org/").await, (Source::System, "sys:81".into()));
        assert_eq!(way(&sys, "https://a.sys.local/").await.0, Source::Direct);
        assert_eq!(way(&found(Value::Null, Place::Downloads, &[], System::default()), "https://x.org/").await.0, Source::Direct);
    }

    #[tokio::test]
    async fn loopback_never_does() {
        let typed = Found::typed("http://proxy.firm:8080", &[]);
        for to in ["http://localhost/", "http://127.0.0.1:9000/", "http://127.8.8.8/", "http://[::1]/", "http://web.shop.localhost/"] {
            assert!(typed.pick(&url(to)).await.proxy.is_none(), "{to}");
        }
        assert!(typed.pick(&url("https://github.com/")).await.proxy.is_some());
    }

    #[tokio::test]
    async fn the_vm_falls_back_to_the_first_place() {
        let first = json!({"downloads": {"mode": "typed", "url": "http://one:1"}});
        assert_eq!(way(&found(first, Place::Vm, &[], system()), VM_URL).await.1, "one:1");
        let own = json!({"downloads": {"mode": "typed", "url": "http://one:1"}, "vm": {"mode": "typed", "url": "http://two:2"}});
        assert_eq!(way(&found(own.clone(), Place::Vm, &[], system()), VM_URL).await.1, "two:2");
        assert_eq!(way(&found(own, Place::Downloads, &[], system()), VM_URL).await.1, "one:1");
        assert_eq!(Saved(json!({"vm": {"mode": "same"}})).effective(Place::Vm), Place::Downloads, "its password is the first place's too");
    }

    #[tokio::test]
    async fn the_password_is_in_no_log() {
        let proxy = Proxy::parse("http://me:s3cr%40t@proxy.firm:8080").unwrap();
        assert_eq!((proxy.user.as_str(), proxy.password.expose()), ("me", "s3cr@t"));
        assert_eq!(proxy.address_with_login(), "http://me:s3cr%40t@proxy.firm:8080");
        let found = Found { typed: Some(proxy.clone()), ..Found::typed("http://proxy.firm:8080", &[]) };
        let pick = found.pick(&url("http://x.org/")).await;
        let vm = wanted_from(&found, false).await;
        let saved = Saved(json!({"downloads": {"mode": "typed", "url": "http://proxy.firm:8080", "user": "me"}}));
        let said = [
            format!("{found:?} {pick:?} {proxy:?}"),
            pick.sentence(&[]),
            pick.explain(&url("http://x.org/"), "connect to http://me:s3cr%40t@proxy.firm failed, s3cr@t").await,
            state(&saved, (true, false), (&pick, &[]), &vm).to_string(),
            Proxy::parse("ftp://me:s3cr@t@x").unwrap_err(),
            conf_script(),
        ];
        for text in said {
            assert!(!text.contains("s3cr"), "{text}");
        }
        let (next, _, password) = changed(&Saved::default(), &json!({"place": "downloads", "mode": "typed", "url": "http://me:s3cr%40t@proxy.firm:8080"})).unwrap();
        assert!(!next.0.to_string().contains("s3cr"), "the settings file has no password");
        assert_eq!(password.as_deref(), Some("s3cr@t"));
    }

    #[test]
    fn a_password_never_follows_to_another_proxy() {
        let saved = Saved(json!({"downloads": {"mode": "typed", "url": "http://one:8080", "user": "me"}}));
        let change = |address: &str, user: &str| changed(&saved, &json!({"place": "downloads", "mode": "typed", "url": address, "user": user})).unwrap().2;
        assert_eq!(change("one:8080", "me"), None, "kept");
        assert_eq!(change("two:8080", "me").as_deref(), Some(""));
        assert_eq!(change("one:8080", "you").as_deref(), Some(""));
        assert!(changed(&saved, &json!({"place": "downloads", "mode": "same"})).is_err(), "only the VM has something to follow");
        assert!(changed(&saved, &json!({"skip": ["a\"b"]})).is_err());
    }

    #[tokio::test]
    async fn a_windows_sign_in_proxy_is_named() {
        let (at, asked) = fake_proxy("HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Negotiate\r\nProxy-Authenticate: NTLM\r\nContent-Length: 0\r\n\r\n").await;
        let pick = Found::typed(&format!("http://{at}"), &[]).pick(&url("https://github.com/")).await;
        let said = pick.explain(&url("https://github.com/"), "tunnel error").await;
        assert!(said.contains("Windows sign-in (NTLM or Kerberos)"), "{said}");
        assert!(asked.lock().unwrap()[0].starts_with("CONNECT github.com:443 HTTP/1.1"));
        assert!(pick.sign_in_wanted(&["Negotiate", "Basic realm=\"firm\""]).contains("asks for a user name"), "Basic is enough");
        assert!(pick.explain(&url("https://github.com/"), "invalid peer certificate: UnknownIssuer").await.contains("under Certificates"));
    }

    #[tokio::test]
    async fn the_vm_gets_the_proxy_and_containers_only_when_switched_on() {
        let found = Found::typed("http://me:p%22w@proxy.firm:8080", &["*.firm.local", "10.0.0.0/8", "192.168.*", "<local>"]);
        let conf = vm_conf(&wanted_from(&found, false).await);
        assert!(conf.contains(r#""HTTPS_PROXY=http://me:p%22w@proxy.firm:8080""#), "{conf}");
        assert!(conf.contains(",.firm.local,10.0.0.0/8\""), "{conf}");
        assert!(!conf.contains("192.168.*") && !conf.contains("<local>"));
        assert!(conf.contains("http_proxy = false"));
        assert!(vm_conf(&wanted_from(&found, true).await).contains("http_proxy = true"));
        let here = wanted_from(&Found::typed("http://127.0.0.1:3128", &[]), true).await;
        assert!(vm_conf(&here).is_empty() && here.pick.note.contains("runs on this PC"));
    }

    #[test]
    fn the_skip_list_reads_names_wildcards_and_nets() {
        let on = |host: &str, entry: &str| skipped(host, &[entry.to_string()]);
        for (host, entry) in [("a.firm.local", "*.firm.local"), ("a.firm.local", ".firm.local"), ("firm.local", "firm.local"), ("10.1.2.3", "10.*"), ("10.1.2.3", "10.0.0.0/8"), ("nas", "<local>"), ("x.org", "*")] {
            assert!(on(host, entry), "{host} {entry}");
        }
        for (host, entry) in [("notfirm.local", "firm.local"), ("11.1.2.3", "10.0.0.0/8"), ("x.org", "<local>"), ("x.org", ""), ("210.1.2.3", "10.*")] {
            assert!(!on(host, entry), "{host} {entry}");
        }
    }

    #[tokio::test]
    async fn gnomes_setting_is_read_and_its_script_named() {
        let manual = "org.gnome.system.proxy mode 'manual'\norg.gnome.system.proxy ignore-hosts ['localhost', '*.firm.local']\norg.gnome.system.proxy.http host 'p.firm'\norg.gnome.system.proxy.http port 8080\norg.gnome.system.proxy.https host ''\norg.gnome.system.proxy.https port 0\n";
        let system = from_gsettings(manual);
        assert_eq!((system.fixed.as_str(), system.skip.len()), ("http=p.firm:8080", 2));
        assert_eq!(from_gsettings("org.gnome.system.proxy mode 'none'\n"), System::default());
        let auto = from_gsettings("org.gnome.system.proxy mode 'auto'\norg.gnome.system.proxy autoconfig-url 'http://firm/p.pac'\n");
        assert_eq!(auto.script.as_deref(), Some("http://firm/p.pac"));
        if !cfg!(windows) {
            assert!(found(Value::Null, Place::Downloads, &[], auto).pick(&url("https://x.org/")).await.note.contains("PAC"));
        }
    }

    #[test]
    fn a_macs_setting_is_read() {
        let said = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.firm.local\n    1 : 10.0.0.0/8\n  }\n  ExcludeSimpleHostnames : 1\n  FTPPassive : 1\n  HTTPEnable : 1\n  HTTPPort : 8080\n  HTTPProxy : p.firm\n  HTTPSEnable : 0\n  HTTPSPort : 8443\n  HTTPSProxy : off.firm\n  SOCKSEnable : 1\n  SOCKSPort : 1080\n  SOCKSProxy : s.firm\n  __SCOPED__ : <dictionary> {\n    en0 : <dictionary> {\n      HTTPSEnable : 1\n      HTTPSProxy : other.firm\n    }\n  }\n}\n";
        let system = from_scutil(said);
        assert_eq!(system.fixed, "http=p.firm:8080;socks5://s.firm:1080");
        assert_eq!(system.skip, ["*.firm.local", "10.0.0.0/8", "<local>"]);
        assert_eq!(system.fixed_for("http").unwrap().shown(), "p.firm:8080");
        assert_eq!(system.fixed_for("https").unwrap().shown(), "socks5://s.firm:1080", "no HTTPS one is on: the SOCKS one");
        assert!(skipped("a.firm.local", &system.skip) && skipped("nas", &system.skip) && !skipped("github.com", &system.skip));
        let script = from_scutil("<dictionary> {\n  ProxyAutoConfigEnable : 1\n  ProxyAutoConfigURLString : http://firm/p.pac\n}\n");
        assert_eq!((script.script.as_deref(), script.fixed.as_str()), (Some("http://firm/p.pac"), ""));
        for none in ["", "<dictionary> {\n}\n", "<dictionary> {\n  HTTPEnable : 0\n  HTTPProxy : p.firm\n  ProxyAutoConfigEnable : 0\n  ProxyAutoConfigURLString : http://firm/p.pac\n}\n"] {
            assert_eq!(from_scutil(none), System::default(), "{none}");
        }
    }

    #[test]
    fn an_address_is_read_in_its_usual_forms() {
        assert_eq!(Proxy::parse("proxy.firm:8080").unwrap().shown(), "proxy.firm:8080");
        assert_eq!(Proxy::parse("socks5h://s.firm:1080").unwrap().shown(), "socks5://s.firm:1080");
        for bad in ["", "ftp://x:1", "http://a b:1"] {
            assert!(Proxy::parse(bad).is_err(), "{bad}");
        }
    }
}
