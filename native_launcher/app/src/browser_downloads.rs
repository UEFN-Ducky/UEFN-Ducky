//! Files a page saves: how far each one is, for the Browser's own list, and what the person does
//! with it there. Edge's list never opens. A page nobody sees starts none.
//!
//! WebView2 finishes no file without its page, so a file that is still coming when its tab closes
//! keeps the page, hidden and empty ([`keep`]). Until Dec 25 2026 it stayed at its last percent for
//! ever, under a name of the engine's.
//!
//! To the page, at most four times a second for each file: `browser_pane_download {pane_id, id,
//! name, bytes, total, state, why, resume, program}`; `total` 0: the site didn't say. The list
//! lives while Ducky runs, a private window's part of it as long as that window.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{BytesReceivedChangedEventHandler, DownloadStartingEventHandler, StateChangedEventHandler};
use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::SetParent;

use super::ask::Ask;
use super::guard::{self, hand_over, is_program, refused, seen};
use super::popup::{self, window_part};
use super::{apply, close, kept, later, push, read_bool, read_pwstr, window_of, with, Pane};

/// Between two events about one file.
const PACE: Duration = Duration::from_millis(250);
/// The list keeps this many files; the oldest that are over go first.
const MOST: usize = 100;
const GONE: &str = "The file isn't there any more.";
const UNKNOWN: &str = "no such download";
const UNFINISHED: &str = "It couldn't be finished";
/// Before the number of a page that lost its tab, instead of its id ([`keep`]).
const UNSEEN: &str = "~files:";

struct File {
    id: String,
    pane: String,
    /// The number of its page's control: the id may name another page by now.
    gen: u64,
    wid: String,
    private: bool,
    path: PathBuf,
    bytes: i64,
    total: i64,
    /// "running", "done" or "stopped", and why it stopped.
    state: &'static str,
    why: &'static str,
    /// Stopped, and can go on from there.
    resume: bool,
    /// None once it is over.
    op: Option<ICoreWebView2DownloadOperation>,
    told: Option<Instant>,
}

impl File {
    fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// It is still coming, or can go on.
    fn is_open(&self) -> bool {
        self.state == "running" || self.resume
    }

    fn row(&self) -> Value {
        let name = self.name();
        json!({
            "type": "browser_pane_download",
            "pane_id": self.pane,
            "id": self.id,
            "program": is_program(&name),
            "name": name,
            "bytes": self.bytes.max(0),
            "total": self.total.max(0),
            "state": self.state,
            "why": self.why,
            "resume": self.resume,
        })
    }

    /// May the page of `pid` see it? A private window's files are its own.
    fn is_for(&self, pid: &str) -> bool {
        window_part(&self.pane) == window_part(pid) || (!self.private && !kept(pid, "").private)
    }
}

#[derive(Default)]
struct Files {
    last: u64,
    list: Vec<File>,
}

thread_local! {
    static FILES: RefCell<Files> = RefCell::default();
}

/// Never call WebView2 inside it.
fn files<R>(f: impl FnOnce(&mut Files) -> R) -> R {
    FILES.with(|x| f(&mut x.borrow_mut()))
}

/// `path`, or with a number behind its name the first one that isn't taken.
fn free_name(path: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !taken(path) {
        return path.to_path_buf();
    }
    let part = |p: Option<&std::ffi::OsStr>| p.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = (part(path.file_stem()), part(path.extension()));
    let numbered = |n: u32| path.with_file_name(if ext.is_empty() { format!("{stem} ({n})") } else { format!("{stem} ({n}).{ext}") });
    (1..10_000).map(numbered).find(|p| !taken(p)).unwrap_or_else(|| numbered(10_000))
}

/// Is an event due? The first one and a change of state always.
fn is_due(told: Option<Instant>, now: Instant, changed: bool) -> bool {
    changed || told.is_none_or(|t| now.saturating_duration_since(t) >= PACE)
}

/// Why a file stopped, in the words the list shows.
fn why(reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON) -> &'static str {
    match reason {
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED => "Paused",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => "Cancelled",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "The disk is full",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED => "Windows doesn't let it be saved there",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY => "Blocked: it may be harmful",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN => "The connection was lost",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED => {
            "The site doesn't allow it"
        }
        _ => UNFINISHED,
    }
}

