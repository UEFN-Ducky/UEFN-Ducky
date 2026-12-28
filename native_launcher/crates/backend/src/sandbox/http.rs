//! Ducky's calls into a sandbox program's own web API, through the relay (S3.7).
//!
//! With the sandbox's loopback closed a port is only reachable through its forward
//! ([`super::relay::reach`]); the request still names the app's own port in `Host`, so a dev
//! server that checks it (Vite) answers. [`open_ports`] gives the port to open from outside
//! for each listening port (the same number when the loopback is open): the Apps rows, the
//! dropdown and the Browser open that one.

use std::future::Future;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::{fail, relay, HTTP_MAX};

/// `http://127.0.0.1:<open>/<path>` and the `Host` the app expects (`127.0.0.1:<port>`).
pub fn target(port: u16, open: u16, path: &str) -> (String, String) {
    (format!("http://127.0.0.1:{open}/{}", path.trim_start_matches('/')), format!("127.0.0.1:{port}"))
}

/// An MCP `url` on a sandbox port, pointed at its open port: (url, Host). The MCP owner sends
/// `Host` with each request.
pub async fn reach_url(conv_id: &str, url: &str) -> Result<(String, String), String> {
    reach_url_by(url, |port| relay::reach(conv_id, port)).await
}

/// [`reach_url`] with the way in passed: the tests stand in for the walls.
pub async fn reach_url_by<F, Fut>(url: &str, reach: F) -> Result<(String, String), String>
where
    F: FnOnce(u16) -> Fut,
    Fut: Future<Output = Result<u16, String>>,
{
    let mut parsed = reqwest::Url::parse(url).map_err(|e| format!("not a url: {e}"))?;
    let port = parsed.port_or_known_default().unwrap_or(0);
    let open = reach(port).await?;
    parsed.set_port(Some(open)).map_err(|()| "url can't take a port".to_string())?;
    Ok((parsed.to_string(), format!("127.0.0.1:{port}")))
}

/// For each listening port, the port to open from outside; a port with no way in is left out.
pub async fn open_ports(conv_id: &str, ports: &[u16]) -> Vec<u16> {
    open_ports_by(ports, |port| relay::reach(conv_id, port)).await
}

/// [`open_ports`] with the way in passed: a port `reach` refuses is never named open.
pub async fn open_ports_by<F, Fut>(ports: &[u16], reach: F) -> Vec<u16>
where
    F: Fn(u16) -> Fut,
    Fut: Future<Output = Result<u16, String>>,
{
    let mut open = Vec::new();
    for port in ports {
        if let Ok(p) = reach(*port).await {
            open.push(p);
        }
    }
    open
}

/// A program row with `open_ports` (`programs::row` / `apps` call this).
pub fn with_open_ports(mut row: Value, open: &[u16]) -> Value {
    row["open_ports"] = json!(open);
    row
}

/// Call a sandbox program's own local web API (only ports its sandbox owns).
#[allow(clippy::too_many_arguments)]
pub async fn http(conv_id: &str, port: i64, method: &str, path: &str, body: Option<&Value>, headers: &Map<String, Value>, timeout_s: f64) -> Value {
    let Ok(port) = u16::try_from(port) else {
        return fail(format!("Port {port} isn't one this chat's sandbox programs use."));
    };
    let before = relay::refused(conv_id, port);
    match relay::reach(conv_id, port).await {
        Ok(open) => {
            let out = request(port, open, method, path, body, headers, timeout_s).await;
            name_the_cap(out, relay::refused(conv_id, port) > before)
        }
        Err(why) => fail(with_way_in(port, why)),
    }
}

/// The way in to a container's port, said where the asked port has none: a container listens on
/// its own network, so its own port number never answers here.
const CONTAINER_PORT: &str = "For a container's port, call sandbox_publish (or sandbox_k8s_port for a cluster's service) and use the pc_port it answers.";

fn with_way_in(port: u16, why: String) -> String {
    if why.starts_with(relay::NO_RELAY_YET) || why == relay::not_owned(port) { format!("{why} {CONTAINER_PORT}") } else { why }
}

/// A call that failed while its forward refused connections met the cap (S3.12): say so.
/// ponytail: a refusal by another caller at the same moment is named too; it is the same flood.
fn name_the_cap(out: Value, refused_meanwhile: bool) -> Value {
    let failed = out["ok"] == false && out.get("status").is_none();
    if failed && refused_meanwhile {
        fail(relay::AT_CAP)
    } else {
        out
    }
}

