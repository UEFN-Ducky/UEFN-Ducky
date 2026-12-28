//! Where each chat's sandbox lives, what it recorded and the environment its programs get
//! (`backend/sandbox/paths.py`, `manifest.py`, `env.py`).
//!
//! Everything here touches the disk: call it from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

static CONV_ID: LazyLock<Regex> = LazyLock::new(|| super::policy::small_regex(r"^[A-Za-z0-9._-]{1,80}$"));
pub const SUBDIRS: [&str; 7] = ["work", "downloads", "logs", "home", "appdata/Local", "appdata/Roaming", "temp"];
/// Unused this long (no file touched) and the sandbox is removed by a prune, unless a keep note
/// says why it stays (`keep::note`). Two weeks filled the person's disk with forgotten
/// sandboxes (Dec 2026); less free space shortens it (`keep::rules`).
pub const PRUNE_AFTER_S: f64 = 2.0 * 24.0 * 3600.0;
/// A sandbox whose chat this store has no row for is removed by a prune only once it is also
/// unused this long. Several Ducky processes can share one sandboxes folder with chat stores
/// of their own (the live tests' backends, one per case): each one's first prune cleared the
/// others' sandboxes in use, boxes, stacks and folders (`statfs /ducky/data/<sandbox>/…: no
/// such file`). Deleting a chat removes its sandbox itself; this is only the backstop.
pub const ORPHAN_AFTER_S: f64 = 3600.0;
/// A prune that finds more sandboxes than this whose chats this store does not know clears none:
/// that many at once means the store is not the one those sandboxes belong to (Dec 24 2026: a
/// live test's empty store cleared the person's own).
pub const ORPHANS_AT_ONCE: usize = 5;
pub const SIZE_WARN_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const TOUCH: &str = ".last_used";
pub const NO_CHAT: &str = "A sandbox belongs to a chat, and no chat is open for this call.";

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

/// Every chat's sandbox lies here: in the folder the person chose (`place`), else today's.
pub fn root() -> PathBuf {
    root_in(super::place::folder(), base)
}

fn root_in(chosen: Option<PathBuf>, base: impl FnOnce() -> PathBuf) -> PathBuf {
    chosen.unwrap_or_else(base).join("sandboxes")
}

/// Shared portable runtimes (one copy for every sandbox).
pub fn tools_root() -> PathBuf {
    if windows_layout() { base().join("tools") } else { crate::app_data_dir().join("tools").join("sandbox") }
}

/// One Rust build folder for every sandbox: a target per worktree filled the disk (20-40 GB each).
// ponytail: cargo locks it, so parallel sandbox builds queue; per-sandbox targets if that wait hurts.
pub fn cargo_target_root() -> PathBuf {
    base().join("cargo-target")
}

/// Each sandbox's OS choice (`walls::level::choose_os`). Beside `sandboxes`, never inside one,
/// so no walled program can write it.
pub fn os_choices_path() -> PathBuf {
    base().join("sandbox-os.json")
}

// ── the Windows layout (S1.18) ───────────────────────────────────────────────
// Walled programs must see nothing of the user folder, so on Windows sandboxes, tools and the
// build folder live in `%ProgramData%\UEFN-Ducky-<user SID>`, owner-only (the user and SYSTEM).
// Never reads the walls level: `walls::level` puts its probe under `root()`.

const SYSTEM_SID: &str = "S-1-5-18";
/// `CREATE_NO_WINDOW`: icacls, PowerShell and git never flash a console.
#[cfg(windows)]
const NO_WINDOW: u32 = 0x0800_0000;

/// Windows, outside the parity tests (they redirect app data and must never touch ProgramData).
fn windows_layout() -> bool {
    cfg!(windows) && std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none()
}

fn program_data() -> PathBuf {
    std::env::var_os("ProgramData").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

/// `base` is an installed Ducky's own base on Windows (`%ProgramData%\UEFN-Ducky-<SID>`), which
/// no test may clear. A folder inside it (a test run in an agent's sandbox) is not.
pub fn is_persons_base(base: &Path) -> bool {
    cfg!(windows) && persons_base_in(base, &program_data())
}

fn persons_base_in(base: &Path, program_data: &Path) -> bool {
    base.parent().is_some_and(|parent| fold_case(parent) == fold_case(program_data)) && base.file_name().is_some_and(|name| name.to_string_lossy().to_ascii_lowercase().starts_with("uefn-ducky-"))
}

fn base() -> PathBuf {
    if windows_layout() {
        own_base(&windows_base(&program_data(), user_sid().unwrap_or("unknown")), &crate::app_data_dir())
    } else {
        tests_base(std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some(), std::env::var_os("DUCKY_TESTS_SANDBOX_BASE")).unwrap_or_else(crate::app_data_dir)
    }
}

/// The live tests' own folder for sandboxes (`DUCKY_TESTS_SANDBOX_BASE`), read only under the
/// tests' isolated app data. On a real Windows PC sandboxes lie outside Ducky's app data, which
/// the walls deny whole; inside it a walled git can't see its own parent folders and no ref can
/// be written ("cannot lock ref 'HEAD'"). Never ProgramData: the tests must not touch it.
fn tests_base(isolated: bool, given: Option<std::ffi::OsString>) -> Option<PathBuf> {
    given.map(PathBuf::from).filter(|dir| isolated && dir.is_absolute())
}

fn windows_base(program_data: &Path, sid: &str) -> PathBuf {
    program_data.join(format!("UEFN-Ducky-{sid}"))
}

/// A Ducky whose data folder lies inside a sandbox (a test copy an agent launched, its
/// LOCALAPPDATA the sandbox's) keeps its sandboxes, tools and VM choices in that data folder.
/// Sharing the user's base, it listed and changed the installed app's sandboxes (S9.23).
fn own_base(user_base: &Path, data: &Path) -> PathBuf {
    if data.starts_with(user_base) || in_a_sandbox(data) { data.join("sandbox-base") } else { user_base.to_path_buf() }
}

/// `data` is laid out as a sandbox's app data (`…\sandboxes\<chat>\appdata\Local\UEFN-Ducky`),
/// whichever sandboxes root holds it: the legacy `%LOCALAPPDATA%\UEFN-Ducky\sandboxes` the
/// installed app's agent sandboxes still use too. The installed app's own data folder
/// (`…\Users\<u>\AppData\Local\UEFN-Ducky`) has `Users` there, never `sandboxes`.
fn in_a_sandbox(data: &Path) -> bool {
    let named = |n: usize, name: &str| data.ancestors().nth(n).and_then(Path::file_name).is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name));
    named(2, "appdata") && named(4, "sandboxes")
}

/// Where sandboxes, tools and the build folder lived before S1.18.
pub(crate) fn legacy_root() -> PathBuf {
    crate::app_data_dir().join("sandboxes")
}

fn hidden(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, NO_WINDOW);
    command
}

/// A Windows program by its full path under System32: the check that makes the sandbox
/// folder private never takes `whoami`, `icacls` or PowerShell from PATH (a walled or
/// trimmed PATH has no PowerShell, and a planted one would answer for the real one). Without
/// the `PSModulePath` a Ducky started from PowerShell 7 has: with it, Windows PowerShell finds
/// 7's modules first and has no `Get-Acl` (it makes its own list when there is none).
fn system32(rel: &str) -> std::process::Command {
    let windows = std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let mut command = hidden(windows.join("System32").join(rel));
    command.env_remove("PSModulePath");
    command
}

fn run(command: &mut std::process::Command) -> Result<String, String> {
    let out = command.output().map_err(|error| error.to_string())?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    if out.status.success() { Ok(text(&out.stdout)) } else { Err(format!("{} {}", text(&out.stderr), text(&out.stdout)).trim().to_string()) }
}

/// This Windows user's SID, read once. The Windows Hello key's name starts with it too
/// (`account_vault`).
pub(crate) fn user_sid() -> Option<&'static str> {
    static SID: OnceLock<Option<String>> = OnceLock::new();
    SID.get_or_init(|| {
        let text = run(system32("whoami.exe").args(["/user", "/fo", "csv", "/nh"])).ok()?;
        let sid = text.rsplit(',').next()?.trim().trim_matches('"').to_string();
        sid.starts_with("S-1-").then_some(sid)
    })
    .as_deref()
}

/// Inheritance off, full control for `sid` and SYSTEM only (no admin needed for the owner),
/// then `sid` as the owner: what an elevated administrator creates belongs to
/// `BUILTIN\Administrators`, and this folder must be the user's own.
///
/// Only for a folder made a moment ago. When the parent's access list lacks Windows'
/// auto-inherit mark (GitHub's Windows Temp), `/inheritance:r` keeps the parent's entries as the
/// folder's own, Administrators among them: `/reset` sets the mark first, so they do go.
fn grant_owner_only(dir: &Path, sid: &str) -> Result<(), String> {
    // Its failure is not the answer either: a folder that still lets others in is refused.
    let _ = run(system32("icacls.exe").arg(dir).arg("/reset"));
    run(system32("icacls.exe").arg(dir).args(["/inheritance:r", "/grant:r", &format!("*{sid}:(OI)(CI)F"), &format!("*{SYSTEM_SID}:(OI)(CI)F")]))?;
    // Its failure is not the answer: `secure_base` reads the owner back and judges that.
    let _ = run(system32("icacls.exe").arg(dir).args(["/setowner", &format!("*{sid}")]));
    Ok(())
}

/// The two-letter name Windows' SDDL text uses for `sid` on this PC, if it has one (`LA` for
/// the built-in Administrator account), asked of Windows itself.
fn sddl_short_name(sid: &str) -> Option<String> {
    let script = format!("(New-Object System.Security.AccessControl.RawSecurityDescriptor('O:{sid}')).GetSddlForm('Owner')");
    let text = run(system32(r"WindowsPowerShell\v1.0\powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &script])).ok()?;
    let name = text.trim().strip_prefix("O:")?;
    (name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_uppercase())).then(|| name.to_string())
}

fn read_sddl(dir: &Path) -> Result<String, String> {
    let script = format!("(Get-Acl -LiteralPath '{}').Sddl", dir.to_string_lossy().replace('\'', "''"));
    run(system32(r"WindowsPowerShell\v1.0\powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &script]))
}

/// The SDDL says: owned by `sid`, inheritance off (`D:P`), and every allow entry is `sid` or SYSTEM.
/// `short` is SDDL's own two-letter name for `sid` ([`sddl_short_name`]), when it has one.
fn owner_only(sddl: &str, sid: &str, short: Option<&str>) -> bool {
    let Some((owner, flags, entries)) = sddl_parts(sddl) else { return false };
    let me = |who: &str| who == sid || short == Some(who);
    // Deny entries only take away; any allow entry must be ours.
    me(owner) && flags.contains('P') && entries.iter().all(|(kind, who)| kind.starts_with('D') || me(who) || is_system(who))
}

fn is_system(who: &str) -> bool {
    who == SYSTEM_SID || who == "SY"
}

/// An SDDL text's owner, its DACL flags and each entry's kind and trustee.
fn sddl_parts(sddl: &str) -> Option<(&str, &str, Vec<(&str, &str)>)> {
    let rest = sddl.trim().strip_prefix("O:")?;
    let end = ["G:", "D:", "S:"].iter().filter_map(|tag| rest.find(tag)).min().unwrap_or(rest.len());
    let dacl = rest.find("D:").map(|at| &rest[at + 2..])?;
    let flags = &dacl[..dacl.find('(').unwrap_or(dacl.len())];
    let entries = dacl
        .split('(')
        .skip(1)
        .map(|ace| {
            let fields: Vec<&str> = ace.trim_end_matches([')', ' ']).split(';').collect();
            (fields.first().copied().unwrap_or_default(), fields.get(5).copied().unwrap_or_default())
        })
        .collect();
    Some((&rest[..end], flags, entries))
}

/// For the log only: what [`owner_only`] did not accept, as SDDL writes it (SIDs and SDDL's
/// two-letter group names, never an account name).
fn not_ours(read: &Result<String, String>, sid: &str, short: Option<&str>) -> String {
    let sddl = match read {
        Ok(sddl) => sddl,
        Err(error) => return format!("its permissions could not be read: {error}"),
    };
    let Some((owner, flags, entries)) = sddl_parts(sddl) else { return "its permissions read as no owner or no access list".into() };
    let me = |who: &str| who == sid || short == Some(who);
    let others: Vec<&str> = entries.iter().filter(|(kind, who)| !kind.starts_with('D') && !me(who) && !is_system(who)).map(|(_, who)| *who).collect();
    format!(
        "owner {owner} ({}), inheritance {}, allow entries for others: [{}]",
        if me(owner) { "this user" } else { "not this user" },
        if flags.contains('P') { "off" } else { "still on" },
        others.join(", ")
    )
}

/// A read-back that fails is read again this often, this far apart (about 3 s), before the
/// refusal: another Ducky process may have made the folder a moment ago and still be making
/// it private. A folder that stays wrong is refused as before.
const BASE_READS: (u32, Duration) = (7, Duration::from_millis(500));

/// Make `base` owner-only, or refuse a folder that already exists with another owner or an
/// entry for anyone else: another user could have pre-created it. Nothing is ever granted on a
/// folder that was already there. `reads` is how often and how far apart it is read ([`BASE_READS`]).
fn secure_base(
    base: &Path,
    sid: &str,
    short: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&Path) -> Result<String, String>,
    grant: &dyn Fn(&Path, &str) -> Result<(), String>,
    reads: (u32, Duration),
) -> Result<(), String> {
    if !base.exists() {
        std::fs::create_dir_all(base).map_err(|error| format!("Couldn't create the sandbox folder {}: {error}", base.display()))?;
        grant(base, sid)?;
    }
    // Read back either way: a folder someone else made first keeps its owner and entries.
    // The short name is asked for only when the plain SID is not what the text shows, and once.
    let name = std::cell::OnceCell::new();
    let ours = |sddl: &str| owner_only(sddl, sid, None) || name.get_or_init(|| short(sid)).as_deref().is_some_and(|name| owner_only(sddl, sid, Some(name)));
    let mut last = Err(String::new());
    for attempt in 0..reads.0.max(1) {
        if attempt > 0 {
            std::thread::sleep(reads.1);
        }
        last = read(base);
        if last.as_deref().is_ok_and(ours) {
            return Ok(());
        }
    }
    tracing::warn!("sandbox folder {} refused after {} read(s): {}", base.display(), reads.0.max(1), not_ours(&last, sid, name.get().and_then(|name| name.as_deref())));
    Err(format!(
        "The sandbox folder {} belongs to someone else or lets other people in, so Ducky won't use it. Delete that folder (as an administrator) and try again.",
        base.display()
    ))
}

/// The sandbox root, created; on Windows its folder made owner-only first (checked once per
/// run) and the old shared tools moved in, the old build folder deleted.
pub fn ensure_root() -> Result<PathBuf, String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    if windows_layout() {
        CHECKED
            .get_or_init(|| {
                let sid = user_sid().ok_or("Couldn't read this Windows user's id, so the sandbox folder can't be made private.")?;
                secure_base(&base(), sid, &sddl_short_name, &read_sddl, &grant_owner_only, BASE_READS)?;
                move_legacy_shared();
                if super::place::folder().is_some() && super::place::missing().is_none() {
                    make_private(&root())?;
                }
                Ok(())
            })
            .clone()?;
    }
    made(root(), super::place::missing())
}

/// `dir`, created; a chosen folder whose drive is away (`missing`) is named and never made
/// anew: an empty root would read as every sandbox deleted.
fn made(dir: PathBuf, missing: Option<String>) -> Result<PathBuf, String> {
    if let Some(missing) = missing {
        return Err(missing);
    }
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    Ok(dir)
}

/// A folder of the person's chosen place (`place`), made owner-only on Windows as the base is.
pub(crate) fn make_private(dir: &Path) -> Result<(), String> {
    if windows_layout() {
        let sid = user_sid().ok_or("Couldn't read this Windows user's id, so the sandbox folder can't be made private.")?;
        return secure_base(dir, sid, &sddl_short_name, &read_sddl, &grant_owner_only, BASE_READS);
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))
}

