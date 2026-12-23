//! Keeps ads, trackers and tracking out of the Browser's pages: the hosts that are blocked
//! ([`BLOCKLIST`], never [`NEVER_BLOCK`]), the sites the person turned the blocker off for
//! (the shield button), tracking parameters cut from page addresses, and the handler every
//! request passes ([`watch`]).
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::OnceLock;

use serde_json::Value;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::WebResourceRequestedEventHandler;
use windows::core::{w, Interface};

use super::{read_pwstr, url_parts, with};

/// Ad, tracker and malvertising hosts, one per line (`#` comments); subdomains are blocked too.
const BLOCKLIST: &str = include_str!("browser_blocklist.txt");
/// Never blocked, whatever the list says: video, sign-in and the bot checks sites need.
const NEVER_BLOCK: &[&str] = &[
    "youtube.com", "youtu.be", "youtube-nocookie.com", "googlevideo.com", "ytimg.com", "ggpht.com",
    "accounts.google.com", "gstatic.com", "recaptcha.net", "challenges.cloudflare.com", "hcaptcha.com",
];
/// Query keys that only track the click (cut from page addresses), besides every `utm_*`.
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "twclid", "ttclid", "igshid",
    "mc_cid", "mc_eid", "_hsenc", "_hsmi", "mkt_tok", "oly_enc_id", "oly_anon_id", "vero_id",
];

/// WebView2 before this major version doesn't check websites that call programs on this PC
/// (`FLAGS` in `browser_env.rs`): the blocker refuses those requests itself.
const CHECKS_LOCAL_SINCE: u32 = 159;

/// `host` is this PC or its own network, written as an address or `localhost`.
fn is_local(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// `host` and every domain above it (`a.b.com`, `b.com`, `com`).
fn suffixes(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |h| h.split_once('.').map(|(_, rest)| rest))
}

/// A request to `host` is an ad or a tracker: it is on [`BLOCKLIST`] (itself or a domain
/// above it) and nothing on [`NEVER_BLOCK`] covers it.
fn blocked_host(host: &str) -> bool {
    static LIST: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || suffixes(&host).any(|h| NEVER_BLOCK.contains(&h)) {
        return false;
    }
    let list = LIST.get_or_init(|| {
        BLOCKLIST.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect()
    });
    let listed = suffixes(&host).any(|h| list.contains(h));
    listed
}

/// The page at `page_url` is on a site the person turned the blocker off for.
fn site_off(page_url: &str, off: &HashSet<String>) -> bool {
    let host = url_parts(page_url).map(|(_, h, _)| h).unwrap_or_default();
    let on_list = !host.is_empty() && suffixes(&host).any(|h| off.contains(h));
    on_list
}

/// The `shield` command's `{off: [hosts]}`: bare lowercase hosts, no `www.`, at most 500.
pub(super) fn shield_hosts(arg: Option<&Value>) -> HashSet<String> {
    let list = arg.and_then(|a| a.get("off")).and_then(Value::as_array);
    list.into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .map(|h| h.strip_prefix("www.").map(str::to_string).unwrap_or(h))
        .filter(|h| !h.is_empty() && !h.contains(['/', ':', ' ']))
        .take(500)
        .collect()
}

/// `url` without its tracking parameters, or None when it has none.
pub(super) fn clean_tracking(url: &str) -> Option<String> {
    let (head, frag) = url.split_once('#').map_or((url, None), |(h, f)| (h, Some(f)));
    let (base, query) = head.split_once('?')?;
    let tracking = |kv: &&str| {
        let key = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
        key.starts_with("utm_") || TRACKING_PARAMS.contains(&key.as_str())
    };
    if !query.split('&').any(|kv| tracking(&kv)) {
        return None;
    }
    let kept: Vec<&str> = query.split('&').filter(|kv| !tracking(kv)).collect();
    let mut out = base.to_string();
    if !kept.is_empty() {
        out = format!("{out}?{}", kept.join("&"));
    }
    if let Some(f) = frag {
        out = format!("{out}#{f}");
    }
    Some(out)
}