/// Follow this page's downloads.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let Ok(w4) = webview.cast::<ICoreWebView2_4>() else { return Ok(()) };
    let key = id.to_string();
    let starting = DownloadStartingEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2DownloadStartingEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        if read_bool(|b| a.Cancel(b)) {
            return Ok(()); // an extension's file on the store's page (`browser_store_page.rs`)
        }
        let path = PathBuf::from(read_pwstr(|p| a.ResultFilePath(p)));
        if !seen(&key, gen) && !popup::is_coming(&key, gen) {
            a.SetCancel(true)?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            refused(&key, gen, format!("downloading {name}"));
            return Ok(());
        }
        a.SetHandled(true)?;
        // In the profile's own folder for them, Downloads. A file that is still coming has its name
        // already.
        let path = files(|f| free_name(&path, |p| p.exists() || f.list.iter().any(|x| x.op.is_some() && x.path == p)));
        a.SetResultFilePath(&HSTRING::from(path.as_os_str()))?;
        start(&key, gen, path, a.DownloadOperation()?)
    }));
    let mut token = Default::default();
    w4.add_DownloadStarting(&starting, &mut token)
}

unsafe fn start(pane: &str, gen: u64, path: PathBuf, op: ICoreWebView2DownloadOperation) -> windows::core::Result<()> {
    let Some((wid, private)) = with(|p| p.live(pane, gen).map(|x| (x.wid.clone(), x.private))) else { return Ok(()) };
    settle();
    let id = files(|f| {
        f.last += 1;
        let id = format!("d{}", f.last);
        let (pane, op) = (pane.to_string(), Some(op.clone()));
        f.list.push(File { id: id.clone(), pane, gen, wid, private, path, bytes: 0, total: 0, state: "running", why: "", resume: false, op, told: None });
        id
    });
    let mut token = Default::default();
    let key = id.clone();
    let more = BytesReceivedChangedEventHandler::create(Box::new(move |op: Option<ICoreWebView2DownloadOperation>, _| {
        op.iter().for_each(|op| look(&key, op));
        Ok(())
    }));
    op.add_BytesReceivedChanged(&more, &mut token)?;
    let key = id.clone();
    let changed = StateChangedEventHandler::create(Box::new(move |op: Option<ICoreWebView2DownloadOperation>, _| {
        op.iter().for_each(|op| look(&key, op));
        Ok(())
    }));
    op.add_StateChanged(&changed, &mut token)?;
    look(&id, &op);
    popup::has_a_file(pane, gen);
    Ok(())
}

/// Read how far a file is, and tell the page when it is time to.
fn look(id: &str, op: &ICoreWebView2DownloadOperation) {
    let (mut bytes, mut total) = (0i64, 0i64);
    let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
    let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
    unsafe {
        let _ = op.BytesReceived(&mut bytes);
        let _ = op.TotalBytesToReceive(&mut total);
        let _ = op.State(&mut state);
        let _ = op.InterruptReason(&mut reason);
    }
    let resume = state == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED && read_bool(|b| unsafe { op.CanResume(b) });
    let (state, why) = match state {
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => ("done", ""),
        COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => ("stopped", why(reason)),
        _ => ("running", ""),
    };
    let told = files(|f| {
        let file = f.list.iter_mut().find(|x| x.id == id)?;
        let changed = (file.state, file.why) != (state, why);
        (file.bytes, file.total, file.state, file.why, file.resume) = (bytes, total, state, why, resume);
        let ended = if file.is_open() { None } else { file.op.take() };
        let now = Instant::now();
        let due = is_due(file.told, now, changed);
        if due {
            file.told = Some(now);
        }
        Some((ended, due.then(|| (file.pane.clone(), file.wid.clone(), file.row()))))
    });
    let Some((ended, event)) = told else { return };
    if let Some((pane, wid, row)) = event {
        tell(&pane, &wid, &row);
    }
    if ended.is_some() {
        later(move || drop(ended)); // this is an event of its own
        settle();
    }
}

/// To the window its Browser is in now, or was in last.
fn tell(pane: &str, was: &str, row: &Value) {
    let wid = with(|p| p.list.iter().find(|x| window_part(&x.id) == window_part(pane)).map(|x| x.wid.clone()));
    push(wid.as_deref().unwrap_or(was), row);
}

pub(super) fn is_unseen(id: &str) -> bool {
    id.starts_with(UNSEEN)
}

