//! `web_search` and `web_fetch` (`web_lookup.py`): questions put to DuckDuckGo's HTML page and
//! Bing side by side, their rows merged and only those that fit the question handed on
//! ([`super::question`]); pictures from Bing's image listing (links only, never the bytes);
//! and pages and PDFs read ([`super::reader`]), only for links this chat has seen. A site or
//! engine that refuses the plain way is opened by Ducky's own browser ([`super::browser`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};

use super::browser::{self, Closed};
use super::net::{self, Fail, Limit, Reply, BROWSER_UA, REDIRECTS};
use super::question::{market, Question};
use super::{reader, seen};
use super::text::{blocked_ip, canonical, cut, events, fence, join, query_value, quote_plus, sanitize, split, unescape, unquote, Ev};
use super::Ctx;
use crate::store::chats::Chats;
use crate::store::duckies::Who;
use crate::store::pyjson::pystr;
use crate::tools::core::REPOS;

/// The engines, by the names the answers use.
const ENGINES: [&str; 2] = ["DuckDuckGo", "Bing"];
/// An engine that refused is left alone this long.
const PAUSE: Duration = Duration::from_secs(600);
/// How long Ducky's own browser may take for one page.
const BROWSER_WAIT: Duration = Duration::from_secs(15);
/// How long one search looks for the answers, and then for its pictures: together well under the
/// call's own limit (`mcp::limits::WEB_SEARCH_LIMIT_S`), so what is there is always handed on.
const SEARCH_TIME: Duration = Duration::from_secs(85);
const PICTURES_TIME: Duration = Duration::from_secs(15);
const ENGINE_HOSTS: [&str; 2] = ["duckduckgo.com", "bing.com"];
const IMAGE_URL: &str = "https://www.bing.com/images/async?first=1&count=6&q=";
const MAX_QUERY: usize = 200;
/// Questions in one call.
const MAX_QUERIES: usize = 5;
/// Bing's first result stands behind 70,000 characters of styles.
const MAX_PAGE: usize = 3_000_000;
const MAX_EXCERPT: usize = 400;
/// Rows read off one engine's page, and handed out per question.
const MAX_ROWS: usize = 20;
const MAX_RESULTS: usize = 10;
/// Rows without the quoted words that stay when no other fits, and how many good ones do without them.
const MAX_LOOSE: usize = 3;
const MAX_IMAGES: usize = 6;
const MAX_REDIRECTS: usize = 3;
const MAX_SEARCHES: u32 = 40;
const MAX_FETCHES: u32 = 60;
/// Links kept on the chat; those of the pages it read are in memory ([`seen`]).
const MAX_KEPT_URLS: usize = 500;
const PAGE_LINKS: usize = 30;
/// A page with less text than this was probably filled in by scripts.
const THIN: usize = 200;
const REFUSED_PDF: &str = "This site refuses programs for this PDF (http 403). Look for the same document on another site.";
const NOT_SEEN: &str = "url was not in this chat's search results, on a page read here, or typed by the user";
const DROP_TAGS: [&str; 4] = ["script", "style", "noscript", "template"];
const PICTURES_NOTE: &str = "Pictures are already shown in the chat card. Do not download them or paste image markdown.";

static IMAGE_QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:pictuers?|pictures?|photos?|images?|pics?)\b").expect("image words"));
static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https://[^\s<>"']+"#).expect("typed urls"));
static IMAGE_ROW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bm="(\{.*?\})""#).expect("image rows"));
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("tags"));
static READ_MORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*(?:…|\.\.\.)?\s*Read more\s*$").expect("read more"));
static ROW_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^((?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\.? \d{1,2}, \d{4}|\d{1,2} [A-Z][a-z]+\.? \d{4}|\d{4}-\d{2}-\d{2}|\d+ (?:minute|hour|day|week|month)s? ago)\s*(?:·|—|–|-|\.\.\.|…)\s*").expect("row dates")
});

/// Per engine: when it may be asked again, and at most two questions at once.
static PAUSED: Mutex<[Option<Instant>; 2]> = Mutex::new([None, None]);
static ASKING: [tokio::sync::Semaphore; 2] = [tokio::sync::Semaphore::const_new(2), tokio::sync::Semaphore::const_new(2)];
static READING: Turns = Turns::new();

/// `reject_url`: why this link may not be read, or None.
pub async fn reject_url(url: &str) -> Option<&'static str> {
    let parts = split(url.trim());
    if parts.scheme != "http" && parts.scheme != "https" {
        return Some("unsupported scheme");
    }
    if parts.has_credentials() {
        return Some("credentials in url");
    }
    let host = parts.hostname().trim().trim_end_matches('.').to_string();
    if host.is_empty() || host == "localhost" || host.ends_with(".local") {
        return Some("blocked host");
    }
    let port = match parts.port() {
        Ok(port) => port.unwrap_or(if parts.scheme == "https" { 443 } else { 80 }),
        Err(()) => return Some("blocked port"),
    };
    if port != 80 && port != 443 {
        return Some("blocked port");
    }
    let ips: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match net::resolve(&host, port).await {
            Ok(ips) if !ips.is_empty() => ips,
            _ => return Some("dns failed"),
        },
    };
    ips.into_iter().any(blocked_ip).then_some("blocked address")
}

/// `unwrap_search_href`: DuckDuckGo's `/l/?uddg=` redirect, unwrapped.
fn unwrap_search_href(href: &str) -> String {
    let mut raw = href.trim().to_string();
    if raw.starts_with("//") {
        raw = format!("https:{raw}");
    }
    let parts = split(&raw);
    if parts.hostname().ends_with("duckduckgo.com") && parts.path.starts_with("/l/") {
        let uddg = query_value(&parts.query, "uddg");
        if !uddg.is_empty() {
            return uddg;
        }
    }
    raw
}

