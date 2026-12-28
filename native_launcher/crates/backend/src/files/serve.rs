//! The page's files that are not the UI build (`panel_httpd.py`'s GET routes): custom
//! duckies, generated media, chat attachments, workflow run files, tool captures, project
//! key art, project media and model folders, plugin panels with the shared UI kit, and the
//! person's sounds. Videos stream with `Range`, never read whole into memory.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use regex::{Regex, RegexBuilder};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::api::Api;
use crate::store::duckies::Who;
use crate::store::sealed_files::Files;
use crate::tools_web::text::unquote;

/// Every response of the page's server carries it (`panel_httpd` `end_headers`): `/ducky`
/// frames this PC from uefnducky.org.
const FRAME_ANCESTORS: &str = "frame-ancestors 'self' https://uefnducky.org https://*.uefnducky.org";
/// A plugin page: its own files only, no outside code (`webview.PLUGIN_UI_HTML_CSP`).
const PLUGIN_HTML_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self' data: blob:; font-src 'self' data:; media-src 'self' data: blob: https:; object-src 'none'; base-uri 'self'";
/// A motion scene: inline script only, nothing loaded from anywhere.
const MOTION_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; media-src data: blob:; font-src data:";
/// An open-ended range (`bytes=N-`, a browser's probe) gets at most this much.
const MAX_RANGE_CHUNK: u64 = 4 * 1024 * 1024;
const COPY_CHUNK: usize = 1024 * 1024;
const SOUND_EXTS: [&str; 5] = ["mp3", "wav", "ogg", "m4a", "webm"];
const PREFIXES: [&str; 10] =
    ["duckies/custom", "generated-images", "chat-attachments", "workflow-media", "tool-captures", "project-thumb", "project-media", "model-files", "plugin-ui", "user-sounds"];

fn ci(pattern: &str) -> Regex {
    RegexBuilder::new(pattern).case_insensitive(true).build().expect("route pattern")
}

static CUSTOM_DUCKY: LazyLock<Regex> = LazyLock::new(|| ci(r"^duckies/custom/([a-z0-9][a-z0-9_-]{0,63})\.png$"));
static GENERATED: LazyLock<Regex> = LazyLock::new(|| ci(r"^generated-images/([A-Za-z0-9._-]+\.(?:png|jpe?g|webp|mp4|webm|mov|mp3|wav|ogg|m4a|html))$"));
static CHAT_ATTACHMENT: LazyLock<Regex> = LazyLock::new(|| ci(r"^chat-attachments/([A-Za-z0-9._-]{1,80})/([A-Za-z0-9._-]+\.(?:png|jpe?g|webp|mp4|webm|mov|mkv))$"));
static WORKFLOW_MEDIA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^workflow-media/([0-9a-f]{32})/([A-Za-z0-9_-]+)/[^/]+$").expect("route pattern"));
static TOOL_CAPTURE: LazyLock<Regex> = LazyLock::new(|| ci(r"^tool-captures/([A-Za-z0-9._-]+\.(?:png|jpe?g|webp))$"));
/// Under the tool pictures' address, which the UI port, the signed links and a phone already
/// know: a site's icon beside a web search is one of them.
static SITE_ICON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^tool-captures/site-icon/([a-z0-9._-]{1,253})\.ico$").expect("route pattern"));
static PROJECT_THUMB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^project-thumb/([A-Za-z0-9_.-]+)$").expect("route pattern"));
static PROJECT_MEDIA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^project-media/(.+)$").expect("route pattern"));
static MODEL_FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^model-files/([^/]+)/(.+)$").expect("route pattern"));
static PLUGIN_KIT: LazyLock<Regex> = LazyLock::new(|| ci(r"^plugin-ui/_kit/([a-z0-9._-]+)$"));
static PLUGIN_UI: LazyLock<Regex> = LazyLock::new(|| ci(r"^plugin-ui/([a-z][a-z0-9_-]{0,63})/(.+)$"));
static PLUGIN_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").expect("route pattern"));
static USER_SOUND: LazyLock<Regex> = LazyLock::new(|| ci(r"^user-sounds/([^/\\]+)$"));

