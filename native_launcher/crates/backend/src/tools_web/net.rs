//! The web tools' requests (`web_lookup._real_transport`, `web_http.py`): one request to a
//! resolved public address, pinned so a second DNS answer can't point it at this PC or the
//! LAN, no proxy, no redirects followed by the client (each caller checks every hop).
//!
//! Nothing about the person goes out: no account header, cookie jar, name, email or path,
//! only the browser-like or generic client name each caller sets.
//!
//! Tests (`DUCKY_TESTS_ISOLATED_APPDATA` set) may name a fake site in
//! `DUCKY_TESTS_WEB_ORIGIN` (`http://127.0.0.1:<port>`): every request goes there as
//! `/<host><path>?<query>`, and `DUCKY_TESTS_WEB_DNS` (`{"host": "ip" | "fail"}`) answers
//! the lookups (any other host is 93.184.216.34), so the address rules run unchanged.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use super::text::{blocked_ip, host_allowed_in, split};

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
pub const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];
const HTTP_MAX_REDIRECTS: usize = 4;

pub type Headers = HashMap<String, String>;

#[derive(Debug, Default, Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub location: String,
}

/// Why a request was not answered.
#[derive(Debug, PartialEq)]
pub enum Fail {
    /// Every address of the host is private (or it has none public).
    Blocked,
    /// The body passed the limit (`web_http`'s "answer too large").
    TooLarge,
    /// Python's exception class name for the failure ("TimeoutError", "OSError", ...).
    Failed(&'static str),
}

/// How much of a body to read.
#[derive(Clone, Copy)]
pub enum Limit {
    /// Read at most this much and keep it (`resp.read(limit + 1)[:limit]`).
    Cut(usize),
    /// More than this is [`Fail::TooLarge`].
    Refuse(usize),
}

/// The parity tests' fake web: only in their build (`--features parity-tests`), never in a
/// shipped one, whatever the environment says.
fn testing() -> bool {
    cfg!(any(test, feature = "parity-tests")) && std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()
}

fn fake_origin() -> Option<String> {
    testing().then(|| std::env::var("DUCKY_TESTS_WEB_ORIGIN").ok()).flatten().filter(|o| !o.trim().is_empty()).map(|o| o.trim().trim_end_matches('/').to_string())
}

/// `socket.getaddrinfo(host, port)`'s addresses; Err when the lookup failed.
pub async fn resolve(host: &str, port: u16) -> Result<Vec<IpAddr>, ()> {
    if fake_origin().is_some() {
        let table: Value = std::env::var("DUCKY_TESTS_WEB_DNS").ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        return match table.get(host).and_then(Value::as_str) {
            Some("fail") => Err(()),
            Some(ip) => ip.parse().map(|ip| vec![ip]).map_err(|_| ()),
            None => Ok(vec![IpAddr::from([93, 184, 216, 34])]),
        };
    }
    tokio::net::lookup_host((host, port)).await.map(|found| found.map(|a| a.ip()).collect()).map_err(|_| ())
}

fn failed(error: &reqwest::Error) -> Fail {
    Fail::Failed(if error.is_timeout() {
        "TimeoutError"
    } else if error.is_connect() {
        "ConnectionError"
    } else {
        "OSError"
    })
}

/// How big a PDF the page reader takes.
pub const MAX_PDF: usize = 30_000_000;

/// `_is_pdf`: the answer is a PDF, also one sent as a plain file with a `.pdf` name.
pub fn is_pdf(headers: &Headers) -> bool {
    let ctype = headers.get("content-type").map(|c| c.to_lowercase()).unwrap_or_default();
    ctype.starts_with("application/pdf") || (ctype.starts_with("application/octet-stream") && headers.get("content-disposition").is_some_and(|cd| cd.to_lowercase().contains(".pdf")))
}

/// `_type_error`: an attachment, or a type the page reader can't read.
pub fn type_error(headers: &Headers) -> Option<&'static str> {
    if is_pdf(headers) {
        return None;
    }
    if headers.get("content-disposition").is_some_and(|cd| cd.to_lowercase().contains("attachment")) {
        return Some("attachment refused");
    }
    let ctype = headers.get("content-type").map(|c| c.split(';').next().unwrap_or_default().trim().to_lowercase()).unwrap_or_default();
    (!["text/html", "text/plain", "application/xhtml+xml"].contains(&ctype.as_str())).then_some("unsupported content type")
}

