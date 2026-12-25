//! What a page itself says and asks, in Ducky's dialogs instead of Edge's: alert, confirm, prompt
//! and leaving with changes, a site's sign-in box, starting another program, and the right-click
//! menu.
//!
//! Two boxes stay the engine's: the list of client certificates, and the picker of screens to
//! share, which shows the windows' pictures.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    BasicAuthenticationRequestedEventHandler, ContentLoadingEventHandler, ContextMenuRequestedEventHandler,
    LaunchingExternalUriSchemeEventHandler, ScriptDialogOpeningEventHandler,
};
use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCSTR_FRIENDLYAPPNAME};

use super::ask::{self, Ask};
use super::guard::{hand_over, refused, seen};
use super::{environment, read_bool, read_pwstr, url_parts, with};

/// Take the engine's own boxes over on this page.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    watch_talk(id, gen, webview)?;
    watch_sign_in(id, gen, webview)?;
    watch_programs(id, gen, webview)?;
    watch_menu(id, gen, webview)
}

/// Who a dialog says is asking: the site, never what the page calls itself.
pub(super) fn site_of(url: &str) -> String {
    match url_parts(url).filter(|(_, host, _)| !host.is_empty()) {
        Some((scheme, host, port)) if port != if scheme == "https" { 443 } else { 80 } => format!("{host}:{port}"),
        Some((_, host, _)) => host,
        None => "This page".into(),
    }
}

// --- alert, confirm, prompt, leave ----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Alert,
    Confirm,
    Prompt,
    Leave,
}

fn kind_of(kind: COREWEBVIEW2_SCRIPT_DIALOG_KIND) -> Kind {
    match kind {
        COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM => Kind::Confirm,
        COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT => Kind::Prompt,
        COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD => Kind::Leave,
        _ => Kind::Alert,
    }
}

#[derive(Debug, PartialEq)]
enum Say {
    /// A dialog; `again`: with the switch that stops this page from asking.
    Ask { again: bool },
    /// The page goes on at once, as after OK (true) or Cancel.
    At(bool),
}

/// `seen`: the page is on screen, and not an agent's. `stopped`: the person switched its dialogs
/// off. `said`: how many it had since it loaded.
fn rule(kind: Kind, seen: bool, stopped: bool, said: u32) -> Say {
    // Nobody is held on a page: without a dialog, leaving is allowed.
    match kind {
        Kind::Alert | Kind::Leave if !seen || stopped => Say::At(true),
        Kind::Confirm | Kind::Prompt if !seen || stopped => Say::At(false),
        Kind::Leave => Say::Ask { again: false },
        _ => Say::Ask { again: said > 0 },
    }
}

/// The dialog of a script's question.
fn script_dialog(kind: Kind, pane: &str, site: &str, text: &str, filled: &str, again: bool) -> Ask {
    let (name, fields) = match kind {
        Kind::Alert => ("alert", json!({"site": site, "text": text, "again": again})),
        Kind::Confirm => ("confirm", json!({"site": site, "text": text, "again": again})),
        Kind::Prompt => ("prompt", json!({"site": site, "text": text, "value": filled, "again": again})),
        Kind::Leave => ("leave", json!({"site": site})),
    };
    let plain = match kind {
        Kind::Confirm => format!("{site} says:\n\n{text}"),
        Kind::Leave => format!("Leave {site}? Changes you made may not be saved."),
        // A box with Yes and No is no place for these.
        Kind::Alert | Kind::Prompt => String::new(),
    };
    Ask { kind: name, pane: pane.into(), fields, plain }
}

