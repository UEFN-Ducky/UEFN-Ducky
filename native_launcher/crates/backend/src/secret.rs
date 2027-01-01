//! The launcher's local secret: what a call to Ducky's own local server carries, in a header
//! or as a websocket's protocol.

/// The launcher's local secret (`server::local_secret`, `<app data>/run/local_secret`),
/// read each time: a relaunch writes a new one. None before the launcher wrote it.
#[allow(clippy::disallowed_methods)] // one small file
pub fn local_secret() -> Option<String> {
    let text = std::fs::read_to_string(crate::app_data_dir().join("run").join("local_secret")).ok()?;
    Some(text.trim().to_string()).filter(|s| !s.is_empty())
}

/// `request` with the local secret's header (`api::router::SECRET_HEADER`), for a call to
/// Ducky's own local server. Never in the URL, where logs would keep it.
pub fn send_secret(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    with_secret(request, local_secret())
}

fn with_secret(request: reqwest::RequestBuilder, secret: Option<String>) -> reqwest::RequestBuilder {
    let value = secret.and_then(|s| reqwest::header::HeaderValue::from_str(&s).ok());
    match value {
        Some(mut value) => {
            // Sensitive: a request's Debug (a log line) prints it as "Sensitive".
            value.set_sensitive(true);
            request.header(crate::api::router::SECRET_HEADER, value)
        }
        None => request,
    }
}

/// From a websocket handshake's header `line`, the offered `ducky-secret.<hex>` protocol:
/// the 101 must echo it, or the browser drops the socket.
pub fn offered_secret_protocol(line: &str) -> Option<String> {
    let (name, value) = line.split_once(':')?;
    if !name.trim().eq_ignore_ascii_case("sec-websocket-protocol") {
        return None;
    }
    value.split(',').map(str::trim).find(|p| p.starts_with("ducky-secret.")).map(str::to_string)
}

/// A 101 `answer` with `protocol` echoed in it (none: as it was).
pub fn echo_protocol(answer: String, protocol: Option<&str>) -> String {
    match protocol {
        Some(p) => answer.replacen("\r\n\r\n", &format!("\r\nSec-WebSocket-Protocol: {p}\r\n\r\n"), 1),
        None => answer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_to_the_ui_port_carries_the_header() {
        let request = with_secret(reqwest::Client::new().get("http://127.0.0.1:4199/__remote/state"), Some("ab12".into())).build().unwrap();
        assert_eq!(request.headers()["x-ducky-local-secret"], "ab12");
        let bare = with_secret(reqwest::Client::new().get("http://127.0.0.1:4199/__remote/state"), None).build().unwrap();
        assert!(!bare.headers().contains_key("x-ducky-local-secret"));
    }

    #[test]
    fn the_secret_is_in_no_log_line_or_url() {
        let request = with_secret(reqwest::Client::new().post("http://127.0.0.1:4199/__remote/rtc_signal"), Some("ab12".into())).build().unwrap();
        assert!(!request.url().as_str().contains("ab12"));
        // reqwest's Debug of a request (what a log line would print) shows no header values.
        assert!(!format!("{request:?}").contains("ab12"));
    }

    #[test]
    fn a_websocket_endpoint_echoes_the_offered_secret_protocol() {
        assert_eq!(offered_secret_protocol("Sec-WebSocket-Protocol: chat, ducky-secret.ab12\r\n").as_deref(), Some("ducky-secret.ab12"));
        assert_eq!(offered_secret_protocol("Sec-WebSocket-Key: ducky-secret.x\r\n"), None);
        let answer = echo_protocol("HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: k\r\n\r\n".into(), Some("ducky-secret.ab12"));
        assert_eq!(answer, "HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: k\r\nSec-WebSocket-Protocol: ducky-secret.ab12\r\n\r\n");
        assert_eq!(echo_protocol("A\r\n\r\n".into(), None), "A\r\n\r\n");
    }
}