/// The tabs of these pages closed. One with a file that is still coming goes on without its tab, until
/// [`settle`] closes it after the last one. The others are given back. A private window keeps none
/// longer than its own pages.
pub(super) fn keep(closing: Vec<Pane>) -> Vec<Pane> {
    let Some((main, _)) = window_of("main") else { return closing };
    let stays = |x: &Pane| {
        let beside = |o: &Pane| o.private && !is_unseen(&o.id) && window_part(&o.id) == window_part(&x.id);
        files(|f| f.has_open(x.gen)) && (!x.private || with(|p| p.list.iter().any(beside)))
    };
    let (coming, gone): (Vec<Pane>, Vec<Pane>) = closing.into_iter().partition(stays);
    coming.into_iter().for_each(|x| go_on(x, main));
    gone
}

/// Hidden, silent and empty: what the page itself did, a call or a song, ends as with its tab. It
/// stays on the list of pages, so its logins are noted and Ducky's end closes it like any other.
fn go_on(mut x: Pane, main: HWND) {
    let (gen, host, page) = (x.gen, x.host, x.webview.clone());
    let wid = std::mem::replace(&mut x.wid, "main".into());
    files(|f| f.list.iter_mut().filter(|f| f.gen == gen).for_each(|f| f.wid.clone_from(&wid)));
    let id = format!("{UNSEEN}{gen}");
    x.id.clone_from(&id);
    (x.css, x.visible, x.waits, x.behind_until) = ([0.0; 4], false, false, None);
    with(|p| p.list.push(x));
    apply(&id);
    unsafe {
        let _ = SetParent(host, Some(main)); // the window it was in may close
        let Some(page) = page else { return };
        if let Ok(w8) = page.cast::<ICoreWebView2_8>() {
            let _ = w8.SetIsMuted(true);
        }
        let _ = page.Navigate(w!("about:blank"));
    }
}

/// The browser of the page with this number died, and its files with it.
pub(super) fn died(gen: u64) {
    let unseen = with(|p| p.list.iter().find(|x| x.gen == gen && is_unseen(&x.id)).map(|x| x.id.clone()));
    if let Some(id) = unseen {
        later(move || drop(close(&id))); // this is an event of its own
    }
    settle();
}

/// A page closed or a file is over: a private window's files leave the list with it, the oldest go
/// when it is long, a file whose page is gone has stopped, and a page that stayed for its files only
/// closes.
pub(super) fn settle() {
    let pages: Vec<(String, u64, bool)> = with(|p| p.list.iter().map(|x| (x.id.clone(), x.gen, x.private)).collect());
    let private: Vec<&str> = pages.iter().filter(|(id, _, private)| *private && !is_unseen(id)).map(|(id, ..)| window_part(id)).collect();
    let (gone, stopped, over) = files(|f| {
        let gone = f.forget(|window| private.contains(&window));
        let stopped = f.stop(|gen| pages.iter().all(|(_, page, _)| *page != gen));
        let over: Vec<String> = pages.iter().filter(|(id, gen, _)| is_unseen(id) && !f.has_open(*gen)).map(|(id, ..)| id.clone()).collect();
        (gone, stopped, over)
    });
    let (ops, rows): (Vec<_>, Vec<_>) = stopped.into_iter().unzip();
    for (pane, wid, row) in rows {
        tell(&pane, &wid, &row);
    }
    if !gone.is_empty() || !ops.is_empty() || !over.is_empty() {
        // This may be an event of theirs.
        later(move || {
            drop((gone, ops));
            over.iter().for_each(|id| drop(close(id)));
        });
    }
}

/// A file that stopped with its page: what to let go of, and whom to tell what.
type Stopped = (Option<ICoreWebView2DownloadOperation>, (String, String, Value));

impl Files {
    /// Is a file of the page with this number still coming?
    fn has_open(&self, gen: u64) -> bool {
        self.list.iter().any(|x| x.gen == gen && x.is_open())
    }

    fn stop(&mut self, is_gone: impl Fn(u64) -> bool) -> Vec<Stopped> {
        let lost = self.list.iter_mut().filter(|x| x.is_open() && is_gone(x.gen));
        lost.map(|x| {
            (x.state, x.why, x.resume) = ("stopped", UNFINISHED, false);
            (x.op.take(), (x.pane.clone(), x.wid.clone(), x.row()))
        })
        .collect()
    }

