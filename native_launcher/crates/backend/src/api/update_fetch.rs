//! Update downloads that survive a bad network (`frontend/update_network.py`: `retryable`,
//! `urlopen`'s content-checked fallback, `fetch_into`, `download_resumable`, `with_alt` (as `after_try`);
//! `frontend/app_stage.py`: `fetch`, `fetch_range`).
//!
//! A dropped connection asks for the rest only (`Range`), and a try that got new bytes
//! never counts against the give-up count. A file checked byte for byte against a signed
//! hash still arrives when this PC can't verify the server's certificate: a tampered
//! file fails that check exactly as it would have over verified TLS.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_RANGE, RANGE, USER_AGENT};
use reqwest::{Client, Response, Url};
use serde_json::json;

use crate::api::site;
use crate::api::usage::track;
use crate::api::Api;

/// Tries in a row that got nothing new before a download gives up.
pub const ATTEMPTS: u32 = 5;
/// The cap on all tries of one download, so a link that drops every few KB still ends.
pub const MAX_TRIES: u32 = 200;
/// The host that worked is tried first this long.
const ALT_KEEP_S: f64 = 24.0 * 3600.0;
const ALT_PATHS: [&str; 1] = ["/api/v1/files/"];
const CHUNK: usize = 256 * 1024;

/// Why a download stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum Fail {
    /// The server answered with this status.
    Http(u16),
    /// The body ended short, or the connection dropped or stalled part way.
    Read(String),
    /// DNS, TCP or the TLS handshake.
    Connect(String),
    /// The server's certificate didn't check out: never bypassed for unchecked content.
    Cert(String),
    /// Nothing a retry fixes (a bad link, the wrong part of a file).
    Other(String),
}

impl Fail {
    /// `retryable`: a try later may get through.
    pub fn retryable(&self) -> bool {
        match self {
            Fail::Http(code) => [408, 429, 500, 502, 503, 504].contains(code),
            Fail::Read(_) | Fail::Connect(_) => true,
            Fail::Cert(_) | Fail::Other(_) => false,
        }
    }

    /// `fail_stage`: where it failed, as the counts name it.
    pub fn stage(&self) -> &'static str {
        match self {
            Fail::Http(_) => "http",
            Fail::Read(_) => "read",
            _ => "connect",
        }
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Http(code) => write!(f, "HTTP Error {code}"),
            Fail::Read(why) | Fail::Connect(why) | Fail::Cert(why) | Fail::Other(why) => f.write_str(why),
        }
    }
}

/// The whole cause, each source after the last.
fn said(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(error);
    while let Some(inner) = cause {
        text = format!("{text}: {inner}");
        cause = inner.source();
    }
    text
}

fn sorted(error: reqwest::Error) -> Fail {
    let status = error.status().map(|status| status.as_u16());
    let (read, other) = (error.is_body() || error.is_decode(), error.is_builder() || error.is_redirect());
    let text = said(&error.without_url());
    match () {
        _ if text.to_lowercase().contains("certificate") => Fail::Cert(text),
        _ if status.is_some() => Fail::Http(status.unwrap_or(0)),
        _ if read => Fail::Read(text),
        _ if other => Fail::Other(text),
        _ => Fail::Connect(text),
    }
}

/// `retry_delay`: the wait before try `attempt + 1` of a person's download.
pub fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs_f64(0.5 * f64::from(attempt + 1))
}

/// `backoff`: a background download waits longer each time (1, 2, 4, 8, 16 s), so a link
/// that is down for half a minute still finishes.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs_f64(2f64.powi(attempt.min(5) as i32).min(30.0))
}

/// One client per route and certificate rule, kept between downloads.
async fn client(url: &Url, unchecked: bool) -> Result<Client, Fail> {
    static CLIENTS: LazyLock<Mutex<HashMap<(String, bool), Client>>> = LazyLock::new(Mutex::default);
    let key = (site::route_of(url).await, unchecked);
    if let Some(client) = CLIENTS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(client.clone());
    }
    let made = site::special(key.0.clone(), move |builder| builder.danger_accept_invalid_certs(unchecked)).await.map_err(|refused| Fail::Connect(refused.message))?;
    Ok(CLIENTS.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(made).clone())
}

