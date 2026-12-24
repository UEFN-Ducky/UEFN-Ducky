//! The blocker's rules for pages its extension can't help: private ones, and every page of a
//! browser that refused it. Reads `browser_shield/rules.json` as the browser itself does
//! (declarativeNetRequest): of the rules that fit a request the highest priority counts, and of
//! equal ones the one that lets it through.
//!
//! There are more than 100,000 sites and 12,000 address patterns in there, and every request of a
//! page waits for the answer: a rule is found by the site, or by one word of its pattern.

use std::collections::HashMap;
use std::net::IpAddr;

use regex::Regex;
use serde_json::Value;

/// What a page asks for.
pub(super) struct Ask<'a> {
    pub(super) url: &'a str,
    /// The host of the page, or of the frame in it, that asks.
    pub(super) from: &'a str,
    /// The rules' word for it: `script`, `image`, `sub_frame`, …
    pub(super) kind: &'a str,
}

/// The part of a rule that reads the address, besides its site.
enum Address {
    Any,
    /// A `urlFilter`, in lowercase.
    Filter(String),
    Pattern(Regex),
}

struct Rule {
    level: u64,
    /// It lets the request through; else it stops it.
    lets: bool,
    kinds: Vec<String>,
    not_kinds: Vec<String>,
    /// `Some(true)`: only when another site asks. `Some(false)`: only when the site asks itself.
    elsewhere: Option<bool>,
    on: Vec<String>,
    not_on: Vec<String>,
    not_sites: Vec<String>,
    address: Address,
}

pub(super) struct Rules {
    rules: Vec<Rule>,
    /// (site, number of its rule), sorted.
    sites: Vec<(&'static str, u16)>,
    /// By a word every address the pattern fits has.
    words: HashMap<String, Vec<u16>>,
    /// The few with neither.
    others: Vec<u16>,
}

/// `host` and every domain above it (`a.b.com`, `b.com`, `com`).
pub(super) fn suffixes(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |h| h.split_once('.').map(|(_, rest)| rest))
}

fn within(host: &str, sites: &[String]) -> bool {
    !sites.is_empty() && suffixes(host).any(|h| sites.iter().any(|s| s == h))
}

/// `shop.co.uk` for `www.shop.co.uk`: what the owner of a name registered, near enough.
fn owner(host: &str) -> &str {
    if host.parse::<IpAddr>().is_ok() {
        return host;
    }
    let ends: Vec<&str> = suffixes(host).collect();
    let country = |end: &str| {
        let parts = end.split_once('.');
        parts.is_some_and(|(a, b)| b.len() == 2 && ["ac", "co", "com", "edu", "go", "gov", "ne", "net", "or", "org"].contains(&a))
    };
    let two = ends.len().saturating_sub(2);
    let at = if ends.get(two).is_some_and(|end| country(end)) { two.saturating_sub(1) } else { two };
    ends[at]
}

/// `^` in a filter: any character that isn't part of a name or a number.
fn separates(byte: u8) -> bool {
    !(byte.is_ascii_alphanumeric() || b"_-.%".contains(&byte))
}

/// `filter` fits `text` from its first byte on, and to its last with `whole`. `*` is anything,
/// `^` a separator or the end.
fn fits_here(filter: &[u8], text: &[u8], whole: bool) -> bool {
    match filter.split_first() {
        None => !whole || text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|at| fits_here(rest, &text[at..], whole)),
        Some((b'^', rest)) => match text.split_first() {
            None => rest.iter().all(|b| b"^*".contains(b)),
            Some((byte, more)) => separates(*byte) && fits_here(rest, more, whole),
        },
        Some((byte, rest)) => text.first() == Some(byte) && fits_here(rest, &text[1..], whole),
    }
}

