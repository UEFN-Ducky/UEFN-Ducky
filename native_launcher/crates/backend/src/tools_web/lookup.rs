//! `web_search` and `web_fetch` (`web_lookup.py`): a search on DuckDuckGo's HTML page (Bing
//! as the fallback), pictures from Bing's image listing (links only, never the bytes), and
//! one page read, only for a link from the last search or one the person typed.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};

use super::net::{self, Fail, Limit, Reply, BROWSER_UA, REDIRECTS};
use super::text::{blocked_ip, canonical, cut, events, fence, join, query_value, quote_plus, sanitize, split, unescape, unquote, Ev};
use super::Ctx;
use crate::store::pyjson::pystr;

const SEARCH_URLS: [&str; 2] = ["https://html.duckduckgo.com/html/?q=", "https://www.bing.com/search?q="];
const ENGINE_HOSTS: [&str; 2] = ["duckduckgo.com", "bing.com"];
const IMAGE_URL: &str = "https://www.bing.com/images/async?first=1&count=6&q=";
const MAX_QUERY: usize = 200;
const MAX_IMAGE_HTML: usize = 200_000;
const MAX_EXCERPT: usize = 400;
const MAX_RESULTS: usize = 8;
const MAX_IMAGES: usize = 6;
const MAX_REDIRECTS: usize = 3;
const MAX_SEARCHES: u32 = 8;
const MAX_FETCHES: u32 = 4;
const DROP_TAGS: [&str; 4] = ["script", "style", "noscript", "template"];
const PICTURES_NOTE: &str = "Pictures are already shown in the chat card. Do not download them or paste image markdown.";

