//! What the window's Browser fetches from the extension store: one address, read into memory with a
//! limit, by the route the PC's network gives it (a proxy too). Nothing of the person goes along:
//! no cookie, no account, no name.
//!
//! Blocks: only on a thread of its own, never the window's or an async worker.

use std::time::Duration;

use reqwest::Url;

use super::site::{network, route_of, special};

/// The longest wait for the next bytes.
const WAIT: Duration = Duration::from_secs(20);
const SLOW: &str = "The store didn't answer in time. Try again in a moment.";

/// The status and body at `link`, `limit` bytes at most; https only, wherever it leads. Err: a
/// sentence for the person.
pub fn get(link: &str, limit: usize) -> Result<(u16, Vec<u8>), String> {
    let url = Url::parse(link).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let client = special(route_of(&url).await, |builder| builder.https_only(true)).await.map_err(|e| e.message)?;
        let asked = tokio::time::timeout(WAIT, client.get(url).send()).await.map_err(|_| SLOW)?;
        let mut answer = asked.map_err(|e| network(e.without_url()).message)?;
        let status = answer.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(more) = tokio::time::timeout(WAIT, answer.chunk()).await.map_err(|_| SLOW)?.map_err(|e| network(e.without_url()).message)? {
            if bytes.len() + more.len() > limit {
                return Err(format!("The store's answer is larger than {} MB.", limit / (1024 * 1024)));
            }
            bytes.extend_from_slice(&more);
        }
        Ok((status, bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_secure_address_is_asked() {
        assert!(get("not an address", 10).is_err());
        assert!(get("http://127.0.0.1:9/", 10).is_err());
        assert!(get("file:///C:/x", 10).is_err());
    }
}