/// GET on each of [`PREFIXES`].
pub fn routes(api: Arc<Api>) -> Router {
    let mut routes = Router::new();
    for prefix in PREFIXES {
        routes = routes.route(&format!("/{prefix}/{{*rest}}"), get(serve));
    }
    routes.with_state(api)
}

/// One answer: status, headers, and the body (bytes, or a file range streamed).
struct Reply {
    status: StatusCode,
    headers: Vec<(HeaderName, String)>,
    body: Body,
}

impl Reply {
    fn new(status: StatusCode) -> Reply {
        Reply { status, headers: Vec::new(), body: Body::empty() }
    }

    fn header(mut self, name: HeaderName, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }

    fn bytes(mut self, data: Vec<u8>) -> Reply {
        self.headers.push((header::CONTENT_LENGTH, data.len().to_string()));
        self.body = Body::from(data);
        self
    }
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        let mut out = Response::new(self.body);
        *out.status_mut() = self.status;
        let headers = out.headers_mut();
        for (name, value) in self.headers {
            if let Ok(value) = value.parse() {
                headers.append(name, value);
            }
        }
        if let Ok(value) = FRAME_ANCESTORS.parse() {
            // Beside a page's own policy, as Python sent both: the browser enforces each.
            headers.append(header::CONTENT_SECURITY_POLICY, value);
        }
        out
    }
}

fn not_found() -> Reply {
    Reply::new(StatusCode::NOT_FOUND).bytes(b"not found".to_vec()).header(header::CONTENT_TYPE, "text/plain")
}

/// `send_plugin_ui_error`: with CORS, so a sandboxed panel's fetch sees the status.
fn plugin_error() -> Reply {
    Reply::new(StatusCode::NOT_FOUND).bytes(Vec::new()).header(header::CONTENT_TYPE, "text/plain").header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*").header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
}

fn mime(path: &Path) -> &'static str {
    crate::api::file_kinds::mime_for_path(&path.file_name().unwrap_or_default().to_string_lossy())
}