/// `urlopen`: a GET whose error statuses are errors. `content_checked`: the caller checks
/// every byte against a signed hash, so a certificate this PC can't verify is tried again
/// without the check.
async fn open(link: &str, range: Option<String>, wait: Duration, content_checked: bool) -> Result<Response, Fail> {
    let url = Url::parse(link).map_err(|error| Fail::Other(format!("not a link: {error}")))?;
    let mut headers = HeaderMap::new();
    if let Ok(agent) = HeaderValue::from_str(&site::USER_AGENT) {
        headers.insert(USER_AGENT, agent);
    }
    if let Some(range) = range.and_then(|range| HeaderValue::from_str(&range).ok()) {
        headers.insert(RANGE, range);
    }
    let mut unchecked = false;
    loop {
        let sending = client(&url, unchecked).await?.get(url.clone()).headers(headers.clone()).send();
        let fail = match tokio::time::timeout(wait, sending).await {
            Err(_) => Fail::Connect("timed out".into()),
            Ok(Ok(response)) if response.status().is_client_error() || response.status().is_server_error() => return Err(Fail::Http(response.status().as_u16())),
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) => sorted(error),
        };
        match fail {
            Fail::Cert(_) if content_checked && !unchecked => unchecked = true,
            fail => return Err(fail),
        }
    }
}

/// The next piece of the body, or `None` at its end.
async fn chunk(response: &mut Response, wait: Duration) -> Result<Option<Vec<u8>>, Fail> {
    match tokio::time::timeout(wait, response.chunk()).await {
        Err(_) => Err(Fail::Read("timed out".into())),
        Ok(got) => got.map(|piece| piece.map(|piece| piece.to_vec())).map_err(|error| Fail::Read(said(&error.without_url()))),
    }
}

/// How a download is run: the wait between tries, a per-read time limit, progress and a
/// way to stop it.
pub struct Plan<'a> {
    pub delay: fn(u32) -> Duration,
    pub wait: Duration,
    pub content_checked: bool,
    pub on_chunk: Option<&'a (dyn Fn(u64, u64) + Sync)>,
    pub cancelled: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl Plan<'_> {
    /// A background update download: `backoff`, a minute per read, content checked.
    pub fn background() -> Plan<'static> {
        Plan { delay: backoff, wait: Duration::from_secs(60), content_checked: true, on_chunk: None, cancelled: None }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.is_some_and(|cancelled| cancelled())
    }
}

/// `fetch_into`: one GET that continues `out` from its length. A server that ignores the
/// range starts the file over; a body that ends short is a `Read` failure.
pub async fn fetch_into(link: &str, out: &mut Vec<u8>, plan: &Plan<'_>) -> Result<(), Fail> {
    let offset = out.len() as u64;
    let range = (offset > 0).then(|| format!("bytes={offset}-"));
    let mut response = match open(link, range, plan.wait, plan.content_checked).await {
        Err(Fail::Http(416)) if offset > 0 => return Ok(()), // nothing past what we have: the caller checks it
        got => got?,
    };
    let mut offset = offset;
    if offset > 0 && response.status().as_u16() != 206 {
        out.clear();
        offset = 0;
    }
    let expected = response.content_length().filter(|length| *length > 0).map_or(0, |length| offset + length);
    while let Some(piece) = chunk(&mut response, plan.wait).await? {
        if plan.cancelled() {
            return Ok(());
        }
        out.extend_from_slice(&piece);
        if let Some(on_chunk) = plan.on_chunk {
            on_chunk(out.len() as u64, expected);
        }
    }
    if expected > 0 && out.len() as u64 != expected {
        return Err(Fail::Read(format!("IncompleteRead({} bytes read, {} more expected)", out.len() as u64 - offset, expected.saturating_sub(out.len() as u64))));
    }
    Ok(())
}

