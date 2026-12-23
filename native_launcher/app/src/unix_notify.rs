//! Desktop notifications on Linux and macOS (`notifications.linux_toast` and `mac_toast`).
//!
//! Linux: `org.freedesktop.Notifications` through `gdbus`, with an Open button and a click
//! on the body; `gdbus monitor` reports the click, with the activation token Wayland wants
//! before a window may take the focus. No notification server: nothing shows, nothing fails.
//!
//! macOS: `osascript`'s `display notification`, title and text passed as arguments, never as
//! script text, so no quote in them can break out. A click there only brings the app forward:
//! Notification Center reports clicks only to a signed bundle's own code (a
//! `UNUserNotificationCenter` delegate), which this launcher does not have yet.
//!
//! Every process runs on the notifier's own thread: the window's loop only hands a toast over.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tray::{Toast, ToastTarget};

pub const FDN: &str = "org.freedesktop.Notifications";
pub const FDN_PATH: &str = "/org/freedesktop/Notifications";
/// The sender's name and the `.desktop` entry the notification belongs to.
const APP_NAME: &str = "UEFN Ducky";
const APP_ID: &str = "uefn-ducky";
const TITLE_CHARS: usize = 120;
/// `gdbus_call`'s limit: a bus that hangs never holds the next notification for long.
const GDBUS_WAIT: Duration = Duration::from_secs(5);
/// An AppImage's own libraries would load into gdbus and break it (`open_files._clean_env`).
const APPIMAGE_ENV: [&str; 4] = ["LD_LIBRARY_PATH", "PYTHONHOME", "PYTHONPATH", "GDK_PIXBUF_MODULE_FILE"];

/// A notification the person clicked: what it was about, and (Linux) the click's activation token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Click {
    pub target: Option<ToastTarget>,
    pub token: Option<String>,
}

/// `open_files.gv_str`: a GVariant string literal.
pub fn gv_str(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The body is markup on most servers: `html.escape(text, quote=False)`.
fn markup_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn title_of(title: &str) -> String {
    let title = if title.trim().is_empty() { tray::DEFAULT_TITLE } else { title };
    title.chars().take(TITLE_CHARS).collect()
}

/// `gdbus`'s arguments for one notification (`linux_toast`).
pub fn notify_args(title: &str, text: &str) -> Vec<String> {
    let mut args: Vec<String> = ["call", "--session", "--dest", FDN, "--object-path", FDN_PATH, "--method"].map(String::from).to_vec();
    args.push(format!("{FDN}.Notify"));
    args.extend([
        gv_str(APP_NAME),
        "uint32 0".to_string(),
        gv_str(APP_ID),
        gv_str(&title_of(title)),
        gv_str(&markup_escape(text)),
        "['default', 'Open', 'open', 'Open']".to_string(),
        format!("{{'desktop-entry': <'{APP_ID}'>}}"),
        "int32 -1".to_string(),
    ]);
    args
}

/// `gdbus`'s arguments for watching the server's signals (`gdbus_monitor`).
pub fn monitor_args() -> Vec<String> {
    ["monitor", "--session", "--dest", FDN, "--object-path", FDN_PATH].map(String::from).to_vec()
}

/// The notification's id in `Notify`'s reply (`(uint32 42,)`).
pub fn notify_id(reply: &str) -> Option<u32> {
    let at = reply.find("uint32 ")? + "uint32 ".len();
    reply[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
}

/// `osascript`'s arguments (`_osascript_toast`).
pub fn osascript_args(title: &str, text: &str) -> Vec<String> {
    let mut args: Vec<String> = ["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"].map(String::from).to_vec();
    args.push(title_of(title));
    args.push(text.to_string());
    args
}

#[derive(Debug, PartialEq, Eq)]
enum Signal {
    Invoked(u32, String),
    Token(u32, String),
    Closed(u32),
}

/// One `gdbus monitor` line, as `notifications._SIGNAL` reads it.
fn parse_signal(line: &str) -> Option<Signal> {
    for name in ["ActionInvoked", "ActivationToken", "NotificationClosed"] {
        let marker = format!(".{name} (uint32 ");
        let Some(at) = line.find(&marker) else { continue };
        let rest = &line[at + marker.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let nid: u32 = digits.parse().ok()?;
        let arg = quoted_arg(&rest[digits.len()..]).unwrap_or_default();
        return Some(match name {
            "ActionInvoked" => Signal::Invoked(nid, arg),
            "ActivationToken" => Signal::Token(nid, arg),
            _ => Signal::Closed(nid),
        });
    }
    None
}

/// `, 'text'` right after the id, its escapes kept as gdbus printed them; None when it isn't
/// there or never closes.
fn quoted_arg(rest: &str) -> Option<String> {
    let body = rest.strip_prefix(", '")?;
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => return Some(out),
            '\\' => {
                out.push(c);
                out.push(chars.next()?);
            }
            c => out.push(c),
        }
    }
    None
}

/// Ducky's notifications still on screen, and the tokens their clicks came with
/// (`handle_linux_signal`).
#[derive(Default)]
pub struct Pending {
    clicks: HashMap<u32, Option<ToastTarget>>,
    tokens: HashMap<u32, String>,
}

impl Pending {
    pub fn shown(&mut self, nid: u32, target: Option<ToastTarget>) {
        self.clicks.insert(nid, target);
    }

    /// The click one monitor line means, once: another program's notification, a close
    /// without a click or any other line gives none.
    pub fn on_line(&mut self, line: &str) -> Option<Click> {
        let (invoked, nid, arg) = match parse_signal(line)? {
            // Sent just before ActionInvoked (spec 1.2).
            Signal::Token(nid, token) => {
                self.tokens.insert(nid, token);
                return None;
            }
            Signal::Invoked(nid, arg) => (true, nid, arg),
            Signal::Closed(nid) => (false, nid, String::new()),
        };
        let target = self.clicks.remove(&nid);
        let token = self.tokens.remove(&nid).filter(|token| !token.is_empty());
        let target = target.filter(|_| invoked && (arg == "open" || arg == "default"))?;
        Some(Click { target, token })
    }
}

type OnClick = Arc<dyn Fn(Click) + Send + Sync>;

/// Shows toasts on a thread of its own.
pub struct Notifier {
    tx: Sender<Toast>,
}

impl Notifier {
    /// `on_click` runs on the watcher's thread for each click on one of Ducky's notifications.
    pub fn start(on_click: impl Fn(Click) + Send + Sync + 'static) -> Notifier {
        let (tx, rx) = mpsc::channel::<Toast>();
        let shower = Shower { pending: Arc::default(), watching: Arc::default(), on_click: Arc::new(on_click) };
        // No thread: the toasts go nowhere, as with no notification server.
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || {
            for toast in rx {
                shower.show(&toast);
            }
        });
        Notifier { tx }
    }

    /// Never waits: the notifier's thread shows it.
    pub fn show(&self, toast: Toast) {
        let _ = self.tx.send(toast);
    }
}