/// `content_etag`: a strong tag of the bytes (BLAKE2b, 12 bytes).
fn etag(data: &[u8]) -> String {
    use blake2::digest::{Update, VariableOutput};
    let mut hasher = blake2::Blake2bVar::new(12).expect("12 is a valid BLAKE2b size");
    hasher.update(data);
    let mut out = [0u8; 12];
    hasher.finalize_variable(&mut out).expect("12 bytes");
    format!("\"{}\"", out.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// `send_not_modified`: the request's If-None-Match already holds `tag`.
fn not_modified(headers: &HeaderMap, tag: &str, cors: bool) -> Option<Reply> {
    let asked = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let tags: Vec<&str> = asked.split(',').map(str::trim).filter(|t| !t.is_empty()).map(|t| t.strip_prefix("W/").unwrap_or(t)).collect();
    if tags.is_empty() || !(tags.contains(&tag) || tags.contains(&"*")) {
        return None;
    }
    let reply = Reply::new(StatusCode::NOT_MODIFIED).header(header::ETAG, tag);
    Some(if cors { reply.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*") } else { reply })
}

/// Bytes with their tag, or 304 when the browser has them.
fn tagged(headers: &HeaderMap, data: Vec<u8>, cors: bool) -> Reply {
    let tag = etag(&data);
    match not_modified(headers, &tag, cors) {
        Some(reply) => reply,
        None => Reply::new(StatusCode::OK).header(header::ETAG, tag).bytes(data),
    }
}

async fn read(path: &Path) -> Option<Vec<u8>> {
    tokio::fs::read(path).await.ok()
}

/// `_parse_range_header`: one `bytes=` range clamped to the file; `Ok(None)` serves it
/// whole, `Err` is unsatisfiable (416).
fn parse_range(range: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = range.filter(|_| size > 0).and_then(|r| r.strip_prefix("bytes=")) else { return Ok(None) };
    let spec = spec.split(',').next().unwrap_or_default().trim();
    let Some((start, end)) = spec.split_once('-') else { return Ok(None) };
    let number = |text: &str| text.trim().parse::<i128>().ok();
    let (start, end) = if start.is_empty() {
        let Some(suffix) = Some(end).filter(|e| !e.is_empty()).and_then(number) else { return Ok(None) };
        if suffix <= 0 {
            return Err(());
        }
        ((size as i128 - suffix).max(0), size as i128 - 1)
    } else {
        let Some(start) = number(start) else { return Ok(None) };
        let Some(end) = (if end.is_empty() { Some(size as i128 - 1) } else { number(end) }) else { return Ok(None) };
        (start, end)
    };
    if start < 0 || start >= size as i128 || end < start {
        return Err(());
    }
    Ok(Some((start as u64, end.min(size as i128 - 1) as u64)))
}

/// `_plan_file_range` + `_copy_file_range`: the file (or its range) streamed. `cap`: an
/// open-ended or suffix range gets at most [`MAX_RANGE_CHUNK`] (a probe never loads it all).
async fn file_range(path: &Path, headers: &HeaderMap, cap: bool) -> Option<Reply> {
    let size = tokio::fs::metadata(path).await.ok()?.len();
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, start, length, mut reply) = match parse_range(range, size) {
        Err(()) => return Some(Reply::new(StatusCode::RANGE_NOT_SATISFIABLE).header(header::CONTENT_RANGE, format!("bytes */{size}")).bytes(Vec::new())),
        Ok(None) => (StatusCode::OK, 0, size, Reply::new(StatusCode::OK)),
        Ok(Some((start, mut end))) => {
            let spec = range.unwrap_or_default().trim_start_matches("bytes=").split(',').next().unwrap_or_default().trim();
            if cap && (spec.ends_with('-') || spec.starts_with('-')) && end - start + 1 > MAX_RANGE_CHUNK {
                end = start + MAX_RANGE_CHUNK - 1;
            }
            (StatusCode::PARTIAL_CONTENT, start, end - start + 1, Reply::new(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")))
        }
    };
    let mut file = tokio::fs::File::open(path).await.ok()?;
    file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    reply.status = status;
    reply.headers.push((header::ACCEPT_RANGES, "bytes".into()));
    reply.headers.push((header::CONTENT_LENGTH, length.to_string()));
    let chunks = futures_util::stream::unfold(file.take(length), |mut rest| async move {
        let mut chunk = vec![0u8; COPY_CHUNK];
        match rest.read(&mut chunk).await {
            Ok(0) => None,
            Ok(n) => {
                chunk.truncate(n);
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(chunk)), rest))
            }
            Err(error) => Some((Err(error), rest)),
        }
    });
    reply.body = Body::from_stream(chunks);
    Some(reply)
}

/// `panel_httpd` `_signed_in_account_may_open`: a chat of another Ducky account on this
/// PC serves none of its files; a chat not saved yet is the current account's.
async fn may_open(api: &Api, conv_id: &str) -> bool {
    let Ok(store) = api.repos.store().await else { return false };
    let Ok(me) = crate::store::account::current(store).await else { return false };
    let Ok(chats) = api.repos.chats().await else { return false };
    match chats.conv_account(conv_id.to_string()).await {
        Ok(owner) => owner.is_none_or(|owner| owner == me.id),
        Err(_) => false,
    }
}

/// `_open_if_sealed`: after a sign-in the background pass may not have reached this chat
/// yet, so its sealed picture opens at the first look. Plain files ask nothing more.
async fn open_for_signed_in(api: &Api, path: &Path) {
    let sealed = {
        let path = path.to_path_buf();
        blocking(move || Ok(crate::store::sealed_file::is_sealed_file(&path))).await
    };
    if !matches!(sealed, Ok(true)) {
        return;
    }
    let (Ok(store), Ok(who)) = (api.repos.store().await, api.repos.who().await) else { return };
    open_sealed(&Files { store, root: api.repos.data_dir() }, path, &who).await;
}

/// A file that can't open (another account's, its key not here yet) is served as it is
/// on disk, as before.
async fn open_sealed(files: &Files<'_>, path: &Path, who: &Who) {
    let _ = files.open_if_sealed(path.to_path_buf(), who).await;
}

/// A sync resolver run off the async workers.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())?
}

async fn serve(State(api): State<Arc<Api>>, headers: HeaderMap, uri: Uri) -> Response {
    if !crate::api::router::may_read_files(&headers) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let raw_rel = uri.path().trim_start_matches('/').to_string();
    let rel = unquote(&raw_rel);
    answer(&api, &headers, &rel, &raw_rel).await.unwrap_or_else(not_found).into_response()
}

/// `do_GET` from its custom-ducky branch on, `None` for a 404.
async fn answer(api: &Arc<Api>, headers: &HeaderMap, rel: &str, raw_rel: &str) -> Option<Reply> {
    if let Some(found) = CUSTOM_DUCKY.captures(rel) {
        let path = api.repos.data_dir().join("duckies").join(format!("{}.png", found[1].to_lowercase()));
        let data = read(&path).await?;
        return Some(tagged(headers, data, false).header(header::CONTENT_TYPE, "image/png").header(header::CACHE_CONTROL, "no-cache"));
    }
    if let Some(found) = GENERATED.captures(rel) {
        let name = found[1].to_string();
        let path = blocking(move || crate::files::generated_media::resolve(&name)).await.ok()?;
        let data = read(&path).await?;
        let mut reply = tagged(headers, data, false).header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "private, max-age=3600");
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("html")) {
            reply = reply.header(header::CONTENT_SECURITY_POLICY, MOTION_CSP);
        }
        return Some(reply);
    }
    if let Some(found) = CHAT_ATTACHMENT.captures(rel) {
        let (conv, name) = (found[1].to_string(), found[2].to_string());
        let open = may_open(api, &conv).await;
        let path = blocking(move || crate::files::media::resolve_chat_attachment(&conv, &name, open)).await.ok()?;
        open_for_signed_in(api, &path).await;
        let reply = file_range(&path, headers, true).await?;
        return Some(reply.header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "private, max-age=3600"));
    }
    if let Some(found) = WORKFLOW_MEDIA.captures(rel) {
        // Plugin panels play originals of any size through these links: streamed with
        // Range, and readable by the sandboxed panel that captures their frames.
        let (sig, token, data_dir) = (found[1].to_string(), found[2].to_string(), api.repos.data_dir().to_path_buf());
        let path = blocking(move || crate::workflows::nodes::files::resolve_media(&data_dir, &sig, &token)).await.ok()?;
        let reply = file_range(&path, headers, true).await?;
        let kind = crate::workflows::nodes::files::content_type(&path);
        return Some(reply.header(header::CONTENT_TYPE, kind).header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*").header(header::CACHE_CONTROL, "private, max-age=3600"));
    }
    if let Some(found) = TOOL_CAPTURE.captures(rel) {
        let name = found[1].to_string();
        let path = blocking(move || crate::files::media::resolve_tool_capture(&name)).await.ok()?;
        let data = read(&path).await?;
        return Some(tagged(headers, data, false).header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "private, max-age=3600"));
    }
    if let Some(found) = SITE_ICON.captures(rel) {
        let Some(icon) = crate::files::site_icon::of(&found[1]).await else {
            return Some(Reply::new(StatusCode::NOT_FOUND).bytes(Vec::new()));
        };
        let reply = Reply::new(StatusCode::OK).header(header::CONTENT_TYPE, icon.kind).header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
        return Some(reply.header(header::CACHE_CONTROL, "private, max-age=86400").bytes(icon.data.clone()));
    }
    if let Some(found) = PROJECT_THUMB.captures(rel) {
        let slug = unquote(&found[1]);
        let thumb = crate::api::project_files::with_known(api, move |known| crate::sources::known::thumbnail_for_slug(known, &slug)).await.ok()?;
        let path = PathBuf::from(thumb);
        let data = read(&path).await.filter(|d| !d.is_empty())?;
        return Some(Reply::new(StatusCode::OK).header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "private, max-age=300").bytes(data));
    }
    if let Some(found) = PROJECT_MEDIA.captures(rel) {
        let token = found[1].to_string();
        let path = crate::api::project_files::with_resolver(api, move |resolve| crate::files::media::resolve_project_media(&token, resolve)).await.ok()?.ok()?;
        let reply = file_range(&path, headers, false).await?;
        return Some(reply.header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "no-cache"));
    }
    // On the raw path: a `quote(..., safe="")` folder token keeps its %2F as one segment.
    if let Some(found) = MODEL_FILES.captures(raw_rel) {
        let (dir, name) = (found[1].to_string(), found[2].to_string());
        let path = crate::api::project_files::with_resolver(api, move |resolve| crate::files::media::resolve_model_file(&dir, &name, resolve)).await.ok()?.ok()?;
        // Streamed (a 500 MB FBX), and same-origin only: the page's viewer is its one reader.
        let reply = file_range(&path, headers, false).await?;
        return Some(reply.header(header::CONTENT_TYPE, mime(&path)).header(header::CACHE_CONTROL, "no-cache"));
    }
    if rel.to_lowercase().starts_with("plugin-ui/") {
        return Some(plugin_ui(api, headers, rel).await);
    }
    if let Some(found) = USER_SOUND.captures(rel) {
        return user_sound(api, headers, &unquote(&found[1])).await;
    }
    None
}

