//! Clones, empties, looks into, exports and imports a volume.
//!
//! Every action starts at [`Volumes::own`]: another chat's volume answers as an unknown one.
//! Copies go through `backup.rs` (a checked archive, read back and compared), so a clone, an
//! export and an import are proven the same way a backup is. Containers that use the volume are
//! stopped only while it is read or changed, and [`with_users_stopped`] starts them again
//! however the work ended.
//!
//! Files of a volume are read by a short-lived helper container of Ducky's own image: no
//! network, a read-only root, the volume read-only unless a change was asked for while nobody
//! uses it. Their content goes to the person's page only, never to an agent.
//!
//! Slow work runs as a tab job (`tab-volume-…`, read with `sandbox_job`): a page call ends
//! after 30 s. [`cancel`] and [`progress`] take that job's id.

#![allow(clippy::disallowed_methods)] // sync code; `tab` runs all of it inside spawn_blocking or a job's own thread

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::backup::{self, Backup, Consistency, Entry, EntryKind, Limits, Source, VolumeIo};
use super::panel::{refusal, unsupported};
use super::volumes::{Kind, Volume, Volumes};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Most bytes of a text file the page shows, and the largest one it can edit.
const TEXT_BYTES: usize = 64 * 1024;
/// Most entries read from one folder.
const DIR_ENTRIES: usize = 10_000;
/// The label of the helper containers, so a crash's leftovers are found.
const HELPER_LABEL: &str = "ducky.helper=volume";
/// In an error: the volume is not as it was.
const NOT_PUT_BACK: &str = "could not be put back";

// ── the engine ──────────────────────────────────────────────────────────────

/// One container that mounts the volume.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Use {
    id: String,
    container: String,
    /// `<stack>/<service>`, or the lone container's own name.
    service: String,
    image: String,
    ports: Vec<String>,
    path: String,
    writes: bool,
    running: bool,
    /// The chat its `ducky.chat` label names; empty for a container Ducky did not make.
    chat: String,
}

/// What this module needs from Podman; a fake in tests.
trait Engine {
    fn io(&self) -> &dyn VolumeIo;
    fn users(&self, volume: &str) -> Result<Vec<Use>, String>;
    fn stop(&self, id: &str) -> Result<(), String>;
    fn start(&self, id: &str) -> Result<(), String>;
    /// Runs `script` in a helper with the volume at `/v`; its output goes to `out`. Answers the
    /// script's own exit code; an `Err` means the helper itself did not run.
    fn helper(&self, volume: &str, help: &Help, out: &mut dyn Write) -> Result<i32, String>;
}

struct Help<'a> {
    script: &'static str,
    args: &'a [&'a str],
    input: &'a [u8],
    /// Mount the volume so it can be changed.
    write: bool,
    seconds: u32,
}

// The scripts' own exit codes.
const MISSING: i32 = 44;
const OUTSIDE: i32 = 45;
const NOT_A_FILE: i32 = 46;
const CHANGED: i32 = 47;

