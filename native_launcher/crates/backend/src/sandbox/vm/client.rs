//! The client that talks to the engine: one program per question, and how many at once.

use super::*;

/// Runs `podman <args>` for the engine. The real one is [`EngineClient`]; tests fake it.
pub trait Client: Send + Sync {
    /// `args` after the client's own first arguments, `env` added to its environment. Ends with
    /// `TimedOut` past `timeout` and `Cancelled` once `cancel` is set, the process killed.
    fn run(&self, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult>;

    /// `service cluster-start`: this owner's kind cluster. Never a podman step.
    fn start_cluster(&self, owner: &OwnerKey) -> Value {
        block_on(|| cluster::MACHINE.start_cluster(owner))
            .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("the cluster start did not run: {e}")}))
    }

    /// `service transfer`: an image archive in or out; stops once `cancel` is set.
    fn transfer(&self, owner: &OwnerKey, args: &[String], cancel: &AtomicBool) -> Result<Value, String> {
        super::super::image_archive::run_transfer(owner, args, cancel)
    }

    /// A service job's `compose …` step (`project_services::service_jobs`). By default the
    /// client's own run; the engine's client runs it where stacks run compose.
    fn compose(&self, owner: &OwnerKey, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
        let _ = owner;
        self.run(args, env, timeout, cancel)
    }
}

/// A `compose -p <project> [-f <file>] …` step as compose's own arguments (no `compose`) and
/// its stdin: the file goes in as `-f -`, since compose may run inside the machine, where a PC
/// path does not exist.
pub(super) fn compose_on_stdin(args: &[String]) -> VmResult<(Vec<String>, Option<Vec<u8>>)> {
    let mut args = args.get(1..).unwrap_or_default().to_vec();
    let Some(at) = args.iter().position(|a| a == "-f").filter(|at| *at + 1 < args.len()) else { return Ok((args, None)) };
    #[allow(clippy::disallowed_methods)] // a small file, on the job's blocking thread
    let bytes = std::fs::read(&args[at + 1]).map_err(|e| VmError::BadRequest { reason: format!("the checked compose copy can't be read ({e}); preview again") })?;
    args[at + 1] = "-".into();
    Ok((args, Some(bytes)))
}

/// Runs one future to its end on a thread of its own (callers here are blocking).
pub(super) fn block_on<F: Future>(make: impl FnOnce() -> F + Send) -> Result<F::Output, String>
where
    F::Output: Send,
{
    std::thread::scope(|s| {
        s.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            Ok(rt.block_on(make()))
        })
        .join()
        .unwrap_or_else(|_| Err("it stopped unexpectedly".into()))
    })
}

/// A cluster or transfer answer as a job's result: its JSON out, or its own sentence as the failure.
pub(super) fn answer_job(answer: Result<Value, String>) -> JobResult {
    match answer {
        Ok(value) => JobResult { exit_code: 0, stdout: value.to_string().into_bytes(), stderr: Vec::new() },
        Err(why) => JobResult { exit_code: 1, stdout: Vec::new(), stderr: why.into_bytes() },
    }
}

/// How long a build's unfinished line waits for its end before it is shown as it stands.
pub(super) const LINE_WAIT: Duration = Duration::from_secs(1);

/// The running build's feed when `args` are that build. A job may run other podman calls on
/// the same thread (a probe, a check): their output is not the build's.
pub(super) fn build_feed(args: &[String], feed: Option<Arc<build::Feed>>) -> Option<Arc<build::Feed>> {
    let first = |n: usize| args.get(n).map(String::as_str);
    // `build::start`: as it is, or one quoted command for the machine's shell (Windows).
    let is_build = first(0) == Some("build") || (first(0) == Some("machine") && first(1) == Some("ssh") && args.last().is_some_and(|command| command.contains("'podman' 'build' ")));
    feed.filter(|_| is_build)
}

/// A running podman's output on its way to the build's feed, in the order it is read.
pub(super) struct Live(pub(super) Mutex<LiveState>);