/// `download_resumable`: [`fetch_into`] until the body is whole, going on after every
/// dropped connection; it gives up after [`ATTEMPTS`] tries in a row with nothing new.
pub async fn download_resumable(link: &str, out: &mut Vec<u8>, plan: &Plan<'_>) -> Result<(), Fail> {
    let mut misses = 0;
    for _ in 0..MAX_TRIES {
        let before = out.len();
        let fail = match fetch_into(link, out, plan).await {
            Ok(()) => return Ok(()),
            Err(fail) => fail,
        };
        if !fail.retryable() {
            return Err(fail);
        }
        misses = if out.len() > before { 0 } else { misses + 1 };
        if misses >= ATTEMPTS || plan.cancelled() {
            return Err(fail);
        }
        tokio::time::sleep((plan.delay)(misses)).await;
    }
    Err(Fail::Read("IncompleteRead".into()))
}

/// `_fetch_range`: bytes `[start, end)` of `link` into `buf`, or `None` when the server
/// ignored the range. `buf` keeps what came, so a second host goes on from it.
async fn range_into(link: &str, start: u64, end: u64, buf: &mut Vec<u8>, plan: &Plan<'_>) -> Result<Option<Vec<u8>>, Fail> {
    let want = (end - start) as usize;
    let mut misses = 0;
    for _ in 0..MAX_TRIES {
        let before = buf.len();
        let tried: Result<Option<Vec<u8>>, Fail> = async {
            let from = start + before as u64;
            let mut response = open(link, Some(format!("bytes={from}-{}", end - 1)), plan.wait, plan.content_checked).await?;
            if response.status().as_u16() != 206 {
                return Ok(None);
            }
            let given = response.headers().get(CONTENT_RANGE).and_then(|value| value.to_str().ok()).and_then(content_range_start);
            if given.is_some_and(|given| given != from) {
                return Err(Fail::Other("the update server sent the wrong part of the update".into()));
            }
            while buf.len() < want {
                let Some(piece) = chunk(&mut response, plan.wait).await? else { break };
                buf.extend_from_slice(&piece[..piece.len().min(want - buf.len())]);
            }
            if buf.len() == want {
                return Ok(Some(buf.clone()));
            }
            Err(Fail::Read(format!("IncompleteRead({} more expected)", want - buf.len())))
        }
        .await;
        let fail = match tried {
            Ok(got) => return Ok(got),
            Err(fail) => fail,
        };
        if !fail.retryable() {
            return Err(fail);
        }
        misses = if buf.len() > before { 0 } else { misses + 1 };
        if misses >= ATTEMPTS {
            return Err(fail);
        }
        tokio::time::sleep((plan.delay)(misses.saturating_sub(1))).await;
    }
    Err(Fail::Other("the update kept stopping part way".into()))
}

/// The first byte a `Content-Range: bytes a-b/n` answer holds.
fn content_range_start(text: &str) -> Option<u64> {
    text.strip_prefix("bytes ")?.split('-').next()?.trim().parse().ok()
}

/// When the second host became the one tried first (seconds since the epoch, 0: never).
static ALT_UNTIL: Mutex<f64> = Mutex::new(0.0);

/// `alt_url`: `link` asking for storage's second host, or `None` when it is not one of the
/// site's download routes or already asks for it.
pub fn alt_url(link: &str) -> Option<String> {
    let mut url = Url::parse(link).ok()?;
    if !ALT_PATHS.iter().any(|path| url.path().starts_with(path)) || url.query_pairs().any(|(key, _)| key == "alt") {
        return None;
    }
    url.query_pairs_mut().append_pair("alt", "1");
    Some(url.to_string())
}

/// `host_order`: the usual link and its second-host twin, the twin first for a day after
/// it was the one that worked.
pub fn host_order(link: &str, now: f64) -> Vec<String> {
    let Some(other) = alt_url(link) else { return vec![link.to_string()] };
    if now < *ALT_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) { vec![other, link.to_string()] } else { vec![link.to_string(), other] }
}