/// A `urlFilter` (lowercase) fits `url` (lowercase): `||` at a part of the host's name, `|` at the
/// address's start or end, else anywhere.
pub(super) fn fits(filter: &str, url: &str) -> bool {
    let (body, whole) = filter.strip_suffix('|').map_or((filter, false), |body| (body, true));
    let text = url.as_bytes();
    if let Some(body) = body.strip_prefix("||") {
        let start = url.find("://").map_or(0, |at| at + 3);
        let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |at| start + at);
        let start = url[start..end].rfind('@').map_or(start, |at| start + at + 1);
        let dots = url[start..end].match_indices('.').map(|(at, _)| start + at + 1);
        return std::iter::once(start).chain(dots).any(|at| fits_here(body.as_bytes(), &text[at..], whole));
    }
    match body.strip_prefix('|') {
        Some(body) => fits_here(body.as_bytes(), text, whole),
        None => (0..=text.len()).any(|at| fits_here(body.as_bytes(), &text[at..], whole)),
    }
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '%'
}

/// The longest word of `filter` that is a whole word in every address it fits.
fn word_of(filter: &str) -> Option<&str> {
    let body = filter.trim_matches('|');
    let (opens, ends) = (filter.starts_with('|'), filter.ends_with('|'));
    let mut best = None;
    let mut at = 0;
    for part in body.split_inclusive(|c| !is_word(c)) {
        let word = part.trim_end_matches(|c| !is_word(c));
        let left = if at == 0 { opens } else { !body[..at].ends_with('*') };
        let right = if word.len() == part.len() { ends } else { !part.ends_with('*') };
        at += part.len();
        if left && right && !word.is_empty() && best.is_none_or(|b: &str| b.len() < word.len()) {
            best = Some(word);
        }
    }
    best
}

fn list(when: &Value, name: &str) -> Vec<String> {
    when[name].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
}

impl Rules {
    /// `text`: `rules.json`, one rule a line.
    pub(super) fn read(text: &'static str) -> Rules {
        let mut all = Rules { rules: Vec::new(), sites: Vec::new(), words: HashMap::new(), others: Vec::new() };
        for line in text.lines() {
            all.add(line.trim_end_matches(','));
        }
        all.sites.sort_unstable();
        all
    }

    fn add(&mut self, line: &'static str) -> Option<()> {
        // Nearly all of the file is in these lists: they stay where they are.
        const SITES: &str = "\"requestDomains\":[\"";
        let cut = line.split_once(SITES).and_then(|(head, rest)| rest.split_once("\"]").map(|(sites, tail)| (head, sites, tail)));
        let rule = cut.map_or_else(|| line.to_string(), |(head, _, tail)| format!("{head}\"requestDomains\":[]{tail}"));
        let rule: Value = serde_json::from_str(&rule).ok()?;
        let lets = match rule["action"]["type"].as_str()? {
            "block" => false,
            "allow" | "allowAllRequests" => true,
            _ => return None,
        };
        let when = &rule["condition"];
        let address = match (when["urlFilter"].as_str(), when["regexFilter"].as_str()) {
            (Some(filter), _) => Address::Filter(filter.to_ascii_lowercase()),
            (None, Some(pattern)) => Address::Pattern(Regex::new(&format!("(?i){pattern}")).ok()?),
            (None, None) => Address::Any,
        };
        let number = u16::try_from(self.rules.len()).ok()?;
        match (&address, cut) {
            (_, Some((_, sites, _))) => self.sites.extend(sites.split("\",\"").map(|site| (site, number))),
            (Address::Filter(filter), None) if word_of(filter).is_some() => {
                self.words.entry(word_of(filter)?.to_string()).or_default().push(number);
            }
            _ => self.others.push(number),
        }
        self.rules.push(Rule {
            level: rule["priority"].as_u64()?,
            lets,
            kinds: list(when, "resourceTypes"),
            not_kinds: list(when, "excludedResourceTypes"),
            elsewhere: when["domainType"].as_str().map(|party| party == "thirdParty"),
            on: list(when, "initiatorDomains"),
            not_on: list(when, "excludedInitiatorDomains"),
            not_sites: list(when, "excludedRequestDomains"),
            address,
        });
        Some(())
    }