/// Before anything is created at `path`: when it lies under the Windows sandbox base, the base
/// is made private first ([`ensure_root`]). A folder made there earlier (tools, the walls
/// probe, the VM's mount point) would create the base with ProgramData's inherited rights, and
/// [`secure_base`] then refuses it for good. `Err` is `ensure_root`'s refusal. Blocks the first
/// time (it asks Windows); a path anywhere else, and every path off Windows, costs nothing.
pub fn private_base_first(path: &Path) -> Result<(), String> {
    base_first(path, super::place::folder().as_deref(), || ensure_root().map(drop))?;
    base_first(path, windows_layout().then(base).as_deref(), || ensure_root().map(drop))
}

fn base_first(path: &Path, base: Option<&Path>, ensure: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if base.is_some_and(|base| path.starts_with(base)) { ensure() } else { Ok(()) }
}

/// The old `tools\sandbox` moves (re-downloaded if it can't); the old `cargo-target` is only a
/// cache, so it is deleted, off this thread (it can be tens of GB).
fn move_legacy_shared() {
    let (old_tools, new_tools) = (crate::app_data_dir().join("tools").join("sandbox"), tools_root());
    if old_tools.is_dir() && !new_tools.exists() && Real.rename(&old_tools, &new_tools).is_ok() {
        let _ = Real.reacl(&new_tools);
    }
    let old_target = crate::app_data_dir().join("cargo-target");
    if old_target.exists() {
        std::thread::spawn(move || remove_tree(&old_target));
    }
}

/// The steps of a move, swapped out by the tests.
pub(crate) trait Mover {
    fn rename(&mut self, from: &Path, to: &Path) -> std::io::Result<()>;
    /// Drop the stale entries a moved folder keeps from its old parent.
    fn reacl(&mut self, dir: &Path) -> Result<(), String>;
    fn repair(&mut self, repo: &Path, tree: &Path) -> Result<(), String>;
}

pub(crate) struct Real;

impl Mover for Real {
    fn rename(&mut self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }
    fn reacl(&mut self, dir: &Path) -> Result<(), String> {
        // Inherit again, everything below too: the parent is owner-only.
        run(system32("icacls.exe").arg(dir).args(["/reset", "/T", "/C", "/Q"])).map(drop)
    }
    fn repair(&mut self, repo: &Path, tree: &Path) -> Result<(), String> {
        run(hidden("git").arg("-C").arg(repo).args(["worktree", "repair"]).arg(tree)).map(drop)
    }
}

/// Move one sandbox: rename (one volume: a fraction of a second), re-ACL, then point each of
/// its worktrees' repos at the new place. A failed rename leaves everything where it was.
pub(crate) fn move_sandbox(old: &Path, new: &Path, mover: &mut dyn Mover) -> Result<(), String> {
    let old_norm = norm(old);
    if let Err(error) = mover.rename(old, new) {
        return Err(format!(
            "This chat's sandbox is still at {} and couldn't move to {}: a program still has files open in it ({error}). Close the programs using it and try again.",
            old.display(),
            new.display()
        ));
    }
    let mut failed = Vec::new();
    if let Err(error) = mover.reacl(new) {
        failed.push(format!("its permissions couldn't be reset ({error})"));
    }
    let mut rows = super::gitops::records(new);
    for row in &mut rows {
        let (Some(repo), Some(path)) = (row["repo"].as_str().map(PathBuf::from), row["path"].as_str().map(PathBuf::from)) else { continue };
        let Ok(rel) = norm(&path).strip_prefix(&old_norm).map(Path::to_path_buf) else { continue };
        let tree = new.join(rel);
        if let Err(error) = mover.repair(&repo, &tree) {
            failed.push(format!("git couldn't repair the worktree {} ({error})", tree.display()));
        }
        row["path"] = json!(tree.to_string_lossy());
    }
    if !rows.is_empty() {
        let _ = std::fs::write(new.join("worktrees.json"), serde_json::to_string_pretty(&rows).unwrap_or_default());
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("This chat's sandbox moved to {}, but {}.", new.display(), failed.join("; "))) }
}

/// A sandbox still under the old app data root moves the first time it is asked for.
fn move_legacy(conv_id: &str, path: &Path) -> Result<(), String> {
    static MOVING: Mutex<()> = Mutex::new(());
    let old = legacy_root().join(conv_id);
    if path.exists() || !is_chat_sandbox(&old) {
        return Ok(());
    }
    let _held = MOVING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if path.exists() || !old.exists() {
        return Ok(()); // another thread moved it meanwhile
    }
    ensure_root()?;
    move_sandbox(&old, path, &mut Real)
}

/// Where `sandbox` builds Rust (S3.11): build output is code, so only a sandbox holding a real
/// worktree of the person's repo shares [`cargo_target_root`]; any other builds in its own
/// `temp/cargo-target`. The walls grant this folder and `CARGO_TARGET_DIR` names it.
pub fn build_folder(sandbox: &Path) -> PathBuf {
    if super::gitops::checked_worktrees(sandbox).is_empty() {
        sandbox.join("temp").join("cargo-target")
    } else {
        cargo_target_root()
    }
}

pub fn valid_conv(conv_id: &str) -> Result<String, String> {
    let cid = conv_id.trim();
    if !CONV_ID.is_match(cid) || cid == "." || cid == ".." {
        return Err(NO_CHAT.into());
    }
    Ok(cid.to_string())
}

pub fn sandbox_dir(conv_id: &str, create: bool) -> Result<PathBuf, String> {
    let id = valid_conv(conv_id)?;
    if let Some(missing) = super::place::missing() {
        return Err(missing);
    }
    let path = root().join(&id);
    if windows_layout() {
        move_legacy(&id, &path)?;
    }
    if create {
        ensure_root()?;
        for sub in SUBDIRS {
            std::fs::create_dir_all(path.join(sub)).map_err(|error| error.to_string())?;
        }
        touch(&path);
    }
    Ok(path)
}

pub fn exists(conv_id: &str) -> bool {
    sandbox_dir(conv_id, false).is_ok_and(|dir| dir.join("work").is_dir())
}

pub fn touch(path: &Path) {
    let _ = std::fs::write(path.join(TOUCH), format!("{}", now() as i64));
}

/// When the sandbox was last used. A mark that can't be read (a power cut leaves it empty) counts
/// from when it was written: the folder's own time can be weeks older.
pub fn last_used(path: &Path) -> f64 {
    let written = |path: &Path| path.metadata().and_then(|meta| meta.modified()).ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64());
    match std::fs::read_to_string(path.join(TOUCH)).ok().and_then(|text| text.trim().parse::<f64>().ok()) {
        Some(at) => at,
        None => written(&path.join(TOUCH)).max(written(path)),
    }
}

/// What is left of a sandbox whose delete didn't finish (a program outside Ducky still held a
/// file): last used at 0, it stays a chat sandbox that `stale_in` takes on the prune's next
/// round, and reads as gone ([`is_gone`]) until then. Using the sandbox again touches it back.
pub fn mark_gone(path: &Path) {
    let _ = std::fs::write(path.join(TOUCH), "0");
}

pub fn is_gone(path: &Path) -> bool {
    std::fs::read_to_string(path.join(TOUCH)).is_ok_and(|text| text.trim() == "0")
}

/// `normcase(realpath(abspath(path)))`: links of the part that exists resolved, `..` folded,
/// and on Windows one case and one slash.
pub fn norm(path: &Path) -> PathBuf {
    fold_case(&resolved(path))
}

/// `path` in one case on Windows (its names compare without case there); as it is elsewhere.
pub fn fold_case(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// [`norm`] with the names' own case kept (the case on disk for the part that exists): for a
/// path that is handed on to a place where case matters, like the Linux box.
pub fn resolved(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut folded = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                folded.pop();
            }
            Component::CurDir => {}
            other => folded.push(other),
        }
    }
    // The deepest folder that exists, resolved; the rest as given.
    let mut rest = Vec::new();
    let mut head = folded.clone();
    let resolved = loop {
        if let Ok(real) = std::fs::canonicalize(&head) {
            break real;
        }
        match head.file_name() {
            Some(name) => rest.push(name.to_os_string()),
            None => break folded.clone(),
        }
        if !head.pop() {
            break folded.clone();
        }
    };
    let mut out = resolved;
    out.extend(rest.iter().rev());
    let text = out.to_string_lossy().into_owned();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text).to_string();
    if cfg!(windows) {
        PathBuf::from(text.replace('/', "\\"))
    } else {
        PathBuf::from(text)
    }
}

pub fn is_inside(path: &Path, folder: &Path) -> bool {
    norm(path).starts_with(norm(folder))
}