unsafe fn watch_talk(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    webview.Settings()?.SetAreDefaultScriptDialogsEnabled(false)?;
    let mut token = Default::default();
    let (said, stopped) = (Rc::new(Cell::new(0u32)), Rc::new(Cell::new(false)));
    let (fresh, on_again, key) = (Rc::clone(&said), Rc::clone(&stopped), id.to_string());
    let loading = ContentLoadingEventHandler::create(Box::new(move |_, _| {
        fresh.set(0);
        on_again.set(false);
        if with(|p| p.live(&key, gen).is_some()) {
            ask::page_left(&key);
        }
        Ok(())
    }));
    webview.add_ContentLoading(&loading, &mut token)?;
    let key = id.to_string();
    let opening = ScriptDialogOpeningEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2ScriptDialogOpeningEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
        a.Kind(&mut kind)?;
        let kind = kind_of(kind);
        let on_screen = seen(&key, gen);
        let again = match rule(kind, on_screen, stopped.get(), said.get()) {
            Say::Ask { again } => again,
            Say::At(yes) => {
                match kind {
                    _ if on_screen => {}
                    Kind::Alert => refused(&key, gen, "showing a message".into()),
                    Kind::Confirm | Kind::Prompt => refused(&key, gen, "asking a question".into()),
                    Kind::Leave => {}
                }
                return if yes { a.Accept() } else { Ok(()) };
            }
        };
        said.set(said.get() + 1);
        let site = site_of(&read_pwstr(|p| a.Uri(p)));
        let (text, filled) = (read_pwstr(|p| a.Message(p)), read_pwstr(|p| a.DefaultText(p)));
        let deferral = a.GetDeferral()?;
        let stop = Rc::clone(&stopped);
        ask::show(script_dialog(kind, &key, &site, &text, &filled, again), move |reply| {
            if again && reply.fields["remember"] == json!(true) {
                stop.set(true);
            }
            // The page may be gone by now: then these fail, and that is all.
            if reply.yes {
                if kind == Kind::Prompt {
                    let typed = reply.fields["text"].as_str().unwrap_or_default();
                    let _ = a.SetResultText(&HSTRING::from(typed));
                }
                let _ = a.Accept();
            }
            let _ = deferral.Complete();
        });
        Ok(())
    }));
    webview.add_ScriptDialogOpening(&opening, &mut token)
}

// --- a site's sign-in box -------------------------------------------------------------------

/// The name and the password go to WebView2 and nowhere else: no log, no event, no state.
unsafe fn watch_sign_in(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let Ok(w10) = webview.cast::<ICoreWebView2_10>() else { return Ok(()) };
    let key = id.to_string();
    let asked = BasicAuthenticationRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2BasicAuthenticationRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            if !seen(&key, gen) {
                a.SetCancel(true)?;
                refused(&key, gen, "signing in".into());
                return Ok(());
            }
            let url = read_pwstr(|p| a.Uri(p));
            let secure = url.to_ascii_lowercase().starts_with("https:");
            let deferral = a.GetDeferral()?;
            let question = Ask { kind: "auth", pane: key.clone(), fields: json!({"site": site_of(&url), "secure": secure}), plain: String::new() };
            ask::show(question, move |reply| {
                let word = |name: &str| reply.fields[name].as_str().map(HSTRING::from);
                let user = word("user").or_else(|| word("name")).unwrap_or_default();
                if reply.yes {
                    if let Ok(answer) = a.Response() {
                        let _ = answer.SetUserName(&user);
                        let _ = answer.SetPassword(&word("password").unwrap_or_default());
                    }
                } else if reply.shown {
                    let _ = a.SetCancel(true);
                }
                // Ducky's dialog never came up: the engine's own asks.
                let _ = deferral.Complete();
            });
            Ok(())
        },
    ));
    let mut token = Default::default();
    w10.add_BasicAuthenticationRequested(&asked, &mut token)
}

// --- other programs -------------------------------------------------------------------------

/// Links that never start a program: what a browser opens itself, what reads this PC's files or
/// runs a script, and the ones that attacks came through. Chrome's list, and Windows' own.
const NEVER: &[&str] = &[
    "about", "afp", "blob", "chrome", "chrome-extension", "chrome-untrusted", "data", "devtools", "disk", "disks", "edge", "extension", "file",
    "filesystem", "hcp", "http", "https", "ie.http", "javascript", "mk", "ms-appinstaller", "ms-cxh", "ms-cxh-full", "ms-help", "ms-msdt",
    "ms-officecmd", "ms-search", "nntp", "res", "search", "search-ms", "shell", "vbscript", "view-source", "vnd.ms.radio", "ws", "wss",
];