/// `try_serve_plugin_ui`: the shared kit, or a file of an enabled plugin's folder. Its
/// HTML pages get the app's scrollbars, the error reporter and live presence first.
async fn plugin_ui(api: &Arc<Api>, headers: &HeaderMap, rel: &str) -> Reply {
    if let Some(found) = PLUGIN_KIT.captures(rel) {
        let (text, kind) = match found[1].to_lowercase().as_str() {
            "ducky.css" => (&KIT.css, "text/css; charset=utf-8"),
            "ducky.js" => (&KIT.js, "text/javascript; charset=utf-8"),
            _ => return plugin_error(),
        };
        return plugin_bytes(headers, text.as_bytes().to_vec(), kind);
    }
    let Some(found) = PLUGIN_UI.captures(rel) else { return not_found() };
    let id = found[1].trim().to_lowercase();
    let parts: Vec<String> = unquote(&found[2]).replace('\\', "/").split('/').filter(|p| !p.is_empty() && *p != ".").map(str::to_string).collect();
    if !PLUGIN_ID.is_match(&id) || parts.is_empty() || parts.iter().any(|p| p == "..") || !crate::api::port_more::plugin_on(api, &id).await {
        return plugin_error();
    }
    let root = api.repos.data_dir().join("uefn_plugins").join(&id);
    let inside = blocking(move || {
        let root = crate::files::paths::real_path(&root);
        let target = crate::files::paths::real_path(&parts.iter().fold(root.clone(), |at, part| at.join(part)));
        if target.starts_with(&root) && root.is_dir() && target.is_file() { Ok(target) } else { Err("not a plugin file".to_string()) }
    });
    let Ok(path) = inside.await else { return plugin_error() };
    let Some(mut data) = read(&path).await else { return plugin_error() };
    let kind = mime(&path);
    if kind.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("text/html") {
        data = with_panel_head(&data);
    }
    plugin_bytes(headers, data, kind)
}