    fn forget(&mut self, is_open: impl Fn(&str) -> bool) -> Vec<File> {
        let (mut gone, mut stay): (Vec<File>, Vec<File>) =
            std::mem::take(&mut self.list).into_iter().partition(|x| x.private && !is_open(window_part(&x.pane)));
        while stay.len() >= MOST {
            let Some(oldest) = stay.iter().position(|x| x.op.is_none()) else { break };
            gone.push(stay.remove(oldest));
        }
        self.list = stay;
        gone
    }
}

fn failed(why: &str) -> Value {
    json!({"ok": false, "error": why})
}

/// `browser_pane_command(pid, "download", {id, do})`: `pause`, `resume`, `cancel`, `open`, `show`
/// (Explorer with the file marked), and without an id `list`. None: answered later, by `call_id`.
pub(super) fn command(call_id: &str, pid: &str, arg: Option<&Value>) -> Option<Value> {
    let word = |name: &str| arg.and_then(|a| a.get(name)).and_then(Value::as_str).unwrap_or_default().to_string();
    let (id, action) = (word("id"), word("do"));
    settle();
    if action == "list" {
        let rows: Vec<Value> = files(|f| f.list.iter().filter(|x| x.is_for(pid)).map(File::row).collect());
        return Some(json!({"ok": true, "downloads": rows}));
    }
    let found = files(|f| f.list.iter().find(|x| x.id == id && x.is_for(pid)).map(|x| (x.op.clone(), x.path.clone(), x.name(), x.state)));
    let Some((op, path, name, state)) = found else { return Some(failed(UNKNOWN)) };
    let done = match action.as_str() {
        "pause" | "resume" | "cancel" => {
            let Some(op) = op else { return Some(failed("It is over already.")) };
            unsafe {
                match action.as_str() {
                    "pause" => op.Pause(),
                    "resume" => op.Resume(),
                    _ => op.Cancel(),
                }
            }
        }
        "open" | "show" if state != "done" => return Some(failed("It isn't finished yet.")),
        "open" | "show" if !path.is_file() => return Some(failed(GONE)),
        "show" => {
            hand_over("explorer.exe", &format!("/select,\"{}\"", path.display()));
            Ok(())
        }
        "open" if is_program(&name) => {
            ask_first(call_id, pid, path, &name);
            return None;
        }
        "open" => {
            hand_over(&path.to_string_lossy(), "");
            Ok(())
        }
        _ => return Some(failed(&format!("unknown command: '{action}'"))),
    };
    Some(done.map_or_else(|e| failed(&e.message()), |()| json!({"ok": true})))
}

/// A program runs only after the person said so: any plugin's script can call [`command`].
fn ask_first(call_id: &str, pid: &str, path: PathBuf, name: &str) {
    let on_screen = with(|p| p.get(pid).is_some_and(|x| x.shown()));
    let lines = ["It is a program and can change things on this PC. Open it only if you trust where it came from."];
    let question = Ask {
        kind: "confirm",
        pane: if on_screen { pid.to_string() } else { String::new() },
        fields: json!({"title": format!("Open {name}?"), "lines": lines, "ok": "Open", "cancel": "Cancel", "danger": true}),
        plain: format!("Open {name}?\n\n{}", lines[0]),
    };
    let call = call_id.to_string();
    guard::ask(question, move |yes| {
        let answer = if !yes {
            failed("cancelled")
        } else if !path.is_file() {
            failed(GONE) // it may be gone by now
        } else {
            hand_over(&path.to_string_lossy(), "");
            json!({"ok": true})
        };
        super::super::answer(&call, Ok(answer));
    });
}

#[cfg(test)]
mod tests {
    use super::super::live::{later_answer, person_presses, questions};
    use super::*;

    const TAB: &str = "plugin:browser:browser::t1";
    const PRIVATE: &str = "plugin:browser:browser~private1::t1";

    fn file(id: &str, pane: &str, path: &Path, state: &'static str) -> File {
        File {
            id: id.into(),
            pane: pane.into(),
            gen: 7,
            wid: "main".into(),
            private: pane == PRIVATE,
            path: path.into(),
            bytes: 12,
            total: 40,
            state,
            why: "",
            resume: false,
            op: None,
            told: None,
        }
    }

    fn call(pid: &str, id: &str, action: &str) -> Option<Value> {
        command("call-1", pid, Some(&json!({"id": id, "do": action})))
    }