    fn of_site<'a>(&'a self, site: &'a str) -> impl Iterator<Item = u16> + 'a {
        let first = self.sites.partition_point(|(s, _)| *s < site);
        self.sites[first..].iter().take_while(move |(s, _)| *s == site).map(|(_, number)| *number)
    }

    /// The request is an ad or a tracker. `host`: of its address.
    pub(super) fn stop(&self, ask: &Ask, host: &str) -> bool {
        let url = ask.url.to_ascii_lowercase();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let own = owner(&host) == owner(ask.from);
        let mut best = (0, true);
        let mut look = |number: u16| {
            let rule = &self.rules[usize::from(number)];
            if (rule.level, rule.lets) > best && rule.fits(ask, &url, &host, own) {
                best = (rule.level, rule.lets);
            }
        };
        suffixes(&host).flat_map(|site| self.of_site(site)).for_each(&mut look);
        url.split(|c| !is_word(c)).filter_map(|word| self.words.get(word)).flatten().copied().for_each(&mut look);
        self.others.iter().copied().for_each(&mut look);
        !best.1
    }
}

impl Rule {
    /// `own`: the site itself asks.
    fn fits(&self, ask: &Ask, url: &str, host: &str, own: bool) -> bool {
        let has = |kinds: &[String]| kinds.iter().any(|k| k == ask.kind);
        // Without a word about kinds a rule is for all but the page itself.
        let kind = if self.kinds.is_empty() { ask.kind != "main_frame" && !has(&self.not_kinds) } else { has(&self.kinds) };
        kind && self.elsewhere.is_none_or(|elsewhere| elsewhere != own)
            && (self.on.is_empty() || within(ask.from, &self.on))
            && !within(ask.from, &self.not_on)
            && !within(host, &self.not_sites)
            && match &self.address {
                Address::Any => true,
                Address::Filter(filter) => fits(filter, url),
                Address::Pattern(pattern) => pattern.is_match(url),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: &str = r#"[
{"action":{"type":"allow"},"condition":{"excludedRequestDomains":["ads.video.example"],"requestDomains":["[::1]","localhost","video.example"],"resourceTypes":["main_frame","script","image"]},"id":1,"priority":4},
{"action":{"type":"modifyHeaders"},"condition":{"resourceTypes":["script"]},"id":2,"priority":5},
{"action":{"type":"block"},"condition":{"requestDomains":["ads.video.example","tracker.example","video.example"]},"id":3,"priority":1},
{"action":{"type":"block"},"condition":{"domainType":"thirdParty","requestDomains":["heatmaps.example"]},"id":4,"priority":1},
{"action":{"type":"allow"},"condition":{"initiatorDomains":["works.example"],"requestDomains":["tracker.example"]},"id":5,"priority":2},
{"action":{"type":"block"},"condition":{"excludedInitiatorDomains":["safe.shop.example"],"initiatorDomains":["shop.example"],"resourceTypes":["script"],"urlFilter":"/Promo/*/banner^"},"id":6,"priority":1},
{"action":{"type":"block"},"condition":{"excludedResourceTypes":["main_frame","stylesheet"],"urlFilter":"-ad-sidebar."},"id":7,"priority":1},
{"action":{"type":"block"},"condition":{"regexFilter":"^https?:\\/\\/[a-z]{10,}\\.click\\/x$"},"id":8,"priority":1},
{"action":{"type":"allow"},"condition":{"urlFilter":"||tracker.example/fine.js"},"id":9,"priority":2},
{"action":{"type":"block"},"condition":{"urlFilter":"||tracker.example/fine.js?bad"},"id":10,"priority":3}
]
"#;

    fn stopped(rules: &Rules, url: &str, from: &str, kind: &str) -> bool {
        let host = url.split("://").nth(1).unwrap().split(['/', '?']).next().unwrap();
        rules.stop(&Ask { url, from, kind }, host)
    }

    #[test]
    fn the_rules_mean_what_they_mean_in_the_browser() {
        let rules = Rules::read(SMALL);
        let stop = |url: &str, from: &str, kind: &str| stopped(&rules, url, from, kind);
        assert!(stop("https://a.tracker.example/x", "news.example", "image"));
        assert!(!stop("https://a.tracker.example/x", "www.works.example", "image"), "an exception for one site");
        assert!(!stop("https://tracker.example/fine.js", "news.example", "script"), "and one for a file");
        assert!(stop("https://tracker.example/fine.js?bad", "news.example", "script"), "above every exception");
        assert!(!stop("https://nottracker.example/x", "news.example", "image"));
        assert!(!stop("https://tracker.example/", "news.example", "main_frame"), "the page itself");
        assert!(stop("https://api.heatmaps.example/x", "news.example", "script"));
        assert!(!stop("https://api.heatmaps.example/x", "app.heatmaps.example", "script"), "a service's own page");
        assert!(!stop("https://video.example/x", "news.example", "script") && !stop("http://localhost/x", "news.example", "script"));
        assert!(stop("https://ads.video.example/x", "news.example", "script"));
        assert!(stop("https://cdn.example/promo/7/banner", "www.shop.example", "script"));
        for (url, from, kind) in [("https://cdn.example/promo/7/banner", "safe.shop.example", "script"), ("https://cdn.example/promo/7/banner", "news.example", "script"),
            ("https://cdn.example/promo/7/banner", "shop.example", "image"), ("https://cdn.example/promo/7/banners", "shop.example", "script")] {
            assert!(!stop(url, from, kind), "{url} {from} {kind}");
        }
        assert!(stop("https://any.example/i/TOP-AD-Sidebar.png", "news.example", "image"));
        assert!(!stop("https://any.example/i/top-ad-sidebar.css", "news.example", "stylesheet"));
        assert!(stop("https://abcdefghijkl.click/x", "news.example", "script") && !stop("https://abc.click/x", "news.example", "script"));
    }

    #[test]
    fn filters_read_addresses_as_the_browser_does() {
        for (filter, url, yes) in [
            ("||ads.example^", "https://x.ads.example/a", true),
            ("||ads.example^", "https://ads.example", true),
            ("||ads.example^", "https://myads.example/", false),
            ("||ads.example^", "https://news.example/?u=ads.example/", false),
            ("||ads.example^", "https://user@ads.example:80/", true),
            ("|https://ads.", "https://ads.example/", true),
            ("|https://ads.", "https://x.example/?https://ads.", false),
            ("/ad.js|", "https://x.example/ad.js", true),
            ("/ad.js|", "https://x.example/ad.js?1", false),
            ("/a*b/c", "https://x.example/axxb/c", true),
            ("^id^", "https://x.example/?id=1", true),
            ("^id^", "https://x.example/?pid=1", false),
        ] {
            assert_eq!(fits(filter, url), yes, "{filter} {url}");
        }
    }

    #[test]
    fn a_filter_is_found_by_a_word_that_is_whole_in_every_address() {
        for (filter, word) in [("||cdn.tracker.example^", Some("tracker")), ("/pagead.js", Some("pagead")), ("adserver", None), ("/banner*ad/", None),
            ("|https://x.", Some("https")), ("-ad-sidebar.", Some("sidebar")), ("/track.gif|", Some("track")), ("%2fopen", None)] {
            assert_eq!(word_of(filter), word, "{filter}");
        }
    }

    #[test]
    fn the_owner_of_a_name() {
        for (host, name) in [("www.shop.example", "shop.example"), ("a.b.shop.co.uk", "shop.co.uk"), ("shop.co.uk", "shop.co.uk"), ("example", "example"),
            ("127.0.0.1", "127.0.0.1"), ("x.co", "x.co"), ("", "")] {
            assert_eq!(owner(host), name, "{host}");
        }
    }
}
