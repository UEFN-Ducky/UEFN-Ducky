//! `web_video` (`web_video.py`): a YouTube video's details, chapters and timestamped
//! transcript, read through YouTube's own app API (no browser).
//!
//! ponytail: frames (`frames=` / `overview=`), audio transcription (`transcribe=true` with
//! no captions) and videos attached in a chat need ffmpeg, the chat's attachments folder
//! and the transcription key; they still run in Python's `web_video` and are refused here.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::net;
use super::text::{cut, fence, query_value, quote, sanitize, split};
use super::Ctx;
use crate::store::pyjson::{float, pystr, truthy};

const HOSTS: [&str; 4] = ["youtube.com", "youtu.be", "googlevideo.com", "ytimg.com"];
const MAX_VIDEOS: u32 = 6;
const MAX_DESCRIPTION: usize = 3_000;
const MAX_FRAMES: usize = 24;
const VIDEO_SUFFIXES: [&str; 7] = [".mp4", ".mov", ".webm", ".mkv", ".avi", ".m4v", ".wmv"];
pub const NOT_HERE: &str = "Frames, audio transcripts and attached videos aren't read by this web_video yet.";
const NEXT_WATCH: &str = "Now look at it: web_video(url, overview=12) saves a contact sheet of 12 evenly spaced frames; web_video(url, frames=[seconds, ...]) saves frames at the moments the transcript points at something on screen (code, numbers, names, charts, a repo). Open every returned path with view_image. Write down each name, repo, PR number, version and setting you see, then find the real code with web_github(action='search', query='\"<exact name>\"').";