/// Strict tracking prevention, and every request of the page and its frames passes the blocker.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2, profile: &ICoreWebView2Profile) -> windows::core::Result<()> {
    if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
        let _ = p3.SetPreferredTrackingPreventionLevel(COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT);
    }
    match webview.cast::<ICoreWebView2_22>() {
        Ok(w22) => w22.AddWebResourceRequestedFilterWithRequestSourceKinds(
            w!("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        )?,
        Err(_) => webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
    }
    let version = with(|p| p.env.clone()).map(|e| read_pwstr(|p| e.BrowserVersionString(p))).unwrap_or_default();
    let unchecked = version.split('.').next().and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v < CHECKS_LOCAL_SINCE);
    let key = id.to_string();
    let requested = WebResourceRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let req = a.Request()?;
            let host_of = |url: String| url_parts(&url).map(|(_, h, _)| h).unwrap_or_default();
            let host = host_of(read_pwstr(|p| req.Uri(p)));
            if unchecked && is_local(&host) {
                let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                a.ResourceContext(&mut context)?;
                let from = req.Headers().map(|h| read_pwstr(|p| h.GetHeader(w!("Referer"), p))).unwrap_or_default();
                // A page itself may open there: only what a page loads or calls is refused.
                if context != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT && !is_local(&host_of(from)) {
                    if let Some(env) = with(|s| s.env.clone()) {
                        a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
                    }
                    return Ok(());
                }
            }
            let blocked = blocked_host(&host).then(|| {
                with(|s| {
                    let page = s.live(&key, gen).map(|x| x.url.clone()).unwrap_or_default();
                    if site_off(&page, &s.shield_off) {
                        return None;
                    }
                    if let Some(x) = s.live(&key, gen) {
                        x.blocked += 1;
                    }
                    Some(s.env.clone())
                })
            });
            if let Some(Some(env)) = blocked {
                if let Some(env) = env {
                    a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
                }
                return Ok(());
            }
            if let Ok(headers) = req.Headers() {
                let _ = headers.SetHeader(w!("Sec-GPC"), w!("1"));
            }
            Ok(())
        },
    ));
    webview.add_WebResourceRequested(&requested, &mut Default::default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn ads_and_trackers_are_blocked_never_youtube_or_sign_in() {
        for host in ["doubleclick.net", "googleads.g.doubleclick.net", "WWW.Google-Analytics.com.", "cdn.taboola.com", "bat.bing.com"] {
            assert!(blocked_host(host), "{host} is blocked");
        }
        for host in ["www.youtube.com", "rr3---sn-abc.googlevideo.com", "i.ytimg.com", "accounts.google.com", "www.google.com",
            "bing.com", "fullstory.com", "github.com", "", "com"] {
            assert!(!blocked_host(host), "{host} loads");
        }
        // A name that only starts like YouTube is still the ad host it is.
        assert!(blocked_host("youtube.com.doubleclick.net"));
        assert!(BLOCKLIST.lines().all(|l| l == l.trim() && !l.contains("://")), "one bare host per line");
    }

    #[test]
    fn this_pc_and_its_network_are_known_by_address() {
        for host in ["localhost", "app.localhost", "127.0.0.1", "127.8.8.8", "::1", "0.0.0.0", "10.0.0.5", "172.16.0.1", "172.31.255.1",
            "192.168.1.1", "169.254.10.10", "fd00::1", "fe80::1"] {
            assert!(is_local(host), "{host}");
        }
        for host in ["example.com", "localhost.example.com", "172.32.0.1", "8.8.8.8", "2606:4700::1111", "10.example.com", ""] {
            assert!(!is_local(host), "{host}");
        }
    }

    #[test]
    fn the_shield_turns_blocking_off_for_listed_sites_only() {
        let off = shield_hosts(Some(&json!({"off": [" WWW.News.com ", "shop.example.org.", "", "a/b", "x:1", 5]})));
        assert_eq!(off, HashSet::from(["news.com".to_string(), "shop.example.org".to_string()]));
        assert!(site_off("https://www.news.com/story", &off));
        assert!(site_off("https://shop.example.org/", &off));
        assert!(!site_off("https://example.org/", &off), "a parent of a listed site stays protected");
        assert!(!site_off("https://notnews.com/", &off));
        assert!(!site_off("about:blank", &off));
        assert!(shield_hosts(None).is_empty() && shield_hosts(Some(&json!({"off": "x"}))).is_empty());
    }

    #[test]
    fn tracking_parameters_are_cut_from_addresses() {
        assert_eq!(clean_tracking("https://x.com/a?utm_source=y&id=2&fbclid=z#top").as_deref(), Some("https://x.com/a?id=2#top"));
        assert_eq!(clean_tracking("https://x.com/a?UTM_Medium=1&gclid=2").as_deref(), Some("https://x.com/a"));
        assert_eq!(clean_tracking("https://x.com/a?id=2&utmost=1"), None);
        assert_eq!(clean_tracking("https://x.com/a#utm_source=y"), None);
        assert_eq!(clean_tracking("https://www.youtube.com/watch?v=abc"), None);
    }
}