fn plugin_bytes(headers: &HeaderMap, data: Vec<u8>, kind: &str) -> Reply {
    let tag = etag(&data);
    if let Some(reply) = not_modified(headers, &tag, true) {
        return reply;
    }
    let mut reply = Reply::new(StatusCode::OK)
        .header(header::CONTENT_TYPE, kind)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ETAG, tag)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .bytes(data);
    if kind.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("text/html") {
        reply.headers.push((header::CONTENT_SECURITY_POLICY, PLUGIN_HTML_CSP.into()));
    }
    reply
}

/// `try_serve_user_sound`: a sound file from Ducky's `sounds` folder.
async fn user_sound(api: &Arc<Api>, headers: &HeaderMap, name: &str) -> Option<Reply> {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.is_empty() || name.contains(['/', '\\']) || name.contains("..") || !SOUND_EXTS.contains(&ext.as_str()) {
        return None;
    }
    let (root, name) = (api.repos.data_dir().join("sounds"), name.to_string());
    let path = blocking(move || {
        let root = crate::files::paths::real_path(&root);
        let target = crate::files::paths::real_path(&root.join(&name));
        if target.starts_with(&root) && target.is_file() { Ok(target) } else { Err("not a sound".to_string()) }
    })
    .await
    .ok()?;
    let data = read(&path).await?;
    let tag = etag(&data);
    if let Some(reply) = not_modified(headers, &tag, true) {
        return Some(reply);
    }
    Some(
        Reply::new(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime(&path))
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::ETAG, tag)
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .bytes(data),
    )
}

/// The plugin UI kit (`plugin_host/ui_kit.py`): the plugin host keeps it as Python
/// strings, read here from the same file so the two never differ.
struct Kit {
    css: String,
    js: String,
    /// `PANEL_SCROLLBAR_STYLE + PANEL_ERROR_SCRIPT + LIVE_PRESENCE_SCRIPT`.
    head: String,
}

