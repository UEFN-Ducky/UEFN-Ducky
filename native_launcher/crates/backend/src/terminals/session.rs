//! One terminal: a shell, its output kept in a capped ring, and the agent command it runs
//! (`frontend/ui_web/terminal/session.py`).
//!
//! The shell is a tokio child; its output is read as it comes by two tasks and kept in the
//! ring, so a command printing 100 MB holds at most the ring's cap and no caller waits on it.
//! An agent command is typed wrapped in begin and done markers carrying the run's tag; the
//! done marker gives its exit code.
//!
//! ponytail: pipes, not a pty (`Needs: portable-pty` for ConPTY, resize and the window's
//! websocket stream): until then these terminal paths stay on Python.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Notify};

use super::output::{agent_command_output, Decoder, Ring, DONE, RING_CHARS};

/// Printed when a PowerShell background run ends (it runs in the shell, with no process to see).
static BG_DONE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"__DUCKY_BGDONE_([0-9a-f]+)__").expect("bg done"));

/// Whether a background command typed in the shell `shell_pid` still runs (Python's
/// `background_alive`): a PowerShell run whose end mark has not shown up, or a process under
/// the shell that was not there before the first background command. `None` when the
/// process list does not show the shell, so it can't be told: the caller keeps the terminal.
pub fn background_alive_in(ran_background: bool, ps_runs_open: bool, before: &HashSet<i64>, procs: &crate::proc::Table, shell_pid: i64) -> Option<bool> {
    if !ran_background {
        return Some(false);
    }
    if ps_runs_open {
        return Some(true);
    }
    if !procs.contains_key(&shell_pid) {
        return None;
    }
    Some(crate::proc::tree(procs, shell_pid).into_iter().skip(1).any(|pid| !before.contains(&pid)))
}

/// Everything under the shell, the shell left out.
fn under(procs: &crate::proc::Table, shell_pid: i64) -> HashSet<i64> {
    crate::proc::tree(procs, shell_pid).into_iter().skip(1).collect()
}

/// An agent's command never waits on a pager or an editor (Oct 22 2026).
const AGENT_ENV: [(&str, &str); 4] = [("GIT_PAGER", "cat"), ("GH_PAGER", "cat"), ("GIT_EDITOR", "true"), ("GH_PROMPT_DISABLED", "1")];

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

/// Eight hex characters, as Python's `uuid4().hex[:8]`.
pub fn hex_id(n: usize) -> String {
    crate::api::uuid4().replace('-', "")[..n].to_string()
}

