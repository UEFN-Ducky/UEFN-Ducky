//! A page read by Ducky's own browser, for a site that refuses the simple way or fills itself
//! by script: hidden, signed out, in the duckies' profile (`browser_reader.rs` in the launcher
//! holds the pages). The caller has already passed the web tools' permission gate.
//!
//! It is a plain browser at a plain pace. A page that asks whether a person is there is never
//! clicked, solved or waited out: it answers [`Closed::HumanCheck`], and [`needs_person`] is
//! what the chat shows. The person opens it in the same profile, so the next [`read`] passes.
//!
//! The way there: this process asks Ducky's page (`browser_pane` in `UiRpcBridge.tsx`), which
//! asks the launcher.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::lookup;
use super::text::{cut, split};
use crate::api::Api;

/// Pages read at the same time.
const MOST: usize = 3;
/// Between two pages of the same site.
const GAP: Duration = Duration::from_secs(2);
/// Ducky's page answers a first word within this, or there is none. It takes a few hundredths of
/// a second; a page busy with many agents, or minimized, is still there after one second.
const HELLO: Duration = Duration::from_secs(3);
/// What the launcher may take beyond the page's own time: the browser starts, the answer travels.
const EXTRA: Duration = Duration::from_secs(8);
const MAX_BYTES: usize = 3 * 1024 * 1024;
/// The same site isn't asked about twice in a chat within this: one round of reading. Longer would
/// leave the person without a button when they said "go on" and the check is still there.
const ASKED_FOR: Duration = Duration::from_secs(45);
/// A check fills its page: one with more words than this (characters) is a page that has one.
const CHECK_TEXT: usize = 600;
/// A page that is only there to sign in has fewer.
const LOGIN_TEXT: usize = 1500;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub html: String,
    pub text: String,
}

/// Why there is no page.
#[derive(Debug, Clone, PartialEq)]
pub enum Closed {
    /// No window of Ducky that can show a page. Answered at once.
    NoWindow,
    /// The site asks whether a person is there. Only the person answers that.
    HumanCheck { url: String },
    /// The page wants an account.
    Login { url: String },
    Failed(String),
}

/// `url` as the browser shows it once it stands still, after at most `wait`.
pub async fn read(url: &str, conv_id: &str, wait: Duration) -> Result<Page, Closed> {
    static PACE: LazyLock<Pace> = LazyLock::new(|| Pace::new(GAP));
    let Some(api) = window() else { return Err(Closed::NoWindow) };
    if let Some(why) = lookup::reject_url(url).await {
        return Err(Closed::Failed(why.into()));
    }
    let hello = pane(api, conv_id, json!(["", "read_ready"]), HELLO).await;
    if hello["ok"] != json!(true) {
        return Err(Closed::NoWindow);
    }
    let args = json!(["", "read", {"url": url, "wait_ms": wait.as_millis() as u64}]);
    PACE.run(&site(url), wait, || pane(api, conv_id, args, wait + EXTRA)).await.map_or_else(
        || Err(Closed::Failed("the browser is busy with other pages".into())),
        |answer| read_answer(&answer),
    )
}

/// The app, when a window of Ducky on Windows is there to show a page.
fn window() -> Option<&'static Arc<Api>> {
    if !cfg!(windows) || !crate::launcher_attached() {
        return None;
    }
    crate::bridge::island_host::app()
}

async fn pane(api: &Api, conv_id: &str, args: Value, budget: Duration) -> Value {
    let mut params = Map::new();
    params.insert("fn".into(), "browser_pane_command".into());
    params.insert("args".into(), args);
    params.insert("conv_id".into(), conv_id.into());
    crate::tools::panel::ui::panel_rpc(api, "browser_pane", params, budget).await
}

