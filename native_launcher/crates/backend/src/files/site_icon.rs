//! A website's small icon for the chat's web searches, asked for by the backend. DuckDuckGo
//! answers for a site it has no icon of with a 404 AND the same grey arrow every time; the page
//! would draw the arrow, only a program sees the 404. Kept in memory, never on disk.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::sync::OnceCell;

const SOURCE: &str = "https://icons.duckduckgo.com/ip3";
const LIMIT: Duration = Duration::from_secs(5);
const MAX_ICON: usize = 100 * 1024;
const MAX_KEPT: usize = 300;
const MAX_BYTES: usize = 6 * 1024 * 1024;
const KEEP: Duration = Duration::from_secs(24 * 3600);
const KEEP_NONE: Duration = Duration::from_secs(3600);
/// After an ask that got no answer at all, the next ones are not even tried for this long: a
/// PC that is offline shows letters at once.
const OFFLINE: Duration = Duration::from_secs(60);
/// No svg: it can hold a script.
const KINDS: [&str; 6] = ["image/x-icon", "image/vnd.microsoft.icon", "image/png", "image/jpeg", "image/gif", "image/webp"];

static PUBLIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-z0-9_-]+\.)+[a-z][a-z0-9-]+$").expect("host pattern"));
static ICONS: LazyLock<Icons> = LazyLock::new(|| Icons::from(SOURCE));

pub struct Icon {
    pub kind: &'static str,
    pub data: Vec<u8>,
}

/// The icon of `site` (a public host name in lower case), or None.
pub async fn of(site: &str) -> Option<Arc<Icon>> {
    ICONS.of(site).await
}

/// A host on the open web, by the page's own rule (`isPublicSite` in `webLookup.ts`): no
/// address, no single name, no name of a home network.
fn is_public(site: &str) -> bool {
    const HOME: [&str; 6] = [".local", ".localhost", ".internal", ".lan", ".home", ".test"];
    site.len() <= 253 && PUBLIC.is_match(site) && !HOME.iter().any(|end| site.ends_with(end))
}

type Found = Option<Arc<Icon>>;

struct Kept {
    at: Instant,
    /// Filled by the first ask; the others for the same site wait for it.
    found: Arc<OnceCell<Found>>,
}

impl Kept {
    fn bytes(&self) -> usize {
        self.found.get().and_then(Option::as_ref).map_or(0, |icon| icon.data.len())
    }

    fn fresh(&self) -> bool {
        self.at.elapsed() < if matches!(self.found.get(), Some(None)) { KEEP_NONE } else { KEEP }
    }
}

struct Icons {
    source: String,
    client: OnceCell<reqwest::Client>,
    kept: Mutex<HashMap<String, Kept>>,
    offline: Mutex<Option<Instant>>,
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Icons {
    fn from(source: &str) -> Icons {
        Icons { source: source.to_string(), client: OnceCell::new(), kept: Mutex::default(), offline: Mutex::default() }
    }

    async fn of(&self, site: &str) -> Found {
        if !is_public(site) {
            return None;
        }
        let cell = {
            let mut kept = lock(&self.kept);
            kept.retain(|_, k| k.fresh());
            kept.entry(site.to_string()).or_insert_with(|| Kept { at: Instant::now(), found: Arc::default() }).found.clone()
        };
        let found = cell.get_or_try_init(|| self.fetch(site)).await.ok().cloned().flatten();
        self.trim();
        found
    }

    /// The oldest go until both limits hold.
    fn trim(&self) {
        let mut kept = lock(&self.kept);
        let mut bytes: usize = kept.values().map(Kept::bytes).sum();
        while kept.len() > MAX_KEPT || bytes > MAX_BYTES {
            let Some(oldest) = kept.iter().min_by_key(|(_, k)| k.at).map(|(site, _)| site.clone()) else { return };
            bytes -= kept.remove(&oldest).map_or(0, |k| k.bytes());
        }
    }

    /// `Ok(None)`: the source has no icon we would show. `Err`: it could not be asked, which is
    /// not kept for the site.
    async fn fetch(&self, site: &str) -> Result<Found, ()> {
        if lock(&self.offline).is_some_and(|at| at.elapsed() < OFFLINE) {
            return Err(());
        }
        let got = tokio::time::timeout(LIMIT, self.ask(site)).await.ok().and_then(Result::ok);
        *lock(&self.offline) = got.is_none().then(Instant::now);
        got.ok_or(())
    }

    /// One request that carries nothing but the site's name.
    async fn ask(&self, site: &str) -> Result<Found, String> {
        let client = self.client.get_or_try_init(client).await?;
        let mut answer = client.get(format!("{}/{site}.ico", self.source)).send().await.map_err(|e| e.to_string())?;
        if answer.status() != reqwest::StatusCode::OK {
            return Ok(None);
        }
        let said = answer.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let said = said.split(';').next().unwrap_or_default().trim().to_lowercase();
        let Some(kind) = KINDS.into_iter().find(|kind| *kind == said) else { return Ok(None) };
        let mut data = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|e| e.to_string())? {
            if data.len() + chunk.len() > MAX_ICON {
                return Ok(None);
            }
            data.extend_from_slice(&chunk);
        }
        Ok((!data.is_empty()).then(|| Arc::new(Icon { kind, data })))
    }
}