/// The scheme of a link that may start another program.
fn program_scheme(uri: &str) -> Option<String> {
    let (scheme, _) = uri.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    // One letter is a drive.
    let well_made = scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !uri.contains(|c: char| c.is_control() || c == '"');
    let own = scheme.contains("ducky");
    (well_made && !own && !NEVER.contains(&scheme.as_str())).then_some(scheme)
}

thread_local! {
    /// "Always for this site", by site and scheme, while Ducky runs.
    static ALWAYS: RefCell<HashSet<(String, String)>> = RefCell::default();
}

/// Is a program started without asking (Some(true)), after asking (Some(false)), or never?
fn starts(seen: bool, pressed: bool, site: &str, scheme: Option<&str>) -> Option<bool> {
    let scheme = scheme.filter(|_| seen && pressed)?;
    Some(ALWAYS.with(|a| a.borrow().contains(&(site.to_string(), scheme.to_string()))))
}

/// The program Windows has for a scheme, by its name.
fn program_name(scheme: &str) -> Option<String> {
    let mut text = [0u16; 260];
    let mut len = text.len() as u32;
    let out = Some(PWSTR(text.as_mut_ptr()));
    let found = unsafe { AssocQueryStringW(ASSOCF_IS_PROTOCOL, ASSOCSTR_FRIENDLYAPPNAME, &HSTRING::from(scheme), PCWSTR::null(), out, &mut len) };
    let name = String::from_utf16_lossy(text.split(|c| *c == 0).next().unwrap_or_default());
    Some(name).filter(|name| found.is_ok() && !name.trim().is_empty())
}

unsafe fn watch_programs(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let Ok(w18) = webview.cast::<ICoreWebView2_18>() else { return Ok(()) };
    let key = id.to_string();
    let launch = LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2LaunchingExternalUriSchemeEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        // Never the engine's box, whatever comes after.
        a.SetCancel(true)?;
        let uri = read_pwstr(|p| a.Uri(p));
        let scheme = program_scheme(&uri);
        let from = read_pwstr(|p| a.InitiatingOrigin(p));
        let page = with(|p| p.live(&key, gen).map(|x| (x.url.clone(), x.private)));
        let Some((url, private)) = page else { return Ok(()) };
        let site = site_of(if url_parts(&from).is_some() { &from } else { &url });
        let start = starts(seen(&key, gen), read_bool(|b| a.IsUserInitiated(b)), &site, scheme.as_deref());
        let (Some(asked_before), Some(scheme)) = (start, scheme) else {
            refused(&key, gen, "opening another program".into());
            return Ok(());
        };
        if asked_before {
            hand_over(&uri, "");
            return Ok(());
        }
        let name = program_name(&scheme).unwrap_or_else(|| scheme.clone());
        let plain = format!("{site} wants to open {name}. Open it?");
        let question = Ask { kind: "program", pane: key.clone(), fields: json!({"site": site, "name": name}), plain };
        ask::show(question, move |reply| {
            if !reply.yes {
                return;
            }
            if !private && reply.fields["remember"] == json!(true) {
                ALWAYS.with(|a| a.borrow_mut().insert((site, scheme)));
            }
            hand_over(&uri, "");
        });
        Ok(())
    }));
    let mut token = Default::default();
    w18.add_LaunchingExternalUriScheme(&launch, &mut token)
}

// --- the right-click menu -------------------------------------------------------------------