pub(super) struct LiveState {
    pub(super) feed: Option<Arc<build::Feed>>,
    /// When stdout's and stderr's unfinished line last grew, and its last byte.
    pub(super) unfinished: [Option<(Instant, u8)>; 2],
}

impl Live {
    pub(super) fn new(feed: Option<Arc<build::Feed>>) -> Self {
        Self(Mutex::new(LiveState { feed, unfinished: [None, None] }))
    }

    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The feed joins pieces into whole lines and masks each one.
    pub(super) fn piece(&self, stderr: bool, bytes: &[u8]) {
        let mut state = self.state();
        let Some(feed) = state.feed.clone() else { return };
        feed.push(stderr, bytes);
        state.unfinished[usize::from(stderr)] = bytes.last().filter(|b| !matches!(b, b'\n' | b'\r')).map(|b| (Instant::now(), *b));
    }

    /// Shows a line that has waited [`LINE_WAIT`] without its end (`Downloading... `). Only one
    /// that stops where words do: a line cut inside a word may hold half a secret, which no
    /// mask recognises, so it waits for its end.
    pub(super) fn show_waiting(&self, now: Instant) {
        let mut state = self.state();
        let Some(feed) = state.feed.clone() else { return };
        for stderr in [false, true] {
            let slot = &mut state.unfinished[usize::from(stderr)];
            if slot.is_some_and(|(at, last)| now.saturating_duration_since(at) >= LINE_WAIT && b" \t.:%)]>?!".contains(&last)) {
                *slot = None;
                feed.push(stderr, b"\n");
            }
        }
    }

    /// Nothing is fed after this returns. A stopped podman's pipe can stay open (Windows' ssh),
    /// and its reader would outlive the build, whose mask is gone by then.
    pub(super) fn stop(&self) {
        self.state().feed = None;
    }
}

/// Reads `pipe` to its end on a thread of its own: each piece goes to `live` at once, all of
/// it is the answer.
pub(super) fn drain(pipe: Option<impl std::io::Read + Send + 'static>, live: &Arc<Live>, stderr: bool) -> std::thread::JoinHandle<Vec<u8>> {
    let live = Arc::clone(live);
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let Some(mut pipe) = pipe else { return all };
        let mut piece = [0u8; 8192];
        loop {
            match pipe.read(&mut piece) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&piece[..n]);
                    live.piece(stderr, &piece[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        all
    })
}

/// The engine's own podman client (`engine::podman` for its OS and machine), built per run so
/// a client that setup or an update moved is the one used. Never a shell.
pub struct EngineClient {
    pub which: Machine,
    pub os: Os,
    pub machine: String,
}

/// The guest side of a Lima call with variables: `limactl shell` passes none of its own into
/// the VM, so they come over stdin ([`guest_vars`]), never argv or a log. Podman's path and
/// arguments are positionals before the first variable is set, so no variable changes what
/// runs. The `exec` is stdin's last line: input that was cut off ends in the error below, not
/// in a container that lacks a variable.
pub(super) const GUEST_VARS_SCRIPT: &str = r#"set -- "$(command -v podman)" "$@"
eval "$(cat)"
echo "Ducky: the variables did not reach the Linux VM whole" >&2
exit 125"#;

/// Runs `work` to its end on a thread and a small runtime of its own, for callers that block
/// (and may stand inside a runtime already). None: no runtime could be made.
pub(crate) fn on_own_thread<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Option<T> {
    let ran = std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().ok().map(|rt| rt.block_on(work)));
    ran.join().ok().flatten()
}

/// Runs blocking `work` that makes a runtime of its own ([`engine::block_limited`]) on a plain
/// thread and waits: a job may come from an async caller, where a second runtime panics. None:
/// `work` panicked.
pub(super) fn on_plain_thread<T: Send>(work: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| scope.spawn(work).join()).ok()
}