/// One request, its body read up to `limit`. `page` stops before the body of a redirect or
/// of a page type the reader refuses, as `_real_transport` does.
pub async fn send(url: &str, method: &str, body: Option<Vec<u8>>, headers: &[(&str, String)], timeout: Duration, limit: Limit, page: bool) -> Result<Reply, Fail> {
    let parts = split(url);
    let host = parts.hostname().trim_end_matches('.').to_string();
    let port = parts.port().ok().flatten().unwrap_or(if parts.scheme == "https" { 443 } else { 80 });
    let ip = resolve(&host, port).await.map_err(|_| Fail::Failed("gaierror"))?.into_iter().find(|ip| !blocked_ip(*ip)).ok_or(Fail::Blocked)?;
    let fake = fake_origin();
    let target = match &fake {
        Some(origin) => format!("{origin}/{host}{}{}", if parts.path.is_empty() { "/" } else { &parts.path }, if parts.query.is_empty() { String::new() } else { format!("?{}", parts.query) }),
        None => url.to_string(),
    };
    let pin = fake.is_none().then(|| (host.clone(), SocketAddr::new(ip, port)));
    // Off the async workers: a new client reads the OS certificate store.
    let client = tokio::task::spawn_blocking(move || {
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().connect_timeout(timeout);
        if let Some((host, addr)) = pin {
            builder = builder.resolve(&host, addr);
        }
        builder.build()
    })
    .await
    .map_err(|_| Fail::Failed("OSError"))?
    .map_err(|e| failed(&e))?;
    let mut sent = HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            sent.insert(name, value);
        }
    }
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| Fail::Failed("ValueError"))?;
    let mut request = client.request(method, &target).headers(sent);
    if let Some(body) = body {
        request = request.body(body);
    }
    let mut response = tokio::time::timeout(timeout, request.send()).await.map_err(|_| Fail::Failed("TimeoutError"))?.map_err(|e| failed(&e))?;
    let status = response.status().as_u16();
    let mut got = Headers::new();
    for (name, value) in response.headers() {
        got.insert(name.as_str().to_lowercase(), String::from_utf8_lossy(value.as_bytes()).into_owned());
    }
    if REDIRECTS.contains(&status) {
        let location = got.get("location").cloned().unwrap_or_default();
        return Ok(Reply { status, headers: got, body: Vec::new(), location });
    }
    if page && type_error(&got).is_some() {
        return Ok(Reply { status, headers: got, ..Reply::default() });
    }
    let limit = if page && is_pdf(&got) { Limit::Refuse(MAX_PDF) } else { limit };
    let cap = match limit {
        Limit::Cut(n) | Limit::Refuse(n) => n,
    };
    let mut data = Vec::new();
    while let Some(chunk) = tokio::time::timeout(timeout, response.chunk()).await.map_err(|_| Fail::Failed("TimeoutError"))?.map_err(|e| failed(&e))? {
        data.extend_from_slice(&chunk);
        if data.len() > cap {
            break;
        }
    }
    if data.len() > cap {
        match limit {
            Limit::Cut(n) => data.truncate(n),
            Limit::Refuse(_) => return Err(Fail::TooLarge),
        }
    }
    Ok(Reply { status, headers: got, body: data, location: String::new() })
}

/// Headers that carry who the caller is.
fn is_credential(name: &str) -> bool {
    ["authorization", "cookie", "proxy-authorization"].contains(&name.to_ascii_lowercase().as_str())
}

/// `web_http.request`: an https request inside `hosts`, following up to four redirects
/// inside them. The error text is safe to show.
pub async fn request(url: &str, hosts: &[&str], method: &str, body: Option<Vec<u8>>, headers: &[(&str, String)], limit: usize, timeout_s: f64) -> Result<Reply, String> {
    let mut current = url.to_string();
    let (mut method, mut body) = (method.to_string(), body);
    let mut sent: Vec<(&str, String)> = vec![("User-Agent", BROWSER_UA.to_string()), ("Accept-Language", "en-US,en;q=0.9".into()), ("Accept-Encoding", "identity".into())];
    for (name, value) in headers {
        sent.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        sent.push((name, value.clone()));
    }
    let first_host = split(url).hostname();
    for _hop in 0..=HTTP_MAX_REDIRECTS {
        let parts = split(&current);
        if parts.scheme != "https" || parts.has_credentials() {
            return Err("only public https addresses".into());
        }
        if !matches!(parts.port(), Ok(None) | Ok(Some(443))) {
            return Err("blocked port".into());
        }
        let host = parts.hostname();
        if !host_allowed_in(&host, hosts) {
            return Err(format!("{} is not one this tool reads", if host.is_empty() { "that host" } else { &host }));
        }
        // A redirect to another host never carries the caller's credentials (a GitHub token).
        if !host.eq_ignore_ascii_case(&first_host) {
            sent.retain(|(name, _)| !is_credential(name));
        }
        let reply = match send(&current, &method, body.clone(), &sent, Duration::from_secs_f64(timeout_s), Limit::Refuse(limit), false).await {
            Ok(reply) => reply,
            Err(Fail::Blocked) => return Err("blocked address".into()),
            Err(Fail::TooLarge) => return Err("answer too large".into()),
            Err(Fail::Failed(name)) => return Err(format!("web request failed: {name}")),
        };
        if REDIRECTS.contains(&reply.status) {
            if reply.location.is_empty() {
                return Err("redirect missing location".into());
            }
            current = super::text::join(&current, &reply.location);
            if reply.status == 303 || ([301, 302].contains(&reply.status) && method == "POST") {
                method = "GET".into();
                body = None;
            }
            continue;
        }
        return Ok(reply);
    }
    Err("too many redirects".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn credentials_are_the_headers_a_redirect_to_another_host_drops() {
        assert!(super::is_credential("Authorization") && super::is_credential("cookie") && super::is_credential("Proxy-Authorization"));
        assert!(!super::is_credential("User-Agent") && !super::is_credential("Accept"));
        let mut sent: Vec<(&str, String)> = vec![("User-Agent", "x".into()), ("Authorization", "Bearer t".into())];
        sent.retain(|(name, _)| !super::is_credential(name));
        assert_eq!(sent, vec![("User-Agent", "x".to_string())]);
    }
}
