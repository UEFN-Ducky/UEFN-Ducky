//! Downloads into a sandbox (`backend/sandbox/fetch.py`, with `web_lookup.reject_url`).
//!
//! Every hop of a redirect chain is checked: public http(s) on 80/443 only, and the address
//! the name resolves to is the one connected to (`resolve` pins it), so a DNS answer can't
//! swap in a private address between the check and the connect.
//!
//! With a proxy ([`super::proxy`]) the same check comes first; only then the request goes out,
//! through the proxy or, for an address to skip, straight. An HTTP proxy is given the name and
//! looks it up again itself.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::proxy::{Found, Pick, Place};

pub const MAX_BYTES: u64 = 800 * 1024 * 1024;
const MAX_HOPS: usize = 6;
const AGENT: &str = "UEFN-Ducky-Sandbox";
/// Where Ducky's own set-up downloads come from. Many company PCs can't look up a public name
/// at all (only the proxy can), so for these public hosts a failed lookup is left to the proxy.
/// Any other name must resolve here first, or its address could not be checked.
const SETUP_HOSTS: [&str; 10] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "nodejs.org",
    "static.rust-lang.org",
    "dl.k8s.io",
    "cdn.dl.k8s.io",
    "get.helm.sh",
    "auth.docker.io",
    "registry-1.docker.io",
];
static NOT_SAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("not safe"));

/// `ipaddress`'s private, loopback, link-local, multicast, reserved or unspecified.
pub fn blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => blocked_v4(v4),
            None => blocked_v6(v6),
        },
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    let n = u32::from(ip);
    let nets: [(u32, u32); 17] = [
        (0x0000_0000, 8),  // 0.0.0.0/8
        (0x0A00_0000, 8),  // 10/8
        (0x6440_0000, 10), // 100.64/10 (shared)
        (0x7F00_0000, 8),  // loopback
        (0xA9FE_0000, 16), // link-local
        (0xAC10_0000, 12), // 172.16/12
        (0xC000_0000, 29), // 192.0.0.0/29
        (0xC000_00AA, 31), // 192.0.0.170/31
        (0xC000_0200, 24), // TEST-NET-1
        (0xC0A8_0000, 16), // 192.168/16
        (0xC612_0000, 15), // benchmarking
        (0xC633_6400, 24), // TEST-NET-2
        (0xCB00_7100, 24), // TEST-NET-3
        (0xE000_0000, 4),  // multicast
        (0xF000_0000, 4),  // reserved
        (0xFFFF_FFFF, 32), // broadcast
        (0xC058_6300, 24), // 6to4 relay
    ];
    nets.iter().any(|(net, bits)| n >> (32 - bits) == net >> (32 - bits))
}

fn blocked_v6(ip: Ipv6Addr) -> bool {
    let n = u128::from(ip);
    let within = |net: u128, bits: u32| n >> (128 - bits) == net >> (128 - bits);
    // Outside 2000::/3 everything is reserved, private, link-local or multicast to `ipaddress`.
    !within(0x2000 << 112, 3) || within(0x2001_0db8 << 96, 32) || within(0x2001 << 112, 23) || within(0x2002 << 112, 16)
}

/// Why `url` may not be fetched ("" when it may), and the addresses to connect to.
pub async fn check_url(url: &str) -> (String, Vec<SocketAddr>) {
    let Ok(parsed) = Url::parse(url) else { return ("unsupported scheme".into(), Vec::new()) };
    if !matches!(parsed.scheme(), "http" | "https") {
        return ("unsupported scheme".into(), Vec::new());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return ("credentials in url".into(), Vec::new());
    }
    let host = parsed.host_str().unwrap_or_default().trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".local") {
        return ("blocked host".into(), Vec::new());
    }
    if parsed.port().is_some_and(|port| port != 80 && port != 443) {
        return ("blocked port".into(), Vec::new());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(found) => found.collect(),
            Err(_) => return ("dns failed".into(), Vec::new()),
        },
    };
    if addrs.is_empty() {
        return ("dns failed".into(), Vec::new());
    }
    if addrs.iter().any(|addr| blocked_ip(addr.ip())) {
        return ("blocked address".into(), Vec::new());
    }
    (String::new(), addrs)
}