/// `host_worked`: `tried`, one of `link`'s hosts, finished a download.
pub fn host_worked(link: &str, tried: &str, now: f64) {
    *ALT_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = if tried != link { now + ALT_KEEP_S } else { 0.0 };
}

/// `with_alt`, after a try on `order[at]`: `Ok` it worked (the host is remembered), or
/// whether the second storage host is tried next. A first host that keeps failing is
/// counted (which host, where it failed, `what` was fetched).
/// ponytail: a loop in each caller, not a closure taking the try: an async closure over
/// `&str` made the download future not `Send`, so no task could run it.
pub(super) async fn after_try<T>(api: Option<&Api>, link: &str, order: &[String], at: usize, tried: Result<T, Fail>) -> Result<Option<T>, Fail> {
    let fail = match tried {
        Ok(out) => {
            if order.len() > 1 {
                host_worked(link, &order[at], crate::store::now());
            }
            return Ok(Some(out));
        }
        Err(fail) if at + 1 >= order.len() || !fail.retryable() => return Err(fail),
        Err(fail) => fail,
    };
    if let Some(api) = api {
        let props = json!({"host": if order[at] != link { "alt" } else { "main" }, "stage": fail.stage(), "what": "pack"});
        track(api, "update.download_fail", props.as_object().expect("an object")).await;
    }
    Ok(None)
}

/// `app_stage.fetch`: the whole of `link`, resumed after drops, on either storage host
/// (the second goes on from the bytes the first got).
pub async fn fetch(api: Option<&Api>, link: &str, plan: &Plan<'_>) -> Result<Vec<u8>, Fail> {
    let (order, mut buf) = (host_order(link, crate::store::now()), Vec::new());
    for at in 0..order.len() {
        let tried = download_resumable(&order[at], &mut buf, plan).await;
        if after_try(api, link, &order, at, tried).await?.is_some() {
            return Ok(buf);
        }
    }
    Err(Fail::Other("no storage host answered".into()))
}