/// Edge's own services, by command name and, where it has none ("other"), by words of its label.
const LEFT_OUT: &[&str] = &["createQrCode", "webCapture", "webSelect", "share", "collections", "openLinkInSidebar", "sidebarSearch", "visualSearch"];
const LEFT_OUT_WORDS: &[&str] = &["qr code", "web capture", "web select", "sidebar", "split screen", "visual search", "copilot", "collections"];
const INSPECT: &str = "inspectElement";

enum Row {
    Line,
    Item { name: String, label: String, shortcut: String, id: i32, enabled: bool, checked: Option<bool>, items: Option<Vec<Row>> },
}

/// The rows as the page draws them, in the engine's order: without the left-out ones, `&` marks out
/// of the labels, a separator between groups only.
fn menu_rows(rows: &[Row], inspect: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let is_line = |row: &Value| row.get("separator").is_some();
    for row in rows {
        let Row::Item { name, label, shortcut, id, enabled, checked, items } = row else {
            if out.last().is_some_and(|last| !is_line(last)) {
                out.push(json!({"separator": true}));
            }
            continue;
        };
        let label = label.replace("&&", "\0").replace('&', "").replace('\0', "&");
        let low = label.to_lowercase();
        let ours = !LEFT_OUT.contains(&name.as_str()) && !LEFT_OUT_WORDS.iter().any(|words| low.contains(words)) && (inspect || name != INSPECT);
        let children = items.as_ref().map(|items| menu_rows(items, inspect));
        if !ours || label.trim().is_empty() || children.as_ref().is_some_and(Vec::is_empty) {
            continue;
        }
        // A window a page opens is a page tab here.
        let label = if name == "openLinkInNewWindow" { "Open link in new tab" } else { label.trim() };
        let mut item = json!({"id": id, "name": name, "label": label, "enabled": enabled});
        if !shortcut.is_empty() {
            item["shortcut"] = json!(shortcut);
        }
        if let Some(checked) = checked {
            item["checked"] = json!(checked);
        }
        if let Some(children) = children {
            item["items"] = json!(children);
        }
        out.push(item);
    }
    while out.last().is_some_and(is_line) {
        out.pop();
    }
    out
}

/// Is `id` a row the person could press?
fn offered(rows: &[Value], id: i64) -> bool {
    rows.iter().any(|row| match row.get("items").and_then(Value::as_array) {
        Some(items) => offered(items, id),
        None => row["id"] == json!(id) && row["enabled"] == json!(true),
    })
}

unsafe fn read_rows(items: &ICoreWebView2ContextMenuItemCollection) -> windows::core::Result<Vec<Row>> {
    let mut count = 0u32;
    items.Count(&mut count)?;
    let mut rows = Vec::new();
    for i in 0..count {
        let item = items.GetValueAtIndex(i)?;
        let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default();
        item.Kind(&mut kind)?;
        if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR {
            rows.push(Row::Line);
            continue;
        }
        let mut id = 0i32;
        item.CommandId(&mut id)?;
        let ticks = matches!(kind, COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_CHECK_BOX | COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_RADIO);
        let folds = kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SUBMENU;
        rows.push(Row::Item {
            name: read_pwstr(|p| item.Name(p)),
            label: read_pwstr(|p| item.Label(p)),
            shortcut: read_pwstr(|p| item.ShortcutKeyDescription(p)),
            id,
            enabled: read_bool(|b| item.IsEnabled(b)),
            checked: ticks.then(|| read_bool(|b| item.IsChecked(b))),
            items: if folds { Some(read_rows(&item.Children()?)?) } else { None },
        });
    }
    Ok(rows)
}