fn read_answer(answer: &Value) -> Result<Page, Closed> {
    let word = |key: &str| answer[key].as_str().unwrap_or_default().to_string();
    if answer["ok"] == json!(true) {
        let part = |key: &str| fit(answer[key].as_str().unwrap_or_default());
        return Ok(Page { url: word("url"), title: word("title"), html: part("html"), text: part("text") });
    }
    Err(match answer["closed"].as_str().unwrap_or_default() {
        "human_check" => Closed::HumanCheck { url: word("url") },
        "login" => Closed::Login { url: word("url") },
        "no_window" => Closed::NoWindow,
        _ => Closed::Failed(if answer["error"].is_string() { word("error") } else { "the browser gave no answer".into() }),
    })
}

/// At most [`MAX_BYTES`] of it, whole characters.
fn fit(text: &str) -> String {
    let mut end = text.len().min(MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn site(url: &str) -> String {
    let host = split(url.trim()).hostname();
    host.trim_end_matches('.').trim_start_matches("www.").to_string()
}

/// [`MOST`] pages at once, [`GAP`] between two of a site.
struct Pace {
    gap: Duration,
    seats: Semaphore,
    /// When the next page of a site may start.
    next: Mutex<HashMap<String, Instant>>,
}

impl Pace {
    fn new(gap: Duration) -> Pace {
        Pace { gap, seats: Semaphore::new(MOST), next: Mutex::default() }
    }

    /// `work` in its turn; None when that is more than `wait` away.
    async fn run<T, F: Future<Output = T>>(&self, site: &str, wait: Duration, work: impl FnOnce() -> F) -> Option<T> {
        let start = {
            let now = Instant::now();
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            next.retain(|_, at| *at > now);
            let start = next.get(site).copied().unwrap_or(now);
            if start > now + wait {
                return None;
            }
            next.insert(site.to_string(), start + self.gap);
            start
        };
        let last = Instant::now() + wait;
        tokio::time::sleep_until(start).await;
        let _seat = tokio::time::timeout_at(last, self.seats.acquire()).await.ok()?.ok()?;
        Some(work().await)
    }
}

// --- for the launcher, which holds the page --------------------------------------------------

/// What stands between a reader and the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wall {
    Human,
    Login,
}

/// Cloudflare's own page sets this variable in a script; a normal page behind Cloudflare doesn't.
static CLOUDFLARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<script\b[^>]*>[^<]{0,4000}_cf_chl_opt").expect("cloudflare"));
/// Whole-page checks of PerimeterX and DataDome.
static OTHERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<div\b[^>]*\bid="px-captcha|<(?:iframe|script)\b[^>]*\bsrc="[^"]*\bcaptcha-delivery\.com/"#).expect("other checks"));
static DUCKDUCKGO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<(?:div|form)\b[^>]*\b(?:id="challenge-form"|class="[^"]*\banomaly-modal)"#).expect("duckduckgo"));
static BING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<div\b[^>]*\bclass="(?:[^"]*\s)?captcha(?:\s[^"]*)?"|<(?:iframe|script)\b[^>]*\bsrc="https://challenges\.cloudflare\.com/"#).expect("bing")
});
/// The boxes a page can also have beside a form: only a page with nothing else is a check.
static BOX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"<div\b[^>]*\bclass="(?:[^"]*\s)?(?:g-recaptcha|h-captcha|cf-turnstile)[\s"]|<iframe\b[^>]*\bsrc="https://(?:[a-z]+\.hcaptcha\.com|www\.google\.com/recaptcha|www\.recaptcha\.net|challenges\.cloudflare\.com)/"#,
    )
    .expect("boxes")
});
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<input\b[^>]*\btype="?password\b"#).expect("password"));
static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<input\b[^>]*\btype="?(?:text|email|search|tel)\b"#).expect("fields"));