/// `unwrap_bing_href`: Bing's `/ck/a?u=a1<base64 url>`, unwrapped.
fn unwrap_bing_href(href: &str) -> String {
    let mut raw = unescape(href).trim().to_string();
    if raw.starts_with("//") {
        raw = format!("https:{raw}");
    }
    let parts = split(&raw);
    if !(parts.hostname().ends_with("bing.com") && parts.path.starts_with("/ck/")) {
        return raw;
    }
    let token = unquote(&query_value(&parts.query, "u"));
    let token = token.strip_prefix("a1").unwrap_or(&token).replace('+', "-").replace('/', "_");
    if token.is_empty() {
        return raw;
    }
    let padded = format!("{token}{}", "=".repeat((4 - token.len() % 4) % 4));
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE.decode(padded) else { return raw };
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    if decoded.starts_with("http://") || decoded.starts_with("https://") {
        decoded
    } else {
        raw
    }
}

/// `extract_html_text`: (title, body) with scripts, styles and comments gone.
pub fn extract_html_text(page: &str) -> (String, String) {
    let (mut skip, mut in_title) = (0usize, false);
    let (mut title, mut parts) = (String::new(), String::new());
    for ev in events(page) {
        match ev {
            Ev::Start(tag, _) => {
                if DROP_TAGS.contains(&tag.as_str()) {
                    skip += 1;
                    continue;
                }
                if skip > 0 {
                    continue;
                }
                if tag == "title" {
                    in_title = true;
                }
                if ["p", "div", "br", "li", "h1", "h2", "h3", "tr"].contains(&tag.as_str()) {
                    parts.push('\n');
                }
            }
            Ev::End(tag) => {
                if DROP_TAGS.contains(&tag.as_str()) && skip > 0 {
                    skip -= 1;
                    continue;
                }
                if tag == "title" {
                    in_title = false;
                }
            }
            Ev::Data(data) if skip == 0 => {
                if in_title {
                    title.push_str(&data);
                } else {
                    parts.push_str(&data);
                }
            }
            Ev::Data(_) => {}
        }
    }
    (sanitize(&title), sanitize(&parts))
}

/// `_SearchResults`: each h2 link, then the paragraph (Bing) or `result__snippet` (DuckDuckGo) after it.
fn search_rows(page: &str) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = Vec::new();
    let (mut skip, mut in_h2, mut in_a, mut want_snippet, mut in_p) = (0usize, false, false, false, false);
    let (mut href, mut buf, mut snip_tag) = (String::new(), String::new(), String::from("p"));
    for ev in events(page) {
        match ev {
            Ev::Start(tag, attrs) => {
                if DROP_TAGS.contains(&tag.as_str()) {
                    skip += 1;
                    continue;
                }
                if skip > 0 {
                    continue;
                }
                if tag == "h2" {
                    in_h2 = true;
                    continue;
                }
                if tag == "a" && in_h2 {
                    in_a = true;
                    // `dict(attrs)`: the last of a repeated attribute wins.
                    href = attrs.iter().rev().find(|(k, _)| k == "href").map(|(_, v)| v.clone()).unwrap_or_default();
                    buf.clear();
                    continue;
                }
                if want_snippet && !in_p {
                    let class = attrs.iter().find(|(k, _)| k == "class").map(|(_, v)| v.as_str()).unwrap_or_default();
                    // DuckDuckGo's normal page, as a browser shows it, names the snippet itself.
                    let named = attrs.iter().any(|(k, v)| k == "data-result" && v == "snippet");
                    if tag == "p" || ((tag == "a" || tag == "div") && (named || class.contains("result__snippet"))) {
                        in_p = true;
                        snip_tag = tag;
                        buf.clear();
                    }
                }
            }
            Ev::End(tag) => {
                if DROP_TAGS.contains(&tag.as_str()) && skip > 0 {
                    skip -= 1;
                    continue;
                }
                if tag == "a" && in_a {
                    let title = sanitize(&buf);
                    if !title.is_empty() {
                        rows.push((title, href.clone(), String::new()));
                        want_snippet = true;
                    }
                    in_a = false;
                    buf.clear();
                    continue;
                }
                if tag == "h2" {
                    in_h2 = false;
                    continue;
                }
                // DuckDuckGo's normal page: the date is a span of its own, right against the text.
                if in_p && tag == "span" && snip_tag != "p" {
                    let dated = format!("{} \u{b7}", buf.trim());
                    if ROW_DATE.find(&dated).is_some_and(|m| m.end() == dated.len()) {
                        buf = dated;
                    }
                }
                if in_p && tag == snip_tag {
                    let snippet = sanitize(&buf);
                    if let Some(last) = rows.last_mut().filter(|r| !snippet.is_empty() && r.2.is_empty()) {
                        last.2 = snippet;
                    }
                    in_p = false;
                    want_snippet = false;
                    buf.clear();
                }
            }
            Ev::Data(data) => {
                if skip == 0 && (in_a || in_p) {
                    buf.push_str(&data);
                }
            }
        }
    }
    rows
}