/// `app_stage.fetch_range`: bytes `[start, end)` of `link`, or `None` when the server
/// ignored the range.
pub async fn fetch_range(api: Option<&Api>, link: &str, start: u64, end: u64, plan: &Plan<'_>) -> Result<Option<Vec<u8>>, Fail> {
    let (order, mut buf) = (host_order(link, crate::store::now()), Vec::new());
    for at in 0..order.len() {
        let tried = range_into(&order[at], start, end, &mut buf, plan).await;
        if let Some(got) = after_try(api, link, &order, at, tried).await? {
            return Ok(got);
        }
    }
    Err(Fail::Other("no storage host answered".into()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fake update server on 127.0.0.1: each request's head goes to `answer`, which
    /// gives the raw bytes sent back before the connection closes.
    pub(crate) async fn serve(answer: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (answer, log) = (Arc::new(answer), Arc::clone(&seen));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (answer, log) = (Arc::clone(&answer), Arc::clone(&log));
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).await.unwrap_or(0) == 1 {
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    log.lock().unwrap().push(head.clone());
                    let _ = socket.write_all(&answer(&head)).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (base, seen)
    }

    pub(crate) fn reply(status: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (name, value) in headers {
            out += &format!("{name}: {value}\r\n");
        }
        let mut out = (out + "\r\n").into_bytes();
        out.extend_from_slice(body);
        out
    }

    pub(crate) fn range_of(head: &str) -> Option<(u64, Option<u64>)> {
        let line = head.lines().find(|line| line.to_lowercase().starts_with("range:"))?;
        let (from, to) = line.split_once('=')?.1.trim().split_once('-')?;
        Some((from.parse().ok()?, to.parse().ok()))
    }

    pub(crate) fn quick() -> Plan<'static> {
        Plan { delay: |_| Duration::ZERO, wait: Duration::from_secs(5), content_checked: true, on_chunk: None, cancelled: None }
    }

    const BODY: &[u8] = b"0123456789";

    #[tokio::test]
    async fn a_dropped_download_goes_on_from_where_it_stopped() {
        let (base, seen) = serve(|head| match range_of(head) {
            None => reply("200 OK", &[("Content-Length", "10".into())], &BODY[..4]), // cut after 4 bytes
            Some((from, _)) => reply("206 Partial Content", &[("Content-Length", (10 - from).to_string())], &BODY[from as usize..]),
        })
        .await;
        assert_eq!(fetch(None, &format!("{base}/pack"), &quick()).await.unwrap(), BODY);
        assert!(seen.lock().unwrap()[1].contains("bytes=4-"));
    }

    #[tokio::test]
    async fn a_server_that_ignores_the_range_starts_over_and_a_404_is_not_retried() {
        let (base, seen) = serve(|head| {
            if head.starts_with("GET /missing") {
                return reply("404 Not Found", &[], b"");
            }
            reply("200 OK", &[("Content-Length", "10".into())], if range_of(head).is_some() { BODY } else { &BODY[..3] })
        })
        .await;
        assert_eq!(fetch(None, &format!("{base}/pack"), &quick()).await.unwrap(), BODY);
        assert_eq!(fetch(None, &format!("{base}/missing"), &quick()).await, Err(Fail::Http(404)));
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn the_second_storage_host_is_tried_when_the_first_keeps_failing() {
        let (base, seen) = serve(|head| match head.lines().next().unwrap_or_default().contains("alt=1") {
            true => reply("200 OK", &[("Content-Length", "10".into())], BODY),
            false => reply("503 Service Unavailable", &[], b""),
        })
        .await;
        let link = format!("{base}/api/v1/files/app-release/pack.zip?v=2");
        assert_eq!(fetch(None, &link, &quick()).await.unwrap(), BODY);
        assert_eq!(seen.lock().unwrap().len(), ATTEMPTS as usize + 1);
        // The host that worked goes first for a day.
        assert_eq!(host_order(&link, crate::store::now())[0], format!("{link}&alt=1"));
        host_worked(&link, &link, 0.0);
        assert_eq!(alt_url(&format!("{link}&alt=1")), None);
        assert_eq!(alt_url(&format!("{base}/other/pack.zip")), None);
    }

    #[tokio::test]
    async fn a_range_comes_back_whole_or_none_when_ignored_and_a_wrong_part_is_refused() {
        let (base, _) = serve(|head| {
            let (from, to) = range_of(head).unwrap();
            let to = to.unwrap() as usize;
            match head.lines().next().unwrap_or_default() {
                line if line.contains("/whole") => reply("200 OK", &[("Content-Length", "10".into())], BODY),
                line if line.contains("/wrong") => reply("206 Partial Content", &[("Content-Range", "bytes 0-9/10".into())], BODY),
                // The first answer stops one byte early; the next asks for the rest only.
                _ if from == 2 => reply("206 Partial Content", &[("Content-Range", format!("bytes 2-{to}/10"))], &BODY[2..to]),
                _ => reply("206 Partial Content", &[("Content-Range", format!("bytes {from}-{to}/10"))], &BODY[from as usize..=to]),
            }
        })
        .await;
        assert_eq!(fetch_range(None, &format!("{base}/pack"), 2, 8, &quick()).await.unwrap().unwrap(), &BODY[2..8]);
        assert_eq!(fetch_range(None, &format!("{base}/whole"), 2, 8, &quick()).await, Ok(None));
        assert_eq!(fetch_range(None, &format!("{base}/wrong"), 2, 8, &quick()).await, Err(Fail::Other("the update server sent the wrong part of the update".into())));
    }

    #[test]
    fn what_a_retry_may_fix() {
        assert!(Fail::Http(503).retryable() && Fail::Read(String::new()).retryable() && Fail::Connect(String::new()).retryable());
        assert!(!Fail::Http(404).retryable() && !Fail::Cert(String::new()).retryable() && !Fail::Other(String::new()).retryable());
        assert_eq!((backoff(0), backoff(4), backoff(9)), (Duration::from_secs(1), Duration::from_secs(16), Duration::from_secs(30)));
        assert_eq!(content_range_start("bytes 12-40/99"), Some(12));
        assert_eq!(content_range_start("items 1-2"), None);
    }
}