struct Shower {
    pending: Arc<Mutex<Pending>>,
    watching: Arc<AtomicBool>,
    on_click: OnClick,
}

impl Shower {
    fn show(&self, toast: &Toast) {
        if cfg!(target_os = "macos") {
            let shown = command("osascript").args(osascript_args(&toast.title, &toast.message)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            if let Ok(mut child) = shown {
                let _ = child.wait();
            }
            return;
        }
        self.watch();
        let Some(reply) = output_within("gdbus", &notify_args(&toast.title, &toast.message), GDBUS_WAIT) else { return };
        if let Some(nid) = notify_id(&reply) {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).shown(nid, toast.target.clone());
        }
    }

    /// `gdbus monitor` once, before the first notification, so its click is never missed. It
    /// ends with the bus; the next notification starts it again.
    fn watch(&self) {
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        let started = command("gdbus").args(monitor_args()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        let Ok(mut child) = started else {
            return self.watching.store(false, Ordering::SeqCst);
        };
        let Some(out) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return self.watching.store(false, Ordering::SeqCst);
        };
        let (pending, watching, on_click) = (Arc::clone(&self.pending), Arc::clone(&self.watching), Arc::clone(&self.on_click));
        let _ = std::thread::Builder::new().name("notify-clicks".into()).spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let click = pending.lock().unwrap_or_else(|e| e.into_inner()).on_line(&line);
                if let Some(click) = click {
                    on_click(click);
                }
            }
            let _ = child.wait();
            watching.store(false, Ordering::SeqCst);
        });
    }
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    if std::env::var_os("APPIMAGE").is_some() {
        for name in APPIMAGE_ENV {
            command.env_remove(name);
        }
    }
    command
}