fn engine_host(host: &str) -> bool {
    ENGINE_HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// `site_of`: a link's host as people name it.
pub fn site_of(url: &str) -> String {
    let host = split(url).hostname();
    host.strip_prefix("www.").unwrap_or(&host).to_string()
}

/// `split_snippet`: (date, snippet) without the engine's own "Read more".
fn split_snippet(raw: &str) -> (String, String) {
    let text = sanitize(raw);
    let text = READ_MORE.replace(&text, "");
    match ROW_DATE.captures(&text) {
        Some(found) => (found[1].to_string(), text[found[0].len()..].trim().to_string()),
        None => (String::new(), text.trim().to_string()),
    }
}

/// `parse_search_results`: public result links only, at most twenty.
pub async fn parse_search_results(page: &str) -> Vec<Value> {
    let mut cleaned = Vec::new();
    for (title, href, snippet) in search_rows(page) {
        let url = unwrap_bing_href(&unwrap_search_href(&href));
        let mut title = sanitize(&title);
        if let Some(bare) = title.strip_prefix("PDF ").filter(|_| split(&url).path.to_lowercase().ends_with(".pdf")) {
            title = bare.trim_start().to_string(); // DuckDuckGo's badge
        }
        if title.is_empty() || engine_host(&split(&url).hostname()) {
            continue; // an ad or an engine link that did not unwrap
        }
        cleaned.push((title, url, split_snippet(&snippet)));
        if cleaned.len() >= MAX_ROWS {
            break;
        }
    }
    let refused = futures_util::future::join_all(cleaned.iter().map(|(_, url, _)| reject_url(url))).await;
    cleaned
        .into_iter()
        .zip(refused)
        .filter(|(_, why)| why.is_none())
        .map(|((title, url, (date, snippet)), _)| json!({"title": title, "url": canonical(&url), "site": site_of(&url), "snippet": snippet, "date": date}))
        .collect()
}

/// `engine_refused`: an engine's page that asks for a person, or holds no result block at all.
pub fn engine_refused(engine: usize, status: u16, page: &str) -> bool {
    let marks: &[&str] = if engine == 0 { &["anomaly-modal", "anomaly.js"] } else { &["challenges.cloudflare.com/turnstile", "/challenge/verify"] };
    if status == 202 || (search_rows(page).is_empty() && marks.iter().any(|m| page.contains(m))) {
        return true;
    }
    let says_none = ["class=\"b_no", "no-results", "result--no-result", "No results", "There are no results"].iter().any(|m| page.contains(m));
    search_rows(page).is_empty() && !says_none
}

/// `merge_rows`: every engine's rows that fit the question, one per page, best fit first.
pub fn merge_rows(question: &Question, query: &str, lists: &[Vec<Value>]) -> Vec<Value> {
    let mut kept: Vec<(usize, bool, String, Value)> = Vec::new();
    for rows in lists {
        for (rank, row) in rows.iter().enumerate() {
            let (title, url, snippet) = (pystr(&row["title"]), pystr(&row["url"]), pystr(&row["snippet"]));
            let Some(fit) = question.fit(&title, &snippet, &url) else { continue };
            let parts = split(&url);
            let page = format!("{}{}?{}", site_of(&url), parts.path.trim_end_matches('/'), parts.query);
            let score = fit.score + MAX_ROWS.saturating_sub(rank) / 4;
            if let Some(same) = kept.iter_mut().find(|k| k.2 == page) {
                same.0 = same.0.max(score) + 5; // both engines name it
                same.1 &= fit.loose;
                if pystr(&same.3["snippet"]).chars().count() < snippet.chars().count() {
                    same.3["snippet"] = json!(snippet);
                }
                continue;
            }
            let mut row = row.clone();
            row["query"] = json!(query);
            kept.push((score, fit.loose, page, row));
        }
    }
    kept.sort_by_key(|(score, loose, _, _)| (*loose, std::cmp::Reverse(*score)));
    let good = kept.iter().filter(|k| !k.1).count();
    if good == 0 {
        kept.truncate(MAX_LOOSE);
    } else if good >= MAX_LOOSE {
        kept.truncate(good);
    }
    kept.truncate(MAX_RESULTS);
    kept.into_iter()
        .map(|(_, loose, _, mut row)| {
            if loose {
                row["loose"] = json!(true);
            }
            row
        })
        .collect()
}

/// `parse_image_results`: picture cards from a Bing image listing (links, never bytes).
pub async fn parse_image_results(page: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for caps in IMAGE_ROW.captures_iter(page) {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&unescape(&caps[1])) else { continue };
        let field = |k: &str| row.get(k).filter(|v| crate::store::pyjson::truthy(v)).map(pystr).unwrap_or_default().replace("\\/", "/");
        let (thumb, page_url) = (field("turl"), field("purl"));
        let title = sanitize(&TAGS.replace_all(&field("t"), ""));
        if split(&thumb).scheme != "https" || reject_url(&thumb).await.is_some() {
            continue;
        }
        if page_url.is_empty() || reject_url(&page_url).await.is_some() {
            continue;
        }
        found.push(json!({"title": if title.is_empty() { "Image".to_string() } else { title }, "url": canonical(&page_url), "thumb": canonical(&thumb)}));
        if found.len() >= MAX_IMAGES {
            break;
        }
    }
    found
}

/// `_real_transport`: one GET of a page, its body cut to the reader's limit.
async fn transport(url: &str) -> Result<Reply, &'static str> {
    let headers = [
        // A browser UA: search pages answer a custom agent name with a bot wall.
        ("User-Agent", BROWSER_UA.to_string()),
        ("Accept", "text/html,text/plain,application/xhtml+xml,application/pdf".to_string()),
        ("Accept-Language", "en-US,en;q=0.9".to_string()),
        ("Accept-Encoding", "identity".to_string()),
    ];
    match net::send(url, "GET", None, &headers, Duration::from_secs(12), Limit::Cut(MAX_PAGE), true).await {
        Ok(reply) => Ok(reply),
        Err(Fail::Blocked) => Err("OSError"),
        Err(Fail::Failed(name)) => Err(name),
        Err(Fail::TooLarge) => Err("PDF over 30 MB"),
    }
}

/// `exchange`: GET `url`, every redirect hop checked again.
pub async fn exchange(url: &str) -> Result<Reply, String> {
    let mut current = url.to_string();
    for hop in 0..=MAX_REDIRECTS {
        if let Some(reason) = reject_url(&current).await {
            return Err(reason.into());
        }
        let reply = transport(&current).await.map_err(|name| format!("web request failed: {name}"))?;
        if REDIRECTS.contains(&reply.status) {
            let loc = reply.location.trim().to_string();
            if loc.is_empty() {
                return Err("redirect missing location".into());
            }
            if hop >= MAX_REDIRECTS {
                return Err("too many redirects".into());
            }
            current = join(&current, &loc);
            continue;
        }
        if reply.status >= 400 {
            return Err(format!("http {}", reply.status));
        }
        if let Some(why) = net::type_error(&reply.headers) {
            return Err(why.into());
        }
        return Ok(reply);
    }
    Err("too many redirects".into())
}

fn excerpt(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > MAX_EXCERPT {
        return format!("{}…", cut(&line, MAX_EXCERPT).trim_end());
    }
    line
}