/// `args` of a new container with this PC's own words: the company certificates and whether the
/// proxy's variables go in. They stand first, so what the caller names wins. Every other command
/// is as it was, and a container that brings the certificates already gets them once.
pub(super) fn with_house_flags(args: &[String], certs: &[String], proxy: &[String]) -> Vec<String> {
    let at = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["run" | "create", ..] => 1,
        ["container", "run" | "create", ..] => 2,
        _ => return args.to_vec(),
    };
    let mut out = args.to_vec();
    let has_certs = certs.first().is_some_and(|volume| args.contains(volume));
    let own = proxy.iter().chain(certs.iter().filter(|_| !has_certs)).cloned();
    out.splice(at..at, own.collect::<Vec<_>>());
    out
}

/// Variables that change what Podman in the VM reads, runs or talks to. An agent names a
/// container's variables and its sandbox folder is in the VM: a `CONTAINERS_CONF` there would
/// be its own Podman settings.
pub(super) fn steers_podman(name: &str) -> bool {
    const NAMES: [&str; 13] = [
        "PATH", "HOME", "TMPDIR", "BASH_ENV", "REGISTRY_AUTH_FILE", "DOCKER_CONFIG", "DOCKER_HOST", "STORAGE_DRIVER", "STORAGE_OPTS", "GCONV_PATH", "GLIBC_TUNABLES",
        "NOTIFY_SOCKET", "DBUS_SESSION_BUS_ADDRESS",
    ];
    const FAMILIES: [&str; 9] = ["XDG_", "LD_", "CONTAINER_", "CONTAINERS_", "_CONTAINERS_", "PODMAN_", "_PODMAN_", "BUILDAH_", "LISTEN_"];
    NAMES.contains(&name) || FAMILIES.iter().any(|family| name.starts_with(family))
}

/// The same for Windows' own client, which runs on the PC: it also finds its settings, its
/// connection and its own files by the person's folders. Windows reads names without case.
pub(super) fn steers_windows_podman(name: &str) -> bool {
    const FOLDERS: [&str; 9] = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "PATHEXT"];
    let name = name.to_ascii_uppercase();
    steers_podman(&name) || FOLDERS.contains(&name.as_str())
}

/// A variable name no shell can export but a container can have: `discovery.type`.
pub(super) fn dotted(name: &str) -> bool {
    name.contains(['.', '-']) && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Where the guest's podman reads the [`dotted`] variables from: an open file of its own, never
/// an argument.
pub(super) const DOTTED_FILE: &str = "/dev/fd/9";

/// `args` and the stdin text that hand Podman the variables `vars` ([`dotted`]) as an env file.
pub(super) fn dotted_vars(args: &[String], vars: &[(String, String)]) -> VmResult<(Vec<String>, String)> {
    let mut text = String::from("exec 9<<'DUCKY_VARS'\n");
    for (name, value) in vars {
        if value.contains(['\n', '\r', '\0']) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't have a value of several lines: a name with a dot takes one line") });
        }
        text.push_str(&format!("{name}={value}\n"));
    }
    text.push_str("DUCKY_VARS\n");
    let (mut out, mut at, mut place) = (Vec::with_capacity(args.len()), 0, None);
    while at < args.len() {
        if args[at] == "-e" && args.get(at + 1).is_some_and(|name| vars.iter().any(|(var, _)| var == name)) {
            place.get_or_insert(out.len());
            at += 2;
            continue;
        }
        out.push(args[at].clone());
        at += 1;
    }
    if let Some(place) = place {
        out.splice(place..place, ["--env-file".to_string(), DOTTED_FILE.to_string()]);
    }
    Ok((out, text))
}

/// `env` as the stdin of [`GUEST_VARS_SCRIPT`]. A refusal names the variable, never its value.
pub(super) fn guest_vars(env: &[(String, String)]) -> VmResult<Vec<u8>> {
    let mut out = String::new();
    for (name, value) in env {
        // The name is shell text: nothing but a plain name gets there.
        let plain = !name.starts_with(|c: char| c.is_ascii_digit()) && !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !plain {
            return Err(VmError::BadRequest { reason: format!("{name:?} can't be the name of a variable here: use letters, digits and _, not starting with a digit") });
        }
        if steers_podman(name) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't be set here: Podman in Ducky's Linux VM reads it itself. Set it in the image or in the start command") });
        }
        out.push_str(&format!("export {name}={}\n", names::sh_quote(value)));
    }
    out.push_str("exec \"$@\" </dev/null\n");
    Ok(out.into_bytes())
}