static IMAGE_QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:pictuers?|pictures?|photos?|images?|pics?)\b").expect("image words"));
static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https://[^\s<>"']+"#).expect("typed urls"));
static IMAGE_ROW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bm="(\{.*?\})""#).expect("image rows"));
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("tags"));
static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z0-9]+").expect("words"));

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
                    if tag == "p" || ((tag == "a" || tag == "div") && class.contains("result__snippet")) {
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

/// `parse_search_results`: public result links only, at most eight.
pub async fn parse_search_results(page: &str) -> Vec<Value> {
    let mut cleaned = Vec::new();
    for (title, href, snippet) in search_rows(page) {
        let url = unwrap_bing_href(&unwrap_search_href(&href));
        if reject_url(&url).await.is_some() || engine_host(&split(&url).hostname()) {
            continue; // an ad or an engine link that did not unwrap
        }
        let title = sanitize(&title);
        if title.is_empty() {
            continue;
        }
        cleaned.push(json!({"title": title, "url": canonical(&url), "snippet": sanitize(&snippet)}));
        if cleaned.len() >= MAX_RESULTS {
            break;
        }
    }
    cleaned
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
    let parts = split(url);
    let limit = if parts.hostname().ends_with("bing.com") && parts.path.starts_with("/images/") { MAX_IMAGE_HTML } else { super::text::MAX_TEXT };
    let headers = [
        // A browser UA: search pages answer a custom agent name with a bot wall.
        ("User-Agent", BROWSER_UA.to_string()),
        ("Accept", "text/html,text/plain,application/xhtml+xml".to_string()),
        ("Accept-Language", "en-US,en;q=0.9".to_string()),
        ("Accept-Encoding", "identity".to_string()),
    ];
    match net::send(url, "GET", None, &headers, Duration::from_secs(12), Limit::Cut(limit), true).await {
        Ok(reply) => Ok(reply),
        Err(Fail::Blocked) => Err("OSError"),
        Err(Fail::Failed(name)) => Err(name),
        Err(Fail::TooLarge) => Err("OSError"),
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

fn query_words(query: &str) -> HashSet<String> {
    WORDS.find_iter(&query.to_lowercase()).map(|m| m.as_str().to_string()).filter(|w| w.len() >= 3).collect()
}

/// `on_topic`: rows naming a word of the query in their title, snippet or link.
pub fn on_topic(rows: &[Value], query: &str) -> usize {
    let words = query_words(query);
    if words.is_empty() {
        return rows.len();
    }
    rows.iter()
        .filter(|row| {
            let blob = format!("{} {} {}", pystr(&row["title"]), pystr(&row["snippet"]), pystr(&row["url"])).to_lowercase();
            words.iter().any(|w| blob.contains(w.as_str()))
        })
        .count()
}

/// `_search_rows`: each engine in turn; the first with rows on topic wins.
async fn search(q: &str) -> Result<Vec<Value>, String> {
    let mut first: Option<Vec<Value>> = None;
    let mut last_err = String::new();
    for base in SEARCH_URLS {
        let reply = match exchange(&format!("{base}{}", quote_plus(q))).await {
            Ok(reply) => reply,
            Err(err) => {
                last_err = err;
                continue;
            }
        };
        let rows = parse_search_results(&String::from_utf8_lossy(&reply.body)).await;
        if !rows.is_empty() && on_topic(&rows, q) > 0 {
            return Ok(rows);
        }
        first.get_or_insert(rows);
    }
    first.ok_or(if last_err.is_empty() { "search failed".to_string() } else { last_err })
}

async fn image_hits(q: &str) -> Vec<Value> {
    match exchange(&format!("{IMAGE_URL}{}", quote_plus(q))).await {
        Ok(reply) if !reply.body.is_empty() => parse_image_results(&String::from_utf8_lossy(&reply.body)).await,
        _ => Vec::new(),
    }
}

/// `run_search`.
pub async fn run_search(query: &str, images: bool, ctx: &mut Ctx, granted: bool) -> Value {
    let q = cut(&sanitize(query), MAX_QUERY);
    if q.is_empty() {
        return json!({"ok": false, "error": "empty query"});
    }
    if let Some(blocked) = super::permission_block(ctx, granted).await {
        return blocked;
    }
    if let Some(limited) = ctx.charge("search", MAX_SEARCHES) {
        return json!({"ok": false, "error": limited});
    }
    let rows = match search(&q).await {
        Ok(rows) => rows,
        Err(err) => return json!({"ok": false, "error": err}),
    };
    let pictures = if images || IMAGE_QUERY.is_match(&q) { image_hits(&q).await } else { Vec::new() };
    if let Some(conv) = ctx.conv.as_mut() {
        let urls: Vec<Value> = rows.iter().chain(&pictures).map(|r| r["url"].clone()).collect();
        conv.insert("web_fetch_urls".into(), Value::Array(urls));
        if ctx.save().await.is_err() {
            return json!({"ok": false, "error": "could not store search results for this chat"});
        }
    }
    let mut lines: Vec<String> = rows.iter().map(|r| format!("{}\n{}\n{}", pystr(&r["title"]), pystr(&r["url"]), pystr(&r["snippet"]))).collect();
    if !pictures.is_empty() {
        lines.push(PICTURES_NOTE.into());
    }
    json!({"ok": true, "query": q, "results": rows, "images": pictures, "text": fence(&lines.join("\n"))})
}

/// `user_typed_urls`: the https links in the person's own messages.
async fn user_typed_urls(conv: &Map<String, Value>) -> HashSet<String> {
    let mut found = HashSet::new();
    for message in conv.get("messages").and_then(Value::as_array).into_iter().flatten() {
        if message["role"] != "user" {
            continue;
        }
        let chunks: Vec<String> = match &message["content"] {
            Value::String(s) => vec![s.clone()],
            Value::Array(blocks) => blocks.iter().map(|b| if let Value::String(s) = b { s.clone() } else if b.is_object() { crate::tools::core::arg_str(b, "text") } else { String::new() }).collect(),
            _ => vec![crate::tools::core::arg_str(message, "text")],
        };
        let joined = chunks.join("\n");
        for m in URL_RE.find_iter(&joined) {
            let url = m.as_str().trim_end_matches([')', '.', ',', ';', ']', '}', '>', '"', '\'']);
            if reject_url(url).await.is_none() {
                found.insert(canonical(url));
            }
        }
    }
    found
}

/// `run_fetch`.
pub async fn run_fetch(url: &str, ctx: &mut Ctx, granted: bool) -> Value {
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
    let mut allowed: HashSet<String> = ctx.field("web_fetch_urls").as_array().into_iter().flatten().map(pystr).collect();
    if let Some(conv) = ctx.conv.as_ref() {
        allowed.extend(user_typed_urls(conv).await);
    }
    if !allowed.contains(&target) {
        return json!({"ok": false, "error": "url was not in the last search results or typed by the user"});
    }
    if let Some(limited) = ctx.charge("fetch", MAX_FETCHES) {
        return json!({"ok": false, "error": limited});
    }
    let reply = match exchange(&target).await {
        Ok(reply) => reply,
        Err(err) => return json!({"ok": false, "error": err}),
    };
    let raw = String::from_utf8_lossy(&reply.body).into_owned();
    let ctype = reply.headers.get("content-type").map(|c| c.split(';').next().unwrap_or_default().trim().to_lowercase()).unwrap_or_default();
    let (title, body) = if ctype == "text/plain" { (String::new(), sanitize(&raw)) } else { extract_html_text(&raw) };
    if body.is_empty() && title.is_empty() {
        return json!({"ok": false, "error": "page had no text"});
    }
    let shown = if body.is_empty() { &title } else { &body };
    json!({"ok": true, "title": title, "url": target, "excerpt": excerpt(shown), "text": fence(shown)})
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn page_text_drops_scripts_and_keeps_the_title() {
        let (title, body) = extract_html_text("<title>T</title><script>evil()</script><p>Hello</p><div>World</div>");
        assert_eq!((title.as_str(), body.as_str()), ("T", "Hello\nWorld"));
    }
}