/// The request itself, to `open`, naming `port` in `Host`.
#[allow(clippy::too_many_arguments)]
async fn request(port: u16, open: u16, method: &str, path: &str, body: Option<&Value>, headers: &Map<String, Value>, timeout_s: f64) -> Value {
    let (url, host) = target(port, open, path);
    let verb = if method.is_empty() { "GET".to_string() } else { method.to_uppercase() };
    let verb = reqwest::Method::from_bytes(verb.as_bytes()).unwrap_or(reqwest::Method::GET);
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs_f64(timeout_s.clamp(1.0, 300.0))).build();
    let Ok(client) = client else { return fail("no HTTP client") };
    let mut request = client.request(verb, &url).header("Host", host);
    let mut typed = false;
    for (key, value) in headers {
        typed |= key.eq_ignore_ascii_case("content-type");
        request = request.header(key.as_str(), value.as_str().map_or_else(|| value.to_string(), str::to_string));
    }
    match body {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => request = request.body(text.clone()),
        Some(other) => request = request.body(other.to_string()),
    }
    if body.is_some_and(|body| !body.is_null()) && !typed {
        request = request.header("Content-Type", "application/json");
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => return fail(format!("Nothing answered on port {port}: {error}")),
    };
    let (status, ctype) = (response.status().as_u16(), response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string());
    let mut raw = Vec::new();
    while raw.len() <= HTTP_MAX {
        match response.chunk().await {
            Ok(Some(chunk)) => raw.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return fail(format!("The program on port {port} answered HTTP {status}, but {}", crate::mcp::unreadable(&error))),
        }
    }
    let truncated = raw.len() > HTTP_MAX;
    raw.truncate(HTTP_MAX);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let parsed = if ctype.contains("json") { serde_json::from_str::<Value>(&text).unwrap_or(Value::Null) } else { Value::Null };
    let mut out = json!({"ok": status < 400, "status": status, "content_type": ctype, "truncated": truncated, "json": parsed});
    if out["json"].is_null() {
        out["text"] = json!(text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A sandbox web app: answers each request with the `Host` it was sent.
    async fn host_echo() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let host = head.lines().find_map(|l| l.strip_prefix("host: ").or_else(|| l.strip_prefix("Host: "))).unwrap_or("").to_string();
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{host}", host.len());
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn an_owned_port_is_reached_through_its_forward_when_loopback_is_closed() {
        let app = host_echo().await;
        let relays = relay::Relays::new(relay::IDLE);
        let open = relays.open("chat", app, &[i64::from(app)], relay::tests::straight()).await.unwrap();
        assert_ne!(open, app);
        let out = request(app, open, "", "/", None, &Map::new(), 5.0).await;
        assert_eq!(out["status"], 200, "{out}");
        assert_eq!(out["text"], format!("127.0.0.1:{app}"), "Host names the app's own port, not the forward's");
    }

    #[tokio::test]
    async fn with_open_loopback_the_port_is_reached_directly() {
        let app = host_echo().await;
        assert_eq!(target(app, app, "/api"), (format!("http://127.0.0.1:{app}/api"), format!("127.0.0.1:{app}")));
        let out = request(app, app, "GET", "x", None, &Map::new(), 5.0).await;
        assert_eq!(out["text"], format!("127.0.0.1:{app}"), "{out}");
    }

    #[tokio::test]
    async fn a_damaged_answer_is_not_nothing_answered() {
        let app = host_echo().await;
        let open = crate::mcp::antivirus_stand_in::before(([127, 0, 0, 1], app).into()).await.port();
        let out = request(app, open, "GET", "/", None, &Map::new(), 5.0).await;
        let said = out["error"].as_str().unwrap();
        assert!(said.contains("answered HTTP 200") && said.contains("arrived damaged") && !said.contains("Nothing answered"), "{said}");
    }

    #[tokio::test]
    async fn http_names_the_cap_when_it_meets_it() {
        let app = host_echo().await;
        let relays = relay::Relays::with_caps(relay::IDLE, 0, 0);
        let open = relays.open("chat", app, &[i64::from(app)], relay::tests::straight()).await.unwrap();
        let out = request(app, open, "GET", "/", None, &Map::new(), 5.0).await;
        assert_eq!(relays.refused("chat", app), 1, "the forward closed it at the cap: {out}");
        assert_eq!(name_the_cap(out, true)["error"], relay::AT_CAP);
        let answered = json!({"ok": false, "status": 500});
        assert_eq!(name_the_cap(answered.clone(), true), answered, "an app's own error stays");
        let down = fail("Nothing answered on port 1: x");
        assert_eq!(name_the_cap(down.clone(), false), down, "no refusal: not the cap");
    }

    #[test]
    fn a_port_with_no_way_in_says_how_a_containers_port_is_reached() {
        for why in [relay::NO_NATIVE_RELAY.to_string(), relay::not_owned(80)] {
            let said = with_way_in(80, why.clone());
            assert!(said.starts_with(&why) && said.contains("sandbox_publish") && said.contains("pc_port"), "{said}");
        }
        assert_eq!(with_way_in(80, relay::AT_CAP.into()), relay::AT_CAP, "another reason stays as it is");
    }

    #[test]
    fn a_row_names_the_port_to_open() {
        let row = with_open_ports(json!({"name": "vite", "ports": {"PORT": 5173}}), &[61544]);
        assert_eq!(row["open_ports"], json!([61544]));
        assert_eq!(row["ports"]["PORT"], 5173, "the app's own port stays");
        assert_eq!(with_open_ports(json!({}), &[])["open_ports"], json!([]));
    }

    #[tokio::test]
    async fn a_walled_port_is_left_out_of_open_ports() {
        let open = open_ports_by(&[5173, 8080], |port| async move { if port == 5173 { Ok(61544) } else { Err(relay::NO_NATIVE_RELAY.to_string()) } }).await;
        assert_eq!(open, vec![61544]);
    }

    #[tokio::test]
    async fn a_url_is_pointed_at_its_forward_and_keeps_the_apps_host() {
        let (url, host) = reach_url_by("http://127.0.0.1:5173/mcp", |port| async move { if port == 5173 { Ok(61544) } else { Err("wrong port".into()) } }).await.unwrap();
        assert_eq!((url.as_str(), host.as_str()), ("http://127.0.0.1:61544/mcp", "127.0.0.1:5173"));
        let refused = reach_url_by("http://127.0.0.1:5173/mcp", |_| async { Err::<u16, _>(relay::NO_NATIVE_RELAY.to_string()) }).await;
        assert_eq!(refused, Err(relay::NO_NATIVE_RELAY.to_string()), "the fix, not a bare connect error");
    }
}