/// The podman client's call with `env`, and its stdin. Windows' client runs on the PC and
/// reads its own environment; Lima's is in the VM.
pub(super) fn client_call(os: Os, paths: &engine::Paths, machine: &str, args: &[String], env: &[(String, String)]) -> VmResult<(std::process::Command, Option<Vec<u8>>)> {
    let mut podman = engine::podman(os, paths, machine);
    if !os.lima() || env.is_empty() {
        if let Some((name, _)) = env.iter().find(|(name, _)| steers_windows_podman(name)) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't be set here: Ducky's Podman on this PC reads it itself. Set it in the image or in the start command") });
        }
        let mut cmd = podman.command(args);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        return Ok((cmd, None));
    }
    let (odd, env): (Vec<_>, Vec<_>) = env.iter().cloned().partition(|(name, _)| dotted(name));
    let mut vars = guest_vars(&env)?;
    let mut args = args.to_vec();
    if !odd.is_empty() {
        let (given, text) = dotted_vars(&args, &odd)?;
        args = given;
        vars = [text.into_bytes(), vars].concat();
    }
    podman.first_args.pop(); // "podman": the script finds it
    let mut all: Vec<String> = ["sh", "-c", GUEST_VARS_SCRIPT, "ducky"].map(String::from).to_vec();
    all.extend(args.iter().cloned());
    Ok((podman.command(&all), Some(vars)))
}