/// Whether `url`, whatever its scheme, port and login, leads to this PC or the home network, for
/// a program that fetches it by itself. A name that isn't found here leads nowhere.
pub async fn leads_home(url: &str) -> bool {
    // The host of an unknown scheme (`oci`) isn't read as an address: 2130706433 is 127.0.0.1.
    let Some(Ok(parsed)) = url.split_once("://").map(|(_, rest)| Url::parse(&format!("http://{rest}"))) else { return true };
    let host = parsed.host_str().unwrap_or_default().trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => blocked_ip(ip),
        Err(_) => tokio::net::lookup_host((host.as_str(), 443)).await.is_ok_and(|mut found| found.any(|addr| blocked_ip(addr.ip()))),
    }
}

/// The addresses of `host` for a program that is let out to public ones only, or the sentence why
/// it isn't. The caller connects to one of these, so a second lookup can't answer otherwise.
pub async fn public_addresses(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let name = host.trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    if let Ok(ip) = name.parse::<IpAddr>() {
        return if blocked_ip(ip) { Err(format!("{name} is an address of this PC or in your home network")) } else { Ok(vec![SocketAddr::new(ip, port)]) };
    }
    let home = || format!("{name} leads to this PC or your home network");
    if name.is_empty() || name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local") {
        return Err(home());
    }
    let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), port)).await.map(Iterator::collect).unwrap_or_default();
    match found.iter().any(|addr| blocked_ip(addr.ip())) {
        true => Err(home()),
        false if found.is_empty() => Err(format!("{name} isn't found")),
        false => Ok(found),
    }
}

/// `reject_url`: the reason only.
pub async fn reject_url(url: &str) -> String {
    check_url(url).await.0
}

/// A plain file name from a URL or a given name.
pub fn safe_name(raw: &str) -> String {
    // urlsplit's path: after the scheme's netloc, before the query.
    let path = match raw.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |at| &rest[at..]),
        None => raw,
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let base = percent_decode(path.rsplit(['/', '\\']).next().unwrap_or_default());
    let name: String = NOT_SAFE.replace_all(&base, "_").trim_matches(['.', '_']).chars().take(120).collect();
    if name.is_empty() { "download".into() } else { name }
}