/// `engine_url`: the engine's page for a program, in the question's language.
fn engine_url(engine: usize, q: &str) -> String {
    if engine == 0 {
        return format!("https://html.duckduckgo.com/html/?q={}", quote_plus(q));
    }
    let (lang, mkt) = market(q);
    format!("https://www.bing.com/search?setlang={lang}&mkt={mkt}&q={}", quote_plus(q))
}

fn paused(engine: usize) -> bool {
    PAUSED.lock().unwrap_or_else(|e| e.into_inner())[engine].is_some_and(|until| until > Instant::now())
}

/// What one engine said to one question.
#[derive(Default)]
struct Answer {
    rows: Vec<Value>,
    blocked: bool,
    error: String,
}

/// `_ask_engine`: one engine, unless it refused in the last ten minutes.
async fn ask_engine(engine: usize, q: &str) -> Answer {
    let refused = || Answer { blocked: true, ..Answer::default() };
    let _turn = ASKING[engine].acquire().await;
    if paused(engine) {
        return refused();
    }
    let blocked = match exchange(&engine_url(engine, q)).await {
        Ok(reply) => {
            let page = String::from_utf8_lossy(&reply.body).into_owned();
            if !engine_refused(engine, reply.status, &page) {
                return Answer { rows: parse_search_results(&page).await, ..Answer::default() };
            }
            true
        }
        Err(why) if why == "http 403" || why == "http 429" => true,
        Err(error) => return Answer { error, ..Answer::default() },
    };
    if blocked {
        PAUSED.lock().unwrap_or_else(|e| e.into_inner())[engine] = Some(Instant::now() + PAUSE);
    }
    refused()
}

/// One question's rows, the engines that answered and those that refused.
#[derive(Default)]
struct Found {
    rows: Vec<Value>,
    engines: Vec<&'static str>,
    blocked: Vec<&'static str>,
    /// Why the browser couldn't show an engine's page.
    closed: Vec<Closed>,
    error: String,
    /// Not answered within [`SEARCH_TIME`].
    late: bool,
}

/// One question's `find`, given up after `time`: the others' rows still come back.
async fn in_time(time: Duration, find: impl std::future::Future<Output = Found>) -> Found {
    let late = || Found { late: true, error: format!("no answer within {} s", time.as_secs()), ..Found::default() };
    tokio::time::timeout(time, find).await.unwrap_or_else(|_| late())
}

/// The sentence for a question that got no answer in time.
fn late_note(q: &str) -> String {
    format!("Not answered within {} s, which says nothing about what exists: {q}. Ask it again on its own.", SEARCH_TIME.as_secs())
}

/// `_find`: both engines at once; when no row fits well, their normal pages through Ducky's
/// own browser, one after the other.
async fn find(q: &str, conv_id: &str) -> Found {
    let question = Question::read(q);
    let (a, b) = tokio::join!(ask_engine(0, q), ask_engine(1, q));
    let mut out = Found::default();
    let mut lists = Vec::new();
    for (engine, answer) in [a, b].into_iter().enumerate() {
        if answer.blocked {
            out.blocked.push(ENGINES[engine]);
        } else if answer.error.is_empty() {
            out.engines.push(ENGINES[engine]);
        } else {
            out.error = answer.error;
        }
        lists.push(answer.rows);
    }
    out.rows = merge_rows(&question, q, &lists);
    for engine in 0..ENGINES.len() {
        if out.rows.iter().any(|r| r["loose"] != true) {
            break;
        }
        let page = if engine == 0 { format!("https://duckduckgo.com/?q={}", quote_plus(q)) } else { engine_url(1, q) };
        let start = Instant::now();
        let read = browser::read(&page, conv_id, BROWSER_WAIT).await;
        if let Err(closed) = &read {
            let why = closed.log();
            eprintln!("web search: Ducky's browser could not show {}: {why}", ENGINES[engine]);
            crate::perf::trace("web_browser", ENGINES[engine], start.elapsed().as_secs_f64() * 1000.0, json!({"why": why}));
        }
        match read {
            Ok(page) => {
                lists.push(parse_search_results(&page.html).await);
                out.rows = merge_rows(&question, q, &lists);
                if !out.engines.contains(&ENGINES[engine]) {
                    out.engines.push(ENGINES[engine]);
                }
                out.blocked.retain(|name| *name != ENGINES[engine]);
            }
            Err(Closed::NoWindow) => break,
            Err(closed) => out.closed.push(closed),
        }
    }
    out
}

/// `nothing_note`: one plain sentence for a question no row fits.
pub fn nothing_note(q: &str, blocked: &[&str]) -> String {
    let question = Question::read(q);
    let place = if question.sites.is_empty() { String::new() } else { format!(" on {}", question.sites.join(" or ")) };
    let mut note = format!("Nothing found{place} that fits: {q}.");
    if !blocked.is_empty() {
        note.push_str(&format!(" {} refused this PC just now, so this is no proof that nothing exists. If you have a web search of your own, use it too.", blocked.join(" and ")));
    }
    let looser = question.looser(q);
    if !looser.is_empty() {
        note.push_str(&format!(" Try a looser question: {looser}"));
    }
    note
}

/// `loose_note`: one sentence when every row lacks some of the quoted words, or "".
pub fn loose_note(q: &str, rows: &[Value]) -> String {
    if rows.is_empty() || rows.iter().any(|r| r["loose"] != true) {
        return String::new();
    }
    let question = Question::read(q);
    let quoted: Vec<String> = question.quoted.iter().map(|p| format!("\"{p}\"")).collect();
    format!("No result holds {} as written; the rows below fit only the rest. Try a looser question: {}", quoted.join(" and "), question.looser(q))
}

async fn image_hits(q: &str) -> Vec<Value> {
    match exchange(&format!("{IMAGE_URL}{}", quote_plus(q))).await {
        Ok(reply) if !reply.body.is_empty() => parse_image_results(&String::from_utf8_lossy(&reply.body)).await,
        _ => Vec::new(),
    }
}