/// PowerShell's single-quoted string; the curly quotes count as quotes too.
fn ps_literal(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// `shlex.quote`.
pub fn sh_quote(text: &str) -> String {
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// The line typed for an agent's command: its output between a begin and a done marker that
/// carry `tag`. The typed line only spells the markers as format strings, so its echo never
/// matches.
pub fn wrap(shell: &str, command: &str, tag: &str, background: bool) -> String {
    let cmd = command.trim_end_matches(['\r', '\n']);
    if shell == "powershell" {
        let set = AGENT_ENV.iter().map(|(k, v)| format!("$env:{k} = '{v}';")).collect::<Vec<_>>().join(" ");
        if background {
            return format!("{set} Invoke-Expression {}; Write-Output (\"__DUCKY_{{0}}__\" -f \"BGDONE_{tag}\")\n", ps_literal(cmd));
        }
        let run = format!("$__duckyOk = $false; Invoke-Expression ({} + \"`n`$__duckyOk = `$?\")", ps_literal(cmd));
        return format!(
            "Write-Output (\"__DUCKY_{{0}}__\" -f \"BEGIN_{tag}\"); {set} $global:LASTEXITCODE = 0; {run}; \
             Write-Output (\"__DUCKY_DONE_{tag}__{{0}}__\" -f $(if ($LASTEXITCODE) {{ $LASTEXITCODE }} elseif ($__duckyOk) {{ 0 }} else {{ 1 }}))\n"
        );
    }
    let env = AGENT_ENV.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
    let run = format!("{env} eval {}", sh_quote(cmd));
    if background {
        return format!("({run}) &\n");
    }
    format!("printf '__DUCKY_%s__\\n' BEGIN_{tag}; {run}; echo __DUCKY_DONE_{tag}__$?__\n")
}

#[derive(Default)]
struct State {
    ring: Ring,
    /// Characters kept since the start, the ring's dropped ones too: a reader's mark.
    written: usize,
    busy: bool,
    alive: bool,
    exit_code: Option<i64>,
    run_tag: String,
    /// The current run's exit code once its done marker showed up.
    done: Option<i64>,
    /// The end of the last output: a done marker can be split across two reads.
    scan: String,
    last_activity: f64,
    /// An agent's background command was typed here and may still run.
    ran_background: bool,
    /// Tags of PowerShell background runs whose end mark has not shown up yet.
    ps_bg_tags: HashSet<String>,
    /// Processes under the shell before its first background command: not that command's.
    bg_before: HashSet<i64>,
}

pub struct Session {
    pub id: String,
    pub shell: String,
    pub cwd: String,
    pub title: String,
    pub hidden: bool,
    pub agent: bool,
    pub owner: String,
    pub pid: u32,
    state: Mutex<State>,
    changed: Notify,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    /// Its tab's WebSocket (`panel_misc::ws::Bridge`), once the bridge listens.
    ws_url: OnceLock<String>,
}

impl Session {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start `argv` in `cwd`, `env` set over this process's own. The shell ends with the
    /// backend (`kill_on_drop`).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(argv: &[String], shell: &str, cwd: &str, title: &str, agent: bool, hidden: bool, env: &[(String, String)]) -> Result<Arc<Session>, String> {
        let (program, args) = argv.split_first().ok_or("no shell to start")?;
        let mut command = tokio::process::Command::new(program);
        command.args(args).envs(env.iter().map(|(k, v)| (k, v))).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: a terminal never opens a window
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        let title: String = if title.trim().is_empty() { shell.to_string() } else { title.trim().chars().take(80).collect() };
        let (stop, stopped) = oneshot::channel();
        let session = Arc::new(Session {
            id: hex_id(12),
            shell: shell.to_string(),
            cwd: cwd.to_string(),
            title,
            hidden,
            agent,
            owner: String::new(),
            pid: child.id().unwrap_or_default(),
            state: Mutex::new(State { alive: true, last_activity: now(), ..State::default() }),
            changed: Notify::new(),
            stdin: tokio::sync::Mutex::new(child.stdin.take()),
            stop: Mutex::new(Some(stop)),
            ws_url: OnceLock::new(),
        });
        if let Some(out) = child.stdout.take() {
            tokio::spawn(read(Arc::clone(&session), out));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(read(Arc::clone(&session), err));
        }
        tokio::spawn(watch(Arc::clone(&session), child, stopped));
        Ok(session)
    }

    /// Output arrived: kept, and a done marker for the current run noted.
    fn keep(&self, text: &str) {
        let mut state = self.state();
        state.ring.keep(text);
        state.written += text.chars().count();
        state.last_activity = now();
        let scan = format!("{}{text}", state.scan);
        if !state.ps_bg_tags.is_empty() {
            for ended in BG_DONE.captures_iter(&scan) {
                state.ps_bg_tags.remove(&ended[1]);
            }
        }
        if state.busy && state.done.is_none() {
            let tag = state.run_tag.clone();
            state.done = DONE.captures_iter(&scan).find(|m| m[1] == tag).and_then(|m| m[2].parse().ok());
        }
        state.scan = super::output::tail_chars(&scan, 128).to_string();
        drop(state);
        self.changed.notify_waiters();
    }

    pub fn is_alive(&self) -> bool {
        self.state().alive
    }

    pub fn is_busy(&self) -> bool {
        self.state().busy
    }

    pub fn last_activity(&self) -> f64 {
        self.state().last_activity
    }

    pub fn ran_background(&self) -> bool {
        self.state().ran_background
    }

    /// Whether a background command started here still runs, from one look at the processes;
    /// once none does the terminal counts as idle again. `None`: the look can't tell.
    pub fn background_alive(&self, procs: &crate::proc::Table) -> Option<bool> {
        let mut state = self.state();
        if !state.ran_background || !state.alive {
            return Some(false);
        }
        let alive = background_alive_in(true, !state.ps_bg_tags.is_empty(), &state.bg_before, procs, i64::from(self.pid));
        if alive == Some(false) {
            state.ran_background = false;
        }
        alive
    }

    pub fn tail(&self, max_chars: usize) -> String {
        self.state().ring.tail(max_chars)
    }

    /// A streaming reader's next piece: the output after `mark` (from [`Session::output_since`]
    /// before, 0 at first) and the new mark. What the ring already dropped is gone.
    pub(crate) fn output_since(&self, mark: usize) -> (String, usize) {
        let state = self.state();
        let new = state.written.saturating_sub(mark).min(state.ring.chars());
        (state.ring.tail(new), state.written)
    }

    /// Returns once more output was kept (or the shell ended); pair with `output_since`.
    pub(crate) async fn changed(&self) {
        self.changed.notified().await
    }

    pub fn run_tag(&self) -> String {
        self.state().run_tag.clone()
    }

    /// A line of Ducky's own in the terminal's output (not typed into the shell).
    pub fn note(&self, line: &str) {
        self.keep(&format!("\r\n{line}\r\n"));
    }

    /// End what a timed-out agent command left running under this shell (the shell stays);
    /// what that was, by name, "" when nothing was left. Call from `spawn_blocking`, right
    /// after the timeout: everything under the shell then is the command's.
    pub fn stop_left_running(&self) -> String {
        let procs = crate::proc::table();
        let shell = i64::from(self.pid);
        let mut names = std::collections::BTreeSet::new();
        for kid in procs.values().filter(|proc| proc.ppid == shell && proc.pid != shell) {
            let under: Vec<String> = crate::proc::tree(&procs, kid.pid).iter().filter_map(|pid| procs.get(pid)).map(|proc| proc.name.clone()).collect();
            if crate::proc::terminate_tree(kid.pid, &kid.name) {
                names.extend(under.into_iter().filter(|name| !name.is_empty()));
            }
        }
        names.into_iter().collect::<Vec<_>>().join(", ")
    }

    pub async fn write(&self, data: &str) -> Result<(), String> {
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin.as_mut().ok_or("the terminal's shell has ended")?;
        pipe.write_all(data.as_bytes()).await.map_err(|error| error.to_string())?;
        pipe.flush().await.map_err(|error| error.to_string())?;
        let mut state = self.state();
        state.last_activity = now();
        if data.contains('\x03') {
            // Ctrl+C drops the rest of the line, a background run's end mark included.
            state.ps_bg_tags.clear();
        }
        Ok(())
    }

    /// End the shell and everything it started.
    pub fn kill(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            let _ = stop.send(());
        }
    }

    /// The tab's WebSocket URL; "" before its bridge listens.
    pub fn ws_url(&self) -> String {
        self.ws_url.get().cloned().unwrap_or_default()
    }

    /// Set once, by the manager, when the session's bridge listens.
    pub(crate) fn set_ws_url(&self, url: String) {
        let _ = self.ws_url.set(url);
    }

    pub fn to_dict(&self) -> Value {
        let state = self.state();
        json!({
            "session_id": self.id, "shell": self.shell, "cwd": self.cwd, "title": self.title, "ws_url": self.ws_url(),
            "busy": state.busy, "alive": state.alive, "exit_code": state.exit_code, "hidden": self.hidden, "owner": self.owner,
        })
    }

    /// Type an agent command and, unless `background`, wait for its done marker.
    /// `timeout_s <= 0`: wait until the shell says done.
    pub async fn run_command(&self, command: &str, background: bool, timeout_s: f64) -> Value {
        let before = if background && !self.ran_background() {
            let shell = i64::from(self.pid);
            Some(tokio::task::spawn_blocking(move || under(&crate::proc::table(), shell)).await.unwrap_or_default())
        } else {
            None
        };
        let wrapped = {
            let mut state = self.state();
            if state.busy && !background {
                return json!({"ok": false, "error": "session busy", "hint": "Wait for the current command or open another terminal."});
            }
            if !background {
                state.run_tag = hex_id(8);
                state.busy = true;
                state.done = None;
                state.scan.clear();
            }
            if let Some(before) = before.filter(|_| !state.ran_background) {
                state.bg_before = before;
            }
            state.ran_background |= background;
            let tag = if background { hex_id(8) } else { state.run_tag.clone() };
            if background && self.shell == "powershell" {
                state.ps_bg_tags.insert(tag.clone());
            }
            wrap(&self.shell, command, &tag, background)
        };
        // A window the command opens while the agent waits on it never takes the person's focus.
        let _focus = (!background).then(super::focus_guard::NoFocusSteal::hold);
        if let Err(error) = self.write(&wrapped).await {
            self.state().busy = false;
            return json!({"ok": false, "error": error});
        }
        if background {
            return json!({"ok": true, "status": "running"});
        }
        let limit = (timeout_s > 0.0).then(|| Duration::from_secs_f64(timeout_s.max(1.0)));
        let finished = match limit {
            Some(limit) => tokio::time::timeout(limit, self.until_done()).await.ok(),
            None => Some(self.until_done().await),
        };
        let output = || agent_command_output(&self.tail(RING_CHARS), &self.run_tag());
        self.state().busy = false;
        match finished {
            None => json!({"ok": false, "error": "command timed out", "output_tail": output()}),
            Some(None) => json!({"ok": false, "error": "The terminal's shell ended before the command finished.", "output_tail": output()}),
            Some(Some(code)) => json!({"ok": true, "exit_code": code, "output_tail": output()}),
        }
    }

    /// The run's exit code, or `None` when the shell ended first.
    async fn until_done(&self) -> Option<i64> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state();
                if state.done.is_some() || !state.alive {
                    return state.done;
                }
            }
            changed.await;
        }
    }
}