/// Is this page a check for people, or a sign-in? `letters`: how much a reader sees on it; `html`:
/// the page as the browser holds it. By the checks' own markers, never by the word "captcha".
pub fn wall(url: &str, letters: usize, html: &str) -> Option<Wall> {
    let parts = split(url);
    let host = parts.hostname();
    let on = |name: &str| host == name || host.ends_with(&format!(".{name}"));
    let google = host.split('.').any(|part| part == "google") && parts.path.starts_with("/sorry/");
    if google || CLOUDFLARE.is_match(html) || (on("duckduckgo.com") && DUCKDUCKGO.is_match(html)) {
        return Some(Wall::Human);
    }
    let short = letters < CHECK_TEXT;
    if short && (OTHERS.is_match(html) || (on("bing.com") && BING.is_match(html))) {
        return Some(Wall::Human);
    }
    if letters < LOGIN_TEXT && PASSWORD.is_match(html) {
        return Some(Wall::Login);
    }
    (short && BOX.is_match(html) && !FIELD.is_match(html)).then_some(Wall::Human)
}

/// [`lookup::reject_url`] for a thread of the launcher: it looks the name up, so never on the
/// window's own.
pub fn refuse(url: &str) -> Option<String> {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return Some("address not checked".into());
    };
    runtime.block_on(lookup::reject_url(url)).map(str::to_string)
}

// --- for the person ----------------------------------------------------------------------------

/// Pages only the person can open: `[{url, say}, ..]` for one card in the chat, whatever number
/// of sites; None when there is nothing to ask. A site is asked about once, also
/// when several of its pages are closed or the agent tries again. The card's button calls
/// `browser_pane_command("", "show_check", {url})`, which opens that page in the duckies' own
/// Browser window.
pub fn needs_person<'a>(conv_id: &str, closed: impl IntoIterator<Item = &'a Closed>) -> Option<Value> {
    static ASKED: LazyLock<Mutex<HashMap<(String, String), Instant>>> = LazyLock::new(Mutex::default);
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    asked.retain(|_, at| at.elapsed() < ASKED_FOR);
    let mut rows: Vec<Value> = Vec::new();
    for one in closed {
        let (url, say) = match one {
            Closed::HumanCheck { url } => (url, format!("{} wants to know that a person is there. Open it and click once, then I go on.", name(url))),
            Closed::Login { url } => (url, format!("{} wants you to be signed in. Open it and sign in there if I should read it.", name(url))),
            Closed::NoWindow | Closed::Failed(_) => continue,
        };
        if asked.insert((conv_id.to_string(), site(url)), Instant::now()).is_none() {
            rows.push(json!({"url": url, "say": say}));
        }
    }
    (!rows.is_empty()).then(|| json!(rows))
}

/// The site as a sentence names it.
fn name(url: &str) -> String {
    cut(&site(url), 80)
}

impl Closed {
    /// The reason for Ducky's own log: no address, so no question either.
    pub fn log(&self) -> String {
        match self {
            Closed::NoWindow => "no window of Ducky answered".into(),
            Closed::HumanCheck { .. } => "asks for a person".into(),
            Closed::Login { .. } => "wants a login".into(),
            Closed::Failed(why) => cut(&why.split_whitespace().filter(|word| !word.contains("://")).collect::<Vec<_>>().join(" "), 120),
        }
    }