/// `run_search`: up to five questions side by side.
pub async fn run_search(queries: &[String], images: bool, ctx: &mut Ctx, granted: bool) -> Value {
    let mut asked: Vec<String> = Vec::new();
    for query in queries {
        let q = cut(&sanitize(query), MAX_QUERY);
        if !q.is_empty() && !asked.contains(&q) && asked.len() < MAX_QUERIES {
            asked.push(q);
        }
    }
    if asked.is_empty() {
        return json!({"ok": false, "error": "empty query"});
    }
    if let Some(blocked) = super::permission_block(ctx, granted).await {
        return blocked;
    }
    let mut paid = 0;
    let mut limited = None;
    while paid < asked.len() && limited.is_none() {
        limited = ctx.charge("search", MAX_SEARCHES);
        paid += usize::from(limited.is_none());
    }
    if let Some(limited) = limited.filter(|_| paid == 0) {
        return json!({"ok": false, "error": limited});
    }
    let left_out = asked.split_off(paid);
    let found = futures_util::future::join_all(asked.iter().map(|q| in_time(SEARCH_TIME, find(q, &ctx.conv_id)))).await;
    if found.iter().all(|f| f.engines.is_empty() && f.blocked.is_empty()) {
        let error = found.iter().map(|f| f.error.clone()).find(|e| !e.is_empty());
        return json!({"ok": false, "error": error.unwrap_or_else(|| "search failed".into())});
    }
    let pictures = if images || IMAGE_QUERY.is_match(&asked[0]) { tokio::time::timeout(PICTURES_TIME, image_hits(&asked[0])).await.unwrap_or_default() } else { Vec::new() };

    // An engine that asks for a person is only worth a click when a question has no answer.
    let card = browser::needs_person(&ctx.conv_id, found.iter().filter(|f| f.rows.is_empty()).flat_map(|f| &f.closed));

    let (mut rows, mut searches, mut notes, mut lines) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (q, f) in asked.iter().zip(found) {
        searches.push(json!({"query": q, "count": f.rows.len(), "engine": f.engines.join(", "), "blocked": f.blocked.join(", ")}));
        if asked.len() > 1 {
            lines.push(format!("== {q}"));
        }
        if f.late {
            notes.push(late_note(q));
            lines.push("(not answered in time)".into());
        } else if f.rows.is_empty() {
            notes.push(nothing_note(q, &f.blocked));
            lines.push("(no result fits)".into());
        }
        let loose = loose_note(q, &f.rows);
        if !loose.is_empty() {
            lines.push(loose.clone());
            notes.push(loose);
        }
        for mut row in f.rows {
            row["n"] = json!(rows.len() + 1);
            let date = pystr(&row["date"]);
            let snippet = pystr(&row["snippet"]);
            lines.push(format!(
                "{}. {}{}\n{}\n{}{snippet}",
                pystr(&row["n"]),
                pystr(&row["title"]),
                if row["loose"] == true { " (without the quoted words)" } else { "" },
                pystr(&row["url"]),
                if date.is_empty() { date } else { format!("{date}: ") },
            ));
            rows.push(row);
        }
    }
    if !left_out.is_empty() {
        notes.push(format!("Not asked, this turn's limit is reached: {}", left_out.join("; ")));
    }
    let urls: Vec<String> = rows.iter().chain(&pictures).map(|r| pystr(&r["url"])).collect();
    seen::add(&ctx.conv_id, urls.iter().cloned());
    let known: Vec<String> = ctx.field("web_fetch_urls").as_array().into_iter().flatten().map(pystr).filter(|u| !urls.contains(u)).collect();
    if let Some(conv) = ctx.conv.as_mut() {
        let mut all = known;
        all.extend(urls);
        let from = all.len().saturating_sub(MAX_KEPT_URLS);
        conv.insert("web_fetch_urls".into(), json!(all[from..]));
        if ctx.save().await.is_err() {
            return json!({"ok": false, "error": "could not store search results for this chat"});
        }
    }
    if !pictures.is_empty() {
        lines.push(PICTURES_NOTE.into());
    }
    let mut out = json!({"ok": true, "query": asked.join(" \u{b7} "), "results": rows, "searches": searches, "images": pictures, "note": notes.join("\n"), "text": fence(&lines.join("\n"))});
    if let Some(card) = card {
        out["needs_person"] = card;
    }
    out
}

/// `user_typed_urls`: whether the person's message holds the link `target`, written as
/// [`canonical`] does. Its caller asked [`reject_url`] about it: the same link, the same answer.
fn names_link(message: &Value, target: &str) -> bool {
    let chunks: Vec<String> = match &message["content"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(blocks) => blocks.iter().map(|b| if let Value::String(s) = b { s.clone() } else if b.is_object() { crate::tools::core::arg_str(b, "text") } else { String::new() }).collect(),
        _ => vec![crate::tools::core::arg_str(message, "text")],
    };
    let joined = chunks.join("\n");
    let found = URL_RE.find_iter(&joined).any(|m| canonical(m.as_str().trim_end_matches([')', '.', ',', ';', ']', '}', '>', '"', '\''])) == target);
    found
}

/// Whether the person typed the link in this chat. Their messages are read one by one.
async fn user_typed(chats: &Chats, who: Who, conv_id: &str, target: &str) -> bool {
    let target = target.to_string();
    chats.person_wrote(who, conv_id.to_string(), move |message| names_link(message, &target)).await.unwrap_or(false)
}

/// Whose turn it is to be read: at most five pages at once, two of them from one site.
struct Turns {
    all: tokio::sync::Semaphore,
    sites: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,
}

impl Turns {
    const fn new() -> Turns {
        Turns { all: tokio::sync::Semaphore::const_new(5), sites: LazyLock::new(Mutex::default) }
    }

    async fn take<T>(&self, site: &str, work: impl std::future::Future<Output = T>) -> T {
        let turn = {
            let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            if sites.len() > 200 {
                sites.retain(|_, turn| Arc::strong_count(turn) > 1);
            }
            Arc::clone(sites.entry(site.to_string()).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2))))
        };
        // The site first: a page that waits for its site takes no place from the others.
        let _site = turn.acquire().await;
        let _all = self.all.acquire().await;
        work.await
    }
}