/// Runs `cmd` to its end, its timeout or a cancel; `stdin` goes in whole, `feed` gets its
/// output while it runs.
#[allow(clippy::disallowed_methods)] // runs a program on a blocking caller's thread, as engine.rs
pub(super) fn run_client(mut cmd: std::process::Command, stdin: Option<Vec<u8>>, timeout: Duration, cancel: &Cancel, feed: Option<Arc<build::Feed>>) -> VmResult<JobResult> {
    use std::process::Stdio;
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| VmError::Refused {
        reason: format!("Ducky's podman client did not start: {e}"),
        fix: "Set the Linux VM up again in the Sandbox tab.".into(),
    })?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // On its own thread: a client that is slow to read holds up no cancel or timeout. One
        // that ended without reading says why itself.
        std::thread::spawn(move || std::io::Write::write_all(&mut pipe, &bytes));
    }
    let live = Arc::new(Live::new(feed));
    let (out, err) = (drain(child.stdout.take(), &live, false), drain(child.stderr.take(), &live, true));
    let deadline = Instant::now() + timeout;
    // ponytail: kills podman itself; a child it started (Windows' ssh to the machine) ends with its pipe.
    let stopped = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(VmError::Refused { reason: format!("podman: {e}"), fix: "Try again.".into() }),
        }
        if let Some(reason) = cancel.reason() {
            break Err(VmError::Cancelled(reason));
        }
        if Instant::now() >= deadline {
            break Err(VmError::TimedOut { after: timeout });
        }
        live.show_waiting(Instant::now());
        std::thread::sleep(Duration::from_millis(20));
    };
    if stopped.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        live.stop();
    }
    let status = stopped?;
    Ok(JobResult { exit_code: status.code().unwrap_or(-1), stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

impl Client for EngineClient {
    fn run(&self, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
        let args = &with_house_flags(args, &super::super::certs::run_flags(), &super::super::proxy::podman_flags());
        let (cmd, stdin) = client_call(self.os, &engine::Paths::of(&self.which), &self.machine, args, env)?;
        // Asked here: the feed belongs to the thread the build called on.
        run_client(cmd, stdin, timeout, cancel, build_feed(args, build::feed()))
    }

    /// `podman compose` on the PC only reaches the machine's pipe, which a Windows PC may not
    /// answer; stacks' runner goes there or inside the machine (`compose::route_windows`).
    fn compose(&self, owner: &OwnerKey, args: &[String], _env: &[(String, String)], timeout: Duration, _cancel: &Cancel) -> VmResult<JobResult> {
        use stacks::Runner;
        let (args, stdin) = compose_on_stdin(args)?;
        let runner = stacks::live_runner(&owner.chat).map_err(|reason| VmError::Refused { reason, fix: "Preview the stack again, then apply.".into() })?;
        // ponytail: a cancel waits for the compose run; its timeout still ends it.
        Ok(match runner.compose(&args, stdin.as_deref(), timeout.as_secs().max(1)) {
            Ok(out) => JobResult { exit_code: 0, stdout: out.into_bytes(), stderr: Vec::new() },
            Err(why) => JobResult { exit_code: 1, stdout: Vec::new(), stderr: why.into_bytes() },
        })
    }
}

/// Windows starts a program with one command line of at most this many UTF-16 units.
pub(super) const WINDOWS_COMMAND_LINE: usize = 32_767;
/// Kept free of it for the client's own path and first arguments.
pub(super) const CLIENT_ROOM: usize = 1_024;

/// On Windows a job whose arguments cannot fit one command line is refused with the reason,
/// before anything starts (the OS would only answer error 206, "the filename or extension is
/// too long"). Elsewhere the limits are far higher and the OS's own answer stands.
pub(super) fn fits_command_line(os: Os, args: &[String]) -> VmResult<()> {
    if os != Os::Windows {
        return Ok(());
    }
    // Quoting adds at most two quotes and a space per argument and doubles a quote or backslash.
    let units: usize = args.iter().map(|a| a.encode_utf16().count() + a.matches(['"', '\\']).count() + 3).sum();
    if units + CLIENT_ROOM <= WINDOWS_COMMAND_LINE {
        return Ok(());
    }
    Err(VmError::BadRequest {
        reason: format!(
            "the job's arguments are about {units} characters, and Windows starts a program with at most {WINDOWS_COMMAND_LINE}. Put the data in a file the job reads, not in an argument"
        ),
    })
}

/// One operation's run: its answer once done, and its cancel request.
#[derive(Default)]
pub(super) struct Slot {
    pub(super) answer: Mutex<Option<VmResult<JobResult>>>,
    pub(super) done: std::sync::Condvar,
    pub(super) cancel: Cancel,
}

/// Runs by `OperationKey`: the same key twice runs once and both callers get its answer.
#[derive(Default)]
pub(super) struct Jobs {
    pub(super) slots: Mutex<Slots>,
}

/// Running jobs by key, and finished answers kept, oldest first, for a repeated key.
#[derive(Default)]
pub(super) struct Slots {
    pub(super) by_key: HashMap<OperationKey, Arc<Slot>>,
    pub(super) finished: std::collections::VecDeque<(OperationKey, usize)>,
    pub(super) bytes: usize,
}

/// Finished answers kept for a repeated key: a retry comes soon after, so the newest few are
/// enough. Kept answers hold their whole output (an inventory `ps` is kilobytes): unbounded
/// in a long session they were the backend's steady growth (S9.26 soak, ~32 KiB per
/// image-run start/stop), so both the count and the bytes are capped.
// ponytail: oldest out first; a key repeated after this many others runs again.
pub(super) const KEPT_ANSWERS: usize = 256;
pub(super) const KEPT_BYTES: usize = 256 << 10;

impl Slots {
    /// `op` finished with `out`: keep it, and let the oldest go past the caps (the newest stays).
    pub(super) fn finished(&mut self, op: &OperationKey, out: &VmResult<JobResult>) {
        let size = op.0.len() + out.as_ref().map_or(0, |r| r.stdout.len() + r.stderr.len());
        self.finished.push_back((op.clone(), size));
        self.bytes += size;
        while self.finished.len() > 1 && (self.finished.len() > KEPT_ANSWERS || self.bytes > KEPT_BYTES) {
            let Some((old, size)) = self.finished.pop_front() else { break };
            self.bytes -= size;
            self.by_key.remove(&old);
        }
    }
}

impl Jobs {
    pub(super) fn once(&self, op: &OperationKey, work: impl FnOnce(&Cancel) -> VmResult<JobResult>) -> VmResult<JobResult> {
        let (slot, mine) = {
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            match slots.by_key.get(op) {
                Some(slot) => (Arc::clone(slot), false),
                None => {
                    let slot = Arc::new(Slot::default());
                    slots.by_key.insert(op.clone(), Arc::clone(&slot));
                    (slot, true)
                }
            }
        };
        if mine {
            let out = work(&slot.cancel);
            *slot.answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(out.clone());
            slot.done.notify_all();
            self.slots.lock().unwrap_or_else(|p| p.into_inner()).finished(op, &out);
            // The job's blocking thread, no lock held: free pages go back to the OS (Linux).
            crate::cli::release_freed_memory();
            return out;
        }
        let mut answer = slot.answer.lock().unwrap_or_else(|p| p.into_inner());
        while answer.is_none() {
            answer = slot.done.wait(answer).unwrap_or_else(|p| p.into_inner());
        }
        answer.clone().unwrap_or(Err(VmError::Unavailable { op: "run" }))
    }

    pub(super) fn cancel(&self, op: &OperationKey, reason: CancelReason) -> VmResult<()> {
        let slot = self.slots.lock().unwrap_or_else(|p| p.into_inner()).by_key.get(op).cloned();
        let slot = slot.ok_or_else(|| VmError::NotFound { name: format!("operation {}", op.0) })?;
        slot.cancel.set(reason);
        Ok(())
    }
}

/// Podman jobs this Ducky runs in the machine at once; the next ones wait their turn. Every
/// container start forks its helpers in the machine at the same moment (conmon, pasta, crun,
/// then the program), and with five processes' jobs landing together a start failed there
/// with "fork/exec /usr/bin/pasta: resource temporarily unavailable" (S9.3, Dec 2026). 8
/// keeps one Ducky's burst small and still lets several chats run side by side.
// ponytail: a judged number, per Ducky process: the limit the machine hit was not measured,
// and another Ducky process is not counted (its overload is answered by `no_room`). A long
// job holds its place, so the ninth waits [`JOB_WAKE_WAIT`] at most and is then told the VM
// is busy; separate short and long jobs if that shows.
pub const JOBS_AT_ONCE: usize = 8;

/// How many jobs are running in the machine, for [`JOBS_AT_ONCE`].
#[derive(Default)]
pub(super) struct Room {
    pub(super) running: Mutex<usize>,
    pub(super) freed: std::sync::Condvar,
}

/// One job's place in the [`Room`], given back when the job ends.
pub(super) struct Place<'a>(pub(super) &'a Room);

impl Room {
    /// Take a place, waiting up to `wait` for one while `limit` jobs run. The job's own
    /// timeout starts after this. A cancelled job stops waiting.
    pub(super) fn enter(&self, limit: usize, wait: Duration, cancel: &Cancel) -> VmResult<Place<'_>> {
        let deadline = Instant::now() + wait;
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        while *running >= limit {
            if let Some(reason) = cancel.reason() {
                return Err(VmError::Cancelled(reason));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(VmError::Refused {
                    reason: format!("the sandbox VM is busy: {limit} jobs are already running in it"),
                    fix: "Try again when one of them has ended.".into(),
                });
            }
            // Short waits: a cancel is seen without anyone signalling.
            running = self.freed.wait_timeout(running, left.min(Duration::from_millis(100))).unwrap_or_else(|p| p.into_inner()).0;
        }
        *running += 1;
        Ok(Place(self))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
        self.0.freed.notify_one();
    }
}

/// Podman could not start one more process in the machine (its own `Error:` line, exit 125
/// or 126): the machine is out of room, which is not the job's failure. A program's own
/// output with the same words is left as it is.
pub(super) fn no_room(out: &JobResult) -> Option<VmError> {
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
    ((out.exit_code == 125 || out.exit_code == 126) && last.starts_with("Error:") && last.contains("resource temporarily unavailable")).then(|| VmError::Refused {
        reason: "the sandbox VM is busy: it had no room to start another process".into(),
        fix: "Try again in a moment; stop containers you no longer need.".into(),
    })
}