unsafe fn watch_menu(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let Ok(w11) = webview.cast::<ICoreWebView2_11>() else { return Ok(()) };
    let key = id.to_string();
    let asked = ContextMenuRequestedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2ContextMenuRequestedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        // Not in an extension's own window, nor where nobody looks.
        let web = with(|p| p.live(&key, gen).is_some_and(|x| x.shown() && x.extension.is_empty()));
        if !web {
            return a.SetHandled(true);
        }
        if ask::broken() {
            return Ok(()); // the engine's own menu
        }
        let rows = menu_rows(&read_rows(&a.MenuItems()?)?, environment::cdp_enabled());
        if rows.is_empty() {
            return a.SetHandled(true);
        }
        let mut at = POINT::default();
        a.Location(&mut at)?;
        let deferral = a.GetDeferral()?;
        let question = Ask { kind: "menu", pane: key.clone(), fields: json!({"items": rows, "at": [at.x, at.y]}), plain: String::new() };
        ask::show(question, move |reply| {
            // Ducky's menu never came up: unhandled, the engine opens its own.
            if reply.shown {
                let _ = a.SetHandled(true);
                let pick = reply.fields["pick"].as_i64().filter(|id| reply.yes && offered(&rows, *id));
                if let Some(pick) = pick.and_then(|id| i32::try_from(id).ok()) {
                    let _ = a.SetSelectedCommandId(pick);
                }
            }
            let _ = deferral.Complete();
        });
        Ok(())
    }));
    let mut token = Default::default();
    w11.add_ContextMenuRequested(&asked, &mut token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_nobody_sees_or_that_was_stopped_shows_no_dialog() {
        use Kind::*;
        for (kind, off_screen, stopped, first, second) in [
            (Alert, Say::At(true), Say::At(true), Say::Ask { again: false }, Say::Ask { again: true }),
            (Confirm, Say::At(false), Say::At(false), Say::Ask { again: false }, Say::Ask { again: true }),
            (Prompt, Say::At(false), Say::At(false), Say::Ask { again: false }, Say::Ask { again: true }),
            // Never held on a page, and no switch that would let it go unasked.
            (Leave, Say::At(true), Say::At(true), Say::Ask { again: false }, Say::Ask { again: false }),
        ] {
            assert_eq!(rule(kind, false, false, 0), off_screen, "{kind:?}");
            assert_eq!(rule(kind, true, true, 3), stopped, "{kind:?}");
            assert_eq!(rule(kind, true, false, 0), first, "{kind:?}");
            assert_eq!(rule(kind, true, false, 1), second, "{kind:?}");
        }
    }

    #[test]
    fn the_site_is_the_address_and_never_the_pages_words() {
        assert_eq!(site_of("https://Example.com/x?y"), "example.com");
        assert_eq!(site_of("https://google.com@evil.example/"), "evil.example");
        assert_eq!(site_of("http://localhost:5173/"), "localhost:5173");
        assert_eq!(site_of("http://example.com:80/"), "example.com");
        for none in ["", "about:blank", "data:text/html,x"] {
            assert_eq!(site_of(none), "This page");
        }
        let dialog = script_dialog(Kind::Prompt, "p", "example.com", "Your name?", "Duck", true);
        assert_eq!((dialog.kind, dialog.pane.as_str()), ("prompt", "p"));
        assert_eq!(dialog.fields, json!({"site": "example.com", "text": "Your name?", "value": "Duck", "again": true}));
        assert_eq!(dialog.plain, "", "Windows' box has no place to type");
    }

    #[test]
    fn only_a_link_of_another_program_starts_one() {
        for (uri, scheme) in [("mailto:duck@example.com", "mailto"), ("Discord://app/x", "discord"), ("zoommtg://zoom.us/join?a=1", "zoommtg")] {
            assert_eq!(program_scheme(uri).as_deref(), Some(scheme));
        }
        for never in [
            "file:///C:/Windows/System32/calc.exe",
            "JavaScript:alert(1)",
            "search-ms:query=x",
            "ms-msdt:/id x",
            "shell:startup",
            "https://example.com/",
            "uefn-ducky://plugin/x",
            "ducky:x",
            "C:\\x",
            "calc.exe",
            "steam://run/1\" --x",
            "steam://run/1\n",
            "",
            ":x",
        ] {
            assert_eq!(program_scheme(never), None, "{never}");
        }
    }

    #[test]
    fn a_program_starts_after_a_press_and_is_asked_once_where_the_person_says_so() {
        ALWAYS.with(|a| a.borrow_mut().clear());
        let zoom = Some("zoommtg");
        assert_eq!(starts(true, true, "zoom.us", zoom), Some(false), "asks");
        assert_eq!(starts(false, true, "zoom.us", zoom), None, "off screen");
        assert_eq!(starts(true, false, "zoom.us", zoom), None, "the page by itself");
        assert_eq!(starts(true, true, "zoom.us", None), None, "a scheme that never starts");
        ALWAYS.with(|a| a.borrow_mut().insert(("zoom.us".into(), "zoommtg".into())));
        assert_eq!(starts(true, true, "zoom.us", zoom), Some(true));
        assert_eq!(starts(true, false, "zoom.us", zoom), None, "a press is needed all the same");
        assert_eq!(starts(true, true, "evil.example", zoom), Some(false));
        assert_eq!(starts(true, true, "zoom.us", Some("steam")), Some(false));
        ALWAYS.with(|a| a.borrow_mut().clear());
    }

    fn item(name: &str, label: &str, id: i32) -> Row {
        Row::Item { name: name.into(), label: label.into(), shortcut: String::new(), id, enabled: true, checked: None, items: None }
    }

    #[test]
    fn the_menu_keeps_the_engines_order_without_edges_services() {
        let rows = vec![
            Row::Line,
            item("createQrCode", "Create QR code", 1),
            Row::Line,
            Row::Item { name: "copyImage".into(), label: "Cop&y image".into(), shortcut: "Ctrl+C".into(), id: 2, enabled: true, checked: None, items: None },
            item("saveImageAs", "Sa&ve image as", 3),
            Row::Line,
            item("webCapture", "Web capture", 4),
            Row::Line,
            item("openLinkInNewWindow", "Open link in new &window", 5),
            item("other", "Fish && chips", 6),
            item("other", "Search the web in sidebar", 7),
            Row::Line,
            item("inspectElement", "&Inspect", 8),
        ];
        let copy = json!({"id": 2, "name": "copyImage", "label": "Copy image", "enabled": true, "shortcut": "Ctrl+C"});
        let plain = |id: i32, name: &str, label: &str| json!({"id": id, "name": name, "label": label, "enabled": true});
        let line = json!({"separator": true});
        let mut want = vec![
            copy,
            plain(3, "saveImageAs", "Save image as"),
            line.clone(),
            plain(5, "openLinkInNewWindow", "Open link in new tab"),
            plain(6, "other", "Fish & chips"),
        ];
        assert_eq!(menu_rows(&rows, false), want);
        want.extend([line, plain(8, "inspectElement", "Inspect")]);
        assert_eq!(menu_rows(&rows, true), want, "remote debugging is on");
    }

    #[test]
    fn a_submenu_folds_its_rows_and_only_offered_rows_can_be_picked() {
        let tick = |id: i32, on: bool| Row::Item {
            name: "other".into(),
            label: format!("Way {id}"),
            shortcut: String::new(),
            id,
            enabled: on,
            checked: Some(on),
            items: None,
        };
        let fold = |label: &str, items: Vec<Row>| Row::Item {
            name: "writingDirection".into(),
            label: label.into(),
            shortcut: String::new(),
            id: 20,
            enabled: true,
            checked: None,
            items: Some(items),
        };
        let rows = menu_rows(&[fold("Writing", vec![tick(1, true), Row::Line, tick(2, false)]), fold("Empty", vec![item("share", "Share", 3)])], false);
        assert_eq!(rows.len(), 1, "a submenu with nothing left goes: {rows:?}");
        assert_eq!(rows[0]["items"].as_array().map(Vec::len), Some(3));
        assert_eq!(rows[0]["items"][0]["checked"], json!(true));
        assert!(offered(&rows, 1));
        for no in [2, 3, 20, 99] {
            assert!(!offered(&rows, no), "{no}");
        }
    }
}