/// The chat whose sandbox holds `path`, or ''.
pub fn owner_of(path: &Path) -> String {
    let (full, base) = (norm(path), norm(&root()));
    let Ok(rel) = full.strip_prefix(&base) else { return String::new() };
    let first = rel.components().next().map(|part| part.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
    if CONV_ID.is_match(&first) { first } else { String::new() }
}

/// `path` is inside a sandbox (that chat's own, when `conv_id` is given).
pub fn is_sandbox_path(path: &Path, conv_id: &str) -> bool {
    let owner = owner_of(path);
    // Paths are folded to lowercase on Windows; a chat id is compared the same way.
    !owner.is_empty() && (conv_id.is_empty() || owner == if cfg!(windows) { conv_id.to_lowercase() } else { conv_id.to_string() })
}

/// Bytes under `path`; links (node_modules junctions, worktree `.git` files) are counted, never followed.
pub fn dir_size(path: &Path, cap_files: usize) -> u64 {
    let (mut total, mut seen, mut folders) = (0u64, 0usize, vec![path.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_dir() {
                folders.push(entry.path());
                continue;
            }
            seen += 1;
            if seen > cap_files {
                return total;
            }
            total += meta.len();
        }
    }
    total
}

/// A folder this service made for a chat: its marker, or its own layout. The release
/// workflows keep worktrees of their own beside the sandboxes; those are never a sandbox.
pub fn is_chat_sandbox(path: &Path) -> bool {
    path.join(TOUCH).is_file() || ["work", "home", "logs"].iter().all(|sub| path.join(sub).is_dir())
}

/// The folders sandboxes live in: the root, and on Windows the old app data root too, whose
/// sandboxes move only when used again (S1.18h). Ducky's own read: no walls rule grants or
/// lists the old root because of it.
fn roots_for(windows_layout: bool) -> Vec<PathBuf> {
    if windows_layout { vec![root(), legacy_root()] } else { vec![root()] }
}

/// Every chat sandbox. On Windows the ones still in the old root come too, `"moved": false`;
/// one whose chat also has a folder in the new root is `"leftover": true` (the new one is the
/// sandbox, the old one only waits for the prune). Callers may ignore both fields.
pub fn list_sandboxes() -> Vec<Value> {
    list_in(&roots_for(windows_layout()))
}

fn list_in(roots: &[PathBuf]) -> Vec<Value> {
    let mut rows = Vec::new();
    for (at, folder) in roots.iter().enumerate() {
        let Ok(entries) = std::fs::read_dir(folder) else { continue };
        let mut found: Vec<(String, PathBuf)> = entries.flatten().map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path())).collect();
        found.sort();
        for (name, path) in found.into_iter().filter(|(name, path)| path.is_dir() && CONV_ID.is_match(name) && is_chat_sandbox(path)) {
            let mut row = json!({"conv_id": name, "path": path.to_string_lossy(), "last_used": last_used(&path)});
            if at > 0 {
                row["moved"] = json!(false);
                if is_chat_sandbox(&roots[0].join(&name)) {
                    row["leftover"] = json!(true);
                }
            }
            rows.push(row);
        }
    }
    rows
}

/// A chat's sandbox where it is now, never moved: the new folder, else (Windows) the old one
/// not moved yet. For deleting it in place (clear, prune); every use goes through [`sandbox_dir`].
pub fn sandbox_dir_in_place(conv_id: &str) -> Result<PathBuf, String> {
    let id = valid_conv(conv_id)?;
    Ok(if windows_layout() { in_place_in(&root(), &legacy_root(), &id) } else { root().join(id) })
}

fn in_place_in(new_root: &Path, old_root: &Path, id: &str) -> PathBuf {
    let (new, old) = (new_root.join(id), old_root.join(id));
    if new.exists() || !is_chat_sandbox(&old) { new } else { old }
}

/// The chat's old folder when it has a new one too (Windows): a leftover to delete.
pub fn leftover_dir(conv_id: &str) -> Option<PathBuf> {
    let id = valid_conv(conv_id).ok()?;
    let old = legacy_root().join(&id);
    (windows_layout() && is_chat_sandbox(&root().join(&id)) && is_chat_sandbox(&old)).then_some(old)
}

/// Deletes one file or link, a read-only one too. A link to a folder (a junction) only goes
/// with `remove_dir`.
fn remove_one(file: &Path, meta: Option<std::fs::Metadata>) -> bool {
    if let Some(meta) = meta.filter(|meta| !meta.file_type().is_symlink()) {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(file, perms);
    }
    std::fs::remove_file(file).or_else(|_| std::fs::remove_dir(file)).is_ok()
}

/// Delete a folder tree or a single file; the paths that could not go (a program still has them
/// open). A link inside (a `node_modules` junction) goes itself: what it points at is never touched.
pub fn remove_tree(path: &Path) -> Vec<String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Vec::new() };
    if !meta.is_dir() {
        return if remove_one(path, Some(meta)) { Vec::new() } else { vec![path.to_string_lossy().into_owned()] };
    }
    if std::fs::remove_dir_all(path).is_ok() {
        return Vec::new();
    }
    // ponytail: a second pass file by file, read-only flags cleared, then what is left is the answer.
    let (mut failed, mut folders, mut dirs) = (Vec::new(), vec![path.to_path_buf()], Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let file = entry.path();
            let meta = std::fs::symlink_metadata(&file).ok();
            if meta.as_ref().is_some_and(std::fs::Metadata::is_dir) {
                folders.push(file);
                continue;
            }
            if !remove_one(&file, meta) {
                failed.push(file.to_string_lossy().into_owned());
            }
        }
        dirs.push(folder);
    }
    for folder in dirs.iter().rev() {
        if std::fs::remove_dir(folder).is_err() && failed.is_empty() {
            failed.push(folder.to_string_lossy().into_owned());
        }
    }
    failed
}

/// Chats whose sandbox is unused for `after_s` (`keep::Rules::remove_after_s`), or whose chat was
/// deleted and whose sandbox is unused for [`ORPHAN_AFTER_S`]; never one with a live keep note.
/// Leftover old
/// folders (Windows, the chat has a new one) are deleted here, in place: clearing them by chat
/// id would take the chat's live sandbox.
///
/// What a prune may clear now, `spared` ones left out. A store that knows no chat at all
/// (`stores_chats` false: new, unreadable or a test's) clears nothing. `Err` is why this prune
/// is refused: a test on an installed Ducky's own base, or more than [`ORPHANS_AT_ONCE`]
/// sandboxes of chats this store does not know.
pub fn prunable(now_s: f64, after_s: f64, stores_chats: bool, chat_exists: &dyn Fn(&str) -> bool, spared: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let tested = cfg!(windows) && (cfg!(test) || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some());
    prunable_in(&roots_for(windows_layout()), tested.then(program_data).as_deref(), now_s, after_s, stores_chats, chat_exists, spared)
}

/// [`prunable`] over `roots`; `tested` is `%ProgramData%` in a process under test.
#[allow(clippy::too_many_arguments)]
fn prunable_in(roots: &[PathBuf], tested: Option<&Path>, now_s: f64, after_s: f64, stores_chats: bool, chat_exists: &dyn Fn(&str) -> bool, spared: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
    if tested.is_some_and(|data| roots.iter().filter_map(|root| root.parent()).any(|base| persons_base_in(base, data))) {
        return Err("This is a test run, and these are an installed Ducky's own sandboxes: none was cleared.".into());
    }
    // Before `stale_in`, which deletes leftovers itself.
    if !stores_chats {
        return Ok(Vec::new());
    }
    let found: Vec<String> = stale_in(roots, now_s, after_s, Some(chat_exists)).into_iter().filter(|id| !spared(id)).collect();
    let unknown = found.iter().filter(|id| !chat_exists(id)).count();
    if unknown > ORPHANS_AT_ONCE {
        return Err(format!("{unknown} sandboxes belong to chats this Ducky doesn't know. That is too many to clear by itself, so none was cleared."));
    }
    Ok(found)
}