static KIT: LazyLock<Kit> = LazyLock::new(|| kit(include_str!("../../../../../ducky_app/backend/uefn_plugins/plugin_host/ui_kit.py")));

/// A Python string literal's body with its escapes undone (`\\`, `\n`, `\t`, quotes);
/// any other backslash stays, as Python keeps it.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(q @ ('"' | '\'')) => out.push(q),
            Some('\n') => {}
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn kit(source: &str) -> Kit {
    let source = source.replace("\r\n", "\n");
    let after = |marker: &str| source.split_once(marker).map(|(_, rest)| rest.to_string()).unwrap_or_default();
    let triple = |name: &str| unescape(after(&format!("\n{name} = \"\"\"\\\n")).split("\"\"\"").next().unwrap_or_default());
    let raw = |name: &str| after(&format!("\n{name} = r\"\"\"")).split("\"\"\"").next().unwrap_or_default().to_string();
    let joined = |name: &str| {
        let block = after(&format!("\n{name} = (\n"));
        let block = block.split("\n)").next().unwrap_or_default();
        block.lines().filter_map(|line| line.trim().strip_prefix('"')?.strip_suffix('"').map(unescape)).collect::<String>()
    };
    Kit {
        css: triple("CSS"),
        js: triple("JS"),
        head: format!("{}{}{}", joined("PANEL_SCROLLBAR_STYLE"), joined("PANEL_ERROR_SCRIPT"), raw("LIVE_PRESENCE_SCRIPT")),
    }
}