/// `$1` a path in the volume, `$2` most entries, `$3` most bytes. Answers `d` NUL and the
/// entries, or `f<size>` NUL and the file's first bytes.
const LOOK: &str = r#"p=$(realpath -e -- "/v$1" 2>/dev/null) || exit 44
case "$p/" in /v/*) ;; *) exit 45 ;; esac
if [ -d "$p" ]; then
  printf 'd\0'
  find "$p" -mindepth 1 -maxdepth 1 -printf '%y\t%s\t%f\0' | head -z -n "$2"
elif [ -f "$p" ]; then
  printf 'f%s\0' "$(stat -c %s "$p")"
  head -c "$3" "$p"
else
  exit 46
fi"#;

/// `$1` a file: all of it.
const READ: &str = r#"p=$(realpath -e -- "/v$1" 2>/dev/null) || exit 44
case "$p" in /v/*) ;; *) exit 45 ;; esac
[ -f "$p" ] || exit 46
exec cat "$p""#;

/// `$1` a file, `$2` the SHA-256 it had when it was read, `$3` the new text's size. The new
/// text is complete beside the file before it takes its place, with the same owner and mode.
const WRITE: &str = r#"p=$(realpath -e -- "/v$1" 2>/dev/null) || exit 44
case "$p" in /v/*) ;; *) exit 45 ;; esac
[ -f "$p" ] || exit 46
[ "$(sha256sum < "$p" | cut -d' ' -f1)" = "$2" ] || exit 47
t=$(mktemp "$(dirname "$p")/.ducky-XXXXXX") || exit 48
trap 'rm -f "$t"' EXIT
cat > "$t" && [ "$(stat -c %s "$t")" = "$3" ] && chown --reference="$p" "$t" && chmod --reference="$p" "$t" && mv -f -- "$t" "$p" || exit 48"#;

/// `$1` the folder, `$2` the entry in it. A link is removed itself, never what it points to.
const REMOVE: &str = r#"d=$(realpath -e -- "/v$1" 2>/dev/null) || exit 44
case "$d/" in /v/*) ;; *) exit 45 ;; esac
[ -e "$d/$2" ] || [ -L "$d/$2" ] || exit 44
rm -rf -- "$d/$2" || exit 48"#;

const CLEAR: &str = r#"find /v -mindepth 1 -delete && [ -z "$(ls -A /v)" ] || exit 48"#;

/// Ducky's Podman.
struct Podman {
    io: backup::PodmanIo,
}

impl Podman {
    /// Only an engine that already runs: a look at a volume never wakes the VM.
    fn started() -> Option<Podman> {
        super::panel::podman_io().map(|io| Podman { io })
    }

    fn text(&self, args: &[&str], seconds: u64) -> Result<String, String> {
        let mut out = Vec::new();
        let (code, said) = run((self.io.podman)(args), &[], &mut out, Duration::from_secs(seconds))?;
        if code == 0 { Ok(String::from_utf8_lossy(&out).into_owned()) } else { Err(format!("podman {} failed: {said}", args[0])) }
    }

    fn image_ready(&self) -> bool {
        self.text(&["image", "exists", &super::vm::image::box_image()], 20).is_ok()
    }

    /// Helpers a crash left behind. A running one ends by itself (`--timeout`).
    fn sweep(&self) {
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        {
            let mut last = locked(&LAST);
            if last.is_some_and(|at| at.elapsed() < Duration::from_secs(600)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let label = format!("label={HELPER_LABEL}");
        let _ = self.text(&["container", "prune", "--force", "--filter", &label, "--filter", "until=10m"], 20);
    }
}

/// The helper's `podman` words. Fewer rights than any container of a chat: no network, a
/// read-only root, only what root needs to read and change other users' files.
fn helper_args(volume: &str, help: &Help, image: &str) -> Vec<String> {
    let seconds = help.seconds.to_string();
    let mount = format!("{volume}:/v{}", if help.write { "" } else { ":ro" });
    let mut args = vec!["run", "--rm"];
    if !help.input.is_empty() {
        args.push("-i");
    }
    args.extend(["--label", HELPER_LABEL, "--network", "none", "--pull", "never", "--read-only", "--log-driver", "none"]);
    args.extend(["--cap-drop", "all", "--cap-add", "DAC_OVERRIDE"]);
    if help.write {
        args.extend(["--cap-add", "FOWNER", "--cap-add", "CHOWN"]);
    }
    args.extend(["--security-opt", "no-new-privileges", "--timeout", &seconds, "-v", &mount, image, "sh", "-c", help.script, "sh"]);
    args.extend(help.args);
    args.into_iter().map(String::from).collect()
}

impl Engine for Podman {
    fn io(&self) -> &dyn VolumeIo {
        &self.io
    }

    fn users(&self, volume: &str) -> Result<Vec<Use>, String> {
        let filter = format!("volume={volume}");
        let look = || -> Result<Vec<Use>, String> {
            let ids = self.text(&["ps", "-a", "--no-trunc", "--filter", &filter, "--format", "{{.ID}}"], 20)?;
            let mut args = vec!["inspect", "--type", "container"];
            args.extend(ids.split_whitespace());
            if args.len() == 3 {
                return Ok(Vec::new());
            }
            let found: Value = serde_json::from_str(&self.text(&args, 20)?).map_err(|e| format!("podman inspect: {e}"))?;
            Ok(users_in(&found, volume))
        };
        // A container removed between the two calls fails the second: look once more.
        look().or_else(|_| look())
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        self.text(&["stop", "--time", "20", id], 60).map(|_| ())
    }

    fn start(&self, id: &str) -> Result<(), String> {
        self.text(&["start", id], 60).map(|_| ())
    }

    fn helper(&self, volume: &str, help: &Help, out: &mut dyn Write) -> Result<i32, String> {
        // `-v` makes a volume that isn't there: never through a look.
        if !self.io.exists(volume)? {
            return Err("the volume is gone from the Linux VM".into());
        }
        self.sweep();
        let args = helper_args(volume, help, &super::vm::image::box_image());
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, said) = run((self.io.podman)(&words), help.input, out, Duration::from_secs(u64::from(help.seconds) + 30))?;
        // Podman's own codes: it, or the shell, did not start.
        if (125..=127).contains(&code) { Err(format!("the helper did not start: {said}")) } else { Ok(code) }
    }
}

/// Runs `cmd` with `input`, its output into `out`; past `limit` it is killed. Bytes, never
/// text: a volume's file may be anything.
fn run(mut cmd: Command, input: &[u8], out: &mut dyn Write, limit: Duration) -> Result<(i32, String), String> {
    cmd.stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("podman did not start: {e}"))?;
    let (stdin, mut stdout, mut stderr) = (child.stdin.take(), child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let child = Mutex::new(child);
    let ended = AtomicBool::new(false);
    let late = AtomicBool::new(false);
    // Never joined: on Lima an ssh master the call left behind can hold stderr open for good.
    let said = Arc::new(Mutex::new(Vec::new()));
    let (tell, told) = std::sync::mpsc::channel();
    let into = Arc::clone(&said);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n @ 1..) = stderr.read(&mut chunk) {
            let mut text = locked(&into);
            if text.len() < 64 * 1024 {
                text.extend_from_slice(&chunk[..n]);
            }
        }
        let _ = tell.send(());
    });
    std::thread::scope(|scope| {
        if let Some(mut stdin) = stdin {
            // A program that ends early closes its side: its exit code says why.
            scope.spawn(move || drop(stdin.write_all(input)));
        }
        scope.spawn(|| {
            let deadline = Instant::now() + limit;
            while !ended.load(Ordering::Relaxed) {
                if Instant::now() >= deadline {
                    late.store(true, Ordering::Relaxed);
                    let _ = locked(&child).kill();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let copied = io::copy(&mut stdout, out);
        if copied.is_err() {
            let _ = locked(&child).kill();
        }
        drop(stdout);
        let status = loop {
            match locked(&child).try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(e.to_string()),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        ended.store(true, Ordering::Relaxed);
        let _ = told.recv_timeout(Duration::from_secs(1));
        let said = String::from_utf8_lossy(&locked(&said)).trim().to_string();
        copied.map_err(|e| e.to_string())?;
        if late.load(Ordering::Relaxed) {
            return Err(format!("podman did not answer within {} s", limit.as_secs()));
        }
        Ok((status?.code().unwrap_or(-1), said))
    })
}

/// The containers in a `podman inspect` answer that mount `volume`, Ducky's helpers left out.
fn users_in(found: &Value, volume: &str) -> Vec<Use> {
    let mut out = Vec::new();
    for c in found.as_array().into_iter().flatten() {
        let label = |key: &str| c["Config"]["Labels"][key].as_str().unwrap_or_default();
        if label("ducky.helper") == "volume" {
            continue;
        }
        let Some(mount) = c["Mounts"].as_array().into_iter().flatten().find(|m| m["Name"] == volume) else { continue };
        let container = c["Name"].as_str().unwrap_or_default().trim_start_matches('/').to_string();
        // `ducky-<chat hash>-shop` is the stack the person named `shop`.
        let stack = label("com.docker.compose.project");
        let stack = stack.strip_prefix("ducky-").and_then(|rest| rest.split_once('-')).map_or(stack, |(_, name)| name);
        let service = match (label("ducky.container"), stack, label("com.docker.compose.service")) {
            (own, _, _) if !own.is_empty() => own.to_string(),
            (_, stack, service) if !stack.is_empty() && !service.is_empty() => format!("{stack}/{service}"),
            _ => container.clone(),
        };
        let mut ports = Vec::new();
        for (inside, bound) in c["NetworkSettings"]["Ports"].as_object().into_iter().flatten() {
            let hosts: Vec<&str> = bound.as_array().into_iter().flatten().filter_map(|b| b["HostPort"].as_str()).collect();
            ports.push(if hosts.is_empty() { inside.clone() } else { format!("{} → {inside}", hosts.join(", ")) });
        }
        out.push(Use {
            id: c["Id"].as_str().unwrap_or_default().into(),
            service,
            image: c["ImageName"].as_str().or_else(|| c["Config"]["Image"].as_str()).unwrap_or_default().into(),
            ports,
            path: mount["Destination"].as_str().unwrap_or_default().into(),
            writes: mount["RW"].as_bool().unwrap_or(true),
            running: c["State"]["Running"].as_bool().unwrap_or(false),
            chat: label("ducky.chat").into(),
            container,
        });
    }
    out.sort_by(|a, b| (!a.writes, &a.service).cmp(&(!b.writes, &b.service)));
    out
}

// ── one action's surroundings ───────────────────────────────────────────────

struct Ctx<'a> {
    store: &'a Volumes,
    engine: &'a dyn Engine,
    /// The volume's own chat: the only one an action may touch.
    chat: &'a str,
    /// Where copies wait while they are checked.
    staging: &'a Path,
    /// The chat's folder on the Backups list.
    backups: &'a Path,
    free: &'a dyn Fn(&Path) -> u64,
    now: u64,
    cancel: &'a AtomicBool,
    /// Bytes copied so far.
    done: &'a AtomicU64,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn own(ctx: &Ctx, id: &str) -> Result<Volume, Value> {
    ctx.store.own(ctx.chat, id).map_err(|why| refusal("not_found", why, None))
}

/// The answer for work that failed: a cancelled one says so.
fn failed(ctx: &Ctx, v: &Volume, why: String) -> Value {
    if ctx.cancel.load(Ordering::Relaxed) && !why.contains(NOT_PUT_BACK) {
        return refusal("cancelled", format!("Cancelled. {} is as it was.", v.key.name), None);
    }
    refusal("failed", why, None)
}

/// One action at a time per volume: a clone must not read what an empty clears.
struct Held(String);

static HELD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn hold(v: &Volume) -> Result<Held, Value> {
    if locked(&HELD).insert(v.engine.clone()) {
        Ok(Held(v.engine.clone()))
    } else {
        Err(refusal("conflict", format!("Ducky is still working on {}; nothing was changed.", v.key.name), Some("Wait until that job ends, then try again.")))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        locked(&HELD).remove(&self.0);
    }
}

/// A private folder for one copy, gone when the work ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(root: &Path) -> Result<Scratch, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // What a crash left: a copy never takes a day.
        for old in fs::read_dir(root).into_iter().flatten().flatten() {
            let age = old.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
                let _ = fs::remove_dir_all(old.path());
            }
        }
        let dir = root.join(format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&dir).map_err(|e| format!("cannot make a folder for the copy: {e}"))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `copies` of the volume must fit where `at` is. A size nobody could measure is not checked:
/// the answer's note says so, and a full disk stops the copy and changes nothing.
fn room(ctx: &Ctx, v: &Volume, copies: u64, at: &Path) -> Result<(), Value> {
    let Some(size) = v.size else { return Ok(()) };
    let needed = (size + size / 10 + (1 << 20)).saturating_mul(copies);
    let free = (ctx.free)(at);
    if free >= needed {
        return Ok(());
    }
    let mb = |bytes: u64| bytes.div_ceil(1 << 20);
    Err(refusal("no_room", format!("{} needs {} MB free on this PC and {} MB are; nothing was changed.", v.key.name, mb(needed), mb(free)), Some("Free some space, then try again.")))
}

fn unmeasured(v: &Volume, out: &mut Value) {
    if v.size.is_none() {
        out["note"] = format!("{}'s size couldn't be measured, so the free space wasn't checked first.", v.key.name).into();
    }
}

/// The stopped users of a volume. Dropping it starts them again, a panic included.
struct Stopped<'a> {
    engine: &'a dyn Engine,
    users: Vec<Use>,
}

impl Stopped<'_> {
    /// The last stopped starts first. Answers who did not start.
    fn start(&mut self) -> Vec<String> {
        let mut left = Vec::new();
        while let Some(u) = self.users.pop() {
            if let Err(why) = self.engine.start(&u.id) {
                left.push(format!("{} ({why})", u.service));
            }
        }
        left
    }
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        self.start();
    }
}

/// Stops the containers that run with the volume, does `work`, and starts them again however it
/// ended. Answers the work's result and who did not start. A container of another chat, or one
/// Ducky did not make, is never stopped: the work is refused.
fn with_users_stopped<T>(ctx: &Ctx, v: &Volume, work: impl FnOnce() -> Result<T, String>) -> Result<(T, Vec<String>), String> {
    let running: Vec<Use> = ctx.engine.users(&v.engine)?.into_iter().filter(|u| u.running).collect();
    if let Some(other) = running.iter().find(|u| u.chat != ctx.chat) {
        return Err(format!("{} uses {} and is not one of this chat's containers, so Ducky doesn't stop it. Stop it first; nothing was changed.", other.container, v.key.name));
    }
    let mut stopped = Stopped { engine: ctx.engine, users: Vec::new() };
    for u in running {
        let (id, service) = (u.id.clone(), u.service.clone());
        // Kept before the stop: one that failed halfway is started again too.
        stopped.users.push(u);
        ctx.engine.stop(&id).map_err(|why| format!("{service} could not be stopped ({why}); nothing was changed."))?;
    }
    let done = work();
    let left = stopped.start();
    match done {
        Ok(it) => Ok((it, left)),
        Err(why) if left.is_empty() => Err(why),
        Err(why) => Err(format!("{why} These did not start again: {}.", left.join(", "))),
    }
}

fn say_left(out: &mut Value, left: &[String]) {
    if !left.is_empty() {
        out["not_started"] = json!(left);
    }
}

/// A checked archive of what `io` holds for `source`, `<dir>/<id>.tar`.
#[allow(clippy::too_many_arguments)]
fn archive(ctx: &Ctx, io: &dyn VolumeIo, source: &Source, size: u64, dir: &Path, id: &str, limits: &Limits, cancel: &AtomicBool) -> Result<Backup, String> {
    let plan = backup::preflight(io, source, size, (ctx.free)(dir), dir, &[], Consistency::WritersStopped)?;
    backup::export_volume(io, &plan, id, ctx.now, limits, &mut |bytes| ctx.done.store(bytes, Ordering::Relaxed), cancel)
}

fn source_of(v: &Volume) -> Source {
    Source { chat: v.key.chat.clone(), project: v.key.project.clone(), name: v.key.name.clone(), engine: v.engine.clone() }
}

fn copy_of(ctx: &Ctx, v: &Volume, dir: &Path) -> Result<Backup, String> {
    archive(ctx, ctx.engine.io(), &source_of(v), v.size.unwrap_or(0), dir, "copy", &Limits::default(), ctx.cancel)
}

/// A backup on the volume's own Backups list, verified before anything is cleared.
// ponytail: `panel::new_backup_id`'s form, which is private there; share it when panel.rs next changes.
fn keep_backup(ctx: &Ctx, v: &Volume) -> Result<Backup, String> {
    let name: String = v.key.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let tag: String = Sha256::digest(v.engine.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    let id = format!("{name}-{}-{tag}", ctx.now);
    let made = archive(ctx, ctx.engine.io(), &source_of(v), v.size.unwrap_or(0), ctx.backups, &id, &Limits::default(), ctx.cancel)?;
    backup::verify(&made.manifest_path, &Limits::default())
}

fn id_of(b: &Backup) -> String {
    b.manifest.archive.trim_end_matches(".tar").to_string()
}

fn files_in(entries: &[Entry]) -> usize {
    entries.iter().filter(|e| matches!(e.kind, EntryKind::File | EntryKind::Hardlink)).count()
}

/// The same files with the same content, owners and modes. The root folder is the volume's own,
/// and which of two hard links is "the link" depends on the order they are read in.
fn same(a: &[Entry], b: &[Entry]) -> bool {
    let facts = |list: &[Entry]| -> BTreeMap<String, Entry> {
        let plain = |e: &Entry| match e.kind {
            EntryKind::Hardlink => Entry { kind: EntryKind::File, link: None, ..e.clone() },
            _ => e.clone(),
        };
        list.iter().filter(|e| e.path != ".").map(|e| (e.path.clone(), plain(e))).collect()
    };
    facts(a) == facts(b)
}

fn clear(ctx: &Ctx, v: &Volume) -> Result<(), String> {
    match ctx.engine.helper(&v.engine, &Help { script: CLEAR, args: &[], input: &[], write: true, seconds: 900 }, &mut io::sink())? {
        0 => Ok(()),
        code => Err(format!("{} could not be cleared (exit {code})", v.key.name)),
    }
}

/// The volume's files become the archive's, and are read back to prove it.
fn fill(ctx: &Ctx, v: &Volume, from: &Backup, cancel: &AtomicBool) -> Result<(), String> {
    clear(ctx, v)?;
    ctx.engine.io().import(&v.engine, &mut Stoppable { inner: BufReader::new(File::open(&from.archive).map_err(|e| e.to_string())?), cancel })?;
    let dir = Scratch::new(ctx.staging)?;
    let got = archive(ctx, ctx.engine.io(), &source_of(v), 0, &dir.0, "read-back", &Limits::default(), cancel)?;
    if same(&from.manifest.entries, &got.manifest.entries) { Ok(()) } else { Err(format!("{} reads back different from the file", v.key.name)) }
}

/// After a failed change: the backup's data again. Not cancellable.
fn put_back(ctx: &Ctx, v: &Volume, why: String, kept: Option<&Backup>) -> String {
    let Some(kept) = kept else { return format!("{why}. {} {NOT_PUT_BACK}: there was no backup.", v.key.name) };
    match fill(ctx, v, kept, &AtomicBool::new(false)) {
        Ok(()) => format!("{why}. {} has its old data again.", v.key.name),
        Err(again) => format!("{why}. {} {NOT_PUT_BACK} ({again}); its data is safe in the backup {}.", v.key.name, id_of(kept)),
    }
}

/// Nobody may have started since the users were stopped.
fn quiet(ctx: &Ctx, v: &Volume) -> Result<(), String> {
    if ctx.cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let writers = ctx.engine.io().writers(&v.engine)?;
    if writers.is_empty() { Ok(()) } else { Err(format!("{} started meanwhile; {} was not changed.", writers.join(", "), v.key.name)) }
}

/// A new volume of the chat's project, filled from a checked archive. Nothing of it stays when
/// that fails.
fn new_volume(ctx: &Ctx, project: &str, name: &str, from: &Backup) -> Result<String, String> {
    let made = ctx.store.declare(ctx.chat, project, Kind::Volume, &json!({ name: null }), ctx.now)?;
    let engine = made.get(name).cloned().ok_or("the new volume got no name")?;
    let filled = backup::restore_copy(ctx.engine.io(), &from.manifest_path, ctx.chat, project, &engine, &Limits::default(), ctx.cancel);
    if let Err(why) = filled {
        let _ = ctx.store.forget(&[engine]);
        return Err(why);
    }
    let _ = ctx.store.record_sizes(&BTreeMap::from([(engine.clone(), from.manifest.archive_bytes)]));
    Ok(engine)
}

/// A new volume's name, refused before anyone is stopped: the form `Volumes::declare` takes.
fn name_free(ctx: &Ctx, project: &str, name: &str) -> Result<(), Value> {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if name.len() > 63 || !name.starts_with(plain) || !name.chars().all(|c| plain(c) || c == '-' || c == '_') {
        return Err(refusal("invalid", "A volume's name is lowercase letters, digits, - or _; nothing was made.".into(), None));
    }
    if ctx.store.access(ctx.chat, project, name).is_ok() {
        return Err(refusal("conflict", format!("{project} already has a volume named {name}; nothing was made."), Some("Pick another name.")));
    }
    Ok(())
}

// ── clone and empty ─────────────────────────────────────────────────────────

/// A second volume with the same data. Its users stop only while the source is read.
fn clone(ctx: &Ctx, id: &str, name: &str) -> Result<Value, Value> {
    let v = own(ctx, id)?;
    let _held = hold(&v)?;
    let name = name.trim();
    name_free(ctx, &v.key.project, name)?;
    // The archive, the new volume (the VM's disk is on this PC too) and its read-back.
    room(ctx, &v, 3, ctx.staging)?;
    let made = || -> Result<Value, String> {
        let dir = Scratch::new(ctx.staging)?;
        let (copy, left) = with_users_stopped(ctx, &v, || copy_of(ctx, &v, &dir.0))?;
        let engine = new_volume(ctx, &v.key.project, name, &copy)?;
        let mut out = json!({"ok": true, "volume_id": engine, "name": name, "files": files_in(&copy.manifest.entries), "bytes": copy.manifest.archive_bytes, "sha256": copy.manifest.sha256});
        say_left(&mut out, &left);
        unmeasured(&v, &mut out);
        Ok(out)
    };
    made().map_err(|why| failed(ctx, &v, why))
}

/// Clears the volume and keeps it, with everything attached to it. `typed` is its name.
fn empty(ctx: &Ctx, id: &str, typed: &str, with_backup: bool) -> Result<Value, Value> {
    let v = own(ctx, id)?;
    if typed != v.key.name {
        return Err(refusal("invalid", format!("Type the volume's name, {}, to empty it; nothing was changed.", v.key.name), None));
    }
    let _held = hold(&v)?;
    if with_backup {
        room(ctx, &v, 1, ctx.backups)?;
    }
    let work = || -> Result<Option<Backup>, String> {
        let kept = if with_backup { Some(keep_backup(ctx, &v)?) } else { None };
        quiet(ctx, &v)?;
        clear(ctx, &v).map_err(|why| put_back(ctx, &v, why, kept.as_ref()))?;
        Ok(kept)
    };
    let (kept, left) = with_users_stopped(ctx, &v, work).map_err(|why| failed(ctx, &v, why))?;
    let _ = ctx.store.record_sizes(&BTreeMap::from([(v.engine.clone(), 0)]));
    let mut out = json!({"ok": true, "volume_id": v.engine, "name": v.key.name, "backup": kept.as_ref().map(id_of)});
    say_left(&mut out, &left);
    if with_backup {
        unmeasured(&v, &mut out);
    }
    Ok(out)
}

// ── a volume to and from a file ─────────────────────────────────────────────

/// Reads until the person cancels.
struct Stoppable<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        self.inner.read(buf)
    }
}

/// Writes and hashes.
struct Hashed<W> {
    inner: W,
    hash: Sha256,
    bytes: u64,
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A file that takes its name only when it is complete; until then it is removed on drop.
struct Partial {
    part: PathBuf,
    to: PathBuf,
}

impl Partial {
    fn new(to: &Path) -> Result<(Partial, File), String> {
        let name = to.file_name().filter(|_| to.is_absolute() && !to.is_dir()).ok_or("pick a file, with its full path")?;
        let part = to.with_file_name(format!(".{}.{}.ducky-partial", name.to_string_lossy(), std::process::id()));
        let _ = fs::remove_file(&part);
        let file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(|e| format!("cannot write next to {}: {e}", to.display()))?;
        Ok((Partial { part, to: to.to_path_buf() }, file))
    }

    fn publish(self) -> Result<(), String> {
        fs::rename(&self.part, &self.to).map_err(|e| format!("cannot write {}: {e}", self.to.display()))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.part);
    }
}

fn hash_file_beside(to: &Path) -> PathBuf {
    let mut name = to.as_os_str().to_owned();
    name.push(".sha256");
    PathBuf::from(name)
}

fn zipped(to: &Path) -> bool {
    let name = to.to_string_lossy().to_lowercase();
    name.ends_with(".gz") || name.ends_with(".tgz")
}

/// `tar` as the picked file (packed when its name ends in `.gz` or `.tgz`), with
/// `<file>.sha256` beside it. Answers the file's size and hash.
fn write_out(tar: &Path, to: &Path, cancel: &AtomicBool) -> Result<(u64, String), String> {
    let (partial, file) = Partial::new(to)?;
    let mut from = Stoppable { inner: BufReader::new(File::open(tar).map_err(|e| e.to_string())?), cancel };
    let out = Hashed { inner: file, hash: Sha256::new(), bytes: 0 };
    let text = |e: io::Error| format!("cannot write {}: {e}", to.display());
    let out = if zipped(to) {
        let mut gz = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
        io::copy(&mut from, &mut gz).map_err(text)?;
        gz.finish().map_err(text)?
    } else {
        let mut out = out;
        io::copy(&mut from, &mut out).map_err(text)?;
        out
    };
    out.inner.sync_all().map_err(text)?;
    let (bytes, hash) = (out.bytes, out.hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>());
    drop(out.inner);
    // An older file's hash must not stand beside the new file.
    let beside = hash_file_beside(to);
    let _ = fs::remove_file(&beside);
    partial.publish()?;
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    fs::write(&beside, format!("{hash}  {name}\n")).map_err(|e| format!("{} is written, its hash file is not: {e}", to.display()))?;
    Ok((bytes, hash))
}

/// The volume as a tar the person picked the place for.
fn export(ctx: &Ctx, id: &str, to: &Path) -> Result<Value, Value> {
    let v = own(ctx, id)?;
    let _held = hold(&v)?;
    // One disk (the same free space to the byte) holds the checked copy and the file.
    let one_disk = (ctx.free)(to) == (ctx.free)(ctx.staging);
    room(ctx, &v, if one_disk { 2 } else { 1 }, ctx.staging)?;
    room(ctx, &v, 1, to)?;
    let made = || -> Result<Value, String> {
        let dir = Scratch::new(ctx.staging)?;
        let (copy, left) = with_users_stopped(ctx, &v, || copy_of(ctx, &v, &dir.0))?;
        let (bytes, sha256) = write_out(&copy.archive, to, ctx.cancel)?;
        let mut out = json!({"ok": true, "path": to, "bytes": bytes, "files": files_in(&copy.manifest.entries), "sha256": sha256});
        say_left(&mut out, &left);
        unmeasured(&v, &mut out);
        Ok(out)
    };
    made().map_err(|why| failed(ctx, &v, why))
}

/// A picked tar as a `VolumeIo`, so `export_volume` checks every entry of it as it checks a
/// volume's own: a link out, a device or a cut-off file is refused.
struct TarFile<'a>(&'a Path);

impl VolumeIo for TarFile<'_> {
    fn writers(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn exists(&self, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    fn export(&self, _: &str, out: &mut dyn Write) -> Result<(), String> {
        let open = || File::open(self.0).map(BufReader::new).map_err(|e| format!("cannot read {}: {e}", self.0.display()));
        let mut start = [0u8; 2];
        let packed = open()?.read_exact(&mut start).is_ok() && start == [0x1f, 0x8b];
        let copied = if packed { io::copy(&mut flate2::read::MultiGzDecoder::new(open()?), out) } else { io::copy(&mut open()?, out) };
        copied.map(|_| ()).map_err(|e| e.to_string())
    }
    fn create(&self, _: &str) -> Result<(), String> {
        Err("a file is only read".into())
    }
    fn import(&self, _: &str, _: &mut dyn Read) -> Result<(), String> {
        Err("a file is only read".into())
    }
    fn remove(&self, _: &str) -> Result<(), String> {
        Err("a file is only read".into())
    }
}

/// A picked tar into a volume. `name` is the volume's own name: over it, after a backup. Any
/// other name: a new volume beside it, in the same project.
fn import(ctx: &Ctx, id: &str, name: &str, from: &Path) -> Result<Value, Value> {
    let v = own(ctx, id)?;
    let _held = hold(&v)?;
    let name = name.trim();
    let over = name == v.key.name;
    if !over {
        name_free(ctx, &v.key.project, name)?;
    }
    let packed = fs::metadata(from).map(|m| m.len()).map_err(|e| refusal("invalid", format!("Can't read {}: {e}", from.display()), None))?;
    let made = || -> Result<Value, String> {
        let dir = Scratch::new(ctx.staging)?;
        // A packed file says nothing true about its size: it stops at the space there is.
        let free = (ctx.free)(&dir.0).saturating_sub(1 << 30).max(1 << 20);
        let all = Limits::default();
        let limits = Limits { max_archive_bytes: all.max_archive_bytes.min(free), ..all };
        let source = Source { engine: "picked-file".into(), ..source_of(&v) };
        let file = archive(ctx, &TarFile(from), &source, packed, &dir.0, "picked", &limits, ctx.cancel)
            .map_err(|why| format!("This file can't be imported: {}. Nothing was changed.", why.trim_start_matches("the export is not a safe archive: ").trim_start_matches("export failed: ")))?;
        let needed = Volume { size: Some(file.manifest.archive_bytes), ..v.clone() };
        let no_room = |no: Value| no["error"].as_str().unwrap_or_default().to_string();
        room(ctx, &needed, 2, ctx.staging).map_err(no_room)?;
        let mut out = json!({"ok": true, "name": name, "files": files_in(&file.manifest.entries), "bytes": file.manifest.archive_bytes});
        if !over {
            out["volume_id"] = new_volume(ctx, &v.key.project, name, &file)?.into();
            return Ok(out);
        }
        room(ctx, &v, 1, ctx.backups).map_err(no_room)?;
        let (kept, left) = with_users_stopped(ctx, &v, || {
            let kept = keep_backup(ctx, &v)?;
            quiet(ctx, &v)?;
            fill(ctx, &v, &file, ctx.cancel).map_err(|why| put_back(ctx, &v, why, Some(&kept)))?;
            Ok(kept)
        })?;
        let _ = ctx.store.record_sizes(&BTreeMap::from([(v.engine.clone(), file.manifest.archive_bytes)]));
        out["volume_id"] = v.engine.as_str().into();
        out["backup"] = id_of(&kept).into();
        say_left(&mut out, &left);
        Ok(out)
    };
    made().map_err(|why| failed(ctx, &v, why))
}

// ── the files inside ────────────────────────────────────────────────────────

/// `/a/b` from what the page sent; no `..`, no control characters.
fn clean(path: &str) -> Result<String, Value> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if !path.starts_with('/') || path.len() > 4096 || path.chars().any(char::is_control) || parts.contains(&"..") {
        return Err(refusal("invalid", "That is not a plain path inside the volume.".into(), None));
    }
    Ok(format!("/{}", parts.join("/")))
}

fn code_text(code: i32) -> (&'static str, &'static str) {
    match code {
        MISSING => ("not_found", "No such file or folder in this volume."),
        OUTSIDE => ("forbidden", "That link points outside the volume."),
        NOT_A_FILE => ("invalid", "That is not a file Ducky can open."),
        CHANGED => ("conflict", "The file changed since you opened it; nothing was saved. Open it again."),
        _ => ("failed", "The volume's files could not be changed or read."),
    }
}

/// Runs a helper and answers its output; its own refusals in the page's words.
fn help(ctx: &Ctx, v: &Volume, help: &Help) -> Result<Vec<u8>, Value> {
    let mut out = Vec::new();
    match ctx.engine.helper(&v.engine, help, &mut out) {
        Ok(0) => Ok(out),
        Ok(code) => {
            let (word, text) = code_text(code);
            Err(refusal(word, text.into(), None))
        }
        Err(why) => Err(refusal("failed", format!("Ducky couldn't look into {}: {why}", v.key.name), None)),
    }
}

/// `{kind: dir | text | binary, …}` from [`LOOK`]'s answer.
fn seen(path: &str, raw: &[u8]) -> Value {
    let (head, body) = raw.iter().position(|b| *b == 0).map_or((raw, &[][..]), |at| (&raw[..at], &raw[at + 1..]));
    if head == b"d" {
        let mut entries: Vec<(bool, String, Value)> = Vec::new();
        let all: Vec<&[u8]> = body.split(|b| *b == 0).filter(|e| !e.is_empty()).collect();
        for entry in all.iter().take(DIR_ENTRIES) {
            let text = String::from_utf8_lossy(entry);
            let mut words = text.splitn(3, '\t');
            let (Some(kind), Some(size), Some(name)) = (words.next(), words.next(), words.next()) else { continue };
            let row = match kind {
                "d" => json!({"name": name, "kind": "dir"}),
                "l" => json!({"name": name, "kind": "link"}),
                "f" => json!({"name": name, "kind": "file", "size": size.parse::<u64>().unwrap_or(0)}),
                _ => continue,
            };
            entries.push((kind != "d", name.to_string(), row));
        }
        entries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let rows: Vec<Value> = entries.into_iter().map(|e| e.2).collect();
        return json!({"kind": "dir", "path": path, "entries": rows, "truncated": all.len() > DIR_ENTRIES});
    }
    let size: u64 = std::str::from_utf8(head).ok().and_then(|h| h.strip_prefix('f')).and_then(|n| n.parse().ok()).unwrap_or(0);
    let truncated = size > TEXT_BYTES as u64;
    let body = &body[..body.len().min(TEXT_BYTES)];
    let text = match std::str::from_utf8(body) {
        Ok(text) => Some(text),
        // A character cut in half by the limit.
        Err(e) if truncated && e.error_len().is_none() => std::str::from_utf8(&body[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    match text.filter(|t| !t.contains('\0')) {
        Some(text) => {
            let hash = (!truncated).then(|| Sha256::digest(body).iter().map(|b| format!("{b:02x}")).collect::<String>());
            json!({"kind": "text", "path": path, "text": text, "size": size, "truncated": truncated, "seen": hash})
        }
        None => json!({"kind": "binary", "path": path, "size": size}),
    }
}

/// `sandbox_volume_files`: who uses the volume, and with a `path` what is there. `action`
/// `write` (with `text` and the `seen` the read gave) and `delete` only while nobody runs with it.
fn files(ctx: &Ctx, args: &Fields) -> Result<Value, Value> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let v = own(ctx, text("volume_id"))?;
    let users = ctx.engine.users(&v.engine).map_err(|why| refusal("disconnected", format!("Ducky couldn't see who uses {}: {why}", v.key.name), None))?;
    let stops: Vec<&str> = users.iter().filter(|u| u.running).map(|u| u.service.as_str()).collect();
    let mut out = json!({
        "ok": true, "volume_id": v.engine, "name": v.key.name, "project": v.key.project, "bytes": v.size,
        "busy": !stops.is_empty(),
        // Who a clone, an empty, an export or an import over it stops for its time.
        "stops": stops,
        "users": users.iter().map(|u| json!({"container": u.container, "service": u.service, "image": u.image, "ports": u.ports, "path": u.path, "writes": u.writes, "running": u.running})).collect::<Vec<_>>(),
    });
    if text("path").is_empty() {
        return Ok(out);
    }
    let path = clean(text("path"))?;
    let action = text("action");
    if matches!(action, "" | "list") {
        let (entries, bytes) = ((DIR_ENTRIES + 1).to_string(), (TEXT_BYTES + 1).to_string());
        let raw = help(ctx, &v, &Help { script: LOOK, args: &[&path, &entries, &bytes], input: &[], write: false, seconds: 20 })?;
        out["at"] = seen(&path, &raw);
        return Ok(out);
    }
    if !matches!(action, "write" | "delete") {
        return Err(refusal("invalid", format!("'{action}' is not something Ducky does with a volume's files."), None));
    }
    if !stops.is_empty() {
        return Err(refusal("conflict", format!("{} uses {}, so its files are read only; nothing was changed.", stops.join(", "), v.key.name), Some("Stop it first, then try again.")));
    }
    let (folder, name) = path.rsplit_once('/').unwrap_or_default();
    if name.is_empty() {
        return Err(refusal("invalid", "That is the volume itself. Use Empty to clear it.".into(), None));
    }
    let _held = hold(&v)?;
    if action == "delete" {
        help(ctx, &v, &Help { script: REMOVE, args: &[folder, name], input: &[], write: true, seconds: 25 })?;
        return Ok(out);
    }
    let new = text("text");
    if new.len() > TEXT_BYTES || new.contains('\0') || text("seen").len() != 64 {
        return Err(refusal("invalid", "Only a text file of up to 64 KB that you opened first can be saved here.".into(), None));
    }
    help(ctx, &v, &Help { script: WRITE, args: &[&path, text("seen"), &new.len().to_string()], input: new.as_bytes(), write: true, seconds: 25 })?;
    out["seen"] = Sha256::digest(new.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>().into();
    Ok(out)
}

/// One file of the volume to a file the person picked.
fn download(ctx: &Ctx, id: &str, path: &str, to: &Path) -> Result<Value, Value> {
    let v = own(ctx, id)?;
    let path = clean(path)?;
    let wrong = |why: String| refusal("failed", why, None);
    let (partial, file) = Partial::new(to).map_err(wrong)?;
    let mut out = Hashed { inner: file, hash: Sha256::new(), bytes: 0 };
    match ctx.engine.helper(&v.engine, &Help { script: READ, args: &[&path], input: &[], write: false, seconds: 1800 }, &mut out) {
        Ok(0) => {}
        Ok(code) => {
            let (word, text) = code_text(code);
            return Err(refusal(word, text.into(), None));
        }
        Err(why) => return Err(wrong(why)),
    }
    out.inner.sync_all().map_err(|e| wrong(e.to_string()))?;
    let bytes = out.bytes;
    drop(out);
    partial.publish().map_err(wrong)?;
    Ok(json!({"ok": true, "path": to, "bytes": bytes}))
}

// ── the jobs ────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Running {
    cancel: AtomicBool,
    done: AtomicU64,
}

static JOBS: LazyLock<Mutex<BTreeMap<String, Arc<Running>>>> = LazyLock::new(Mutex::default);

/// Asks the running volume job `job_id` to stop; false when there is none. What it was changing
/// is put back.
pub fn cancel(job_id: &str) -> bool {
    locked(&JOBS).get(job_id).map(|job| job.cancel.store(true, Ordering::Relaxed)).is_some()
}

/// Bytes the running volume job `job_id` copied so far.
pub fn progress(job_id: &str) -> Option<u64> {
    locked(&JOBS).get(job_id).map(|job| job.done.load(Ordering::Relaxed))
}

/// The person's pick in Ducky's window: None when they closed the box.
fn picked(rt: &tokio::runtime::Handle, args: Value) -> Result<Option<PathBuf>, Value> {
    match rt.block_on(crate::port_window::pick::dialog(args)) {
        Some(paths) => Ok(paths.first().map(PathBuf::from)),
        None => Err(refusal("unsupported", "Only Ducky's own window can show the file box; nothing ran.".into(), Some("Open the Sandbox tab in Ducky's window."))),
    }
}

/// One job's work, on its own thread.
fn work(name: &str, args: &Fields, chat: &str, rt: &tokio::runtime::Handle, job: &Running) -> Result<Value, Value> {
    use crate::port_window::pick::{ALL_FILES, OPEN, SAVE};
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let id = text("volume_id");
    let store = super::containers::live_volumes().map_err(|why| refusal("failed", why, None))?;
    let v = store.own(chat, id).map_err(|why| refusal("not_found", why, None))?;
    let nothing = || json!({"ok": true, "picked": false});
    let tars = "Tar archives (*.tar;*.gz;*.tgz)";
    let file = match name {
        "sandbox_volume_export" => picked(rt, json!([SAVE, "", false, format!("{}.tar.gz", v.key.name), [ALL_FILES]]))?,
        "sandbox_volume_import" => picked(rt, json!([OPEN, "", false, "", [tars, ALL_FILES]]))?,
        "sandbox_volume_files" => picked(rt, json!([SAVE, "", false, text("path").rsplit('/').next().unwrap_or_default(), [ALL_FILES]]))?,
        _ => Some(PathBuf::new()),
    };
    let Some(file) = file else { return Ok(nothing()) };
    let engine = Podman::started().ok_or_else(off)?;
    // Before anyone is stopped: the first helper on this PC makes Ducky's image, minutes.
    if name != "sandbox_volume_export" && !engine.image_ready() {
        make_image()?;
    }
    if v.size.is_none() && name != "sandbox_volume_files" {
        super::storage::measure_sizes_into(store);
    }
    let data = crate::app_data_dir();
    let (staging, backups) = (data.join("sandbox-volume-staging"), data.join("sandbox-backups").join(chat));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let ctx = Ctx { store, engine: &engine, chat, staging: &staging, backups: &backups, free: &super::image_archive::disk_free, now, cancel: &job.cancel, done: &job.done };
    match name {
        "sandbox_volume_clone" => clone(&ctx, id, text("name")),
        "sandbox_volume_empty" => empty(&ctx, id, text("identity"), args.get("backup").and_then(Value::as_bool).unwrap_or(true)),
        "sandbox_volume_export" => export(&ctx, id, &file),
        "sandbox_volume_import" => import(&ctx, id, text("identity"), &file),
        _ => download(&ctx, id, text("path"), &file),
    }
}

fn off() -> Value {
    refusal("disconnected", "Ducky's Linux VM isn't running; nothing ran.".into(), Some("Start the VM in the Sandbox tab, then try again."))
}

fn make_image() -> Result<(), Value> {
    use super::vm::image::{ensure_box_image, BoxImage};
    let engine = super::vm::production().ok_or_else(off)?;
    match ensure_box_image(engine.as_ref()) {
        Ok(BoxImage::Ready(_)) => Ok(()),
        Ok(BoxImage::SettingUp) => Err(refusal("setting_up", "Ducky's helper image is still being made; nothing ran.".into(), Some("Try again in a few minutes."))),
        Err(why) => Err(refusal("failed", why, None)),
    }
}

fn answer(name: &'static str, args: Fields, rt: tokio::runtime::Handle) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let id = text("volume_id");
    let Some(chat) = super::containers::volume_owner(&id) else {
        return refusal("not_found", "That volume isn't in the Sandbox tab any more; nothing ran.".into(), Some("Look at the Volumes page again."));
    };
    let Some(engine) = Podman::started() else { return off() };
    if name == "sandbox_volume_files" && text("action") != "copy_out" {
        // The first look on this PC makes the helper's image, longer than a page call lives.
        if !text("path").is_empty() && !engine.image_ready() {
            let _ = super::tab_job("tab-volume-helper".into(), Box::new(|| make_image().map_or_else(|no| no, |()| json!({"ok": true}))));
            return refusal("setting_up", "Ducky is making the small helper it looks into volumes with (a few minutes, only the first time).".into(), Some("Open Files again when it is done."));
        }
        let store = match super::containers::live_volumes() {
            Ok(store) => store,
            Err(why) => return refusal("failed", why, None),
        };
        let none = Path::new("");
        let (cancel, done) = (AtomicBool::new(false), AtomicU64::new(0));
        let ctx = Ctx { store, engine: &engine, chat: &chat, staging: none, backups: none, free: &|_: &Path| u64::MAX, now: 0, cancel: &cancel, done: &done };
        return files(&ctx, &args).unwrap_or_else(|no| no);
    }
    let key = format!("tab-volume-{}-{id}", name.trim_start_matches("sandbox_volume_"));
    let job = key.clone();
    super::tab_job(key, Box::new(move || {
        let running = Arc::new(Running::default());
        locked(&JOBS).insert(job.clone(), Arc::clone(&running));
        // A panic must end the job too, or the page would wait for good.
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(name, &args, &chat, &rt, &running)));
        locked(&JOBS).remove(&job);
        out.unwrap_or_else(|_| Err(refusal("failed", "The job stopped unexpectedly. Its containers were started again.".into(), None))).unwrap_or_else(|no| no)
    }))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("volume_tools") {
        return later;
    }
    if !matches!(name, "sandbox_volume_clone" | "sandbox_volume_empty" | "sandbox_volume_files" | "sandbox_volume_export" | "sandbox_volume_import") {
        return unsupported(name);
    }
    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || answer(name, args, rt)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent's call; `who` says which chat asks. A volume's files are the person's to read.
pub async fn agent(_args: Value, _who: Value) -> Value {
    unsupported(module_path!())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::volumes::{Attach, Mode};

    const CHAT: &str = "chat-1";
    const DB: &str = "ducky-vol-chat-1.shop.db";

    /// One tar entry: name, type, content, link target.
    fn entry(name: &str, kind: u8, data: &[u8], link: &str) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[108..115].copy_from_slice(b"0001747");
        h[116..123].copy_from_slice(b"0001747");
        h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
        out
    }

    fn tar(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut out = entries.concat();
        out.resize(out.len() + 1024, 0);
        out
    }

    fn db() -> Vec<u8> {
        tar(&[entry("pgdata/", b'5', b"", ""), entry("pgdata/PG_VERSION", b'0', b"17", ""), entry("pgdata/rows", b'0', &[7; 3000], "")])
    }

    #[derive(Default)]
    struct Fake {
        data: Mutex<BTreeMap<String, Vec<u8>>>,
        users: Mutex<Vec<Use>>,
        log: Mutex<Vec<String>>,
        /// The next this many imports fail after they wrote something.
        bad_imports: AtomicU64,
        bad_export: bool,
        /// What a look answers.
        look: Vec<u8>,
        cancel_on_export: Option<Arc<AtomicBool>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { data: Mutex::new(BTreeMap::from([(DB.to_string(), db())])), ..Fake::default() }
        }
        fn used(self) -> Fake {
            let user = Use { id: "c1".into(), container: "ducky-1-shop-api-1".into(), service: "shop/api".into(), path: "/data".into(), writes: true, running: true, chat: CHAT.into(), ..Use::default() };
            locked(&self.users).push(user);
            self
        }
        fn log(&self) -> Vec<String> {
            locked(&self.log).clone()
        }
        fn said(&self, line: &str) -> bool {
            self.log().iter().any(|l| l == line)
        }
        fn running(&self) -> bool {
            locked(&self.users).iter().all(|u| u.running)
        }
        fn data(&self, engine: &str) -> Option<Vec<u8>> {
            locked(&self.data).get(engine).cloned()
        }
        fn set(&self, id: &str, running: bool) {
            locked(&self.log).push(format!("{} {id}", if running { "start" } else { "stop" }));
            locked(&self.users).iter_mut().filter(|u| u.id == id).for_each(|u| u.running = running);
        }
    }

    impl VolumeIo for Fake {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(locked(&self.users).iter().filter(|u| u.running).map(|u| u.container.clone()).collect())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(locked(&self.data).contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
            if self.bad_export {
                return Err("the VM went away".into());
            }
            if let Some(cancel) = &self.cancel_on_export {
                cancel.store(true, Ordering::Relaxed);
            }
            let data = self.data(engine).ok_or("no such volume")?;
            out.write_all(&data).map_err(|e| e.to_string())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            locked(&self.log).push(format!("create {engine}"));
            locked(&self.data).insert(engine.into(), tar(&[]));
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String> {
            let mut data = Vec::new();
            input.read_to_end(&mut data).map_err(|e| e.to_string())?;
            if self.bad_imports.load(Ordering::Relaxed) > 0 {
                self.bad_imports.fetch_sub(1, Ordering::Relaxed);
                locked(&self.data).insert(engine.into(), tar(&[entry("half", b'0', b"x", "")]));
                return Err("exit 125".into());
            }
            locked(&self.data).insert(engine.into(), data);
            Ok(())
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            locked(&self.log).push(format!("remove {engine}"));
            locked(&self.data).remove(engine);
            Ok(())
        }
    }

    impl Engine for Fake {
        fn io(&self) -> &dyn VolumeIo {
            self
        }
        fn users(&self, _: &str) -> Result<Vec<Use>, String> {
            Ok(locked(&self.users).clone())
        }
        fn stop(&self, id: &str) -> Result<(), String> {
            self.set(id, false);
            Ok(())
        }
        fn start(&self, id: &str) -> Result<(), String> {
            self.set(id, true);
            Ok(())
        }
        fn helper(&self, volume: &str, help: &Help, out: &mut dyn Write) -> Result<i32, String> {
            locked(&self.log).push(format!("helper {} {}", if help.write { "rw" } else { "ro" }, help.args.join(" ")));
            if help.script == CLEAR {
                locked(&self.data).insert(volume.into(), tar(&[]));
            } else {
                out.write_all(&self.look).map_err(|e| e.to_string())?;
            }
            Ok(0)
        }
    }

    /// A folder of this test, and what every action needs around it.
    struct World {
        dir: PathBuf,
        store: Volumes,
        cancel: Arc<AtomicBool>,
        done: AtomicU64,
        free: u64,
    }

    impl World {
        fn new(tag: &str) -> World {
            let dir = std::env::temp_dir().join(format!("ducky-volume-tools-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let store = Volumes::in_memory();
            store.declare(CHAT, "shop", Kind::Volume, &json!({"db": null}), 1).unwrap();
            store.record_sizes(&BTreeMap::from([(DB.to_string(), 4096)])).unwrap();
            World { dir, store, cancel: Arc::default(), done: AtomicU64::new(0), free: u64::MAX }
        }

        fn run<T>(&self, chat: &str, engine: &Fake, act: impl FnOnce(&Ctx) -> T) -> T {
            // One at a time: the tests share the volume's name, and so its hold.
            static ONE: Mutex<()> = Mutex::new(());
            let _one = locked(&ONE);
            let free = |_: &Path| self.free;
            let (staging, backups) = (self.dir.join("staging"), self.dir.join("backups"));
            act(&Ctx { store: &self.store, engine, chat, staging: &staging, backups: &backups, free: &free, now: 100, cancel: &self.cancel, done: &self.done })
        }

        fn staging_left(&self) -> usize {
            fs::read_dir(self.dir.join("staging")).into_iter().flatten().count()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn fields(value: Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_clone_has_the_same_hash() {
        let (w, e) = (World::new("clone"), Fake::new().used());
        let out = w.run(CHAT, &e, |ctx| clone(ctx, DB, "db-test")).unwrap();
        let new = out["volume_id"].as_str().unwrap();
        assert_eq!(e.data(new), e.data(DB));
        assert_eq!(out["sha256"], Sha256::digest(db()).iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(out["files"], 2);
        assert_eq!(w.store.own(CHAT, "shop/db-test").unwrap().engine, new);
        // The user is back before the new volume is made.
        let log = e.log();
        let at = |line: &str| log.iter().position(|l| l.starts_with(line)).unwrap();
        assert!(at("stop c1") < at("start c1") && at("start c1") < at("create"), "{log:?}");
        assert_eq!(w.staging_left(), 0);
        // The same name again, and a name no volume may have.
        assert_eq!(w.run(CHAT, &e, |ctx| clone(ctx, DB, "db-test")).unwrap_err()["code"], "conflict");
        let before = e.log().len();
        assert_eq!(w.run(CHAT, &e, |ctx| clone(ctx, DB, "../x")).unwrap_err()["code"], "invalid");
        assert_eq!(e.log().len(), before, "nobody was stopped for a bad name");
    }

    #[test]
    fn empty_keeps_the_volume_and_its_links() {
        let (w, e) = (World::new("empty"), Fake::new().used());
        w.store.attach(CHAT, DB, "blog/web", Attach { mode: Mode::Ro, path: "/mnt/db".into() }, &[], 2).unwrap();
        let before = w.store.own(CHAT, DB).unwrap();
        assert_eq!(w.run(CHAT, &e, |ctx| empty(ctx, DB, "other", true)).unwrap_err()["code"], "invalid");
        assert_eq!(e.data(DB), Some(db()), "a wrong name clears nothing");
        let out = w.run(CHAT, &e, |ctx| empty(ctx, DB, "db", true)).unwrap();
        assert_eq!(e.data(DB), Some(tar(&[])));
        let after = w.store.own(CHAT, DB).unwrap();
        assert_eq!((after.engine, after.attached_to, after.generation), (before.engine, before.attached_to, before.generation));
        assert!(!e.log().iter().any(|l| l.starts_with("create") || l.starts_with("remove")), "{:?}", e.log());
        assert!(e.running());
        let kept = w.dir.join("backups").join(format!("{}.manifest.json", out["backup"].as_str().unwrap()));
        assert_eq!(backup::verify(&kept, &Limits::default()).unwrap().manifest.source.engine, DB);
    }

    #[test]
    fn users_start_again_after_a_failure() {
        let w = World::new("fail");
        let e = Fake { bad_export: true, ..Fake::new().used() };
        for out in [w.run(CHAT, &e, |ctx| clone(ctx, DB, "copy")), w.run(CHAT, &e, |ctx| empty(ctx, DB, "db", true))] {
            assert_eq!(out.unwrap_err()["code"], "failed");
            assert!(e.running() && e.said("stop c1"));
            assert_eq!(e.data(DB), Some(db()), "the source is as it was");
        }
        assert!(w.store.own(CHAT, "shop/copy").is_err(), "no half volume is recorded");
        // The new volume can't be filled: it goes, and its record too.
        let e = Fake::new().used();
        e.bad_imports.store(1, Ordering::Relaxed);
        assert!(w.run(CHAT, &e, |ctx| clone(ctx, DB, "copy")).is_err());
        assert_eq!(locked(&e.data).len(), 1);
        assert!(w.store.own(CHAT, "shop/copy").is_err());
        assert!(e.running());
    }

    #[test]
    fn a_container_of_someone_else_is_never_stopped() {
        let (w, e) = (World::new("foreign"), Fake::new().used());
        locked(&e.users)[0].chat = "chat-2".into();
        assert!(w.run(CHAT, &e, |ctx| clone(ctx, DB, "copy")).unwrap_err()["error"].as_str().unwrap().contains("nothing was changed"));
        assert!(e.log().is_empty(), "{:?}", e.log());
    }

    #[test]
    fn too_little_room_stops_nobody() {
        let (mut w, e) = (World::new("room"), Fake::new().used());
        w.free = 2 << 20;
        assert_eq!(w.run(CHAT, &e, |ctx| clone(ctx, DB, "copy")).unwrap_err()["code"], "no_room");
        assert!(e.log().is_empty(), "{:?}", e.log());
    }

    #[test]
    fn a_free_volume_is_listed() {
        let w = World::new("list");
        let e = Fake { look: b"d\0f\t2\tPG_VERSION\0d\t4096\tbase\0l\t3\tlatest\0s\t0\tsocket\0".to_vec(), ..Fake::new() };
        let look = |e: &Fake, path: &str| w.run(CHAT, e, |ctx| files(ctx, &fields(json!({"volume_id": DB, "path": path})))).unwrap();
        let out = look(&e, "/pgdata");
        assert_eq!((&out["busy"], &out["at"]["kind"]), (&json!(false), &json!("dir")));
        let names: Vec<&str> = out["at"]["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["base", "PG_VERSION", "latest"], "folders first, no sockets");
        assert!(e.log()[0].starts_with("helper ro /pgdata "));
        let e = Fake { look: b"f2\x0017".to_vec(), ..Fake::new() };
        assert_eq!(look(&e, "/pgdata/PG_VERSION")["at"]["text"], "17");
        let e = Fake { look: b"f3\0a\0b".to_vec(), ..Fake::new() };
        assert_eq!(look(&e, "/x")["at"]["kind"], "binary");
        // Without a path nothing is started: only who uses it.
        let e = Fake::new();
        assert!(look(&e, "")["at"].is_null() && e.log().is_empty());
        assert!(w.run(CHAT, &e, |ctx| files(ctx, &fields(json!({"volume_id": DB, "path": "/../etc"})))).is_err());
    }

    #[test]
    fn a_busy_volume_is_read_only() {
        let w = World::new("busy");
        let change = |e: &Fake, action: &str| {
            let args = json!({"volume_id": DB, "path": "/pgdata/PG_VERSION", "action": action, "text": "18", "seen": "0".repeat(64)});
            w.run(CHAT, e, |ctx| files(ctx, &fields(args)))
        };
        let busy = Fake::new().used();
        for action in ["write", "delete"] {
            let no = change(&busy, action).unwrap_err();
            assert_eq!(no["code"], "conflict");
            assert!(no["error"].as_str().unwrap().contains("shop/api"), "{no}");
        }
        assert!(busy.log().is_empty(), "no helper was started");
        let free = Fake::new();
        assert!(change(&free, "write").is_ok() && change(&free, "delete").is_ok());
        assert_eq!(free.log()[1], "helper rw /pgdata PG_VERSION");
        assert!(w.run(CHAT, &free, |ctx| files(ctx, &fields(json!({"volume_id": DB, "path": "/", "action": "delete"})))).is_err());
        // The mount itself says it: only a change may write.
        let look = Help { script: LOOK, args: &["/"], input: &[], write: false, seconds: 20 };
        let args = helper_args(DB, &look, "ducky-box:1");
        assert!(args.contains(&format!("{DB}:/v:ro")) && args.windows(2).any(|w| w == ["--network", "none"]), "{args:?}");
        assert!(helper_args(DB, &Help { write: true, ..look }, "ducky-box:1").contains(&format!("{DB}:/v")));
    }

    #[test]
    fn another_chats_volume_is_refused() {
        let (w, e) = (World::new("other"), Fake::new());
        let file = w.dir.join("x.tar");
        fs::write(&file, db()).unwrap();
        let all = [
            w.run("chat-2", &e, |ctx| files(ctx, &fields(json!({"volume_id": DB, "path": "/"})))),
            w.run("chat-2", &e, |ctx| clone(ctx, DB, "mine")),
            w.run("chat-2", &e, |ctx| empty(ctx, DB, "db", true)),
            w.run("chat-2", &e, |ctx| export(ctx, DB, &w.dir.join("y.tar"))),
            w.run("chat-2", &e, |ctx| import(ctx, DB, "db", &file)),
            w.run("chat-2", &e, |ctx| download(ctx, DB, "/pgdata/PG_VERSION", &w.dir.join("z"))),
        ];
        for out in all {
            let no = out.unwrap_err();
            assert_eq!(no["code"], "not_found");
            assert!(!no.to_string().contains(CHAT), "{no}");
        }
        assert!(e.log().is_empty());
        assert_eq!(fs::read_dir(&w.dir).unwrap().count(), 1, "only the test's own file");
    }

    #[test]
    fn export_then_import_is_the_same() {
        let (w, e) = (World::new("file"), Fake::new().used());
        for name in ["db.tar", "db.tar.gz"] {
            let to = w.dir.join(name);
            let out = w.run(CHAT, &e, |ctx| export(ctx, DB, &to)).unwrap();
            let hash = Sha256::digest(fs::read(&to).unwrap()).iter().map(|b| format!("{b:02x}")).collect::<String>();
            assert_eq!((&out["files"], &out["sha256"]), (&json!(2), &json!(hash)));
            assert_eq!(fs::read_to_string(w.dir.join(format!("{name}.sha256"))).unwrap(), format!("{hash}  {name}\n"));
            // Into a new volume.
            let new = name.replace('.', "-");
            let made = w.run(CHAT, &e, |ctx| import(ctx, DB, &new, &to)).unwrap();
            assert_eq!(e.data(made["volume_id"].as_str().unwrap()), Some(db()));
        }
        assert!(fs::metadata(w.dir.join("db.tar.gz")).unwrap().len() < fs::metadata(w.dir.join("db.tar")).unwrap().len());
        // Over the old one: its data is kept first.
        locked(&e.data).insert(DB.into(), tar(&[entry("new", b'0', b"n", "")]));
        let out = w.run(CHAT, &e, |ctx| import(ctx, DB, "db", &w.dir.join("db.tar.gz"))).unwrap();
        assert_eq!(e.data(DB), Some(db()));
        assert!(w.dir.join("backups").join(format!("{}.tar", out["backup"].as_str().unwrap())).is_file());
        assert!(e.running());
        assert_eq!(w.staging_left(), 0);
    }

    #[test]
    fn a_failed_import_puts_the_old_data_back() {
        let (w, e) = (World::new("undo"), Fake::new().used());
        let file = w.dir.join("in.tar");
        fs::write(&file, tar(&[entry("new", b'0', b"n", "")])).unwrap();
        e.bad_imports.store(1, Ordering::Relaxed);
        let no = w.run(CHAT, &e, |ctx| import(ctx, DB, "db", &file)).unwrap_err();
        assert!(no["error"].as_str().unwrap().contains("has its old data again"), "{no}");
        assert_eq!(e.data(DB), Some(db()));
        assert!(e.running());
    }

    #[test]
    fn a_device_entry_is_refused() {
        let (w, e) = (World::new("device"), Fake::new().used());
        let file = w.dir.join("bad.tar");
        let cut = db()[..1500].to_vec();
        let bad = [
            tar(&[entry("sda", b'3', b"", "")]),
            tar(&[entry("out", b'2', b"", "../../etc/passwd")]),
            tar(&[entry("abs", b'2', b"", "/etc/passwd")]),
            tar(&[entry("../up", b'0', b"x", "")]),
            cut,
            b"not a tar".to_vec(),
        ];
        for data in bad {
            fs::write(&file, data).unwrap();
            for name in ["db", "fresh"] {
                let no = w.run(CHAT, &e, |ctx| import(ctx, DB, name, &file)).unwrap_err();
                assert!(no["error"].as_str().unwrap().starts_with("This file can't be imported"), "{no}");
            }
        }
        assert!(e.log().is_empty(), "nobody was stopped, nothing was made: {:?}", e.log());
        assert_eq!(e.data(DB), Some(db()));
    }

    #[test]
    fn a_cancel_leaves_no_half_file() {
        let w = World::new("cancel");
        let e = Fake { cancel_on_export: Some(Arc::clone(&w.cancel)), ..Fake::new().used() };
        let to = w.dir.join("db.tar.gz");
        fs::write(&to, b"older").unwrap();
        let no = w.run(CHAT, &e, |ctx| export(ctx, DB, &to)).unwrap_err();
        assert_eq!(no["code"], "cancelled");
        // Cancelled while the picked file is written.
        fs::write(w.dir.join("in.tar"), db()).unwrap();
        assert!(write_out(&w.dir.join("in.tar"), &to, &w.cancel).is_err());
        let mut left: Vec<String> = fs::read_dir(&w.dir).unwrap().map(|f| f.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["db.tar.gz", "in.tar", "staging"]);
        assert_eq!(fs::read(&to).unwrap(), b"older", "the file that was there stays");
        assert!(e.running());
        assert_eq!(w.staging_left(), 0);
    }

    #[test]
    fn a_running_job_is_cancelled_by_its_id() {
        let job = Arc::new(Running::default());
        job.done.store(5, Ordering::Relaxed);
        locked(&JOBS).insert("tab-volume-test".into(), Arc::clone(&job));
        assert_eq!(progress("tab-volume-test"), Some(5));
        assert!(cancel("tab-volume-test") && job.cancel.load(Ordering::Relaxed));
        locked(&JOBS).remove("tab-volume-test");
        assert!(!cancel("tab-volume-test"));
    }

    #[test]
    fn users_are_read_from_podman_inspect() {
        let found = json!([
            {"Id": "a", "Name": "ducky-1a2b-shop-db-1", "ImageName": "docker.io/library/postgres:17", "State": {"Running": true},
             "Config": {"Labels": {"ducky.chat": CHAT, "com.docker.compose.project": "ducky-1a2b-shop", "com.docker.compose.service": "db"}},
             "NetworkSettings": {"Ports": {"5432/tcp": [{"HostIp": "127.0.0.1", "HostPort": "55432"}]}},
             "Mounts": [{"Type": "volume", "Name": DB, "Destination": "/var/lib/postgresql", "RW": true}]},
            {"Id": "b", "Name": "helper", "Config": {"Labels": {"ducky.helper": "volume"}}, "Mounts": [{"Name": DB}]},
            {"Id": "c", "Name": "other", "Config": {"Labels": null}, "Mounts": [{"Name": "another"}]},
        ]);
        let users = users_in(&found, DB);
        assert_eq!(users.len(), 1);
        let u = &users[0];
        assert_eq!((u.service.as_str(), u.path.as_str(), u.ports.join("")), ("shop/db", "/var/lib/postgresql", "55432 → 5432/tcp".into()));
        assert!(u.running && u.writes && u.chat == CHAT);
    }
}