/// `program`'s output when it succeeds within `limit`; past it, it is stopped.
fn output_within(program: &str, args: &[String], limit: Duration) -> Option<String> {
    let mut child = command(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = out.read_to_string(&mut text);
        text
    });
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().ok()?;
                return status.success().then_some(text);
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "/org/freedesktop/Notifications: org.freedesktop.Notifications.";

    fn chat(id: &str) -> Option<ToastTarget> {
        Some(ToastTarget { kind: "chat".into(), id: id.into() })
    }

    #[test]
    fn gdbus_gets_the_title_and_text_as_gvariant_strings() {
        let args = notify_args("Chat \"Ünïcode\" it's\nnext", "a <b> & c\nd 'x' \\ e");
        assert_eq!(
            args,
            [
                "call",
                "--session",
                "--dest",
                "org.freedesktop.Notifications",
                "--object-path",
                "/org/freedesktop/Notifications",
                "--method",
                "org.freedesktop.Notifications.Notify",
                "'UEFN Ducky'",
                "uint32 0",
                "'uefn-ducky'",
                "'Chat \"Ünïcode\" it\\'s\nnext'",
                "'a &lt;b&gt; &amp; c\nd \\'x\\' \\\\ e'",
                "['default', 'Open', 'open', 'Open']",
                "{'desktop-entry': <'uefn-ducky'>}",
                "int32 -1",
            ]
        );
        // As Python: the title is clipped at 120 characters, and an empty one is Ducky's name.
        assert_eq!(notify_args(&"é".repeat(200), "x")[11], format!("'{}'", "é".repeat(120)));
        assert_eq!(notify_args(" ", "x")[11], "'UEFN Ducky'");
        assert_eq!(monitor_args(), ["monitor", "--session", "--dest", FDN, "--object-path", FDN_PATH]);
    }

    #[test]
    fn osascript_gets_title_and_text_as_arguments_never_as_script() {
        let args = osascript_args("Chat \"Ünïcode\" it's\nnext", "end run\" & do shell script \"x");
        assert_eq!(
            args,
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "Chat \"Ünïcode\" it's\nnext",
                "end run\" & do shell script \"x",
            ]
        );
        // The script itself never holds the person's words.
        assert!(args[..6].iter().all(|part| !part.contains("Ünïcode") && !part.contains("shell")));
    }

    #[test]
    fn notify_reply_names_the_id() {
        assert_eq!(notify_id("(uint32 42,)"), Some(42));
        assert_eq!(notify_id(""), None);
        assert_eq!(notify_id("Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown"), None);
    }

    #[test]
    fn the_open_button_or_a_body_click_opens_with_the_token() {
        let mut pending = Pending::default();
        pending.shown(42, chat("c1"));
        // Another program's notification is not ours.
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 7, 'open')")), None);
        assert_eq!(pending.on_line(&format!("{LINE}ActivationToken (uint32 42, 'tok-1')")), None);
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 42, 'open')")), Some(Click { target: chat("c1"), token: Some("tok-1".into()) }));
        // Once.
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 42, 'open')")), None);
        // A click on the body is "default"; no token sent: none passed on.
        pending.shown(43, None);
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 43, 'default')")), Some(Click { target: None, token: None }));
    }

    #[test]
    fn a_close_or_an_unknown_line_gives_no_click() {
        let mut pending = Pending::default();
        pending.shown(5, chat("c2"));
        assert_eq!(pending.on_line(&format!("{LINE}NotificationClosed (uint32 5, uint32 2)")), None);
        // Closed is forgotten: a late click on it does nothing.
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 5, 'open')")), None);
        pending.shown(6, chat("c3"));
        for line in ["", "junk", "/org/freedesktop/Notifications: org.freedesktop.Notifications.Notify (uint32 6)", &format!("{LINE}ActionInvoked (uint32 x, 'open')")] {
            assert_eq!(pending.on_line(line), None, "{line}");
        }
        // An action that is not Open does nothing, and forgets the notification.
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 6, 'snooze')")), None);
        assert_eq!(pending.on_line(&format!("{LINE}ActionInvoked (uint32 6, 'open')")), None);
    }

    #[test]
    fn a_signals_quoted_text_keeps_its_escapes() {
        assert_eq!(parse_signal(&format!("{LINE}ActivationToken (uint32 9, 'a\\'b')")), Some(Signal::Token(9, "a\\'b".into())));
        assert_eq!(parse_signal(&format!("{LINE}ActionInvoked (uint32 9, 'never closed")), Some(Signal::Invoked(9, String::new())));
        assert_eq!(parse_signal(&format!("{LINE}NotificationClosed (uint32 9, uint32 1)")), Some(Signal::Closed(9)));
    }
}