/// `with_panel_error_script`: [`Kit::head`] right after `<head>` (else `<html>`, else the
/// doctype, so the page never drops into quirks mode), before the plugin's own styles.
fn with_panel_head(html: &[u8]) -> Vec<u8> {
    static TAG: LazyLock<regex::bytes::Regex> =
        LazyLock::new(|| regex::bytes::RegexBuilder::new(r"<head\b[^>]*>|<html\b[^>]*>|<!doctype\b[^>]*>").case_insensitive(true).build().expect("tag pattern"));
    let window = &html[..html.len().min(8192)];
    let first = |tag: &[u8]| TAG.find_iter(window).find(|m| m.as_bytes()[..5].eq_ignore_ascii_case(tag)).map(|m| m.end());
    let cut = first(b"<head").or_else(|| first(b"<html")).or_else(|| first(b"<!doc")).unwrap_or(0);
    [&html[..cut], KIT.head.as_bytes(), &html[cut..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kit_reads_as_the_plugin_host_sends_it() {
        assert!(KIT.css.starts_with("/* Ducky plugin UI kit.") && KIT.css.ends_with("animation-play-state: paused; }\n"));
        assert!(KIT.css.contains(r#"content: "\2713";"#));
        assert!(KIT.js.contains("window.DuckyKit") && KIT.js.contains(r"/ducky\.js(\?.*)?$/"));
        assert!(KIT.head.starts_with("<style>:where(html:not([data-dk-own-scrollbars]))"));
        assert!(KIT.head.contains("method:'panel.error'") && KIT.head.ends_with("})();</script>"));
        assert!(KIT.head.contains(r#"replace(/["\\]/g, "\\$&")"#), "the presence script is raw");
    }

    #[test]
    fn the_head_goes_after_head_then_html_then_the_doctype() {
        let page = with_panel_head(b"<!DOCTYPE html><html lang=en><HEAD><title>x</title>");
        let at = page.windows(7).position(|w| w == b"<style>").unwrap();
        assert_eq!(&page[..at], b"<!DOCTYPE html><html lang=en><HEAD>");
        let bare = with_panel_head(b"<p>hi</p>");
        assert!(bare.starts_with(b"<style>") && bare.ends_with(b"<p>hi</p>"));
    }

    #[test]
    fn ranges_read_as_python_reads_them() {
        assert_eq!(parse_range(None, 100), Ok(None));
        assert_eq!(parse_range(Some("bytes=0-"), 100), Ok(Some((0, 99))));
        assert_eq!(parse_range(Some("bytes=10-20"), 100), Ok(Some((10, 20))));
        assert_eq!(parse_range(Some("bytes=-30"), 100), Ok(Some((70, 99))));
        assert_eq!(parse_range(Some("bytes=90-500"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=-0"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=x-"), 100), Ok(None));
        assert_eq!(parse_range(Some("items=0-1"), 100), Ok(None));
    }

    #[tokio::test]
    async fn a_range_request_streams_its_part() {
        let path = std::env::temp_dir().join(format!("ducky-serve-range-{}.bin", std::process::id()));
        std::fs::write(&path, vec![7u8; 100]).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=10-19".parse().unwrap());
        let reply = file_range(&path, &headers, false).await.unwrap();
        assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);
        assert!(reply.headers.iter().any(|(n, v)| *n == header::CONTENT_RANGE && v == "bytes 10-19/100"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_site_icon_has_its_own_address_and_a_capture_keeps_its() {
        assert_eq!(&SITE_ICON.captures("tool-captures/site-icon/www.epri.com.ico").unwrap()[1], "www.epri.com");
        for other in ["tool-captures/shot_1.png", "tool-captures/site-icon/a/b.com.ico", "tool-captures/site-icon/a.com:80.ico", "tool-captures/site-icon/.ico"] {
            assert!(!SITE_ICON.is_match(other), "{other}");
        }
        assert!(!TOOL_CAPTURE.is_match("tool-captures/site-icon/a.com.ico"));
    }

    #[test]
    fn model_files_stream_and_send_no_cors_header() {
        let source = include_str!("serve.rs");
        let code = &source[..source.find("\nmod tests {").unwrap()];
        let branch = &code[code.find("MODEL_FILES.captures(raw_rel)").unwrap()..code.find("starts_with(\"plugin-ui/\")").unwrap()];
        assert!(branch.contains("file_range(") && !branch.contains("ACCESS_CONTROL_ALLOW_ORIGIN"), "{branch}");
        assert!(code.contains("if !crate::api::router::may_read_files(&headers)"), "every file route checks its caller");
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn a_sealed_picture_of_the_signed_in_account_is_served_on_the_first_request() {
        const PICTURE: &[u8] = b"\x89PNG a picture";
        let dir = std::env::temp_dir().join(format!("ducky-serve-sealed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let store = crate::store::Store::open(&db).unwrap();
        let files = Files { store: &store, root: &dir };
        let alice = Who { id: "serve-sealed-alice".into(), entropy: b"alice".to_vec() };
        let bob = Who { id: "serve-sealed-bob".into(), entropy: b"bob".to_vec() };
        files.ensure_keypair(&alice).await.unwrap();
        files.ensure_keypair(&bob).await.unwrap();
        let (mine, other) = (dir.join("chat").join("mine.png"), dir.join("chat").join("other.png"));
        for (path, owner) in [(&mine, &alice), (&other, &bob)] {
            std::fs::write(path, PICTURE).unwrap();
            assert!(files.seal_file(path.clone(), owner.id.clone()).await.unwrap());
        }

        for (path, served) in [(&mine, true), (&other, false)] {
            open_sealed(&files, path, &alice).await;
            let reply = file_range(path, &HeaderMap::new(), true).await.unwrap();
            assert_eq!(reply.status, StatusCode::OK);
            let body = axum::body::to_bytes(reply.body, usize::MAX).await.unwrap();
            assert_eq!(body.as_ref() == PICTURE, served, "{}", path.display());
        }

        let source = include_str!("serve.rs");
        let code = &source[..source.find("\nmod tests {").unwrap()];
        let branch = &code[code.find("CHAT_ATTACHMENT.captures(rel)").unwrap()..code.find("WORKFLOW_MEDIA.captures(rel)").unwrap()];
        let (opens, streams) = (branch.find("open_for_signed_in(api, &path).await"), branch.find("file_range("));
        assert!(opens.is_some() && opens < streams, "the attachment opens before it streams: {branch}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tag_is_quoted_hex_and_matches_if_none_match() {
        let tag = etag(b"abc");
        assert_eq!(tag.len(), 26);
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, format!("W/{tag}, \"x\"").parse().unwrap());
        assert!(not_modified(&headers, &tag, false).is_some());
        assert!(not_modified(&HeaderMap::new(), &tag, false).is_none());
    }
}