    #[test]
    fn a_file_gets_a_free_name() {
        let at = |name: &str| Path::new("dl").join(name);
        let taken = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| Path::new("dl").join(n) == p);
        assert_eq!(free_name(&at("duck.zip"), taken(&[])), at("duck.zip"));
        assert_eq!(free_name(&at("duck.zip"), taken(&["duck.zip"])), at("duck (1).zip"));
        assert_eq!(free_name(&at("duck.zip"), taken(&["duck.zip", "duck (1).zip"])), at("duck (2).zip"));
        assert_eq!(free_name(&at("LICENSE"), taken(&["LICENSE"])), at("LICENSE (1)"));
        assert_eq!(free_name(&at("a.tar.gz"), taken(&["a.tar.gz"])), at("a.tar (1).gz"));
    }

    #[test]
    fn a_page_hears_of_a_file_four_times_a_second_and_of_every_change() {
        let start = Instant::now();
        let after = |ms: u64| start + Duration::from_millis(ms);
        assert!(is_due(None, start, false), "the first word");
        assert!(!is_due(Some(start), after(100), false));
        assert!(is_due(Some(start), after(250), false));
        assert!(is_due(Some(start), after(1), true), "done, however soon");
        let mut told = None;
        let sent = (0..1000).filter(|ms| is_due(told, after(*ms), false) && told.replace(after(*ms)).is_none_or(|_| true)).count();
        assert_eq!(sent, 4);
    }

    #[test]
    fn an_older_browser_still_finds_its_words() {
        let row = file("d1", TAB, Path::new("dl/setup.exe"), "running").row();
        assert_eq!((&row["type"], &row["pane_id"]), (&json!("browser_pane_download"), &json!(TAB)));
        assert_eq!((&row["name"], &row["program"]), (&json!("setup.exe"), &json!(true)));
        assert_eq!((&row["bytes"], &row["total"], &row["state"]), (&json!(12), &json!(40), &json!("running")));
        let unknown = File { total: -1, ..file("d1", TAB, Path::new("a.zip"), "running") }.row();
        assert_eq!((&unknown["total"], &unknown["program"]), (&json!(0), &json!(false)));
    }

    #[test]
    fn a_program_opens_only_after_a_yes() {
        let dir = std::env::temp_dir().join(format!("ducky-downloads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (program, picture) = (dir.join("setup.exe"), dir.join("duck.png"));
        std::fs::write(&program, "x").unwrap();
        std::fs::write(&picture, "x").unwrap();
        files(|f| f.list = vec![file("d1", TAB, &program, "done"), file("d2", TAB, &picture, "done"), file("d3", TAB, &picture, "running")]);
        let opened = || guard::HANDED_OVER.take();
        let answer = || later_answer("call-1", Duration::from_secs(1));

        assert_eq!(call(TAB, "d2", "open"), Some(json!({"ok": true})));
        assert_eq!(opened(), [picture.to_string_lossy()]);
        assert_eq!(questions(), Vec::<String>::new(), "a picture just opens");

        person_presses(false);
        assert_eq!(call(TAB, "d1", "open"), None);
        assert_eq!(answer(), json!({"ok": false, "error": "cancelled"}));
        assert!(questions()[0].starts_with("Open setup.exe?"));
        assert_eq!(opened(), Vec::<String>::new());

        person_presses(true);
        assert_eq!(call(TAB, "d1", "open"), None);
        assert_eq!(answer(), json!({"ok": true}));
        assert_eq!(opened(), [program.to_string_lossy()]);

        assert_eq!(call(TAB, "d1", "show"), Some(json!({"ok": true})));
        assert_eq!(opened(), [format!("explorer.exe /select,\"{}\"", program.display())]);
        assert_eq!(call(TAB, "d3", "open").unwrap()["ok"], json!(false), "not finished");
        assert_eq!(call(TAB, "d1", "pause").unwrap()["ok"], json!(false), "over");
        assert_eq!(call(TAB, "d9", "open"), Some(failed(UNKNOWN)));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(call(TAB, "d1", "open"), Some(failed(GONE)));
        assert_eq!(opened(), Vec::<String>::new());
        person_presses(false);
        questions();
        files(|f| f.list.clear());
    }

    #[test]
    fn a_private_windows_files_are_its_own_and_go_with_it() {
        let path = Path::new("a.zip");
        let mut f = Files { last: 2, list: vec![file("d1", TAB, path, "done"), file("d2", PRIVATE, path, "done")] };
        let sees = |f: &Files, pid: &str| f.list.iter().filter(|x| x.is_for(pid)).map(|x| x.id.clone()).collect::<Vec<_>>();
        assert_eq!(sees(&f, "plugin:browser:browser2::t4"), ["d1"], "another window of the Browser");
        assert_eq!(sees(&f, PRIVATE), ["d2"]);
        assert_eq!(sees(&f, "plugin:maps:map"), Vec::<String>::new(), "another plugin");
        assert!(f.forget(|window| window == window_part(PRIVATE)).is_empty(), "it is still open");
        assert_eq!(f.forget(|_| false).len(), 1);
        assert_eq!(sees(&f, TAB), ["d1"]);
        assert_eq!(sees(&f, PRIVATE), Vec::<String>::new());
    }

    /// The pages on the launcher's list, after what waits for the message loop.
    fn pages() -> Vec<String> {
        super::super::LATER.take().into_iter().for_each(|job| job());
        with(|p| p.list.iter().map(|x| x.id.clone()).collect())
    }

    #[test]
    fn a_page_outlives_its_tab_while_a_file_is_still_coming() {
        let _main = super::super::moving_live::Window::new("main");
        let other = "plugin:browser:browser::t2";
        let open = |id: &str| super::super::new_pane(id, "focus-1", id.contains("~private"), HWND::default());
        let from = |id: &str, page: &str, gen: u64, state| File { gen, ..file(id, page, Path::new("a.zip"), state) };
        let said = |n: usize| files(|f| f.list.get(n).map(|x| (x.state, x.why, x.wid.clone())));
        let (one, two) = (open(TAB), open(other));
        files(|f| f.list = vec![from("d1", TAB, one, "running"), from("d2", other, two, "done")]);
        close(other);
        assert_eq!(pages(), [TAB], "its file is there already");
        close(TAB);
        let unseen = format!("{UNSEEN}{one}");
        assert_eq!(pages(), [unseen.as_str()]);
        assert_eq!(with(|p| p.get(&unseen).map(|x| (x.wid.clone(), x.visible))), Some(("main".into(), false)), "its window may close");
        assert_eq!(said(0), Some(("running", "", "focus-1".into())));
        files(|f| f.list[0].state = "done");
        settle();
        assert_eq!(pages(), Vec::<String>::new());

        // Its browser died: no word of the file ever comes again.
        let (three, four) = (open(TAB), open(other));
        files(|f| f.list = vec![from("d3", TAB, three, "running"), from("d4", other, four, "running")]);
        close(TAB);
        died(three);
        assert_eq!(pages(), [other]);
        assert_eq!((said(0), said(1)), (Some(("stopped", UNFINISHED, "focus-1".into())), Some(("running", "", "main".into()))));
        with(|p| p.get(other).map(|x| x.gen += 1));
        settle();
        assert_eq!(said(1), Some(("stopped", UNFINISHED, "main".into())));
        with(|p| p.list.clear());

        // A private window takes its files along, and a tab of it doesn't.
        let beside = PRIVATE.replace("::t1", "::t2");
        let five = open(PRIVATE);
        open(&beside);
        files(|f| f.list = vec![from("d5", PRIVATE, five, "running")]);
        close(PRIVATE);
        assert_eq!(pages(), [beside.clone(), format!("{UNSEEN}{five}")]);
        close(&beside);
        assert_eq!(pages(), Vec::<String>::new());
        assert_eq!(said(0), None);
    }

    #[test]
    fn the_list_has_an_end() {
        let mut f = Files { last: 0, list: (0..MOST + 5).map(|n| file(&format!("d{n}"), TAB, Path::new("a"), "done")).collect() };
        assert_eq!(f.forget(|_| true).len(), 6, "room for the next one");
        assert_eq!((f.list.len(), f.list[0].id.as_str()), (MOST - 1, "d6"));
    }

    #[test]
    fn a_stopped_file_says_why() {
        assert_eq!(why(COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED), "Paused");
        assert_eq!(why(COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE), "The disk is full");
        assert_eq!(why(COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT), "The connection was lost");
        assert_eq!(why(COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT), "It couldn't be finished");
    }
}