/// A page read off the web, before a part of it is handed on.
struct Got {
    read: reader::Read,
    how: &'static str,
    note: String,
}

async fn read_html(html: String, base: String) -> Result<reader::Read, String> {
    tokio::task::spawn_blocking(move || reader::readable(&html, &base)).await.map_err(|_| "page could not be read".to_string())
}

/// `_read_plain`: the page or PDF without a browser.
async fn read_plain(target: &str) -> Result<Got, String> {
    let reply = tokio::time::timeout(Duration::from_secs(90), exchange(target)).await.map_err(|_| "web request failed: TimeoutError".to_string())??;
    if net::is_pdf(&reply.headers) {
        let super::pdf::Pdf { title, lines, pages, read } = super::pdf::read(reply.body).await?;
        let note = if lines.is_empty() {
            format!("This PDF holds pictures only ({pages} pages): there is no text in it to read.")
        } else if pages > read {
            format!("Only the first {read} of {pages} pages were read.")
        } else {
            String::new()
        };
        return Ok(Got { read: reader::Read { title, lines, ..Default::default() }, how: "pdf", note });
    }
    let raw = String::from_utf8_lossy(&reply.body).into_owned();
    let ctype = reply.headers.get("content-type").map(|c| c.split(';').next().unwrap_or_default().trim().to_lowercase()).unwrap_or_default();
    let read = if ctype == "text/plain" { reader::Read { lines: reader::plain_lines(&raw), ..Default::default() } } else { read_html(raw, target.to_string()).await? };
    Ok(Got { read, how: "page", note: String::new() })
}

/// `_page_error`: what an agent does next about a page it can't have: a PDF its site hands to
/// no program, a page that is gone, a site that lets no program in. Any other error stays.
fn page_error(target: &str, why: String) -> String {
    match why.as_str() {
        "http 403" if split(target).path.to_lowercase().ends_with(".pdf") => REFUSED_PDF.into(),
        "http 404" | "http 410" => format!("{why}: the page is gone. Don't try it again: read another result, or search for its title."),
        "http 401" | "http 403" | "http 429" | "http 503" => {
            format!("{why}: the site lets no program in, and Ducky's own browser could not read it either. Go on without it, and name it as not read.")
        }
        _ => why,
    }
}

/// The answer for a page only the person can open, None for any other reason.
fn person_needed(target: &str, conv_id: &str, closed: &Closed) -> Option<Value> {
    if !matches!(closed, Closed::HumanCheck { .. } | Closed::Login { .. }) {
        return None;
    }
    let mut out = json!({"ok": false, "error": closed.why(), "url": target, "site": site_of(target), "how": "browser"});
    // A site is asked about once; its other pages only say why they weren't read.
    if let Some(card) = browser::needs_person(conv_id, [closed]) {
        out["needs_person"] = card;
    }
    Some(out)
}

/// Errors of the plain way the browser may do better with: a site that refuses programs, or a
/// connection that failed. The browser asks Windows about a certificate, which fetches a missing
/// root; the plain way knows only the roots already there. A name that doesn't exist, a blocked
/// address and a timeout stay as they are.
fn browser_may(why: &str) -> bool {
    ["http 401", "http 403", "http 429", "http 503", "web request failed: ConnectionError"].contains(&why)
}

/// `read_page`: the plain way first; a page that refuses it or is nearly empty through
/// Ducky's own browser. Err holds the whole answer.
async fn read_page(target: &str, conv_id: &str) -> Result<Got, Value> {
    let plain = read_plain(target).await;
    let (refused, thin) = match &plain {
        Err(why) => (browser_may(why), false),
        Ok(got) => (false, got.how == "page" && got.read.letters() < THIN),
    };
    if refused || thin {
        match browser::read(target, conv_id, BROWSER_WAIT).await {
            Ok(page) => {
                let read = if page.html.is_empty() { Ok(reader::Read { title: page.title, lines: reader::plain_lines(&page.text), ..Default::default() }) } else { read_html(page.html, page.url).await };
                if let Some(read) = read.ok().filter(|r| refused || plain.as_ref().is_ok_and(|p| r.letters() > p.read.letters())) {
                    return Ok(Got { read, how: "browser", note: String::new() });
                }
            }
            Err(closed) if refused => {
                if let Some(answer) = person_needed(target, conv_id, &closed) {
                    return Err(answer);
                }
            }
            Err(_) => {}
        }
    }
    plain.map_err(|why| json!({"ok": false, "error": page_error(target, why)}))
}

/// `page_answer`: the part of a page from `offset`, or the places with the words of `find`.
fn page_answer(target: &str, got: &Got, find: &str, offset: usize) -> Value {
    let read = &got.read;
    let whole = reader::whole_text(&read.lines);
    let mut note = got.note.clone();
    let mut out = json!({
        "ok": true, "title": read.title, "url": target, "site": site_of(target), "date": read.date,
        "excerpt": excerpt(if whole.is_empty() { &read.title } else { &whole }), "how": got.how, "next_offset": null,
    });
    let text = if find.is_empty() {
        let (mut part, next) = reader::part_of(&whole, offset);
        out["next_offset"] = json!(next);
        if offset > 0 && part.is_empty() {
            note = format!("The page ends before {offset}: it has {} letters.", whole.chars().count());
        }
        if offset == 0 {
            if part.is_empty() {
                part.clone_from(&read.title);
            }
            part.push_str(&reader::links_text(&read.links, PAGE_LINKS));
        }
        part
    } else {
        let (places, count, said) = reader::find_places(&read.lines, find);
        if note.is_empty() {
            note = said;
        } else if count > 0 && !said.is_empty() {
            note = format!("{note} {said}");
        }
        let shown: Vec<String> = places
            .iter()
            .map(|p| {
                let page = p["page"].as_u64().map(|n| format!("page {n}: ")).unwrap_or_default();
                let heading = pystr(&p["heading"]);
                format!("{page}{}{}", if heading.is_empty() { heading } else { format!("[{heading}]\n") }, pystr(&p["text"]))
            })
            .collect();
        out["found"] = json!(places);
        out["found_total"] = json!(count);
        shown.join("\n\n")
    };
    if !note.is_empty() {
        out["note"] = json!(note);
    }
    out["text"] = json!(if text.is_empty() { note } else { fence(&text) });
    out
}