/// Read one of the shell's pipes into the ring until it closes. Each read is 64 KB at most,
/// so a fast writer is held back by the pipe itself, never by memory.
async fn read(session: Arc<Session>, mut pipe: impl AsyncRead + Unpin) {
    let (mut decoder, mut buffer) = (Decoder::default(), vec![0u8; 64 * 1024]);
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = decoder.push(&buffer[..n]);
                session.keep(&text);
            }
        }
    }
}

/// The shell's whole tree ends when its watch is dropped unfinished (the runtime shutting
/// down). `kill_on_drop` alone ends only Git Bash's launcher: the bash under it keeps the
/// pipes open, the runtime's blocking pipe reads never return and the process never exits.
struct EndTree(i64);

impl Drop for EndTree {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        let procs = crate::proc::table();
        if let Some(name) = procs.get(&self.0).map(|proc| proc.name.clone()) {
            crate::proc::terminate_tree(self.0, &name);
        }
    }
}

/// Wait for the shell to end, or end it (and its tree) when asked.
async fn watch(session: Arc<Session>, child: Child, stop: oneshot::Receiver<()>) {
    // Declared before the guard, so it drops after it: the launcher is still there to find
    // the tree by.
    let mut child = child;
    let mut guard = EndTree(i64::from(session.pid));
    let ended = tokio::select! {
        ended = child.wait() => Some(ended),
        _ = stop => None,
    };
    guard.0 = 0; // it ended, or the stop below ends its tree
    let code = match ended {
        Some(ended) => ended.ok().and_then(|status| status.code()),
        None => {
            let pid = i64::from(session.pid);
            // The shell's children first: a test run it started must not outlive it.
            let _ = tokio::task::spawn_blocking(move || {
                let procs = crate::proc::table();
                if let Some(name) = procs.get(&pid).map(|proc| proc.name.clone()) {
                    crate::proc::terminate_tree(pid, &name);
                }
            })
            .await;
            let _ = child.start_kill();
            child.wait().await.ok().and_then(|status| status.code())
        }
    };
    *session.stdin.lock().await = None;
    {
        let mut state = session.state();
        state.alive = false;
        state.busy = false;
        state.exit_code = code.map(i64::from);
    }
    session.changed.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typed_line_spells_its_markers_so_its_echo_never_matches() {
        let line = wrap("bash", "echo 'hi' # note", "ab12cd34", false);
        assert_eq!(
            line,
            "printf '__DUCKY_%s__\\n' BEGIN_ab12cd34; GIT_PAGER=cat GH_PAGER=cat GIT_EDITOR=true GH_PROMPT_DISABLED=1 eval 'echo '\"'\"'hi'\"'\"' # note'; echo __DUCKY_DONE_ab12cd34__$?__\n"
        );
        assert!(!DONE.is_match(&line));
        let ps = wrap("powershell", "Write-Host ‘x’", "ab", false);
        assert!(ps.contains("'Write-Host ‘‘x’’'") && ps.contains("-f \"BEGIN_ab\"") && !ps.contains("__DUCKY_BEGIN_ab__"));
        assert_eq!(wrap("bash", "sleep 5", "t", true), "(GIT_PAGER=cat GH_PAGER=cat GIT_EDITOR=true GH_PROMPT_DISABLED=1 eval 'sleep 5') &\n");
        assert_eq!(sh_quote("plain-word_1.txt"), "plain-word_1.txt");
    }

    fn procs(rows: &[(i64, i64)]) -> crate::proc::Table {
        rows.iter().map(|&(pid, ppid)| (pid, crate::proc::Proc { pid, ppid, ..Default::default() })).collect()
    }

    #[test]
    fn only_what_a_background_command_started_keeps_its_terminal() {
        let before: HashSet<i64> = [20].into();
        // The shell 10, a process 20 that was there before, and 30 the dev server started later.
        let table = procs(&[(10, 1), (20, 10), (30, 20)]);
        assert_eq!(background_alive_in(true, false, &before, &table, 10), Some(true));
        assert_eq!(background_alive_in(true, false, &before, &procs(&[(10, 1), (20, 10)]), 10), Some(false));
        assert_eq!(background_alive_in(false, true, &before, &table, 10), Some(false));
        // A PowerShell run with no process to see still runs until its end mark.
        assert_eq!(background_alive_in(true, true, &before, &procs(&[(10, 1)]), 10), Some(true));
        // A process list that can't see the shell can't tell: never a reason to close.
        assert_eq!(background_alive_in(true, false, &before, &procs(&[]), 10), None);
        assert_eq!(BG_DONE.captures_iter("x __DUCKY_BGDONE_ab12__\r\n").map(|m| m[1].to_string()).collect::<Vec<_>>(), ["ab12"]);
    }

    #[tokio::test]
    async fn a_reader_gets_each_piece_of_output_once() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        let (_, mark) = session.output_since(0);
        session.note("one");
        let (first, mark) = session.output_since(mark);
        assert_eq!(first, "\r\none\r\n");
        assert_eq!(session.output_since(mark), (String::new(), mark));
        session.note("two");
        assert_eq!(session.output_since(mark).0, "\r\ntwo\r\n");
        session.kill();
    }

    fn shell() -> (Vec<String>, &'static str) {
        if cfg!(windows) {
            let ps = super::super::shells::resolve_shell("powershell", true).expect("PowerShell");
            (ps, "powershell")
        } else {
            (vec!["sh".into()], "bash")
        }
    }

    #[tokio::test]
    async fn a_command_reports_its_exit_code_and_its_own_output() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        let ran = session.run_command("echo first", false, 60.0).await;
        assert_eq!((ran["ok"].clone(), ran["exit_code"].clone()), (json!(true), json!(0)), "{ran}");
        assert_eq!(ran["output_tail"], "first");
        let failed = session.run_command(if label == "powershell" { "cmd /c exit 3" } else { "sh -c 'exit 3'" }, false, 60.0).await;
        assert_eq!(failed["exit_code"], 3, "{failed}");
        session.kill();
        for _ in 0..100 {
            if !session.is_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!session.is_alive());
        assert_eq!(session.write("x\n").await, Err("the terminal's shell has ended".into()));
    }

    #[tokio::test]
    async fn a_flood_of_output_stays_under_the_cap_and_other_work_goes_on() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        // ~100 MB of output.
        let flood = if label == "powershell" {
            "$l = 'x' * 1000; foreach ($i in 1..100000) { [Console]::Out.WriteLine($l) }"
        } else {
            "i=0; l=$(printf '%01000d' 0); while [ $i -lt 100000 ]; do echo $l; i=$((i+1)); done"
        };
        let run = { let session = Arc::clone(&session); tokio::spawn(async move { session.run_command(flood, false, 600.0).await }) };
        // Meanwhile a timer keeps its time: nothing here blocks the runtime.
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        let ran = run.await.unwrap();
        assert_eq!(ran["exit_code"], 0, "{}", ran["error"]);
        assert!(session.state().ring.chars() <= RING_CHARS);
        session.kill();
    }
}