fn stale_in(roots: &[PathBuf], now_s: f64, after_s: f64, chat_exists: Option<&dyn Fn(&str) -> bool>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for row in list_in(roots) {
        if row["leftover"] == true {
            remove_tree(Path::new(row["path"].as_str().unwrap_or_default()));
            continue;
        }
        let id = row["conv_id"].as_str().unwrap_or_default().to_string();
        if super::keep::note(Path::new(row["path"].as_str().unwrap_or_default()), now_s).is_some() {
            continue;
        }
        let idle = now_s - row["last_used"].as_f64().unwrap_or_default();
        let orphan = idle > ORPHAN_AFTER_S && chat_exists.is_some_and(|exists| !exists(&id));
        if (orphan || idle > after_s) && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

// ── manifest.json ────────────────────────────────────────────────────────────

pub const MAX_EVENTS: usize = 300;
const MAX_FIELD: usize = 600;
static MANIFEST: Mutex<()> = Mutex::new(());

pub fn manifest_read(sandbox: &Path) -> Value {
    match std::fs::read_to_string(sandbox.join("manifest.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
        Some(data @ Value::Object(_)) => data,
        _ => json!({"events": []}),
    }
}

fn short(value: &Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > MAX_FIELD => Value::String(format!("{}…", text.chars().take(MAX_FIELD).collect::<String>())),
        Value::Array(items) => Value::Array(items.iter().take(40).map(short).collect()),
        Value::Object(fields) => Value::Object(fields.iter().take(40).map(|(k, v)| (k.chars().take(60).collect(), short(v))).collect()),
        other => other.clone(),
    }
}

pub fn events(sandbox: &Path) -> Vec<Value> {
    manifest_read(sandbox)["events"].as_array().into_iter().flatten().filter(|e| e.is_object()).map(names_only).collect()
}

/// An event's `env` as its sorted names and `ports` as a plain list: a value is never kept nor
/// returned. A launch event kept the env's values (`sandbox_status` showed a token, S9.12);
/// an old one is cleaned here as it is read, and on the next write.
fn names_only(event: &Value) -> Value {
    let mut event = event.clone();
    let Some(map) = event.as_object_mut() else { return event };
    if let Some(env) = map.get("env") {
        let mut names: Vec<String> = match env {
            Value::Object(env) => env.keys().cloned().collect(),
            Value::Array(list) => list.iter().filter_map(Value::as_str).map(|e| e.split('=').next().unwrap_or_default().to_string()).collect(),
            _ => Vec::new(),
        };
        names.retain(|name| !name.is_empty());
        names.sort();
        names.dedup();
        map.insert("env".into(), json!(names));
    }
    if let Some(Value::Object(ports)) = map.get("ports") {
        let list: Vec<String> = ports.keys().cloned().collect();
        map.insert("ports".into(), json!(list));
    }
    event
}

/// Append one event (download, clone, worktree, setup, run, launch, stop, evidence).
pub fn record(sandbox: &Path, kind: &str, fields: Value) {
    let _held = MANIFEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut data = manifest_read(sandbox);
    let mut list = events(sandbox);
    let mut event = Map::from_iter([("at".to_string(), json!((now() * 10.0).round() / 10.0)), ("kind".to_string(), json!(kind))]);
    if let Value::Object(more) = short(&fields) {
        event.extend(more);
    }
    list.push(names_only(&Value::Object(event)));
    let drop_n = list.len().saturating_sub(MAX_EVENTS);
    data["events"] = Value::Array(list.split_off(drop_n));
    let mut text = Vec::new();
    let mut writer = serde_json::Serializer::with_formatter(&mut text, serde_json::ser::PrettyFormatter::with_indent(b" "));
    if serde::Serialize::serialize(&data, &mut writer).is_ok() {
        let (file, part) = (sandbox.join("manifest.json"), sandbox.join("manifest.json.part"));
        if std::fs::write(&part, &text).is_ok() {
            let _ = std::fs::rename(&part, &file);
        }
    }
}

pub fn summary(sandbox: &Path, last: usize) -> Value {
    let list = events(sandbox);
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for event in &list {
        let kind = match &event["kind"] {
            Value::String(kind) => kind.clone(),
            Value::Null => "None".into(),
            other => other.to_string(),
        };
        if !counts.contains_key(&kind) {
            order.push(kind.clone());
        }
        *counts.entry(kind).or_default() += 1;
    }
    // Python's dict keeps first-seen order.
    let counts: Map<String, Value> = order.into_iter().map(|kind| (kind.clone(), json!(counts[&kind]))).collect();
    let from = list.len().saturating_sub(last);
    json!({"counts": counts, "recent": list[from..]})
}

// ── the programs' environment ────────────────────────────────────────────────

/// Bin folders of the portable runtimes set up so far (shared by every sandbox).
pub fn tool_bins() -> Vec<String> {
    let base = tools_root();
    let mut out = Vec::new();
    let dirs = |folder: &Path| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|p| p.is_dir()).collect();
        found.sort();
        found
    };
    let pythons: Vec<PathBuf> = dirs(&base.join("uv-python"))
        .into_iter()
        .filter(|dir| dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cpython-")) && dir.join("python.exe").is_file())
        .collect();
    if let Some(newest) = pythons.last() {
        out.push(newest.to_string_lossy().into_owned());
        out.push(newest.join("Scripts").to_string_lossy().into_owned());
    }
    for child in dirs(&base) {
        let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.ends_with(".part") || name == "uv-python" {
            continue;
        }
        for sub in ["", "bin", "cmd", "Scripts", "mingw64/bin", "usr/bin"] {
            let folder = if sub.is_empty() { child.clone() } else { child.join(sub) };
            // `cargo.exe`: the rustup proxies in `<tools>\cargo-bin` (S1.18g); the clang wrapper:
            // llvm-mingw, the arm64 toolchain's linker (`runtimes::LLVM_MINGW`).
            if folder.is_dir() && ["node.exe", "uv.exe", "python.exe", "git.exe", "npm.cmd", "cargo.exe", "aarch64-w64-mingw32-clang.exe"].iter().any(|exe| folder.join(exe).is_file()) {
                out.push(folder.to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// Windows' own spelling is `Path` (Git Bash writes `PATH`), and a name there has no case: one
/// entry, spelled `PATH`, as every reader here asks for it. With two, a program got the one
/// without Ducky's tools.
fn one_path_name(env: &mut BTreeMap<String, String>) {
    while let Some(key) = env.keys().find(|key| *key != "PATH" && key.eq_ignore_ascii_case("PATH")).cloned() {
        let path = env.remove(&key).unwrap_or_default();
        env.entry("PATH".into()).or_insert(path);
    }
}

/// This process's environment with every profile and cache folder pointed into `sandbox`.
pub fn sandbox_env(sandbox: &Path, extra: &Map<String, Value>) -> BTreeMap<String, String> {
    // The person's secrets (tokens, keys, Ducky's own run ids and MCP bridges) never reach a
    // sandbox program (S2.7); what the caller passes in `extra` is added after, so it stays.
    let mut env = super::walls::environment::clean_env(std::env::vars(), &[]);
    if cfg!(windows) {
        one_path_name(&mut env);
    } else {
        // Before `HOME` becomes the sandbox's: rustup looks for its toolchains under `HOME`.
        let real_home = env.get("HOME").map(PathBuf::from).unwrap_or_default();
        let set = env.get("RUSTUP_HOME").map(PathBuf::from);
        if let Some(dir) = super::walls::toolchains::rustup_home(set, &real_home, |dir| dir.is_dir()) {
            env.insert("RUSTUP_HOME".into(), dir.to_string_lossy().into_owned());
        }
    }
    if cfg!(target_os = "macos") {
        use super::walls::macos::{dev_tools, developer_dir, path_with_dev_tools};
        if let Some(tools) = dev_tools(&developer_dir(), |dir| dir.is_dir()) {
            let path = env.get("PATH").cloned().unwrap_or_default();
            env.insert("PATH".into(), path_with_dev_tools(&path, &tools.bins));
            env.entry("DEVELOPER_DIR".into()).or_insert_with(|| tools.dir.to_string_lossy().into_owned());
            if let Some(sdk) = tools.sdk {
                env.entry("SDKROOT".into()).or_insert_with(|| sdk.to_string_lossy().into_owned());
            }
        }
    }
    let at = |rel: &str| sandbox.join(rel).to_string_lossy().into_owned();
    let (home, temp) = (at("home"), at("temp"));
    for (key, value) in [
        ("USERPROFILE", home.clone()),
        ("HOME", home),
        ("APPDATA", at("appdata/Roaming")),
        ("LOCALAPPDATA", at("appdata/Local")),
        ("TEMP", temp.clone()),
        ("TMP", temp),
        ("PIP_CACHE_DIR", at("appdata/Local/pip-cache")),
        ("PYTHONUSERBASE", at("home/.python")),
        ("UV_CACHE_DIR", at("appdata/Local/uv-cache")),
        ("UV_PYTHON_INSTALL_DIR", tools_root().join("uv-python").to_string_lossy().into_owned()),
        ("npm_config_cache", at("appdata/Local/npm-cache")),
        ("npm_config_prefix", at("appdata/Roaming/npm")),
        ("CARGO_HOME", at("home/.cargo")),
        ("CARGO_TARGET_DIR", build_folder(sandbox).to_string_lossy().into_owned()),
        ("GOPATH", at("home/go")),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        // Deep node_modules trees pass Windows' 260-character limit; git refuses them unless told.
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", "core.longpaths".into()),
        ("GIT_CONFIG_VALUE_0", "true".into()),
        ("DUCKY_SANDBOX", sandbox.to_string_lossy().into_owned()),
        // A Ducky started in here never updates itself or installs CLIs into the person's PATH.
        ("DUCKY_SKIP_CLI_UPDATE", "1".into()),
    ] {
        env.insert(key.into(), value);
    }
    if !cfg!(windows) {
        // The temp folder's name on macOS and Linux. Without it Node (and every tool that reads
        // only this one) writes to Ducky's own temp folder, which the walls keep closed
        // ("EPERM: operation not permitted, mkdtemp", macOS CI, Dec 14 2026).
        env.insert("TMPDIR".into(), at("temp"));
    }
    if cfg!(target_os = "macos") {
        use super::walls::macos::{ca_env, CA_FILE};
        let has_file = Path::new(CA_FILE).is_file();
        for (key, file) in ca_env(|name| env.contains_key(name), has_file) {
            env.insert(key.into(), file.into());
        }
    }
    // The company certificates the person switched on; none, and nothing is set.
    env.extend(super::certs::walled_env(sandbox));
    let langs = super::runtimes::languages::added(sandbox, &tools_root(), sandbox);
    env.extend(langs.env);
    let bins = [langs.bins, tool_bins()].concat();
    if !bins.is_empty() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = env.get("PATH").cloned().unwrap_or_default();
        env.insert("PATH".into(), [bins, vec![path]].concat().join(sep));
    }
    for (key, value) in extra {
        if let (false, Value::String(value)) = (key.is_empty(), value) {
            let key = if cfg!(windows) && key.eq_ignore_ascii_case("PATH") { "PATH" } else { key };
            env.insert(key.into(), value.clone());
        }
    }
    env
}

pub use super::walls::windows::Letters;

/// The one spelling the rules, the environment and the launch share.
use super::walls::drives::spell;

/// Windows' own program folders, the only PATH entries a walled run gets besides Ducky's tools.
fn windows_folders() -> Vec<PathBuf> {
    let windows = std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    vec![windows.join("System32"), windows.clone(), windows.join("System32").join("WindowsPowerShell").join("v1.0")]
}

/// [`sandbox_env`] for a walled run on its drive letters (S1.18d): every path a tool sees is on
/// the sandbox's letter, the tools' letter or the shared build letter, so Node and libgit2 never
/// walk up into a folder no rule lists. PATH holds only Ducky's tools and Windows' own folders,
/// and nothing inherited that names the profile or the real root stays. Without letters (macOS,
/// Linux, a Windows PC without native walls) it is exactly [`sandbox_env`].
pub fn sandbox_env_on(sandbox: &Path, extra: &Map<String, Value>, letters: Option<Letters>) -> BTreeMap<String, String> {
    // A unit test never writes into the real tools folder; `sandbox_env_with` takes the file.
    let preload = if cfg!(test) || letters.is_none() { None } else { node_preload(&tools_root()) };
    sandbox_env_with(sandbox, extra, letters, preload.as_deref())
}

/// What every node inside the Windows walls loads first. Windows' own realpath answers the
/// folder behind a drive letter, which the walls deny (Vite's first build failed on it): the
/// answer is put back on the letter. And a recursive `mkdir` refused with
/// EPERM is tried again. Inside the walls a folder another thread is creating at that moment
/// answers EPERM for a few milliseconds (unwalled Windows answers ENOENT or EEXIST, which
/// node handles), and `npm install` then fails on its first scoped package.
pub const NODE_PRELOAD: &str = include_str!("walls/node_preload.cjs");
const NODE_PRELOAD_FILE: &str = "ducky-node-preload.cjs";

/// [`NODE_PRELOAD`] in the tools folder (read-only inside the walls), written when missing or
/// changed. None when it can't be written: node then starts without it.
fn node_preload(tools: &Path) -> Option<PathBuf> {
    let file = tools.join(NODE_PRELOAD_FILE);
    if std::fs::read_to_string(&file).ok().as_deref() != Some(NODE_PRELOAD) {
        std::fs::create_dir_all(tools).ok()?;
        std::fs::write(&file, NODE_PRELOAD).ok()?;
    }
    Some(file)
}

/// `NODE_OPTIONS` loading `preload` (its path as the walls see it) before `theirs`. Written
/// with `/`: a backslash is an escape there.
fn node_options(preload: &Path, theirs: Option<&str>) -> String {
    let path = preload.to_string_lossy().replace('\\', "/").replace("://", ":/");
    let ours = format!("--require {path}");
    match theirs.map(str::trim).filter(|theirs| !theirs.is_empty()) {
        Some(theirs) => format!("{ours} {theirs}"),
        None => ours,
    }
}

/// The arm64 toolchain's target flags in a walled sandbox ([`sandbox_env_with`]): llvm-mingw's
/// clang starts its cc1 child (itself) and `ld.lld` from its own folder resolved to the real
/// path, and a walled program can start a tool through the tools letter only, never by its real
/// path ("clang-23.exe: Permission denied", "ld.lld: Permission denied", S9.9 ARM64). With
/// `-no-canonical-prefixes` clang keeps the letter: for rustc's links, and for the C and C++
/// that build scripts compile through cc-rs (which reads these before `CFLAGS`/`CXXFLAGS`).
// ponytail: not covered: clang called by hand or by cmake; a wrapper clang if those matter.
// A person's `RUSTFLAGS` (cargo takes one source) or target-named `CFLAGS_…` replace these.
pub const GNULLVM_ENV: [(&str, &str); 3] = [
    ("CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_RUSTFLAGS", "-C link-arg=-no-canonical-prefixes"),
    ("CFLAGS_aarch64_pc_windows_gnullvm", "-no-canonical-prefixes"),
    ("CXXFLAGS_aarch64_pc_windows_gnullvm", "-no-canonical-prefixes"),
];

/// [`sandbox_env_on`] with node's preload file given (`None`: no `NODE_OPTIONS` is added).
fn sandbox_env_with(sandbox: &Path, extra: &Map<String, Value>, letters: Option<Letters>, preload: Option<&Path>) -> BTreeMap<String, String> {
    let Some(letters) = letters else { return sandbox_env(sandbox, extra) };
    let (tools, target) = (tools_root(), cargo_target_root());
    let on = |path: &Path| -> PathBuf {
        let mut out = spell(letters.sandbox, sandbox, path);
        if out == path {
            out = spell(letters.tools, &tools, path);
        }
        match letters.build {
            Some(build) if out == path => spell(build, &target, path),
            _ => out,
        }
    };
    let mut env: BTreeMap<String, String> = sandbox_env(sandbox, &Map::new())
        .into_iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("PATH"))
        .map(|(key, value)| {
            let spelled = on(Path::new(&value)).to_string_lossy().into_owned();
            (key, spelled)
        })
        .collect();
    // The real folders no value may name: the profile, Ducky's app data, the root and its parts.
    let real = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute() && p.parent().is_some());
    let forbidden: Vec<String> = [real("USERPROFILE"), real("HOME"), real("APPDATA"), real("LOCALAPPDATA")]
        .into_iter()
        .flatten()
        .chain([crate::app_data_dir(), base(), sandbox.to_path_buf(), tools.clone(), target.clone()])
        .map(|p| p.to_string_lossy().to_lowercase())
        .filter(|text| text.len() > 3)
        .collect();
    env.retain(|_, value| {
        let value = value.to_lowercase();
        !forbidden.iter().any(|folder| value.contains(folder.as_str()))
    });
    let s = |rel: &str| under_letter(letters.sandbox, rel);
    let t = |rel: &str| under_letter(letters.tools, rel);
    // The shared build folder only for a sandbox holding a checked worktree (S3.11); without its
    // letter it builds in its own temp rather than name the real folder.
    let build = build_folder(sandbox);
    let cargo_target = match letters.build {
        Some(letter) if build == target => under_letter(letter, ""),
        _ if build == target => s("temp/cargo-target"),
        _ => on(&build).to_string_lossy().into_owned(),
    };
    for (key, value) in [
        ("HOMEDRIVE", format!("{}:", letters.sandbox)),
        ("HOMEPATH", "\\home".to_string()),
        ("PLAYWRIGHT_BROWSERS_PATH", s("appdata/Local/ms-playwright")),
        ("RUSTUP_HOME", t("rustup")),
        // The toolchain Ducky installed in that read-only home, by its full name. Without it
        // rustup takes Windows' msvc host (S9.9 ARM64: "syncing channel updates for
        // stable-aarch64-pc-windows-msvc") and tries to install it, writing its temp files in
        // the shared home the walls keep read-only. rustup has no temp folder of its own to move,
        // so nothing is ever installed from inside: no auto-install, and the home stays closed.
        ("RUSTUP_TOOLCHAIN", super::runtimes::rust_toolchain(super::runtimes::this_arch()).to_string()),
        ("RUSTUP_AUTO_INSTALL", "0".to_string()),
        ("UV_PYTHON_INSTALL_DIR", t("uv-python")),
        ("CARGO_TARGET_DIR", cargo_target),
    ] {
        env.insert(key.into(), value);
    }
    env.extend(GNULLVM_ENV.iter().map(|(key, value)| (key.to_string(), value.to_string())));
    // PowerShell takes `npm` for `npm.ps1`, and behind the walls it can't read whether scripts may
    // run: "AuthorizationManager check failed". No wall of Ducky's: it only opens script files.
    env.entry("PSExecutionPolicyPreference".into()).or_insert_with(|| "Bypass".into());
    // Written for the letters: a value that only holds a path (Java's options) isn't spelled above.
    let langs = super::runtimes::languages::added(sandbox, Path::new(&t("")), Path::new(&s("")));
    env.extend(langs.env);
    let path: Vec<String> = langs
        .bins
        .into_iter()
        .chain(tool_bins().iter().map(|bin| on(Path::new(bin)).to_string_lossy().into_owned()))
        .chain(windows_folders().iter().map(|folder| folder.to_string_lossy().into_owned()))
        .collect();
    env.insert("PATH".into(), path.join(";"));
    let preload = preload.map(on);
    if let Some(file) = &preload {
        let theirs = env.remove("NODE_OPTIONS");
        env.insert("NODE_OPTIONS".into(), node_options(file, theirs.as_deref()));
    }
    for (key, value) in extra {
        if let (false, Value::String(value)) = (key.is_empty(), value) {
            let value = on(Path::new(value)).to_string_lossy().into_owned();
            match &preload {
                // The caller's own node options are kept, after Ducky's preload.
                Some(file) if key.eq_ignore_ascii_case("NODE_OPTIONS") => env.insert("NODE_OPTIONS".into(), node_options(file, Some(&value))),
                _ => env.insert(key.clone(), value),
            };
        }
    }
    env
}

/// `<letter>:\rel`, `rel` written with `/`.
fn under_letter(letter: char, rel: &str) -> String {
    let mut out = PathBuf::from(format!("{letter}:\\"));
    out.extend(rel.split('/').filter(|part| !part.is_empty()));
    out.to_string_lossy().into_owned()
}

/// A TCP port nothing listens on right now (127.0.0.1).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|socket| socket.local_addr()).map_or(0, |addr| addr.port())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // test_sandbox.py: test_each_chat_gets_its_own_folders_and_bad_ids_are_refused (the id rules)
    #[test]
    fn bad_chat_ids_are_refused() {
        for bad in ["", "..", "a/b", &"x".repeat(81), "a b"] {
            assert_eq!(valid_conv(bad), Err(NO_CHAT.into()), "{bad:?}");
        }
        assert_eq!(valid_conv(" chat-sbx-1 "), Ok("chat-sbx-1".into()));
    }

    #[test]
    fn no_choice_is_todays_folder() {
        let base = || PathBuf::from("/base");
        assert_eq!(root_in(None, base), base().join("sandboxes"));
        assert_eq!(root_in(Some(PathBuf::from("/chosen")), base), PathBuf::from("/chosen").join("sandboxes"));
    }

    #[test]
    fn a_missing_drive_makes_no_new_root() {
        use crate::sandbox::place::missing_in;
        let chosen = temp_base("unplugged");
        let dir = root_in(Some(chosen.clone()), || unreachable!());
        let said = made(dir.clone(), missing_in(&chosen)).unwrap_err();
        assert!(said.contains("is not connected") && said.contains(&*chosen.to_string_lossy()), "{said}");
        assert!(!chosen.exists(), "no empty root in place of the person's");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(made(dir.clone(), missing_in(&chosen)), Ok(dir));
        let _ = std::fs::remove_dir_all(&chosen);
    }

    /// The same grants and denials wherever the root is: only the root's own part differs.
    #[test]
    fn the_walls_follow_the_root() {
        use crate::sandbox::walls::{linux::linux_rules, windows::win_rules_on, Policy};
        let (home, today, chosen) = (Path::new("/home/person"), temp_base("today"), temp_base("chosen"));
        let on = |place: &Path| root_in(Some(place.to_path_buf()), || unreachable!()).join("chat-1");
        let rules: [&dyn Fn(&Path) -> Policy; 2] = [&|sandbox| win_rules_on(sandbox, home, &[], "c", false, None), &|sandbox| linux_rules(sandbox, home, &[], "c")];
        for rules in rules {
            let (here, there) = (rules(&on(&today)), rules(&on(&chosen)));
            let follow = |dirs: &[PathBuf]| dirs.iter().map(|dir| dir.strip_prefix(&today).map_or(dir.clone(), |rel| chosen.join(rel))).collect::<Vec<_>>();
            assert_eq!((follow(&here.rw), follow(&here.ro), follow(&here.list)), (there.rw.clone(), there.ro.clone(), there.list.clone()));
            assert_eq!(here.deny, there.deny);
            assert!(there.rw.contains(&on(&chosen).join("work")));
            assert!(!there.rw.iter().chain(&there.ro).any(|dir| on(&chosen).starts_with(dir)), "nothing at or above the sandbox is granted");
        }
    }

    #[test]
    fn owner_is_the_first_folder_under_the_root() {
        let inside = root().join("chat-sbx-1").join("work").join("x.txt");
        assert!(is_sandbox_path(&inside, "chat-sbx-1"));
        assert!(!is_sandbox_path(&inside, "other-chat"));
        assert!(!is_sandbox_path(&root().join("..").join("elsewhere"), ""));
    }

    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};

    fn temp_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-build-{tag}-{}", crate::api::uuid4()))
    }

    #[test]
    fn a_sandbox_with_a_worktree_shares_the_build_folder() {
        let base = temp_base("shared");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        assert_eq!(build_folder(&sandbox), cargo_target_root());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_sandbox_without_one_builds_in_its_own_temp() {
        let base = temp_base("own");
        let sandbox = base.join("box");
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        assert_eq!(build_folder(&sandbox), sandbox.join("temp").join("cargo-target"));
        let none = Map::new();
        assert_ne!(sandbox_env(&root().join("chat-a"), &none)["CARGO_TARGET_DIR"], sandbox_env(&root().join("chat-b"), &none)["CARGO_TARGET_DIR"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_worktree_row_pointing_outside_the_sandbox_does_not_count() {
        let base = temp_base("outside");
        let (repo, sandbox, _) = repo_with_worktree(&base);
        let outside = base.join("outside");
        run_git(&["worktree", "add", "-q", "--detach", &outside.to_string_lossy(), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &outside)]);
        assert_eq!(build_folder(&sandbox), sandbox.join("temp").join("cargo-target"));
        let _ = std::fs::remove_dir_all(&base);
    }

    // The rules side is `policy_for` (S3.1), which grants `build_folder`; this pins the env to it.
    #[test]
    fn the_environment_and_the_rules_name_the_same_folder() {
        let base = temp_base("same");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        let none = Map::new();
        assert_eq!(sandbox_env(&sandbox, &none)["CARGO_TARGET_DIR"], build_folder(&sandbox).to_string_lossy());
        record_rows(&sandbox, &[(&repo, &tree)]);
        assert_eq!(sandbox_env(&sandbox, &none)["CARGO_TARGET_DIR"], build_folder(&sandbox).to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `link` pointing at the folder `target`: a junction on Windows (no admin needed).
    pub(crate) fn link_folder(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            // mklink takes a `/` in a path for a switch.
            let plain = |path: &Path| path.to_string_lossy().replace('/', "\\");
            let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(plain(link)).arg(plain(target)).output().unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn a_launchs_env_values_are_never_kept_nor_returned() {
        let dir = std::env::temp_dir().join(format!("ducky-env-names-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // A manifest written before the fix: the old launch kept its values.
        let old = json!({"events": [{"at": 1.0, "kind": "launch", "name": "old", "pid": 3, "env": {"OLD_TOKEN": "old-secret"}, "ports": {"PORT": 5173}}]});
        std::fs::write(dir.join("manifest.json"), old.to_string()).unwrap();
        assert_eq!(events(&dir)[0]["env"], json!(["OLD_TOKEN"]), "an old values-event is cleaned when read");
        assert_eq!(events(&dir)[0]["ports"], json!(["PORT"]));
        record(&dir, "launch", json!({"pid": 9, "name": "envapp", "ports": {"PORT": 5174}, "env": {"S912_TOKEN": "secret", "API_URL": "http://x"}}));
        let file = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
        let status = summary(&dir, 20).to_string();
        for text in [&file, &status, &json!(events(&dir)).to_string()] {
            // (ports are checked by shape below: a number could match the event's time.)
            for value in ["secret", "http://x"] {
                assert!(!text.contains(value), "{value} in {text}");
            }
        }
        let last = events(&dir).pop().unwrap();
        assert_eq!((&last["env"], &last["ports"]), (&json!(["API_URL", "S912_TOKEN"]), &json!(["PORT"])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sandbox_left_half_deleted_reads_as_gone_and_the_next_prune_takes_it() {
        let dir = std::env::temp_dir().join(format!("ducky-gone-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        touch(&dir);
        assert!(!is_gone(&dir));
        mark_gone(&dir);
        assert!(is_gone(&dir) && is_chat_sandbox(&dir), "still a chat sandbox, so the prune sees it");
        assert!(now() - last_used(&dir) > PRUNE_AFTER_S, "and takes it on its next round");
        touch(&dir);
        assert!(!is_gone(&dir), "the chat used its sandbox again");
        // A power cut emptied the mark: used when it was written, not when the folder was made.
        std::fs::write(dir.join(TOUCH), "").unwrap();
        let week = SystemTime::now() - Duration::from_secs(7 * 24 * 3600);
        let mark = std::fs::OpenOptions::new().write(true).open(dir.join(TOUCH)).unwrap();
        mark.set_modified(week).unwrap();
        assert!(now() - last_used(&dir) < 60.0, "the folder is newer");
        mark.set_modified(SystemTime::now() + Duration::from_secs(600)).unwrap();
        assert!(last_used(&dir) > now() + 500.0, "the mark is newer");
        drop(mark);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_link_inside_goes_and_what_it_points_at_stays() {
        let base = std::env::temp_dir().join(format!("ducky-tree-link-{}", crate::api::uuid4()));
        let (target, tree) = (base.join("theirs"), base.join("tree"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(tree.join("web")).unwrap();
        std::fs::write(target.join("keep.txt"), "the person's").unwrap();
        link_folder(&target, &tree.join("web").join("node_modules"));
        assert!(remove_tree(&tree).is_empty());
        assert!(!tree.exists());
        assert!(target.join("keep.txt").is_file());
        // A single file goes too (a move left the mount marker behind and called it 'in use'), a
        // read-only one as well, and a link itself, never what it names.
        let file = base.join(".ducky-mount-1a2b3c4d");
        std::fs::write(&file, "").unwrap();
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms).unwrap();
        assert!(remove_tree(&file).is_empty() && !file.exists());
        let link = base.join("link");
        link_folder(&target, &link);
        assert!(remove_tree(&link).is_empty() && std::fs::symlink_metadata(&link).is_err());
        assert!(target.join("keep.txt").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn long_fields_are_cut() {
        let cut = short(&json!({"command": "x".repeat(2000), "list": (0..60).collect::<Vec<_>>()}));
        assert!(cut["command"].as_str().unwrap().chars().count() < 700);
        assert_eq!(cut["list"].as_array().unwrap().len(), 40);
    }

    // ── sandboxes still in the old root (S1.18h) ──

    /// A chat sandbox folder at `dir`, last used `at`.
    fn sandbox_at(dir: &Path, at: f64) {
        for sub in ["work", "home", "logs"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("work").join("big.bin"), vec![0u8; 4096]).unwrap();
        std::fs::write(dir.join(TOUCH), format!("{}", at as i64)).unwrap();
    }

    #[test]
    fn an_unmoved_old_sandbox_is_listed() {
        let base = temp_base("old-listed");
        let roots = [base.join("new"), base.join("old")];
        sandbox_at(&roots[1].join("c7"), now());
        let rows = list_in(&roots);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["conv_id"], "c7");
        assert_eq!(rows[0]["moved"], false);
        assert!(rows[0].get("leftover").is_none());
        assert_eq!(PathBuf::from(rows[0]["path"].as_str().unwrap()), roots[1].join("c7"));
        assert!(dir_size(Path::new(rows[0]["path"].as_str().unwrap()), 1000) >= 4096, "its size reads like any other");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pruning_an_old_sandbox_deletes_it_in_place() {
        let base = temp_base("old-pruned");
        let roots = [base.join("new"), base.join("old")];
        sandbox_at(&roots[1].join("c7"), now() - PRUNE_AFTER_S - 60.0);
        assert_eq!(stale_in(&roots, now(), PRUNE_AFTER_S, None), ["c7"]);
        let here = in_place_in(&roots[0], &roots[1], "c7");
        assert_eq!(here, roots[1].join("c7"), "cleared where it is");
        assert!(remove_tree(&here).is_empty());
        assert!(!roots[1].join("c7").exists());
        assert!(!roots[0].join("c7").exists(), "nothing is made in the new root");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An agent's keep note holds an old sandbox (and a deleted chat's) until the note expires.
    #[test]
    fn a_keep_note_holds_a_sandbox_until_it_expires() {
        let base = temp_base("kept");
        let roots = [base.join("new")];
        let dir = roots[0].join("c7");
        sandbox_at(&dir, now() - PRUNE_AFTER_S - 60.0);
        super::super::keep::write(&dir, "c7", "a release guard runs from here", 1.0, now()).unwrap();
        assert!(stale_in(&roots, now(), PRUNE_AFTER_S, Some(&|_| false)).is_empty());
        assert_eq!(stale_in(&roots, now() + 3700.0, PRUNE_AFTER_S, None), ["c7"], "expired: it goes");
        assert_eq!(stale_in(&roots, now(), 12.0 * 3600.0, None), Vec::<String>::new(), "a shorter limit is no way round it");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Another process's chat (unknown to this store) whose sandbox is in use stays; once it
    /// is unused past the grace, or its delete was left half done, the prune takes it.
    #[test]
    fn a_sandbox_in_use_whose_chat_this_store_lacks_is_kept() {
        let base = temp_base("orphan-grace");
        let roots = [base.join("new"), base.join("old")];
        sandbox_at(&roots[0].join("busy"), now() - 5.0);
        sandbox_at(&roots[0].join("quiet"), now() - ORPHAN_AFTER_S - 60.0);
        sandbox_at(&roots[0].join("mine"), now() - ORPHAN_AFTER_S - 60.0);
        let known = |id: &str| id == "mine";
        assert_eq!(stale_in(&roots, now(), PRUNE_AFTER_S, Some(&known)), ["quiet"], "in use or known: kept");
        mark_gone(&roots[0].join("busy"));
        let mut got = stale_in(&roots, now(), PRUNE_AFTER_S, Some(&known));
        got.sort();
        assert_eq!(got, ["busy", "quiet"], "a half-deleted one goes on the next round");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Dec 24 2026: a live test's backend, its store empty, cleared the person's own sandboxes.
    #[test]
    fn a_store_that_knows_no_chat_clears_nothing() {
        let base = temp_base("prune-empty");
        let roots = [base.join("new"), base.join("old")];
        sandbox_at(&roots[0].join("old-one"), now() - PRUNE_AFTER_S - 60.0);
        sandbox_at(&roots[0].join("moved"), now());
        sandbox_at(&roots[1].join("moved"), now() - PRUNE_AFTER_S - 60.0);
        assert_eq!(prunable_in(&roots, None, now(), PRUNE_AFTER_S, false, &|_| false, &|_| false), Ok(Vec::new()));
        assert!(roots[1].join("moved").is_dir(), "not even a leftover goes");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_test_never_prunes_an_installed_duckys_own_base() {
        let data = temp_base("prune-real");
        let own = data.join("UEFN-Ducky-S-1-5-21-1-2-3-1001");
        let roots = [own.join("sandboxes")];
        sandbox_at(&roots[0].join("c1"), now() - PRUNE_AFTER_S - 60.0);
        let prune = |roots: &[PathBuf], tested: Option<&Path>| prunable_in(roots, tested, now(), PRUNE_AFTER_S, true, &|_| false, &|_| false);
        assert!(prune(&roots, Some(&data)).unwrap_err().contains("test run"));
        assert_eq!(prune(&roots, None).unwrap(), ["c1"], "the installed app itself prunes there");
        // A test's own base inside it (a run in an agent's sandbox) is the test's to prune.
        let inside = [roots[0].join("agent").join("work").join("sbx").join("sandboxes")];
        sandbox_at(&inside[0].join("c2"), now() - PRUNE_AFTER_S - 60.0);
        assert_eq!(prune(&inside, Some(&data)).unwrap(), ["c2"]);
        assert!(!persons_base_in(&data.join("ducky-walls-live"), &data) && !persons_base_in(&data, &data));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_prune_takes_a_deleted_chats_sandbox_and_stops_at_too_many() {
        let base = temp_base("prune-many");
        let roots = [base.join("new")];
        let idle = now() - ORPHAN_AFTER_S - 60.0;
        sandbox_at(&roots[0].join("mine"), idle);
        sandbox_at(&roots[0].join("app"), idle);
        sandbox_at(&roots[0].join("gone0"), idle);
        let known = |id: &str| id.starts_with("mine");
        let prune = || prunable_in(&roots, None, now(), PRUNE_AFTER_S, true, &known, &|id| id == "app");
        assert_eq!(prune().unwrap(), ["gone0"], "a known chat's and a spared one stay");
        // Known chats' sandboxes idle past the limit are this store's own: any number goes.
        for n in 0..=ORPHANS_AT_ONCE {
            sandbox_at(&roots[0].join(format!("mine{n}")), now() - PRUNE_AFTER_S - 60.0);
        }
        assert_eq!(prune().unwrap().len(), ORPHANS_AT_ONCE + 2);
        for n in 1..=ORPHANS_AT_ONCE {
            sandbox_at(&roots[0].join(format!("gone{n}")), idle);
        }
        assert!(prune().unwrap_err().starts_with("6 sandboxes"), "one too many: none goes");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_new_folder_wins_over_an_old_one() {
        let base = temp_base("old-leftover");
        let roots = [base.join("new"), base.join("old")];
        sandbox_at(&roots[0].join("c7"), now());
        sandbox_at(&roots[1].join("c7"), now() - PRUNE_AFTER_S - 60.0);
        let rows = list_in(&roots);
        assert_eq!(rows.len(), 2);
        assert_eq!(PathBuf::from(rows[0]["path"].as_str().unwrap()), roots[0].join("c7"));
        assert!(rows[0].get("moved").is_none());
        assert_eq!((&rows[1]["moved"], &rows[1]["leftover"]), (&json!(false), &json!(true)));
        assert_eq!(in_place_in(&roots[0], &roots[1], "c7"), roots[0].join("c7"));
        // The prune removes the leftover itself and never names the chat: its sandbox is in use.
        assert!(stale_in(&roots, now(), PRUNE_AFTER_S, None).is_empty());
        assert!(!roots[1].join("c7").exists());
        assert!(roots[0].join("c7").join("work").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn macos_and_linux_list_one_root() {
        assert_eq!(roots_for(false), [root()]);
        assert_eq!(roots_for(true).len(), 2);
        if !cfg!(windows) {
            assert!(!windows_layout());
            assert_eq!(sandbox_dir_in_place("c7").unwrap(), root().join("c7"));
            assert!(leftover_dir("c7").is_none());
        }
    }

    // ── the walled environment on drive letters (S1.18d) ──

    fn letters() -> Option<Letters> {
        Some(Letters { sandbox: 'S', tools: 'T', build: None })
    }

    #[test]
    fn with_letters_no_value_names_the_real_root_or_the_profile() {
        let sandbox = root().join("chat-letters");
        let extra = Map::from_iter([("MY_SETTING".to_string(), json!("on"))]);
        let env = sandbox_env_on(&sandbox, &extra, letters());
        let real = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute() && p.parent().is_some());
        let forbidden: Vec<String> = [real("USERPROFILE"), real("HOME"), real("LOCALAPPDATA")]
            .into_iter()
            .flatten()
            .chain([crate::app_data_dir(), root(), sandbox.clone(), tools_root(), cargo_target_root()])
            .map(|p| p.to_string_lossy().to_lowercase())
            .collect();
        for (key, value) in &env {
            for folder in &forbidden {
                assert!(!value.to_lowercase().contains(folder.as_str()), "{key}={value} names {folder}");
            }
        }
        let s = PathBuf::from(r"S:\");
        assert_eq!(env["TEMP"], s.join("temp").to_string_lossy());
        assert_eq!(env["USERPROFILE"], s.join("home").to_string_lossy());
        assert_eq!(env["RUSTUP_HOME"], PathBuf::from(r"T:\").join("rustup").to_string_lossy());
        // rustup runs the installed toolchain (gnullvm on arm64), never syncs another into T:.
        assert_eq!(env["RUSTUP_TOOLCHAIN"], super::super::runtimes::rust_toolchain(super::super::runtimes::this_arch()));
        assert!(env["RUSTUP_TOOLCHAIN"].ends_with("-pc-windows-gnu") || env["RUSTUP_TOOLCHAIN"].ends_with("-pc-windows-gnullvm"), "never msvc");
        assert_eq!(env["RUSTUP_AUTO_INSTALL"], "0");
        // clang links by the tools letter, never by the real path a walled start is refused.
        assert_eq!(env["CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_RUSTFLAGS"], "-C link-arg=-no-canonical-prefixes");
        // …and so does the C and C++ cc-rs compiles for build scripts (cc1 is clang itself).
        assert_eq!(env["CFLAGS_aarch64_pc_windows_gnullvm"], "-no-canonical-prefixes");
        assert_eq!(env["CXXFLAGS_aarch64_pc_windows_gnullvm"], "-no-canonical-prefixes");
        assert_eq!(env["UV_PYTHON_INSTALL_DIR"], PathBuf::from(r"T:\").join("uv-python").to_string_lossy());
        assert_eq!(env["CARGO_TARGET_DIR"], s.join("temp").join("cargo-target").to_string_lossy());
        assert_eq!(env["MY_SETTING"], "on", "the caller's values stay");
    }

    #[test]
    fn a_sandbox_program_gets_the_sandboxs_temp_folder_under_every_name() {
        let sandbox = root().join("chat-temp-names");
        let temp = sandbox.join("temp").to_string_lossy().into_owned();
        let env = sandbox_env(&sandbox, &Map::new());
        assert_eq!((env["TEMP"].as_str(), env["TMP"].as_str()), (temp.as_str(), temp.as_str()));
        if !cfg!(windows) {
            // Node reads only this name: without it a walled `npx playwright install` fails.
            assert_eq!(env["TMPDIR"], temp);
        }
        let extra = Map::from_iter([("TMPDIR".to_string(), json!("/mine"))]);
        assert_eq!(sandbox_env(&sandbox, &extra)["TMPDIR"], "/mine", "the caller's value wins");
        // macOS: HTTPS tools are pointed at the public CA file, unless the person set their own.
        let ca = crate::sandbox::walls::macos::CA_FILE;
        for name in crate::sandbox::walls::macos::CA_VARS {
            let mine = std::env::var(name).ok();
            let expect = if cfg!(target_os = "macos") && Path::new(ca).is_file() { mine.or(Some(ca.to_string())) } else { mine };
            assert_eq!(env.get(*name).cloned(), expect, "{name}");
        }
    }

    #[test]
    fn a_sandbox_environment_drops_secret_names_and_keeps_the_callers() {
        use crate::sandbox::walls::environment::secret_name;
        let extra = Map::from_iter([("STRIPE_SECRET".to_string(), json!("sk-test")), ("PORT".to_string(), json!("8080"))]);
        let env = sandbox_env(&root().join("chat-secrets"), &extra);
        for (key, value) in &env {
            // `sandbox_env` writes this one itself, always the same (git's long-paths switch);
            // any other value would be an inherited one.
            let own = key == "GIT_CONFIG_KEY_0" && value == "core.longpaths";
            assert!(!secret_name(key) || extra.contains_key(key) || own, "{key} came from Ducky's own environment");
        }
        assert_eq!((env["GIT_CONFIG_COUNT"].as_str(), env["GIT_CONFIG_VALUE_0"].as_str()), ("1", "true"), "only Ducky's own git pair counts");
        assert_eq!(env["STRIPE_SECRET"], "sk-test");
        assert_eq!(env["PORT"], "8080");
        assert!(env.contains_key("DUCKY_SANDBOX") && env.contains_key("DUCKY_SKIP_CLI_UPDATE"));
    }

    #[test]
    fn the_environment_spells_like_the_drives_module() {
        let sandbox = root().join("chat-spell");
        let outside = PathBuf::from(if cfg!(windows) { r"C:\Elsewhere\data" } else { "/elsewhere/data" });
        let extra = Map::from_iter([
            ("INSIDE".to_string(), json!(sandbox.join("temp").to_string_lossy())),
            ("OUTSIDE".to_string(), json!(outside.to_string_lossy())),
        ]);
        let env = sandbox_env_on(&sandbox, &extra, letters());
        let drives = |path: &Path| crate::sandbox::walls::drives::spell('S', &sandbox, path).to_string_lossy().into_owned();
        assert_eq!(env["INSIDE"], drives(&sandbox.join("temp")));
        assert_eq!(env["OUTSIDE"], drives(&outside));
        assert_eq!(env["OUTSIDE"], outside.to_string_lossy(), "a path outside the root comes back unchanged");
    }

    #[test]
    fn a_folder_under_the_base_makes_the_base_private_first() {
        let base = std::env::temp_dir().join("ducky-base-first");
        let asked = std::cell::Cell::new(0);
        let ensure = |answer: Result<(), String>| {
            asked.set(asked.get() + 1);
            answer
        };
        // Tools, the walls probe, the VM's mount point, the OS choices: all under the base.
        for under in ["tools", "tools/compose", "sandboxes", "sandboxes/.walls-probe", "cargo-target", ""] {
            assert_eq!(base_first(&base.join(under), Some(&base), || ensure(Ok(()))), Ok(()), "{under}");
        }
        assert_eq!(asked.get(), 6, "asked before each of them is made");
        // A base that is refused: the creator gets that refusal, never a silent skip.
        assert_eq!(base_first(&base.join("tools"), Some(&base), || ensure(Err("refused".into()))), Err("refused".into()));
        // Anywhere else (a test's own folder, app data), and off the Windows layout: nothing is asked.
        asked.set(0);
        assert_eq!(base_first(&std::env::temp_dir().join("elsewhere"), Some(&base), || ensure(Err("never".into()))), Ok(()));
        assert_eq!(base_first(&base.join("tools"), None, || ensure(Err("never".into()))), Ok(()));
        assert_eq!(asked.get(), 0);
    }

    #[test]
    fn made_first_by_ducky_the_base_is_owner_only_and_passes() {
        // The order the fix gives: the base does not exist, `secure_base` makes it and grants
        // the owner; the read-back is owner-only, so it passes (and a tools folder made after
        // inherits that).
        let base = std::env::temp_dir().join(format!("ducky-base-fresh-{}-{}", std::process::id(), now() as u64));
        let granted = std::cell::Cell::new(false);
        let grant = |_: &Path, _: &str| {
            granted.set(true);
            Ok(())
        };
        let read = |_: &Path| Ok(format!("O:S-1-5-21-1D:P(A;OICI;FA;;;S-1-5-21-1)(A;OICI;FA;;;{SYSTEM_SID})"));
        assert_eq!(secure_base(&base, "S-1-5-21-1", &|_| None, &read, &grant, (1, Duration::ZERO)), Ok(()));
        assert!(granted.get() && base.is_dir());
        // The bug's order: something made the base first, with inherited rights: refused, nothing granted.
        granted.set(false);
        let wide = |_: &Path| Ok("O:BAD:AI(A;OICIID;FA;;;BA)(A;OICIID;0x1200a9;;;BU)".to_string());
        assert!(secure_base(&base, "S-1-5-21-1", &|_| None, &wide, &grant, (1, Duration::ZERO)).is_err());
        assert!(!granted.get(), "nothing is granted on a folder that was already there");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn node_inside_the_windows_walls_loads_duckys_preload_first() {
        let sandbox = root().join("chat-node");
        let file = tools_root().join(NODE_PRELOAD_FILE);
        let env = sandbox_env_with(&sandbox, &Map::new(), letters(), Some(&file));
        // On the tools letter (never the real folder), with `/`: a backslash is an escape there.
        assert!(env["NODE_OPTIONS"].starts_with("--require T:/ducky-node-preload.cjs"), "{}", env["NODE_OPTIONS"]);
        // The caller's own options stay, after it.
        let extra = Map::from_iter([("node_options".to_string(), json!("--max-old-space-size=4096"))]);
        let env = sandbox_env_with(&sandbox, &extra, letters(), Some(&file));
        assert_eq!(env["NODE_OPTIONS"], "--require T:/ducky-node-preload.cjs --max-old-space-size=4096");
        assert!(!env.contains_key("node_options"), "one spelling: Windows' environment has no case");
        // No file (it could not be written), or no letters (no native walls, macOS, Linux): nothing added.
        assert!(!sandbox_env_with(&sandbox, &Map::new(), letters(), None).values().any(|value| value.contains("ducky-node-preload")));
        assert_eq!(sandbox_env_with(&sandbox, &Map::new(), None, Some(&file)), sandbox_env(&sandbox, &Map::new()));
        assert_eq!(node_options(Path::new(r"T:\x.cjs"), Some("  ")), "--require T:/x.cjs");
    }

    #[test]
    fn script_files_open_in_powershell_only_inside_the_windows_walls() {
        const POLICY: &str = "PSExecutionPolicyPreference";
        let sandbox = root().join("chat-policy");
        assert_eq!(sandbox_env_on(&sandbox, &Map::new(), letters())[POLICY], "Bypass");
        // The caller's own stays; nothing is set where no letters are, nor in a terminal's own values.
        let extra = Map::from_iter([(POLICY.to_string(), json!("AllSigned"))]);
        assert_eq!(sandbox_env_on(&sandbox, &extra, letters())[POLICY], "AllSigned");
        let inherited = std::env::var(POLICY).ok();
        assert_eq!(sandbox_env(&sandbox, &Map::new()).get(POLICY).cloned(), inherited);
        assert_eq!(sandbox_env_on(&sandbox, &Map::new(), None).get(POLICY).cloned(), inherited);
    }

    #[test]
    fn the_node_preload_is_written_once_and_retries_only_a_refused_recursive_mkdir() {
        let tools = std::env::temp_dir().join(format!("ducky-node-preload-{}", crate::api::uuid4()));
        let file = node_preload(&tools).expect("written");
        assert_eq!(file, tools.join("ducky-node-preload.cjs"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), NODE_PRELOAD);
        // An older or edited copy is replaced; a current one is left alone.
        std::fs::write(&file, "old").unwrap();
        assert_eq!(node_preload(&tools), Some(file.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), NODE_PRELOAD);
        let _ = std::fs::remove_dir_all(&tools);
        // Only EPERM, only mkdir, only recursive, only on Windows, and a bounded number of tries:
        // a folder the walls really deny still fails.
        for part in ["process.platform === 'win32'", "error.code === 'EPERM'", "error.syscall === 'mkdir'", "options.recursive === true", "const TRIES = 8;", "n > TRIES", "syncBuiltinESMExports"] {
            assert!(NODE_PRELOAD.contains(part), "{part}");
        }
        for name in ["fs.mkdirSync = ", "fs.mkdir = ", "fs.promises.mkdir = "] {
            assert_eq!(NODE_PRELOAD.matches(name).count(), 1, "{name}");
        }
        // Windows' own realpath leaves the letters (Vite: `Cannot read directory "C:/"`): its answer
        // is put back on them, in all three forms.
        for name in ["fs.realpathSync.native = ", "fs.realpath.native = ", "fs.promises.realpath = "] {
            assert_eq!(NODE_PRELOAD.matches(name).count(), 1, "{name}");
        }
        // Nothing else of fs is replaced, it reads no file, and of the environment only the two
        // variables that name a letter.
        assert!(NODE_PRELOAD.split("fs.").skip(1).all(|rest| ["mkdir", "promises", "realpath"].iter().any(|known| rest.starts_with(known))));
        assert!(NODE_PRELOAD.split("process.env.").skip(1).all(|rest| rest.starts_with("HOMEDRIVE") || rest.starts_with("CARGO_TARGET_DIR")));
        assert!(!NODE_PRELOAD.contains("readFile"));
    }

    #[test]
    fn without_letters_the_environment_is_unchanged() {
        let sandbox = root().join("chat-plain");
        let extra = Map::from_iter([("PORT".to_string(), json!("8080"))]);
        assert_eq!(sandbox_env_on(&sandbox, &extra, None), sandbox_env(&sandbox, &extra));
    }

    #[test]
    fn the_path_holds_only_tool_and_windows_folders() {
        let env = sandbox_env_on(&root().join("chat-path"), &Map::new(), letters());
        assert_eq!(env.keys().filter(|key| key.eq_ignore_ascii_case("PATH")).count(), 1);
        let windows: Vec<String> = windows_folders().iter().map(|f| f.to_string_lossy().into_owned()).collect();
        for entry in env["PATH"].split(';') {
            assert!(entry.starts_with("T:") || windows.iter().any(|w| w == entry), "{entry}");
        }
        for folder in &windows {
            assert!(env["PATH"].split(';').any(|entry| entry == folder), "{folder}");
        }
    }

    // ── the Windows layout (S1.18) ──

    #[test]
    fn the_tests_sandbox_base_counts_only_under_isolated_app_data() {
        let dir = std::env::temp_dir().join("ducky-tests-base");
        let given = || Some(dir.clone().into_os_string());
        assert_eq!(tests_base(true, given()), Some(dir.clone()));
        assert_eq!(tests_base(false, given()), None, "the app never reads it");
        assert_eq!(tests_base(true, None), None);
        assert_eq!(tests_base(true, Some("relative/base".into())), None, "a full path only");
    }

    #[test]
    fn path_shapes_per_os() {
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(windows_base(Path::new(r"C:\ProgramData"), sid), Path::new(r"C:\ProgramData").join("UEFN-Ducky-S-1-5-21-1-2-3-1001"));
        // A test copy run from a sandbox (its data folder inside the base) gets its own base.
        let user = windows_base(Path::new(r"C:\ProgramData"), sid);
        let copy = user.join("sandboxes").join("chat-1").join("appdata").join("Local").join("UEFN-Ducky");
        assert_eq!(own_base(&user, &copy), copy.join("sandbox-base"));
        assert_eq!(own_base(&user, Path::new(r"C:\Users\a\AppData\Local\UEFN-Ducky")), user, "the installed app keeps the user's base");
        // A copy launched from an agent sandbox under the legacy root (S9.23 rerun) gets its own too.
        let installed = Path::new("Users").join("a").join("AppData").join("Local").join("UEFN-Ducky");
        let legacy = ["sandboxes", "chat-2", "appdata", "Local", "UEFN-Ducky"].iter().fold(installed.clone(), |p, part| p.join(part));
        assert_eq!(own_base(&user, &legacy), legacy.join("sandbox-base"));
        assert_eq!(own_base(&user, &installed), user, "the installed app's own folder is no sandbox");
        let near = ["sandboxes", "appdata", "Local", "UEFN-Ducky"].iter().fold(PathBuf::from("data"), |p, part| p.join(part));
        assert_eq!(own_base(&user, &near), user, "only the sandbox layout counts");
        if windows_layout() {
            let base = root().parent().unwrap().to_path_buf();
            if in_a_sandbox(&crate::app_data_dir()) {
                // These tests run in an agent's sandbox too: then they are such a copy.
                assert_eq!(base, crate::app_data_dir().join("sandbox-base"));
            } else {
                assert!(base.file_name().unwrap().to_string_lossy().starts_with("UEFN-Ducky-S-1-"), "{base:?}");
            }
            assert_eq!(tools_root(), base.join("tools"));
            assert_eq!(cargo_target_root(), base.join("cargo-target"));
        } else {
            assert_eq!(root(), crate::app_data_dir().join("sandboxes"));
            assert_eq!(tools_root(), crate::app_data_dir().join("tools").join("sandbox"));
            assert_eq!(cargo_target_root(), crate::app_data_dir().join("cargo-target"));
        }
    }

    #[test]
    fn a_foreign_owner_is_refused() {
        let me = "S-1-5-21-1-2-3-1001";
        let mine = format!("O:{me}G:{me}D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)");
        assert!(owner_only(&mine, me, None));
        assert!(!owner_only(&format!("O:S-1-5-21-9-9-9-1002G:{me}D:P(A;OICI;FA;;;{me})"), me, None), "another owner");
        assert!(!owner_only(&format!("O:BAD:P(A;OICI;FA;;;{me})"), me, None), "administrators own it");
        assert!(!owner_only(&format!("O:{me}D:P(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)"), me, None), "Users may read");
        assert!(!owner_only(&format!("O:{me}D:(A;OICI;FA;;;{me})"), me, None), "inheritance still on");
        assert!(owner_only(&format!("O:{me}D:P(D;OICI;FA;;;WD)(A;OICI;FA;;;{me})"), me, None), "a deny entry only takes away");
        let no_short = |_: &str| -> Option<String> { None };

        let base = temp_base("acl");
        std::fs::create_dir_all(&base).unwrap();
        let granted = std::cell::Cell::new(false);
        let grant = |_: &Path, _: &str| -> Result<(), String> {
            granted.set(true);
            Ok(())
        };
        let foreign = |_: &Path| -> Result<String, String> { Ok(format!("O:S-1-5-21-9-9-9-1002D:P(A;OICI;FA;;;S-1-5-21-9-9-9-1002)(A;OICI;FA;;;{me})")) };
        let once = (1, Duration::ZERO);
        let refused = secure_base(&base, me, &no_short, &foreign, &grant, once).unwrap_err();
        assert!(refused.contains(&base.display().to_string()), "{refused}");
        assert!(!granted.get(), "a folder someone else made is never taken over");
        let ours = |_: &Path| -> Result<String, String> { Ok(mine.clone()) };
        assert!(secure_base(&base, me, &no_short, &ours, &grant, once).is_ok());

        let fresh = base.join("new");
        assert!(secure_base(&fresh, me, &no_short, &ours, &grant, once).is_ok());
        assert!(granted.get() && fresh.is_dir(), "a new folder is made owner-only");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The built-in Administrator (GitHub's Windows runners): SDDL text calls that account `LA`.
    #[test]
    fn the_owner_rule_knows_this_users_short_name_and_nobody_elses() {
        let me = "S-1-5-21-1-2-3-500";
        let la = Some("LA");
        let mine = "O:LAG:S-1-5-21-1-2-3-513D:P(A;OICI;FA;;;LA)(A;OICI;FA;;;SY)";
        assert!(owner_only(mine, me, la), "this user, under SDDL's short name");
        assert!(owner_only(&format!("O:{me}D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)"), me, la), "this user's own SID");
        assert!(!owner_only(mine, me, None), "a short name is this user only when Windows says so");
        assert!(!owner_only(mine, "S-1-5-21-1-2-3-1001", None), "the Administrator account is another user to anyone else");
        // Administrators as the owner is never this user, elevated or not: Ducky sets the
        // owner when it makes the folder instead of loosening this.
        assert!(!owner_only("O:BAG:S-1-5-21-1-2-3-513D:P(A;OICI;FA;;;LA)(A;OICI;FA;;;SY)", me, la), "Administrators own it");
        assert!(!owner_only("O:S-1-5-21-1-2-3-1002D:P(A;OICI;FA;;;LA)(A;OICI;FA;;;SY)", me, la), "another user owns it");
        assert!(!owner_only("O:LAD:P(A;OICI;FA;;;LA)(A;OICI;FA;;;BA)", me, la), "Administrators are let in");
        assert!(!owner_only("O:LAD:P(A;OICI;FA;;;LA)(A;OICI;0x1301bf;;;BU)", me, la), "other people can write");
        assert!(!owner_only("O:LAD:P(A;OICI;FA;;;LA)(A;OICI;0x1301bf;;;S-1-5-21-1-2-3-1002)", me, la), "another user can write");

        let base = temp_base("acl-short");
        std::fs::create_dir_all(&base).unwrap();
        let grant = |_: &Path, _: &str| -> Result<(), String> { Ok(()) };
        let read = |_: &Path| -> Result<String, String> { Ok(mine.to_string()) };
        let asked = std::cell::Cell::new(0);
        let short = |sid: &str| -> Option<String> {
            asked.set(asked.get() + 1);
            (sid == me).then(|| "LA".to_string())
        };
        let once = (1, Duration::ZERO);
        assert!(secure_base(&base, me, &short, &read, &grant, once).is_ok(), "Windows says LA is this user");
        assert!(secure_base(&base, me, &|_| None, &read, &grant, once).is_err(), "no short name: LA is someone else");
        let plain = |_: &Path| -> Result<String, String> { Ok(format!("O:{me}D:P(A;OICI;FA;;;{me})")) };
        asked.set(0);
        assert!(secure_base(&base, me, &short, &plain, &grant, once).is_ok());
        assert_eq!(asked.get(), 0, "the short name is not asked for when the SID itself is there");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Another Ducky process made the folder a moment ago and is still making it private: the
    /// read-back is read again. A folder that stays wrong gets the same refusal, and no grant.
    #[test]
    fn a_folder_still_being_made_private_is_read_again_and_a_wrong_one_is_still_refused() {
        let me = "S-1-5-21-1-2-3-1001";
        let wide = format!("O:{me}D:AI(A;OICIID;FA;;;{me})(A;OICIID;0x1200a9;;;BU)");
        let mine = format!("O:{me}D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)");
        let base = temp_base("acl-again");
        std::fs::create_dir_all(&base).unwrap();
        let (reads, granted, asked) = (std::cell::Cell::new(0), std::cell::Cell::new(false), std::cell::Cell::new(0));
        let grant = |_: &Path, _: &str| -> Result<(), String> {
            granted.set(true);
            Ok(())
        };
        let short = |_: &str| -> Option<String> {
            asked.set(asked.get() + 1);
            None
        };
        let settles = |_: &Path| -> Result<String, String> {
            reads.set(reads.get() + 1);
            Ok(if reads.get() == 1 { wide.clone() } else { mine.clone() })
        };
        let again = (4, Duration::ZERO);
        assert!(secure_base(&base, me, &short, &settles, &grant, again).is_ok());
        assert_eq!(reads.get(), 2, "it stops at the first good read");

        reads.set(0);
        asked.set(0);
        let stays_wide = |_: &Path| -> Result<String, String> {
            reads.set(reads.get() + 1);
            Ok(wide.clone())
        };
        let refused = secure_base(&base, me, &short, &stays_wide, &grant, again).unwrap_err();
        let once = secure_base(&base, me, &short, &stays_wide, &grant, (1, Duration::ZERO)).unwrap_err();
        assert_eq!(refused, once, "the same refusal after the retries");
        assert!(refused.contains("belongs to someone else or lets other people in"), "{refused}");
        assert_eq!(reads.get(), 5, "four reads, then the one read of the second call");
        assert_eq!(asked.get(), 2, "the short name is asked for once per call, not per read");
        assert!(!granted.get(), "nothing is granted on a folder that was already there");
        let _ = std::fs::remove_dir_all(&base);

        // What the log line says: SIDs and SDDL's group names only.
        assert_eq!(not_ours(&Ok(wide), me, None), "owner S-1-5-21-1-2-3-1001 (this user), inheritance still on, allow entries for others: [BU]");
        let theirs = "O:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;S-1-5-21-9-9-9-1002)".to_string();
        assert_eq!(not_ours(&Ok(theirs), me, None), "owner BA (not this user), inheritance off, allow entries for others: [BA, S-1-5-21-9-9-9-1002]");
        assert!(not_ours(&Err("Access is denied".into()), me, None).contains("could not be read: Access is denied"));
    }

    /// The real thing: a folder Ducky makes passes Ducky's own check, for an ordinary user and
    /// for an elevated administrator (whose new folders Windows gives to Administrators).
    #[cfg(windows)]
    #[test]
    fn a_folder_ducky_makes_is_this_users_own() {
        let sid = user_sid().expect("this Windows user's SID");
        let base = temp_base("acl-live");
        std::fs::create_dir_all(&base).unwrap();
        let made = base.join("made");
        let answer = secure_base(&made, sid, &sddl_short_name, &read_sddl, &grant_owner_only, BASE_READS);
        let sddl = read_sddl(&made);
        let _ = std::fs::remove_dir_all(&base);
        assert!(answer.is_ok(), "{answer:?}; the folder reads {sddl:?}");
        assert!(!sddl.unwrap().starts_with("O:BA"), "the owner is the user, not Administrators");
    }

    /// Opened from the Start menu, Ducky's variable is `Path`: a program named without its
    /// folder read as "isn't on the sandbox's PATH" (GitHub's Windows, from PowerShell).
    #[test]
    fn the_sandbox_path_is_one_variable_however_windows_spells_it() {
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
        let mut windows = env(&[("Path", r"C:\Windows"), ("PATHEXT", ".EXE"), ("TEMP", "t")]);
        one_path_name(&mut windows);
        assert_eq!(windows, env(&[("PATH", r"C:\Windows"), ("PATHEXT", ".EXE"), ("TEMP", "t")]));
        let mut both = env(&[("PATH", "first"), ("Path", "second"), ("path", "third")]);
        one_path_name(&mut both);
        assert_eq!(both, env(&[("PATH", "first")]));
        if cfg!(windows) {
            let asked = Map::from_iter([("Path".to_string(), json!(r"C:\mine"))]);
            let made = sandbox_env(&temp_base("path-name"), &asked);
            let named: Vec<_> = made.iter().filter(|(key, _)| key.eq_ignore_ascii_case("PATH")).collect();
            assert_eq!(named, [(&"PATH".to_string(), &r"C:\mine".to_string())], "the caller's own, once");
        }
    }

    /// Started from PowerShell 7, Ducky has 7's module list. Windows PowerShell then finds 7's
    /// security module, can't load it and has no `Get-Acl`: every sandbox folder read as someone
    /// else's, and every update as unsigned.
    #[cfg(windows)]
    #[test]
    fn no_check_hands_windows_powershell_the_modules_of_powershell_7() {
        let powershell = r"WindowsPowerShell\v1.0\powershell.exe";
        let base = temp_base("acl-ps7");
        let module = base.join("Microsoft.PowerShell.Security");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("Microsoft.PowerShell.Security.psd1"), "@{ ModuleVersion = '7.0.0.0'; PowerShellVersion = '7.0'; CmdletsToExport = @('Get-Acl') }").unwrap();
        let ask = ["-NoProfile", "-NonInteractive", "-Command", "(Get-Acl -LiteralPath $env:SystemRoot).Sddl"];
        let with_seven = run(system32(powershell).env("PSModulePath", &base).args(ask));
        let ours = run(system32(powershell).args(ask));
        let _ = std::fs::remove_dir_all(&base);
        assert!(with_seven.as_ref().is_err_and(|error| error.contains("Get-Acl")), "the control: 7's modules take Get-Acl away: {with_seven:?}");
        assert!(ours.as_ref().is_ok_and(|sddl| sddl.starts_with("O:")), "{ours:?}");
        assert!(system32(powershell).get_envs().any(|(name, value)| name == "PSModulePath" && value.is_none()), "the list is never passed on");
        for (file, source) in [("update_stage.rs", include_str!("../api/update_stage.rs")), ("vm/windows.rs", include_str!("vm/windows.rs"))] {
            let from = source.find("powershell\")").or_else(|| source.find("powershell.exe\")")).unwrap_or_else(|| panic!("{file} starts Windows PowerShell"));
            assert!(source[from..].chars().take(900).collect::<String>().contains("env_remove(\"PSModulePath\")"), "{file}: the list is never passed on");
        }
    }

    /// A parent whose access list lacks Windows' auto-inherit mark (GitHub's Windows Temp) lets
    /// Administrators in: the folder Ducky makes under it still lets in this user and SYSTEM only.
    #[cfg(windows)]
    #[test]
    fn a_folder_made_under_a_parent_without_the_inherit_mark_is_this_users_own() {
        let sid = user_sid().expect("this Windows user's SID");
        let base = temp_base("acl-old-parent");
        let script = format!(
            "$s = New-Object System.Security.AccessControl.DirectorySecurity; \
             $s.SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})'); \
             [void][IO.Directory]::CreateDirectory('{}', $s)",
            base.to_string_lossy().replace('\'', "''")
        );
        run(system32(r"WindowsPowerShell\v1.0\powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &script])).unwrap();
        let parent = read_sddl(&base).unwrap();
        let made = base.join("made");
        let answer = secure_base(&made, sid, &sddl_short_name, &read_sddl, &grant_owner_only, BASE_READS);
        let sddl = read_sddl(&made);
        let _ = std::fs::remove_dir_all(&base);
        assert!(parent.contains("D:P(") && parent.contains(";;;BA)"), "the parent has no inherit mark and lets Administrators in: {parent}");
        assert!(answer.is_ok(), "{answer:?}; the folder reads {sddl:?}");
    }

    /// Records each step; `rename` really renames unless told to fail.
    #[derive(Default)]
    struct Steps {
        fail_rename: bool,
        log: Vec<String>,
    }

    impl Mover for Steps {
        fn rename(&mut self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.log.push("rename".into());
            if self.fail_rename {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "in use"));
            }
            std::fs::rename(from, to)
        }
        fn reacl(&mut self, dir: &Path) -> Result<(), String> {
            self.log.push(format!("acl {}", dir.file_name().unwrap().to_string_lossy()));
            Ok(())
        }
        fn repair(&mut self, repo: &Path, tree: &Path) -> Result<(), String> {
            let rel = tree.strip_prefix(tree.ancestors().nth(2).unwrap()).unwrap();
            self.log.push(format!("repair {} {}", repo.file_name().unwrap().to_string_lossy(), rel.to_string_lossy().replace('\\', "/")));
            Ok(())
        }
    }

    #[test]
    fn a_failed_rename_answers_the_sentence_and_leaves_the_old_folder() {
        let base = temp_base("busy");
        let (old, new) = (base.join("old").join("chat-1"), base.join("new").join("chat-1"));
        std::fs::create_dir_all(old.join("work")).unwrap();
        let mut steps = Steps { fail_rename: true, ..Steps::default() };
        let said = move_sandbox(&old, &new, &mut steps).unwrap_err();
        assert!(said.contains("a program still has files open"), "{said}");
        assert!(old.join("work").is_dir());
        assert!(!new.exists(), "never an empty new folder");
        assert_eq!(steps.log, ["rename"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_order_is_rename_acl_repair() {
        let base = temp_base("move");
        let (old, new) = (base.join("old").join("chat-1"), base.join("new").join("chat-1"));
        let repo = base.join("repo");
        std::fs::create_dir_all(old.join("work").join("wt")).unwrap();
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        record_rows(&old, &[(&repo, &old.join("work").join("wt"))]);
        let mut steps = Steps::default();
        move_sandbox(&old, &new, &mut steps).unwrap();
        assert_eq!(steps.log, ["rename", "acl chat-1", "repair repo work/wt"]);
        assert!(!old.exists() && new.join("work").join("wt").is_dir());
        let rows = crate::sandbox::gitops::records(&new);
        assert!(norm(Path::new(rows[0]["path"].as_str().unwrap())).starts_with(norm(&new)), "the record follows the move");
        let _ = std::fs::remove_dir_all(&base);
    }
}