/// `run_fetch`.
pub async fn run_fetch(url: &str, find: &str, offset: usize, ctx: &mut Ctx, granted: bool) -> Value {
    if let Some(blocked) = super::permission_block(ctx, granted).await {
        return blocked;
    }
    let target = canonical(url);
    let reason = reject_url(url).await;
    if target.is_empty() || reason.is_some() {
        return json!({"ok": false, "error": reason.unwrap_or("blocked url")});
    }
    if !super::video::video_id(&target).is_empty() {
        // A video page has no readable text: hand back what web_video reads instead.
        let ask = super::video::Ask { url: target, ..Default::default() };
        return super::video::run_video(&ask, ctx, true).await;
    }
    let mut allowed = seen::has(&ctx.conv_id, &target) || ctx.field("web_fetch_urls").as_array().into_iter().flatten().any(|u| pystr(u) == target);
    if !allowed && ctx.conv.is_some() {
        if let (Ok(who), Ok(chats)) = (REPOS.who().await, REPOS.chats().await) {
            allowed = user_typed(chats, who, &ctx.conv_id, &target).await;
        }
    }
    if !allowed {
        return json!({"ok": false, "error": NOT_SEEN});
    }
    if let Some(limited) = ctx.charge("fetch", MAX_FETCHES) {
        return json!({"ok": false, "error": limited});
    }
    let got = match READING.take(&site_of(&target), read_page(&target, &ctx.conv_id)).await {
        Ok(got) => got,
        Err(answer) => return answer,
    };
    if got.read.lines.is_empty() && got.read.title.is_empty() && got.note.is_empty() {
        return json!({"ok": false, "error": "page had no text"});
    }
    let written = got.read.lines.iter().flat_map(|l| URL_RE.find_iter(&l.text)).map(|m| canonical(m.as_str().trim_end_matches([')', '.', ',', ';', ']', '}'])));
    seen::add(&ctx.conv_id, got.read.links.iter().map(|l| l.url.clone()).chain(written));
    page_answer(&target, &got, &cut(&sanitize(find), MAX_QUERY), offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_link_the_person_typed_is_allowed_and_one_an_agent_wrote_is_not() {
        let dir = std::env::temp_dir().join(format!("ducky-typed-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let (who, chats) = (repos.who().await.unwrap(), repos.chats().await.unwrap());
        let rows = vec![
            json!({"role": "user", "content": "read (https://EXAMPLE.com/old#top), please"}),
            json!({"role": "assistant", "content": "see https://example.com/agent"}),
            json!({"role": "user", "content": [{"type": "text", "text": "or https://example.com/block."}, "https://example.com/bare"]}),
            json!({"role": "user", "content": "and now?"}),
        ];
        let doc = json!({"id": "c", "title": "c", "folder_id": "", "created": 1.0, "updated": 1.0});
        let save = crate::store::chat_messages::Save { project_id: "p".into(), doc: doc.as_object().cloned().unwrap(), messages: Some(rows.clone()), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.unwrap();
        for (url, typed) in [("old", true), ("block", true), ("bare", true), ("agent", false), ("none", false)] {
            assert_eq!(user_typed(chats, who.clone(), "c", &format!("https://example.com/{url}")).await, typed, "{url}");
        }
        assert!(!user_typed(chats, who.clone(), "another", "https://example.com/old").await);
        // The turn: the person's messages, none of the agent's, and one more with the next.
        assert_eq!(chats.person_count(who.clone(), "c".into()).await.unwrap(), 3);
        chats.upsert_run_message(who.clone(), "c".into(), String::new(), json!({"role": "user", "content": "go on"}), 2.0, None).await.unwrap();
        assert_eq!((chats.person_count(who.clone(), "c".into()).await.unwrap(), chats.person_count(who.clone(), "another".into()).await.unwrap()), (4, 0));
        // The settings saved as a search saves them (`Ctx::save`): every message is still there.
        let mut head = chats.conv_get(who.clone(), "c".into(), None, false).await.unwrap().unwrap().as_object().cloned().unwrap();
        head.remove("messages");
        head.insert("web_fetch_urls".into(), json!(["https://example.com/found"]));
        let save = crate::store::chat_messages::Save { project_id: "p".into(), doc: head, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.unwrap();
        let kept = chats.messages_get(who, "c".into()).await.unwrap();
        assert_eq!((kept.len(), &kept[1]["content"]), (5, &rows[1]["content"]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_question_without_an_answer_in_time_never_holds_the_others() {
        let quick = async { Found { rows: vec![json!({"title": "a"})], engines: vec!["Bing"], ..Found::default() } };
        let found = tokio::join!(in_time(Duration::from_millis(50), quick), in_time(Duration::from_millis(50), std::future::pending()));
        assert!(found.0.rows.len() == 1 && !found.0.late);
        assert!(found.1.late && found.1.rows.is_empty() && found.1.error.starts_with("no answer within"));
        assert!(late_note("uefn grass").contains("uefn grass") && !late_note("x").contains("Nothing found"));
        // The tool answers before its call is stopped.
        assert!((SEARCH_TIME + PICTURES_TIME).as_secs_f64() + 10.0 <= crate::mcp::limits::WEB_SEARCH_LIMIT_S);
    }

    #[test]
    fn rows_without_the_quoted_words_are_few_and_said() {
        let row = |title: &str, n: usize| json!({"title": title, "url": format!("https://dev.epicgames.com/{n}"), "site": "dev.epicgames.com", "snippet": "", "date": ""});
        let ask = r#"site:dev.epicgames.com "Stormwing" "Spawner""#;
        let merged = |titles: &[&str]| merge_rows(&Question::read(ask), ask, &[titles.iter().enumerate().map(|(n, t)| row(t, n)).collect()]);
        let spawners = ["Using Item Spawner Devices", "Using VFX Spawner Devices", "Using SUV Spawner Devices", "Using Guard Spawner Devices"];
        let loose = merged(&spawners);
        assert_eq!(loose.len(), 3);
        assert_eq!(loose_note(ask, &loose), "No result holds \"Stormwing\" and \"Spawner\" as written; the rows below fit only the rest. Try a looser question: site:dev.epicgames.com Stormwing Spawner");
        // One good row: the others stay, marked one by one.
        let one = merged(&[&spawners[..], &["Stormwing Spawner"]].concat());
        assert_eq!((one.len(), one[0]["loose"].is_null(), loose_note(ask, &one).as_str()), (5, true, ""));
        let three = merged(&[&spawners[..], &["Stormwing Spawner", "Stormwing and Spawner", "Spawner for the Stormwing"]].concat());
        assert!(three.len() == 3 && three.iter().all(|r| r["loose"].is_null()));
        assert_eq!(loose_note(ask, &[]), "");
    }

    #[test]
    fn a_page_that_cant_be_had_says_what_to_do_next() {
        let said = |url: &str, why: &str| page_error(url, why.to_string());
        assert_eq!(said("https://a.example/x.PDF", "http 403"), REFUSED_PDF);
        assert!(said("https://a.example/x", "http 404").starts_with("http 404: the page is gone"));
        assert!(said("https://a.example/x", "http 403").contains("name it as not read"));
        assert_eq!(said("https://a.example/x", "dns failed"), "dns failed");
    }

    #[test]
    fn a_failed_connection_is_tried_in_the_browser_and_a_missing_name_is_not() {
        assert!(browser_may("web request failed: ConnectionError") && browser_may("http 403"));
        for why in ["web request failed: gaierror", "web request failed: TimeoutError", "web request failed: OSError", "dns failed", "blocked address", "http 404"] {
            assert!(!browser_may(why), "{why}");
        }
    }

    #[test]
    fn engine_links_unwrap_to_their_target() {
        assert_eq!(unwrap_search_href("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&rut=x"), "https://example.com/a");
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("https://example.org/p?q=1");
        assert_eq!(unwrap_bing_href(&format!("https://www.bing.com/ck/a?u=a1{token}&ntb=1")), "https://example.org/p?q=1");
    }

    #[test]
    fn search_rows_take_the_link_then_its_snippet() {
        let page = r#"<h2><a href="https://a.com/x">A <b>one</b></a></h2><p>first &amp; best</p><h2><a href="/l/?uddg=b">B</a></h2><div class="result__snippet">two</div>"#;
        assert_eq!(search_rows(page), vec![("A one".into(), "https://a.com/x".into(), "first & best".into()), ("B".into(), "/l/?uddg=b".into(), "two".into())]);
    }

    #[tokio::test]
    async fn five_pages_at_once_and_two_of_one_site() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let turns = Turns::new();
        let most_of = |sites: Vec<String>| {
            let turns = &turns;
            async move {
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let page = || async {
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    now.fetch_sub(1, Ordering::SeqCst);
                };
                futures_util::future::join_all(sites.iter().map(|site| turns.take(site, page()))).await;
                most.load(Ordering::SeqCst)
            }
        };
        assert_eq!(most_of((0..12).map(|n| format!("s{n}.example")).collect()).await, 5);
        assert_eq!(most_of(vec!["one.example".to_string(); 6]).await, 2);
    }

    #[test]
    fn duckduckgos_normal_page_reads_as_rows_too() {
        let page = r#"<article data-testid="result"><h2><a data-testid="result-title-a" href="https://a.com/x"><span>A one</span></a></h2><div data-result="snippet"><div><span><span>Nov 5, 2026</span> <b>first</b> best</span></div></div></article>"#;
        assert_eq!(search_rows(page), vec![("A one".into(), "https://a.com/x".into(), "Nov 5, 2026 \u{b7} first best".into())]);
    }

    #[tokio::test]
    async fn duckduckgos_badge_and_date_are_not_part_of_the_words() {
        let page = r#"<article><h2><a href="https://1.1.1.1/a/rows.pdf"><span><span>PDF</span> Rights-of-Way (ROW)</span></a></h2><div data-result="snippet"><div><span><span>345kV and <b>larger</b></span></span></div></div></article>
            <article><h2><a href="https://1.1.1.1/pdf"><span>PDF readers</span></a></h2><div data-result="snippet"><div><span><span>Dec 15, 2026</span><span>TL;DR A <b>strip</b> of land</span></span></div></div></article>"#;
        let rows = parse_search_results(page).await;
        let words: Vec<_> = rows.iter().map(|r| (pystr(&r["title"]), pystr(&r["date"]), pystr(&r["snippet"]))).collect();
        let row = |t: &str, d: &str, s: &str| (t.to_string(), d.to_string(), s.to_string());
        assert_eq!(words, [row("Rights-of-Way (ROW)", "", "345kV and larger"), row("PDF readers", "Dec 15, 2026", "TL;DR A strip of land")]);
    }

    #[test]
    fn a_page_only_the_person_can_open_says_so_and_asks_once_per_site() {
        let check = Closed::HumanCheck { url: "https://a.example/x".into() };
        let first = person_needed("https://a.example/x", "lookup-chat", &check).unwrap();
        assert_eq!((first["ok"].clone(), first["needs_person"][0]["url"].clone()), (json!(false), json!("https://a.example/x")));
        let again = person_needed("https://a.example/y", "lookup-chat", &check).unwrap();
        assert!(again.get("needs_person").is_none() && pystr(&again["error"]).contains("not read"));
        assert!(person_needed("https://a.example/x", "lookup-chat", &Closed::NoWindow).is_none());
    }

    #[test]
    fn page_text_drops_scripts_and_keeps_the_title() {
        let (title, body) = extract_html_text("<title>T</title><script>evil()</script><p>Hello</p><div>World</div>");
        assert_eq!((title.as_str(), body.as_str()), ("T", "Hello\nWorld"));
    }
}
