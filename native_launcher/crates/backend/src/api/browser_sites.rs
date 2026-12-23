//! Which websites Ducky's agents and plugins may act on in the Browser tab.

use std::sync::LazyLock;

use reqwest::Url;

use crate::tools_web::text::unquote;

/// Account, payment, bank and password pages: a host with its subdomains, some with the start
/// of a path. One file for every part of Ducky that asks (`browser_overlay.py` reads it too).
static NEVER: LazyLock<Vec<String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../ducky_app/frontend/ui_web/browser_never_hosts.json")).expect("browser_never_hosts.json")
});

/// Only the person uses this page, even with every site allowed: there an agent fooled by a page
/// could change a password, a recovery address or a card.
pub fn never(url: &str) -> bool {
    let Ok(url) = Url::parse(url.trim()) else { return false };
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    let path = unquote(url.path()).to_lowercase();
    let path: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    NEVER.iter().any(|entry| {
        let mut parts = entry.split('/');
        let site = parts.next().unwrap_or_default();
        let same = host == site || host.strip_suffix(site).is_some_and(|above| above.ends_with('.'));
        same && parts.enumerate().all(|(i, part)| path.get(i) == Some(&part))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_and_payment_pages_are_the_persons_only() {
        // test_browser_overlay.py runs the same table.
        let table = include_str!("../../../../../ducky_app/frontend/ui_web/test_browser_never_hosts.json");
        let table: serde_json::Map<String, serde_json::Value> = serde_json::from_str(table).unwrap();
        for (url, want) in &table {
            assert_eq!(never(url), want == true, "{url}");
        }
    }
}