async fn client() -> Result<reqwest::Client, String> {
    let build = || reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).referer(false).build();
    // Off the async workers: a new client reads the OS certificate store.
    tokio::task::spawn_blocking(build).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::Path;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::IntoResponse;

    use super::*;

    /// A stand-in for DuckDuckGo: what it answers goes by the site's first word.
    async fn stand_in() -> (Icons, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let answer = move |Path(name): Path<String>, headers: HeaderMap| {
            count.fetch_add(1, Ordering::SeqCst);
            async move {
                assert!(!headers.contains_key("referer") && !headers.contains_key("cookie") && !headers.contains_key("user-agent"), "{headers:?}");
                tokio::time::sleep(Duration::from_millis(30)).await;
                let png = |status: StatusCode, size: usize| (status, [(header::CONTENT_TYPE, "image/png")], vec![7u8; size]).into_response();
                match name.split('.').next().unwrap_or_default() {
                    "none" => png(StatusCode::NOT_FOUND, 1478),
                    "big" => png(StatusCode::OK, MAX_ICON + 1),
                    "svg" => ([(header::CONTENT_TYPE, "image/svg+xml")], "<svg/>").into_response(),
                    "moved" => (StatusCode::FOUND, [(header::LOCATION, "/good.com.ico")]).into_response(),
                    _ => png(StatusCode::OK, 60 * 1024),
                }
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let icons = Icons::from(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, axum::Router::new().route("/{name}", axum::routing::get(answer))).await });
        (icons, asked)
    }

    #[tokio::test]
    async fn only_a_picture_with_a_200_is_an_icon() {
        let (icons, asked) = stand_in().await;
        let icon = icons.of("good.com").await.unwrap();
        assert_eq!((icon.kind, icon.data.len()), ("image/png", 60 * 1024));
        for site in ["none.com", "big.com", "svg.com", "moved.com"] {
            assert!(icons.of(site).await.is_none(), "{site}");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 5, "a redirect is not followed");
    }

    #[tokio::test]
    async fn a_site_is_asked_for_once_also_at_the_same_time_and_when_it_has_none() {
        let (icons, asked) = stand_in().await;
        let (a, b, c) = tokio::join!(icons.of("good.com"), icons.of("good.com"), icons.of("none.com"));
        assert!(a.is_some() && b.is_some() && c.is_none());
        assert!(icons.of("good.com").await.is_some() && icons.of("none.com").await.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn what_is_no_public_site_is_never_asked_for() {
        let (icons, asked) = stand_in().await;
        let long = format!("{}.com", "a".repeat(260));
        for site in ["127.0.0.1", "localhost", "nas.local", "router.lan", "intranet", "", ".com", "a.com.", "A.com", "a.com/x", "a.com?x", "a@b.com", "[::1]", long.as_str()] {
            assert!(icons.of(site).await.is_none(), "{site}");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_oldest_go_when_the_memory_is_full() {
        let (icons, _) = stand_in().await;
        // 60 KB each: 6 MB holds 102 of them.
        for i in 0..110 {
            assert!(icons.of(&format!("s{i}.com")).await.is_some());
        }
        let kept = lock(&icons.kept);
        assert!(kept.values().map(Kept::bytes).sum::<usize>() <= MAX_BYTES);
        assert!(kept.contains_key("s109.com") && !kept.contains_key("s0.com"), "{}", kept.len());
    }

    #[tokio::test]
    async fn offline_is_told_once_and_not_kept_for_the_site() {
        // A port nobody listens on.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let icons = Icons::from(&format!("http://{free}"));
        assert!(icons.of("a.com").await.is_none());
        let begin = Instant::now();
        assert!(icons.of("b.com").await.is_none());
        assert!(begin.elapsed() < Duration::from_millis(200), "not tried again");
        assert!(lock(&icons.kept).values().all(|k| k.found.get().is_none()), "asked again once it is back");
    }
}