    /// Why this source wasn't read, for the agent's own words to the person.
    pub fn why(&self) -> String {
        match self {
            Closed::NoWindow => "Ducky has no window open to read it in".into(),
            Closed::HumanCheck { url } => format!("{} asks for a person, and nobody has clicked there yet. Go on without it and name it as not read", name(url)),
            Closed::Login { url } => format!("{} wants a login. Go on without it and name it as not read; never ask for a password in the chat", name(url)),
            Closed::Failed(why) => why.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const CF: &str = r#"<html><head><title>Just a moment...</title></head><body><script nonce="x">(function(){window._cf_chl_opt = {cvId: '3'};}());</script></body></html>"#;

    #[test]
    fn checks_are_known_by_their_own_markers() {
        let human = |url: &str, html: &str| assert_eq!(wall(url, 80, html), Some(Wall::Human), "{url} {html}");
        human("https://shop.example/", CF);
        human("https://www.google.com/sorry/index?continue=x", "<html></html>");
        human("https://html.duckduckgo.com/html/?q=x", r#"<div class="anomaly-modal__mask">"#);
        human("https://www.bing.com/search?q=x", r#"<div class="captcha"><div class="captcha_header">One last step</div></div>"#);
        human("https://a.example/", r#"<div id="px-captcha"></div>"#);
        human("https://a.example/", r#"<iframe src="https://geo.captcha-delivery.com/captcha/?x=1"></iframe>"#);
        human("https://a.example/", r#"<form><div class="g-recaptcha" data-sitekey="k"></div><textarea id="g-recaptcha-response" style="display:none"></textarea></form>"#);
        human("https://a.example/", r#"<iframe data-x="1" src="https://newassets.hcaptcha.com/captcha/v1/x"></iframe>"#);
    }

    #[test]
    fn a_page_that_only_names_or_has_a_captcha_is_a_page() {
        let page = |url: &str, letters: usize, html: &str| assert_eq!(wall(url, letters, html), None, "{html}");
        page("https://blog.example/", 90, "<title>How a captcha works</title><p>Are you human? Verify you are human: captcha, _cf_chl_opt, hCaptcha</p>");
        page("https://docs.example/", 90, r#"<pre>&lt;div class="g-recaptcha"&gt;&lt;/div&gt; and _cf_chl_opt</pre>"#);
        // Behind Cloudflare, but let in.
        page("https://a.example/", 90, r#"<p>x</p><script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script><script>window.__CF$cv$params={r:'1'}</script>"#);
        // A contact form with a box, and an article with one below its comments.
        page("https://a.example/contact", 90, r#"<input type="email" name="mail"><div class="g-recaptcha" data-sitekey="k"></div>"#);
        page("https://a.example/", 9000, r#"<p>long</p><div class="g-recaptcha" data-sitekey="k"></div>"#);
        page("https://notbing.com.example/", 90, r#"<div class="captcha">"#);
    }

    #[test]
    fn a_sign_in_page_is_a_login() {
        let html = r#"<form><input type="email"><input type="password"><div class="g-recaptcha"></div></form>"#;
        assert_eq!(wall("https://a.example/login", 120, html), Some(Wall::Login));
        assert_eq!(wall("https://a.example/", 9000, html), None, "a page with a sign-in in its corner");
        assert_eq!(wall("https://a.example/login", 120, &format!("{CF}{html}")), Some(Wall::Human), "the check comes first");
    }

    #[test]
    fn the_launchers_answer_becomes_a_page_or_a_reason() {
        let page = json!({"ok": true, "url": "https://a.example/", "title": "A", "html": "<p>x</p>", "text": "x"});
        assert_eq!(read_answer(&page), Ok(Page { url: "https://a.example/".into(), title: "A".into(), html: "<p>x</p>".into(), text: "x".into() }));
        let url = "https://a.example/".to_string();
        assert_eq!(read_answer(&json!({"ok": false, "closed": "human_check", "url": url})), Err(Closed::HumanCheck { url: url.clone() }));
        assert_eq!(read_answer(&json!({"ok": false, "closed": "login", "url": url})), Err(Closed::Login { url }));
        assert_eq!(read_answer(&json!({"ok": false, "closed": "no_window"})), Err(Closed::NoWindow));
        assert_eq!(read_answer(&json!({"ok": false, "closed": "failed", "error": "http 404"})), Err(Closed::Failed("http 404".into())));
        assert_eq!(read_answer(&json!({"error": "timeout", "timed_out": true})), Err(Closed::Failed("timeout".into())));
        assert_eq!(read_answer(&json!({})), Err(Closed::Failed("the browser gave no answer".into())));
    }

    #[test]
    fn a_page_is_cut_at_a_whole_character() {
        let long = "é".repeat(MAX_BYTES);
        let kept = fit(&format!("a{long}"));
        assert!(kept.len() <= MAX_BYTES && kept.len() > MAX_BYTES - 4);
        assert_eq!(fit("short"), "short");
    }

    #[tokio::test]
    async fn without_a_window_the_answer_comes_at_once() {
        let start = std::time::Instant::now();
        assert_eq!(read("https://example.com/", "c1", Duration::from_secs(20)).await, Err(Closed::NoWindow));
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn private_addresses_and_other_ports_are_refused() {
        for (url, why) in [
            ("http://127.0.0.1/", "blocked address"),
            ("http://192.168.1.1/", "blocked address"),
            ("http://localhost/", "blocked host"),
            ("https://1.1.1.1:8443/", "blocked port"),
            ("https://me:pw@1.1.1.1/", "credentials in url"),
            ("file:///C:/x", "unsupported scheme"),
        ] {
            assert_eq!(refuse(url).as_deref(), Some(why), "{url}");
        }
        assert_eq!(refuse("https://1.1.1.1/"), None);
    }

    #[tokio::test]
    async fn three_at_once_and_a_gap_between_pages_of_a_site() {
        assert_eq!((MOST, GAP), (3, Duration::from_secs(2)));
        let gap = Duration::from_millis(400);
        let pace = Pace::new(gap);
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let work = || async {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            now.fetch_sub(1, Ordering::SeqCst);
        };
        let long = Duration::from_secs(30);
        let sites: Vec<String> = (0..7).map(|n| format!("s{n}.example")).collect();
        let done = futures_util::future::join_all(sites.iter().map(|s| pace.run(s, long, work))).await;
        assert!(done.iter().all(Option::is_some));
        assert_eq!(most.load(Ordering::SeqCst), MOST);
        let start = Instant::now();
        let at = || async { start.elapsed() };
        let (a, b, c) = tokio::join!(pace.run("x.example", long, at), pace.run("x.example", long, at), pace.run("y.example", long, at));
        assert!(a.unwrap() < gap && c.unwrap() < gap);
        assert!(b.unwrap() >= gap);
        // Its turn would come after the time it has.
        assert_eq!(pace.run("x.example", Duration::from_millis(1), at).await, None);
    }

    /// Five questions in one search ask one engine for five pages. In twentieths of the real
    /// times: a page every 2 s, 4 s for each, 15 s of waiting.
    #[tokio::test]
    async fn five_questions_all_get_their_turn_at_one_engine() {
        let pace = Pace::new(GAP / 20);
        let page = || tokio::time::sleep(Duration::from_millis(4000 / 20));
        let done = futures_util::future::join_all((0..5).map(|_| pace.run("engine.example", Duration::from_secs(15) / 20, page))).await;
        assert!(done.iter().all(Option::is_some));
    }

    #[test]
    fn the_log_holds_no_address() {
        let url = "https://www.bing.com/search?q=my+question".to_string();
        let all = [Closed::NoWindow, Closed::HumanCheck { url: url.clone() }, Closed::Login { url: url.clone() }, Closed::Failed(format!("timeout at {url} after 15 s"))];
        let said: Vec<String> = all.iter().map(Closed::log).collect();
        assert_eq!(said, ["no window of Ducky answered", "asks for a person", "wants a login", "timeout at after 15 s"]);
    }

    #[test]
    fn one_card_for_all_sites_and_one_question_for_each() {
        let check = |url: &str| Closed::HumanCheck { url: url.into() };
        let closed = [check("https://www.a.example/1"), check("https://a.example/2"), Closed::NoWindow, Closed::Login { url: "https://b.example/in".into() }];
        let card = needs_person("card-chat", &closed).unwrap();
        assert_eq!(card.as_array().map(Vec::len), Some(2));
        assert_eq!(card[0]["url"], "https://www.a.example/1");
        assert_eq!(card[0]["say"], "a.example wants to know that a person is there. Open it and click once, then I go on.");
        assert_eq!(card[1]["url"], "https://b.example/in");
        assert!(needs_person("card-chat", &closed).is_none(), "asked a moment ago");
        assert!(needs_person("another-chat", &closed).is_some());
        assert!(needs_person("card-chat", &[Closed::Failed("http 500".into())]).is_none());
        assert!(closed[0].why().contains("a.example") && closed[3].why().contains("never ask for a password"));
    }
}