/// YouTube's own apps: (client id, client, user agent). Their caption addresses need no browser token.
fn clients() -> [(&'static str, Value, &'static str); 2] {
    [
        (
            "3",
            json!({"clientName": "ANDROID", "clientVersion": "20.10.38", "androidSdkVersion": 30, "osName": "Android", "osVersion": "11"}),
            "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip",
        ),
        (
            "5",
            json!({"clientName": "IOS", "clientVersion": "20.10.4", "deviceMake": "Apple", "deviceModel": "iPhone16,2", "osName": "iPhone", "osVersion": "18.3.2.22D82"}),
            "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        ),
    ]
}

static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{11}$").expect("video ids"));
static API_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""INNERTUBE_API_KEY":"([^"]+)""#).expect("api key"));
static VISITOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""VISITOR_DATA":"([^"]+)""#).expect("visitor"));
static FMT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&fmt=[^&]*").expect("fmt"));

#[derive(Default)]
pub struct Ask {
    pub url: String,
    pub frames: Vec<Value>,
    pub overview: i64,
    pub lang: String,
    pub transcribe: bool,
}

/// `video_id`: the 11-character id in a watch / shorts / live / embed / youtu.be link, or "".
pub fn video_id(url: &str) -> String {
    let mut raw = url.trim().to_string();
    if ID.is_match(&raw) {
        return raw;
    }
    let first = raw.split('/').next().unwrap_or_default().to_lowercase();
    let first = first.trim_end_matches('.');
    if !raw.contains("://") && (first.ends_with("youtube.com") || first.ends_with("youtu.be")) {
        raw = format!("https://{raw}");
    }
    let parts = split(&raw);
    if parts.scheme != "http" && parts.scheme != "https" {
        return String::new();
    }
    let host = parts.hostname().trim_end_matches('.').to_string();
    let segs: Vec<&str> = parts.path.split('/').filter(|s| !s.is_empty()).collect();
    let found = if host == "youtu.be" || host.ends_with(".youtu.be") {
        segs.first().map(|s| s.to_string()).unwrap_or_default()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        if segs.len() > 1 && ["shorts", "live", "embed", "v", "e"].contains(&segs[0]) {
            segs[1].to_string()
        } else {
            query_value(&parts.query, "v")
        }
    } else {
        String::new()
    };
    if ID.is_match(&found) {
        found
    } else {
        String::new()
    }
}

/// `parse_time`: seconds from 75, 75.5, "75", "1:15", "0:01:15" or "75s".
pub fn parse_time(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0),
        other => {
            let text = if other.is_null() { String::new() } else { pystr(other) };
            let text = text.trim().to_lowercase();
            let text = text.trim_end_matches('s');
            if text.is_empty() {
                return None;
            }
            let out = if text.contains(':') {
                let mut total = 0.0;
                for part in text.split(':') {
                    total = total * 60.0 + part.trim().parse::<f64>().ok()?;
                }
                total
            } else {
                text.parse::<f64>().ok()?
            };
            (out.is_finite() && out >= 0.0).then_some(out)
        }
    }
}

/// `clock`: m:ss, or h:mm:ss.
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    let (h, rest) = (s / 3600, s % 3600);
    let (m, sec) = (rest / 60, rest % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// `json_after`: the JSON object assigned right after `marker` in a page script.
pub fn json_after(page: &str, marker: &str) -> Option<Map<String, Value>> {
    let mut from = 0;
    while let Some(at) = page[from..].find(marker).map(|i| from + i) {
        let after = at + marker.len();
        if let Some(brace) = page[after..].find('{').map(|i| after + i) {
            if brace - after < 8 {
                if let Some(Ok(Value::Object(obj))) = serde_json::Deserializer::from_str(&page[brace..]).into_iter::<Value>().next() {
                    return Some(obj);
                }
            }
        }
        from = at + page[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn text_of(node: &Value) -> String {
    match node {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            if let Some(Value::String(s)) = o.get("simpleText") {
                return s.clone();
            }
            o.get("runs").and_then(Value::as_array).map(|runs| runs.iter().filter(|r| r.is_object()).map(|r| crate::tools::core::arg_str(r, "text")).collect()).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// `chapters_from`: chapter markers from the watch page's `ytInitialData`.
pub fn chapters_from(initial: &Value) -> Vec<Value> {
    let mut found: Vec<(f64, Value)> = Vec::new();
    let mut seen: HashSet<(i64, String)> = HashSet::new();
    let mut stack: Vec<&Value> = vec![initial];
    let mut steps = 0;
    while let Some(node) = stack.pop() {
        steps += 1;
        if steps > 200_000 {
            break;
        }
        match node {
            Value::Object(o) => {
                if let Some(ch) = o.get("chapterRenderer").filter(|c| c.is_object()) {
                    let title = sanitize(&text_of(&ch["title"]));
                    if let (false, Some(ms)) = (title.is_empty(), ch.get("timeRangeStartMillis").filter(|v| v.is_number()).and_then(Value::as_f64)) {
                        if seen.insert((ms as i64, title.clone())) {
                            let t = round1(ms / 1000.0);
                            found.push((t, json!({"t": t, "time": clock(ms / 1000.0), "title": cut(&title, 200)})));
                        }
                    }
                }
                stack.extend(o.values());
            }
            Value::Array(a) => stack.extend(a.iter()),
            _ => {}
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, c)| c).collect()
}

/// `pick_caption`: (track, translate to). The creator's captions beat auto ones; English by default.
pub fn pick_caption(tracks: &[Value], lang: &str) -> (Option<Value>, String) {
    let rows: Vec<&Value> = tracks.iter().filter(|t| t.is_object() && truthy(&t["baseUrl"])).collect();
    if rows.is_empty() {
        return (None, String::new());
    }
    let manual: Vec<&Value> = rows.iter().copied().filter(|t| t["kind"] != "asr").collect();
    let auto: Vec<&Value> = rows.iter().copied().filter(|t| t["kind"] == "asr").collect();
    let find = |pool: &[&Value], code: &str| -> Option<Value> {
        let code = code.to_lowercase();
        let base = code.split('-').next().unwrap_or_default().to_string();
        pool.iter().find(|t| {
            let got = crate::tools::core::arg_str(t, "languageCode").to_lowercase();
            got == code || got.split('-').next().unwrap_or_default() == base
        }).map(|t| (*t).clone())
    };
    let want = lang.trim().to_lowercase();
    for pool in [&manual, &auto] {
        if let Some(hit) = find(pool, if want.is_empty() { "en" } else { &want }) {
            return (Some(hit), String::new());
        }
    }
    if !want.is_empty() {
        if let Some(src) = manual.iter().chain(auto.iter()).find(|t| truthy(&t["isTranslatable"])) {
            return (Some((*src).clone()), want);
        }
    }
    (Some((*manual.first().or(auto.first()).expect("a track")).clone()), String::new())
}

/// `transcript_lines`: json3 caption events as sentence-sized lines with their start.
pub fn transcript_lines(data: &Value) -> Vec<(f64, String)> {
    let mut pieces = Vec::new();
    for ev in data["events"].as_array().into_iter().flatten() {
        if !ev.is_object() || !truthy(&ev["segs"]) {
            continue;
        }
        let joined: String = ev["segs"].as_array().into_iter().flatten().filter(|s| s.is_object()).map(|s| crate::tools::core::arg_str(s, "utf8")).collect();
        let text = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            let start = if truthy(&ev["tStartMs"]) { float(&ev["tStartMs"]).unwrap_or(0.0) } else { 0.0 };
            pieces.push((start / 1000.0, text));
        }
    }
    let mut lines = Vec::new();
    let (mut start, mut buf) = (0.0, String::new());
    for (t, text) in pieces {
        if buf.is_empty() {
            start = t;
        }
        buf = format!("{buf} {text}").trim().to_string();
        let n = buf.chars().count();
        if (n >= 160 && buf.ends_with(['.', '?', '!'])) || n >= 320 {
            lines.push((start, std::mem::take(&mut buf)));
        }
    }
    if !buf.is_empty() {
        lines.push((start, buf));
    }
    lines
}

struct Found {
    player: Value,
    ua: String,
    page_player: Value,
    initial: Value,
}

async fn watch_page(vid: &str) -> String {
    let headers = [("Accept", "text/html".to_string()), ("Cookie", "SOCS=CAI; CONSENT=YES+cb".to_string())];
    match net::request(&format!("https://www.youtube.com/watch?v={vid}&hl=en&gl=US"), &HOSTS, "GET", None, &headers, 6_000_000, 20.0).await {
        Ok(resp) if resp.status == 200 => String::from_utf8_lossy(&resp.body).into_owned(),
        _ => String::new(),
    }
}

/// `_player`: (player response, the answering client's user agent).
async fn player(vid: &str, key: &str, visitor: &str) -> Result<(Value, String), String> {
    let mut reasons: Vec<String> = Vec::new();
    for (client_id, client, ua) in clients() {
        let mut client = client;
        client["hl"] = json!("en");
        client["gl"] = json!("US");
        let version = pystr(&client["clientVersion"]);
        let body = json!({"context": {"client": client}, "videoId": vid, "contentCheckOk": true, "racyCheckOk": true});
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            ("User-Agent", ua.to_string()),
            ("Origin", "https://www.youtube.com".to_string()),
            ("X-YouTube-Client-Name", client_id.to_string()),
            ("X-YouTube-Client-Version", version),
        ];
        if !visitor.is_empty() {
            headers.push(("X-Goog-Visitor-Id", visitor.to_string()));
        }
        let url = format!("https://www.youtube.com/youtubei/v1/player?prettyPrint=false{}", if key.is_empty() { String::new() } else { format!("&key={}", quote(key)) });
        let resp = match net::request(&url, &HOSTS, "POST", Some(body.to_string().into_bytes()), &headers, 8_000_000, 20.0).await {
            Ok(resp) => resp,
            Err(e) => {
                reasons.push(e);
                continue;
            }
        };
        let data: Value = if resp.status == 200 {
            match serde_json::from_slice(&resp.body) {
                Ok(data) => data,
                Err(e) => {
                    reasons.push(e.to_string());
                    continue;
                }
            }
        } else {
            json!({})
        };
        let status = if data["playabilityStatus"].is_object() { data["playabilityStatus"].clone() } else { json!({}) };
        if status["status"] == "OK" {
            return Ok((data, ua.to_string()));
        }
        let reason = [&status["reason"], &status["status"]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| format!("http {}", resp.status));
        reasons.push(reason);
    }
    let reason = reasons.into_iter().find(|r| !r.is_empty()).unwrap_or_else(|| "no answer".into());
    let low = reason.to_lowercase();
    if low.contains("sign in") || low.contains("bot") {
        return Err(format!("YouTube won't share this video without signing in ({reason}). It may be age-limited. Open it in the Browser tab (browser_open) and ask the person to look."));
    }
    Err(format!("YouTube didn't play this video: {reason}"))
}

async fn lookup(vid: &str) -> Result<Found, String> {
    let page = watch_page(vid).await;
    let grab = |re: &Regex| re.captures(&page).map(|c| c[1].to_string()).unwrap_or_default();
    let (key, visitor) = (grab(&API_KEY), grab(&VISITOR));
    let (player, ua) = player(vid, &key, &visitor).await?;
    let page_player = json_after(&page, "ytInitialPlayerResponse = ").map(Value::Object).unwrap_or(json!({}));
    let initial = json_after(&page, "ytInitialData = ").map(Value::Object).unwrap_or(json!({}));
    Ok(Found { player, ua, page_player, initial })
}

/// `vd.get(k) or page_vd.get(k)` as text.
fn either(a: &Value, b: &Value, key: &str) -> String {
    [&a[key], &b[key]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn details(found: &Found, vid: &str) -> Map<String, Value> {
    let vd = if found.player["videoDetails"].is_object() { found.player["videoDetails"].clone() } else { json!({}) };
    let page_vd = if truthy(&found.page_player["videoDetails"]) { found.page_player["videoDetails"].clone() } else { json!({}) };
    let micro_root = [&found.page_player["microformat"], &found.player["microformat"]].into_iter().find(|v| truthy(v)).cloned().unwrap_or(json!({}));
    let micro = if truthy(&micro_root["playerMicroformatRenderer"]) { micro_root["playerMicroformatRenderer"].clone() } else { json!({}) };
    let length_raw = [&vd["lengthSeconds"], &page_vd["lengthSeconds"]].into_iter().find(|v| truthy(v)).cloned().unwrap_or(Value::Null);
    let length = parse_time(&length_raw).filter(|l| *l != 0.0).unwrap_or(0.0);
    let description = sanitize(&either(&vd, &page_vd, "shortDescription"));
    let published = [&micro["publishDate"], &micro["uploadDate"]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default();
    let keywords: Vec<Value> = vd["keywords"].as_array().into_iter().flatten().take(15).map(|k| json!(cut(&sanitize(&pystr(k)), 60))).collect();
    let fields = json!({
        "video_id": vid,
        "url": format!("https://www.youtube.com/watch?v={vid}"),
        "title": cut(&sanitize(&either(&vd, &page_vd, "title")), 300),
        "channel": cut(&sanitize(&either(&vd, &page_vd, "author")), 200),
        "channel_url": crate::tools::core::arg_str(&micro, "ownerProfileUrl"),
        "length_s": length,
        "length": clock(length),
        "published": cut(&published, 10),
        "views": either(&vd, &page_vd, "viewCount"),
        "keywords": keywords,
        "description": cut(&description, MAX_DESCRIPTION),
        "chapters": chapters_from(&found.initial),
    });
    fields.as_object().cloned().unwrap_or_default()
}

/// `_captions`: (lines, caption info, every caption language).
async fn captions(found: &Found, lang: &str) -> (Vec<(f64, String)>, Map<String, Value>, Vec<String>) {
    let renderer = &found.player["captions"]["playerCaptionsTracklistRenderer"];
    let tracks: Vec<Value> = renderer["captionTracks"].as_array().into_iter().flatten().filter(|t| t.is_object()).cloned().collect();
    let mut codes: Vec<String> = tracks.iter().map(|t| crate::tools::core::arg_str(t, "languageCode")).filter(|c| !c.is_empty()).collect::<HashSet<_>>().into_iter().collect();
    codes.sort();
    let (track, translate_to) = pick_caption(&tracks, lang);
    let Some(track) = track else { return (Vec::new(), Map::new(), codes) };
    let mut url = format!("{}&fmt=json3", FMT.replace_all(&pystr(&track["baseUrl"]), ""));
    if !translate_to.is_empty() {
        url = format!("{url}&tlang={}", quote(&translate_to));
    }
    let data = match net::request(&url, &HOSTS, "GET", None, &[("User-Agent", found.ua.clone())], 8_000_000, 20.0).await {
        Ok(resp) if resp.status == 200 && !resp.body.is_empty() => serde_json::from_slice(&resp.body).unwrap_or(json!({})),
        _ => json!({}),
    };
    let lines = if data.is_object() { transcript_lines(&data) } else { Vec::new() };
    let code = crate::tools::core::arg_str(&track, "languageCode");
    let mut info = Map::new();
    info.insert("lang".into(), json!(if translate_to.is_empty() { code.clone() } else { translate_to.clone() }));
    info.insert("auto".into(), json!(track["kind"] == "asr"));
    if !translate_to.is_empty() {
        info.insert("translated_from".into(), json!(code));
    }
    (lines, info, codes)
}

async fn transcript_result(found: &Found, d: &Map<String, Value>, lang: &str, transcribe: bool) -> Value {
    let (lines, caption, codes) = captions(found, lang).await;
    if lines.is_empty() && transcribe {
        return json!({"ok": false, "error": NOT_HERE});
    }
    let body = lines.iter().map(|(t, text)| format!("[{}] {text}", clock(*t))).collect::<Vec<_>>().join("\n");
    let note = if lines.is_empty() { "This video has no captions. Call web_video(url, transcribe=true) to transcribe its audio (needs an OpenAI key), or read it from frames." } else { "" };
    let get = |k: &str| pystr(&d[k]);
    let mut head = vec![
        format!("Video: {}", get("title")),
        format!("Channel: {}", get("channel")),
        format!(
            "Length: {}{}{}",
            get("length"),
            if get("published").is_empty() { String::new() } else { format!(" · Published {}", get("published")) },
            if get("views").is_empty() { String::new() } else { format!(" · {} views", get("views")) }
        ),
    ];
    if !get("description").is_empty() {
        head.push("Description:".into());
        head.push(get("description"));
    }
    if let Some(chapters) = d["chapters"].as_array().filter(|c| !c.is_empty()) {
        head.push("Chapters:".into());
        head.extend(chapters.iter().map(|c| format!("[{}] {}", pystr(&c["time"]), pystr(&c["title"]))));
    }
    if !body.is_empty() {
        let mut kind = if truthy(&caption.get("auto").cloned().unwrap_or_default()) { "auto-generated captions".to_string() } else { "the creator's captions".to_string() };
        if let Some(from) = caption.get("translated_from").filter(|v| truthy(v)) {
            kind = format!("{kind}, translated from {}", pystr(from));
        }
        let lang = caption.get("lang").filter(|v| truthy(v)).map_or_else(|| "audio".to_string(), pystr);
        head.push(format!("Transcript ({lang}, {kind}):"));
        head.push(body.clone());
    }
    let excerpt = if !body.is_empty() {
        cut(&body.split_whitespace().collect::<Vec<_>>().join(" "), 300)
    } else {
        Some(cut(&get("description"), 300)).filter(|e| !e.is_empty()).unwrap_or_else(|| get("title"))
    };
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("kind".into(), json!("video"));
    for k in ["video_id", "url", "title", "channel", "channel_url", "length", "length_s", "published", "views", "chapters"] {
        out.insert(k.into(), d[k].clone());
    }
    out.insert("captions".into(), if caption.is_empty() { Value::Null } else { Value::Object(caption) });
    out.insert("caption_languages".into(), json!(codes));
    out.insert("transcript_lines".into(), json!(lines.len()));
    out.insert("excerpt".into(), json!(excerpt));
    out.insert("text".into(), json!(fence(&head.join("\n"))));
    out.insert("next".into(), json!(NEXT_WATCH));
    if !note.is_empty() {
        out.insert("note".into(), json!(note));
    }
    Value::Object(out)
}

/// A path the person attached rather than a link (what Python's `_attached_video` reads).
fn looks_attached(url: &str) -> bool {
    let raw = url.trim().trim_matches('"').to_lowercase();
    !raw.is_empty() && !raw.contains("://") && VIDEO_SUFFIXES.iter().any(|s| raw.ends_with(s))
}

/// `run_video`: details and the transcript.
pub async fn run_video(ask: &Ask, ctx: &mut Ctx, granted: bool) -> Value {
    if looks_attached(&ask.url) {
        return json!({"ok": false, "error": NOT_HERE});
    }
    let vid = video_id(&ask.url);
    if vid.is_empty() {
        return json!({"ok": false, "error": "Not a YouTube video link (watch, shorts, live, embed or youtu.be) or a video attached in this chat."});
    }
    if let Some(blocked) = super::permission_block(ctx, granted).await {
        return blocked;
    }
    let mut times = Vec::new();
    for raw in &ask.frames {
        match parse_time(raw) {
            Some(t) => times.push(t),
            None => return json!({"ok": false, "error": format!("{} is not a time. Use seconds (75) or m:ss (1:15).", crate::store::pyjson::repr(raw))}),
        }
    }
    if times.len() > MAX_FRAMES {
        return json!({"ok": false, "error": format!("At most {MAX_FRAMES} frames per call.")});
    }
    if let Some(limited) = ctx.charge("video", MAX_VIDEOS) {
        return json!({"ok": false, "error": limited});
    }
    let found = match lookup(&vid).await {
        Ok(found) => found,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let d = details(&found, &vid);
    if !times.is_empty() || ask.overview > 0 {
        return json!({"ok": false, "error": NOT_HERE});
    }
    transcript_result(&found, &d, &ask.lang, ask.transcribe).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_come_from_every_link_shape() {
        for url in ["dQw4w9WgXcQ", "https://youtu.be/dQw4w9WgXcQ?t=3", "youtube.com/watch?v=dQw4w9WgXcQ", "https://m.youtube.com/shorts/dQw4w9WgXcQ"] {
            assert_eq!(video_id(url), "dQw4w9WgXcQ", "{url}");
        }
        assert_eq!(video_id("https://example.com/watch?v=dQw4w9WgXcQ"), "");
    }

    #[test]
    fn times_read_as_python_reads_them() {
        assert_eq!(parse_time(&json!("1:15")), Some(75.0));
        assert_eq!(parse_time(&json!("75s")), Some(75.0));
        assert_eq!(parse_time(&json!(true)), None);
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn captions_join_into_sentences() {
        let long = "word ".repeat(40);
        let data = json!({"events": [{"tStartMs": 0, "segs": [{"utf8": long}]}, {"tStartMs": 2000, "segs": [{"utf8": "end."}]}, {"tStartMs": 4000, "segs": [{"utf8": "next"}]}]});
        let lines = transcript_lines(&data);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], (4.0, "next".to_string()));
    }
}