pub(super) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            if let Some(byte) = std::str::from_utf8(&bytes[at + 1..at + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Write the chunks to `<dest>.part` with their SHA-256 on a blocking thread, then move it
/// to `dest` when the size and the checksum hold.
pub async fn save_stream(mut next: impl FnMut() -> futures_chunk::Next, dest: PathBuf, max_bytes: u64, expect_sha256: &str) -> Result<(u64, String), String> {
    let mut part = dest.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let (chunks, inbox) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let to = part.clone();
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let writer = tokio::task::spawn_blocking(move || -> Result<(u64, String), String> {
        if let Some(folder) = to.parent() {
            std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
        }
        let mut out = std::fs::File::create(&to).map_err(|error| error.to_string())?;
        let (mut digest, mut total) = (Sha256::new(), 0u64);
        for chunk in inbox {
            total += chunk.len() as u64;
            digest.update(&chunk);
            out.write_all(&chunk).map_err(|error| error.to_string())?;
        }
        Ok((total, format!("{:x}", digest.finalize())))
    });
    let (mut total, mut failure) = (0u64, None);
    loop {
        match next().await {
            Ok(Some(chunk)) => {
                total += chunk.len() as u64;
                if total > max_bytes {
                    failure = Some(format!("the file is over the {} MB limit", max_bytes / (1024 * 1024)));
                    break;
                }
                if chunks.send(chunk).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    drop(chunks);
    let written = writer.await.map_err(|error| error.to_string())?;
    let finish = move |ok: bool| {
        #[allow(clippy::disallowed_methods)] // a blocking thread
        tokio::task::spawn_blocking(move || if ok { std::fs::rename(&part, &dest).map_err(|error| error.to_string()) } else { std::fs::remove_file(&part).map_err(|error| error.to_string()) })
    };
    let outcome = match (failure, written) {
        (Some(failure), _) => Err(failure),
        (None, Err(error)) => Err(error),
        (None, Ok((_, sha))) if !expect_sha256.is_empty() && !sha.eq_ignore_ascii_case(expect_sha256) => Err(format!("checksum mismatch (got {sha}, expected {expect_sha256})")),
        (None, Ok(done)) => Ok(done),
    };
    match outcome {
        Ok(done) => {
            finish(true).await.map_err(|error| error.to_string())??;
            Ok(done)
        }
        Err(error) => {
            let _ = finish(false).await;
            Err(error)
        }
    }
}

/// The next chunk of a body, boxed so a test can feed its own.
pub mod futures_chunk {
    pub type Next = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<u8>>, String>> + Send>>;
}

/// A checked address and the client that reaches it: `current` passed the rules, and the client
/// goes the way `found` picks for it.
pub(super) struct Way {
    pub url: Url,
    pub client: reqwest::Client,
    pub pick: Pick,
}

/// The rules first, then the proxy: an address to skip is not an allowed address.
pub(super) async fn way_to(found: &Found, current: &str, timeout_s: f64) -> Result<Way, String> {
    let (why, addrs) = check_url(current).await;
    if !why.is_empty() && why != "dns failed" {
        return Err(format!("{current}: {why}"));
    }
    let url = Url::parse(current).map_err(|error| error.to_string())?;
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_lowercase();
    let pick = found.pick(&url).await;
    let by_name = !why.is_empty();
    if by_name && !(pick.proxy.is_some() && SETUP_HOSTS.contains(&host.as_str())) {
        let hint = if pick.proxy.is_some() { " (this PC can't look the name up itself, and Ducky checks an address before it asks the proxy for it)" } else { "" };
        return Err(format!("{current}: {why}{hint}"));
    }
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs_f64(timeout_s.clamp(10.0, 3600.0)));
    if let Some(addr) = addrs.first() {
        builder = builder.resolve(&host, *addr);
    }
    builder = match &pick.proxy {
        Some(proxy) => builder.proxy(proxy.for_client(by_name)?),
        None => builder.no_proxy(),
    };
    for der in super::certs::extra_roots().await {
        builder = builder.add_root_certificate(reqwest::Certificate::from_der(&der).map_err(|error| error.to_string())?);
    }
    let client = builder.build().map_err(|error| error.to_string())?;
    Ok(Way { url, client, pick })
}

/// `GET current`, checked. A failure says what the proxy wants when it is the proxy's.
async fn open(found: &Found, current: &str, timeout_s: f64) -> Result<(Url, reqwest::Response), String> {
    let way = way_to(found, current, timeout_s).await?;
    let response = match way.client.get(way.url.clone()).header("Accept-Encoding", "identity").send().await {
        Ok(response) => response,
        Err(error) => return Err(way.pick.explain(&way.url, &super::proxy::whole_error(&error)).await),
    };
    if response.status().as_u16() == 407 {
        let asks: Vec<&str> = response.headers().get_all("proxy-authenticate").iter().filter_map(|value| value.to_str().ok()).collect();
        return Err(way.pick.sign_in_wanted(&asks));
    }
    Ok((way.url, response))
}

/// One small request, for the proxy's Test button: the answer's status.
pub async fn reach(found: &Found, url: &str) -> Result<u16, String> {
    let (_, response) = open(found, url, 20.0).await?;
    match response.status().as_u16() {
        status if status >= 400 => Err(format!("http {status}")),
        status => Ok(status),
    }
}

/// Follow `url` (6 hops at most, each one checked) into `dest`, through the person's proxy.
pub async fn download(url: &str, dest: &Path, max_bytes: u64, expect_sha256: &str, timeout_s: f64) -> Result<Value, String> {
    download_with(&Found::now(Place::Downloads).await, url, dest, max_bytes, expect_sha256, timeout_s).await
}

async fn download_with(found: &Found, url: &str, dest: &Path, max_bytes: u64, expect_sha256: &str, timeout_s: f64) -> Result<Value, String> {
    let mut current = url.to_string();
    for _ in 0..MAX_HOPS {
        let (parsed, response) = open(found, &current, timeout_s).await?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            if location.is_empty() {
                return Err("redirect without a location".into());
            }
            current = parsed.join(&location).map_err(|error| error.to_string())?.to_string();
            continue;
        }
        if status >= 400 {
            return Err(format!("http {status}"));
        }
        if let Some(length) = response.content_length().filter(|length| *length > max_bytes) {
            return Err(format!("the file is {} MB; the limit is {} MB", length / (1024 * 1024), max_bytes / (1024 * 1024)));
        }
        let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let body = std::sync::Arc::new(tokio::sync::Mutex::new(response));
        let next = move || -> futures_chunk::Next {
            let body = std::sync::Arc::clone(&body);
            Box::pin(async move { body.lock().await.chunk().await.map(|chunk| chunk.map(|bytes| bytes.to_vec())).map_err(|error| error.to_string()) })
        };
        let (bytes, sha256) = save_stream(next, dest.to_path_buf(), max_bytes, expect_sha256).await?;
        return Ok(json!({"path": dest.to_string_lossy(), "bytes": bytes, "sha256": sha256, "url": url, "final_url": current, "content_type": content_type}));
    }
    Err("too many redirects".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_special_addresses_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.1", "172.16.5.5", "169.254.1.1", "0.0.0.0", "224.0.0.1", "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1", "2001:db8::1"] {
            assert!(blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700::1111"] {
            assert!(!blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn an_address_of_this_pc_or_the_home_network_is_known_in_every_form() {
        for url in ["http://127.0.0.1:5000/x", "oci://2130706433/web", "oci://0x7f000001:5000/web", "https://user:word@10.1.2.3/x", "key=https://192.168.0.1/f", "git://169.254.1.1", "http://[::1]/x", "http://[::ffff:10.1.2.3]:81/x", "http://localhost./x", "http://web.localhost/x", "oci://printer.local/x", "nothing", "http://"] {
            assert!(leads_home(url).await, "{url}");
        }
        for url in ["https://1.1.1.1/x", "oci://8.8.8.8:5000/web", "http://[2606:4700::1111]/x"] {
            assert!(!leads_home(url).await, "{url}");
        }
    }

    #[test]
    fn names_are_plain() {
        assert_eq!(safe_name("https://x.org/a/My%20File (1).zip?x=1"), "My_File_1_.zip");
        assert_eq!(safe_name("https://x.org/"), "download");
        assert_eq!(safe_name("my.zip"), "my.zip");
        assert_eq!(safe_name(".."), "download");
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-fetch-{}", crate::api::uuid4())).join(name)
    }

    #[tokio::test]
    async fn a_download_goes_through_the_proxy() {
        let (at, asked) = super::super::proxy::tests::fake_proxy("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello").await;
        let found = Found::typed(&format!("http://{at}"), &[]);
        let dest = scratch("f.bin");
        let got = download_with(&found, "http://1.1.1.1/f.bin", &dest, 100, "", 10.0).await.unwrap();
        assert_eq!(got["bytes"], 5);
        assert!(asked.lock().unwrap()[0].starts_with("GET http://1.1.1.1/f.bin HTTP/1.1"), "the proxy is asked for the whole address");
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    #[tokio::test]
    async fn a_skipped_address_is_still_blocked_by_the_rules() {
        let (at, asked) = super::super::proxy::tests::fake_proxy("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        let skips = Found::typed(&format!("http://{at}"), &["10.0.0.0/8", "192.168.*", "localhost"]);
        for url in ["http://10.1.2.3/x", "http://192.168.0.1/x", "http://localhost/x"] {
            let said = download_with(&skips, url, &scratch("x"), 100, "", 10.0).await.unwrap_err();
            assert!(said.contains("blocked"), "{said}");
        }
        // Not skipped: the proxy is no way around the rules either.
        let through = Found::typed(&format!("http://{at}"), &[]);
        assert!(download_with(&through, "http://10.1.2.3/x", &scratch("x"), 100, "", 10.0).await.unwrap_err().contains("blocked address"));
        assert!(asked.lock().unwrap().is_empty(), "the proxy was never asked");
    }

    #[tokio::test]
    async fn a_plain_answer_that_wants_the_windows_sign_in_is_named() {
        let (at, _) = super::super::proxy::tests::fake_proxy("HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: NTLM\r\nContent-Length: 0\r\n\r\n").await;
        let said = reach(&Found::typed(&format!("http://{at}"), &[]), "http://1.1.1.1/").await.unwrap_err();
        assert!(said.contains("Windows sign-in"), "{said}");
    }

    fn feed(parts: Vec<Vec<u8>>) -> impl FnMut() -> futures_chunk::Next {
        let mut parts = parts.into_iter();
        move || {
            let part = parts.next();
            Box::pin(async move { Ok(part) })
        }
    }

    #[tokio::test]
    async fn a_stream_lands_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("ducky-fetch-{}", crate::api::uuid4()));
        let dest = dir.join("f.bin");
        let sha = format!("{:x}", Sha256::digest(b"hello"));
        let got = save_stream(feed(vec![b"hel".to_vec(), b"lo".to_vec()]), dest.clone(), 100, &sha).await.unwrap();
        assert_eq!(got, (5, sha));
        assert!(save_stream(feed(vec![b"hello".to_vec()]), dir.join("g.bin"), 100, "00").await.unwrap_err().starts_with("checksum mismatch"));
        assert!(save_stream(feed(vec![vec![0; 2 * 1024 * 1024]]), dir.join("h.bin"), 1024 * 1024, "").await.unwrap_err().contains("over the 1 MB limit"));
        #[allow(clippy::disallowed_methods)]
        {
            assert!(dest.is_file() && !dir.join("g.bin").exists() && !dir.join("g.bin.part").exists());
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
