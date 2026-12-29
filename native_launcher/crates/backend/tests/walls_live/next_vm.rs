//! Live: data location, disk size, shrink and migrate.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_vm::
//! ```
//!
//! These cases move, resize and replace a VM's disk, so each makes a VM of its own and removes
//! it. [`on_its_own_vm`] runs the case again in a child process without `WALLS_LIVE_DATA`: the
//! child's Ducky has only its own data root, and can't reach a prepared VM or the person's.
//! They run only when asked for by this module's name: the CI's word `vm` matches it too, and
//! three more VMs don't belong in those rows.
//!
//! The proof is one file of random bytes in a volume. The container hashes it at each start and
//! serves the hash; a lost file is made again from new random bytes, so its hash is another.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::next_containers::{app_data, container, engine_paths, field, podman, start, BUSYBOX, CALL, PCS, READY, UP};
use crate::services::{free_port, get, unique, wait_until, Answer, Fixture, Reply, Sandbox};
use crate::support::{self, Host, Snapshot};
use crate::this_pc::SLOWER;
use backend::sandbox::vm_disk::HELD_STEP;

/// Set in the child that holds the throwaway VM.
const CHILD: &str = "WALLS_LIVE_NEXT_VM_CHILD";
/// A VM's set-up, its images and a few copies of its disk. On Windows a healthy case takes 3 to
/// 15 minutes; the row that ran longer lost GitHub's whole PC, and its log with it. A Mac's one
/// processor takes 15 to 18 minutes for the set-up alone, and each case has a row of its own.
const CASE: Duration = Duration::from_secs(if cfg!(windows) { 25 } else if cfg!(target_os = "macos") { 190 } else { 90 } * 60);
/// Before [`CASE`] is over the case's own waits end, so it fails with its reason and cleans up.
const CLEAN_UP: Duration = Duration::from_secs(3 * 60);
/// A first set-up of the VM, its image too (`guests::setup_vm_on_a_fresh_machine`'s limit).
const SET_UP: Duration = Duration::from_secs(25 * 60 * SLOWER);
/// One move, resize or shrink.
const CHANGE: Duration = Duration::from_secs(30 * 60 * SLOWER);

/// `limit`, or what is left of the case's own time.
fn left(limit: Duration) -> Duration {
    static BEGAN: OnceLock<Instant> = OnceLock::new();
    limit.min((CASE - CLEAN_UP).saturating_sub(BEGAN.get_or_init(Instant::now).elapsed()))
}

/// Shows each line of `from` as it comes and keeps it. Written past libtest's capture, which
/// would hold everything back until the case has ended.
fn show_live(from: impl Read + Send + 'static) -> Arc<Mutex<String>> {
    let kept = Arc::new(Mutex::new(String::new()));
    let keep = kept.clone();
    std::thread::spawn(move || {
        let (mut from, mut line) = (BufReader::new(from), Vec::new());
        while from.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
            let _ = std::io::stderr().write_all(&line);
            keep.lock().unwrap().push_str(&String::from_utf8_lossy(&line));
            line.clear();
        }
    });
    kept
}

/// Runs the case's child, its lines shown live, for `limit` at most: what it printed, and
/// whether it ended well. Past the limit it ends with everything it started.
fn run_child(cmd: &mut Command, limit: Duration) -> (String, Result<(), String>) {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("start the case's child");
    let (out, _err) = (show_live(child.stdout.take().unwrap()), show_live(child.stderr.take().unwrap()));
    let began = Instant::now();
    let end = loop {
        if let Some(status) = child.try_wait().expect("the case's child") {
            break if status.success() { Ok(()) } else { Err(format!("it ended with {status}")) };
        }
        if began.elapsed() >= limit {
            if cfg!(windows) {
                let _ = support::run_with_timeout(Command::new("taskkill.exe").args(["/PID", &child.id().to_string(), "/T", "/F"]), CALL);
            }
            let _ = child.kill();
            let _ = child.wait();
            break Err(format!("it was still running after {} minutes and was ended", limit.as_secs() / 60));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // The last lines are still on their way through the pipe.
    std::thread::sleep(Duration::from_secs(1));
    let said = out.lock().unwrap().clone();
    (said, end)
}

/// Whether this run named the module (`next_vm`), not only a word inside its name.
fn asked_for<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> bool {
    args.into_iter().skip(1).any(|a| a.as_ref().contains("next_vm"))
}

/// Runs `body` in a child of its own, on a data root and a VM nobody else uses.
fn on_its_own_vm(case: &str, body: fn(&mut World)) {
    if support::host_or_skip(PCS).is_none() {
        return;
    }
    if std::env::var_os(CHILD).is_some() {
        assert!(crate::can::vm_data().is_none(), "{case}: WALLS_LIVE_DATA reached the child: its VM is not this case's to change");
        // On Linux and a Mac a move takes the account's whole Lima home along, other VMs included.
        let others = other_lima_vms();
        if !others.is_empty() {
            return crate::can::unsupported(&format!("next_vm::{case}"), &format!("this account's Lima home holds other VMs ({}), which a move would take along: run it on an account of its own", others.join(", ")));
        }
        left(CASE); // the case's clock starts
        let mut world = World { fx: start("next-vm").expect("the parent checked the host"), places: Vec::new() };
        return body(&mut world);
    }
    if !asked_for(std::env::args()) {
        return eprintln!("walls-live: skipped, next_vm::{case} makes a VM of its own: run it by name (next_vm::)");
    }
    let _one = crate::guests::alone();
    let mut cmd = Command::new(std::env::current_exe().expect("this test binary"));
    cmd.args(["--ignored", "--exact", &format!("next_vm::{case}"), "--nocapture"]).env(CHILD, "1").env_remove("WALLS_LIVE_DATA");
    let (said, end) = run_child(&mut cmd, CASE);
    if let Err(why) = end {
        panic!("next_vm::{case} failed in its child (above): {why}");
    }
    assert_eq!(crate::count_ran(&said), Ok(1), "next_vm::{case}: the child ran nothing");
}

/// The VMs in this account's Lima home (Lima's own folders start with `_`). None on Windows.
fn other_lima_vms() -> Vec<String> {
    if cfg!(windows) {
        return Vec::new();
    }
    let entries = fs::read_dir(backend::sandbox::vm::macos::lima_home()).into_iter().flatten().flatten();
    entries.filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|name| !name.starts_with('_')).collect()
}

/// The child's fixture. On Windows the VM goes with the data root (`vm_teardown`), and here the
/// extra distros a move or a shrink was using when a case failed. A Lima VM lies in the
/// account's own Lima home, so it is deleted here while `limactl` is still there.
struct World {
    fx: Fixture,
    /// The folders data was moved to.
    places: Vec<PathBuf>,
}

impl World {
    /// A new folder to move the data to. On Linux and a Mac a short one in the home folder: the
    /// product refuses `/tmp` and paths too long for Lima's sockets.
    fn place(&mut self, name: &str) -> PathBuf {
        let place = match std::env::var_os("HOME").filter(|_| !cfg!(windows)) {
            Some(home) => PathBuf::from(home).join(format!(".dwl{}{name}", std::process::id())),
            None => self.fx.root.path().join(name),
        };
        fs::create_dir(&place).unwrap();
        self.places.push(place.clone());
        place
    }
}

impl Drop for World {
    fn drop(&mut self) {
        use backend::sandbox::vm::engine::{self, Os};
        let paths = engine_paths(&self.fx);
        let machine = engine::machine_for(Os::current(), &paths);
        if cfg!(windows) {
            // `place` and `vm_disk` name them after this case's own machine.
            for extra in ["old", "copy", "fresh"] {
                let _ = support::run_with_timeout(Command::new("wsl.exe").args(["--unregister", &format!("podman-{machine}-{extra}")]), CALL);
            }
            return;
        }
        // Ducky first: a call to it after this would only set the VM up again.
        kill_ducky();
        let mut delete = engine::limactl(&paths).command(&["delete", "-f", machine.as_str()]);
        match support::run_with_timeout(&mut delete, Duration::from_secs(300)) {
            Ok(run) if run.ok() => eprintln!("walls-live: this case's VM {machine}: removed"),
            Ok(run) => eprintln!("walls-live: this case's VM {machine} could not be removed: {}", run.text()),
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => eprintln!("walls-live: this case set no VM up (its Ducky has no limactl)"),
            Err(why) => eprintln!("walls-live: this case's VM {machine} could not be removed: {why}"),
        }
        // After a move the Lima home is a link into the chosen folder, and the old one waits
        // beside it. Both hold only this case's VM (`other_lima_vms`).
        if fs::read_link(&paths.lima_home).is_ok_and(|to| self.places.iter().any(|p| to.starts_with(p))) {
            let _ = fs::remove_file(&paths.lima_home);
            let _ = fs::remove_dir_all(paths.lima_home.with_extension("before-move"));
        }
        for place in &self.places {
            let _ = fs::remove_dir_all(place);
        }
    }
}

/// Ends this process's own `Ducky-Backend` at once, as a crash does. Only a child of this
/// process: never the person's Ducky. True when there was one.
fn kill_ducky() -> bool {
    let me = std::process::id();
    let mut kill = if cfg!(windows) {
        let script = format!("Get-CimInstance Win32_Process -Filter 'ParentProcessId={me}' | Where-Object {{ $_.Name -like 'Ducky-Backend*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force; $_.ProcessId }}");
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        cmd
    } else {
        // A Mac's pkill has no `-e` (say what was ended); both end 0 only when there was one.
        let mut cmd = Command::new("pkill");
        cmd.args(["-KILL", "-P", &me.to_string(), "-f", "Ducky-Backend"]);
        cmd
    };
    let run = support::run_with_timeout(&mut kill, CALL).expect("start the kill");
    eprintln!("{}", run.text());
    run.ok() && (!cfg!(windows) || !run.stdout.trim().is_empty())
}

/// Whether a `sandbox_vm_start` answer says the VM is on its way: being set up or started, its
/// disk still being changed (`vm_disk::before_start`), or the route's 30 s limit answered while
/// the set-up goes on.
fn on_its_way(reply: &Reply) -> bool {
    reply.value["code"] == "setting_up" || ["timed out after ", "by itself in a few minutes"].iter().any(|said| reply.text.contains(said))
}

/// The VM up, as the Sandbox tab's Start makes it: a new data root has none, and a container's
/// create refuses there. Any other refusal fails the case with its words.
#[track_caller]
fn vm_up(sb: &Sandbox) {
    wait_until("Ducky's Linux VM to come up", left(SET_UP), || {
        let reply = sb.panel("sandbox_vm_start", json!({}), UP);
        if reply.answer != Answer::Ok && on_its_way(&reply) {
            return None;
        }
        reply.done();
        Some(())
    });
}

/// The container with the known file.
struct Known {
    id: String,
    name: String,
    port: u16,
    hash: String,
}

impl Known {
    /// Sets the case's VM up first.
    #[track_caller]
    fn make(sb: &Sandbox) -> Self {
        vm_up(sb);
        let (name, port) = (unique("known"), free_port());
        let script = "rm -rf /www; mkdir -p /www; [ -f /data/known ] || head -c 33554432 /dev/urandom > /data/known; sync; sha256sum /data/known | cut -c1-64 > /www/new; mv /www/new /www/hash; exec httpd -f -p 80 -h /www";
        let more = json!({"ports": [{"guest_port": 80, "host_port": port}], "volumes": [{"name": "known", "guest": "/data"}]});
        let id = container(sb, &name, BUSYBOX, script, more);
        let hash = wait_until("the known file's first hash", READY, || get(port, "/hash")).trim().to_string();
        assert_eq!(hash.len(), 64, "no hash: {hash}");
        eprintln!("walls-live: the known file's hash is {hash}");
        Self { id, name, port, hash }
    }

    /// Starts the container again, so it reads the disk again, and compares.
    #[track_caller]
    fn same(&self, sb: &Sandbox, after: &str) {
        vm_up(sb);
        // A Ducky that has just started lists the container once it has read the engine.
        wait_until("the container in the list", READY, || {
            let rows = sb.panel("sandbox_rows", json!({"limit": 500}), CALL).ok().value["items"].clone();
            rows.as_array().into_iter().flatten().any(|row| row["id"] == self.id.as_str()).then_some(())
        });
        sb.act_done(&self.id, "restart");
        let now = wait_until(&format!("the known file's hash after {after}"), READY, || get(self.port, "/hash"));
        assert_eq!(now.trim(), self.hash, "the file changed or was lost by {after}");
        eprintln!("walls-live: the same hash after {after}");
    }

    /// The container's name in the engine.
    #[track_caller]
    fn engine_name(&self, fx: &Fixture) -> String {
        let listed = podman(fx, &["ps", "-a", "--format", "{{.Names}}"]);
        listed.stdout.lines().map(str::trim).find(|n| n.contains(&self.name)).unwrap_or_else(|| panic!("no container of {} in the engine: {}", self.name, listed.text())).to_string()
    }
}

/// WSL 3 holds a stopped distro's disk for as long as any other distro runs, and on GitHub's PC
/// one always does: its own agent runs `ls` in the default distro about every 32 s. Closing that
/// one doesn't help, WSL's VM lives a minute longer. So all of WSL ends here, as its own words
/// say, on that throwaway PC only, and only while Ducky's machine is stopped.
fn end_wsl(why: &str) {
    if !cfg!(windows) || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted") {
        return;
    }
    let ended = support::run_with_timeout(Command::new("wsl.exe").arg("--shutdown").env("WSL_UTF8", "1"), CALL).expect("start wsl");
    eprintln!("walls-live: {why}: {}", ended.text());
}

/// Whether a change failed because WSL still held the disk.
fn held(why: &str) -> bool {
    ["your other Linux distros run", "currently in use", "os error 32"].iter().any(|said| why.contains(said))
}

/// How a change's job stands: `Ok(true)` done, `Ok(false)` still going, `Err` why it failed.
fn ended(answer: &Value) -> Result<bool, String> {
    let job = field(answer, &["job"]).unwrap_or(answer);
    if let Some(why) = job["error"].as_str().filter(|why| !why.is_empty()) {
        return Err(why.to_string());
    }
    match job["state"].as_str() {
        Some("failed" | "cancelled" | "error") => Err(job.to_string()),
        Some("running" | "queued" | "pending") => Ok(false),
        _ => Ok(job["running"] != true),
    }
}

/// Changes the VM's disk and follows it to its end. A disk WSL holds is freed as the person
/// would: while Ducky waits for it, or after its refusal, with Ducky's VM stopped first.
#[track_caller]
fn change_disk(sb: &Sandbox, args: &Value, what: &str) {
    const TRIES: u32 = 3;
    for attempt in 1..=TRIES {
        sb.panel("sandbox_vm_disk", args.clone(), CHANGE).done();
        let done = wait_until(&format!("{what} to end"), left(CHANGE), || {
            let answer = sb.panel("sandbox_vm_disk", json!({"action": "read"}), CALL).ok();
            if field(&answer.value, &["job"]).is_some_and(|job| job["running"] == true && job["step"] == HELD_STEP) {
                end_wsl(HELD_STEP);
            }
            match ended(&answer.value) {
                Ok(done) => done.then_some(Ok(())),
                Err(why) => Some(Err(why)),
            }
        });
        match done {
            Ok(()) => return,
            Err(why) if attempt < TRIES && held(&why) => {
                eprintln!("walls-live: {what}, try {attempt}: {why}");
                sb.panel("sandbox_vm_stop", json!({}), UP).done();
                end_wsl("closing the other distros");
            }
            Err(why) => panic!("{what} failed: {why}"),
        }
    }
}

#[track_caller]
fn follow(sb: &Sandbox, method: &str, look: &str, what: &str) {
    wait_until(&format!("{what} to end"), left(CHANGE), || {
        let answer = sb.panel(method, json!({"action": look}), CALL).ok();
        ended(&answer.value).unwrap_or_else(|why| panic!("{what} failed: {why}")).then_some(())
    });
}

/// Moves Ducky's data to `place` and, once it answers from there, deletes the old copy: on
/// Windows that one is a second WSL distro.
#[track_caller]
fn move_to(sb: &Sandbox, place: &Path, known: &Known, what: &str) {
    // `busy` while a killed move is still being taken away: its own fix is to try again.
    wait_until(&format!("{what} to start"), READY, || {
        let reply = sb.panel("sandbox_place", json!({"action": "move", "folder": place}), CHANGE);
        (reply.value["code"] != "busy").then(|| reply.done())
    });
    follow(sb, "sandbox_place", "state", what);
    known.same(sb, what);
    sb.panel("sandbox_place", json!({"action": "delete_old"}), CHANGE).done();
    known.same(sb, &format!("{what}, with the old copy deleted"));
}

/// The reading of the VM's disk while the VM runs.
#[track_caller]
fn disk(sb: &Sandbox) -> Value {
    vm_up(sb);
    wait_until("a live reading of the VM's disk", READY, || {
        let disk = sb.panel("sandbox_vm_disk", json!({"action": "read"}), CALL).ok().value["disk"].clone();
        (disk["live"] == true).then_some(disk)
    })
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[test]
#[ignore]
fn a_volume_survives_a_move_a_resize_and_a_shrink() {
    on_its_own_vm("a_volume_survives_a_move_a_resize_and_a_shrink", |world| {
        let sb = world.fx.sandbox("disk");
        let known = Known::make(&sb);

        let place = world.place("moved");
        sb.panel("sandbox_place", json!({"action": "check", "folder": place}), CALL).done();
        move_to(&sb, &place, &known, "the move");
        assert!(Snapshot::of(&place).bytes > 100 << 20, "the VM's disk is not in the chosen folder: {:?}", Snapshot::of(&place));

        const GB: u64 = 40;
        change_disk(&sb, &json!({"action": "resize", "gb": GB}), "the resize");
        // The VM's own word for its size; a file system keeps a part for itself.
        let size = disk(&sb)["size_mb"].as_u64().expect("the disk's size");
        assert!((GB * 1024 * 8 / 10..=GB * 1024).contains(&size), "the disk was set to {GB} GB and the VM sees {size} MB");
        known.same(&sb, "the resize");
        sb.panel("sandbox_vm_disk", json!({"action": "resize", "gb": 1}), CALL).refused();

        // 2 GB written and deleted: the disk's file keeps them until a shrink.
        let inside = known.engine_name(&world.fx);
        let filled = podman(&world.fx, &["exec", inside.as_str(), "sh", "-c", "head -c 2147483648 /dev/urandom > /data/big && sync && rm /data/big && sync"]);
        assert!(filled.ok(), "the disk could not be filled: {}", filled.text());
        let before = disk(&sb)["file_mb"].as_u64().expect("the disk file's size");
        change_disk(&sb, &json!({"action": "shrink"}), "the shrink");
        let after = disk(&sb)["file_mb"].as_u64().expect("the disk file's size");
        eprintln!("walls-live: the disk's file went from {before} MB to {after} MB");
        assert!(after + 1024 < before, "2 GB were deleted and the disk's file went from {before} MB to {after} MB only");
        known.same(&sb, "the shrink");
    });
}

#[test]
#[ignore]
fn a_move_killed_in_the_middle_leaves_the_old_disk_working() {
    on_its_own_vm("a_move_killed_in_the_middle_leaves_the_old_disk_working", |world| {
        let mut sb = world.fx.sandbox("killed");
        let known = Known::make(&sb);
        let place = world.place("half");
        sb.panel("sandbox_place", json!({"action": "move", "folder": place}), CHANGE).done();
        // Killed while the copy is under way: something is there, and the move has not ended.
        let began = Instant::now();
        while Snapshot::of(&place).bytes == 0 {
            assert!(began.elapsed() < CHANGE, "the move wrote nothing into the chosen folder");
            std::thread::sleep(Duration::from_millis(50));
        }
        let going = sb.panel("sandbox_place", json!({"action": "state"}), CALL).ok();
        assert_eq!(ended(&going.value), Ok(false), "the move ended before it could be interrupted; nothing is proved: {}", going.text);
        assert!(kill_ducky(), "this case's Ducky was not found, so nothing was interrupted");

        world.fx.restart_backend(&mut sb);
        known.same(&sb, "a move killed in the middle");
        // The half copy is no second home, and the next try is not blocked by it.
        let again = world.place("again");
        move_to(&sb, &again, &known, "the move after the killed one");
    });
}

/// An engine record as an older Ducky left it. The older engine is this one's program in a
/// folder of its own under a lower number: the switch is real, a change of the data's format
/// between two real versions is not covered.
#[test]
#[ignore]
fn an_older_pinned_engine_migrates_and_keeps_its_volume() {
    if support::current_host() != Some(Host::Windows) {
        // `PodmanDriver::upgrade_target`: only Windows has an engine client outside its VM.
        return crate::can::unsupported("next_vm::an_older_pinned_engine_migrates_and_keeps_its_volume", "only Windows has an engine client outside its VM to update");
    }
    on_its_own_vm("an_older_pinned_engine_migrates_and_keeps_its_volume", |world| {
        const OLD: &str = "5.0.0";
        let mut sb = world.fx.sandbox("migrate");
        let known = Known::make(&sb);
        // Data in the VM lets an update wait for a backup of it.
        let volumes = sb.panel("sandbox_volumes", json!({}), CALL).done();
        let mine = volumes.value["volumes"].as_array().into_iter().flatten().find(|v| v["owner"]["conv_id"] == sb.chat.conv.as_str()).unwrap_or_else(|| panic!("the volume is not listed: {}", volumes.text));
        // A volume in use is not backed up, and the stop's job can end before its container is down.
        sb.act_done(&known.id, "stop");
        let backup = wait_until("the volume to be free for its backup", READY, || {
            let made = sb.panel("sandbox_backup", json!({"row_id": mine["id"], "label": "protected"}), CHANGE).done();
            (!made.text.contains("stop the writers first")).then_some(made)
        });
        sb.wait_job(&backup, "the backup");
        let _ = sb.panel("sandbox_vm_stop", json!({}), UP);

        let data = app_data(&world.fx);
        let (record, saved_exe) = (data.join("podman").join("engine.json"), data.join("vm").join("podman").join("podman-exe"));
        let version = || serde_json::from_str::<Value>(&fs::read_to_string(&record).unwrap_or_default()).unwrap_or(Value::Null)["current"].clone();
        let current = version();
        let pinned = current["version"].as_str().unwrap_or_else(|| panic!("no engine record at {}", record.display())).to_string();
        let dir = PathBuf::from(current["dir"].as_str().unwrap());
        let old = world.fx.root.path().join("old-engine");
        copy_tree(&dir, &old).unwrap();
        let exe = PathBuf::from(fs::read_to_string(&saved_exe).unwrap().trim());
        let old_exe = old.join(exe.strip_prefix(&dir).expect("the saved program is in the recorded folder"));
        assert!(old_exe.is_file(), "{}", old_exe.display());
        fs::write(&saved_exe, old_exe.to_string_lossy().as_bytes()).unwrap();
        fs::write(&record, json!({"current": {"version": OLD, "dir": old}, "rollback": null}).to_string()).unwrap();

        world.fx.restart_backend(&mut sb);
        sb.panel("sandbox_vm_migrate", json!({}), CHANGE).done();
        wait_until("the engine record naming the pinned version", UP, || (version()["version"] == pinned.as_str()).then_some(()));
        known.same(&sb, "the migration");
    });
}

mod plain {
    use super::*;

    #[test]
    fn a_vm_is_made_only_when_the_module_is_named() {
        assert!(asked_for(["walls_live", "--ignored", "next_vm::"]));
        assert!(!asked_for(["walls_live", "--ignored", "vm"]), "the CI's word");
        assert!(!asked_for(["target/next_vm/walls_live", "--ignored"]), "the program's own path");
    }

    #[test]
    fn a_child_shows_its_lines_and_one_past_its_time_is_ended() {
        let shell = |windows: &str, unix: &str| {
            let mut cmd = Command::new(if cfg!(windows) { "cmd.exe" } else { "sh" });
            cmd.args(if cfg!(windows) { ["/c", windows] } else { ["-c", unix] });
            cmd
        };
        let (said, end) = run_child(&mut shell("echo first& exit 3", "echo first; exit 3"), Duration::from_secs(30));
        assert!(said.contains("first") && end.unwrap_err().contains('3'), "{said}");
        assert!(run_child(&mut shell("exit 0", "exit 0"), Duration::from_secs(30)).1.is_ok());
        let began = Instant::now();
        let (said, end) = run_child(&mut shell("echo before& ping -n 60 127.0.0.1 >nul", "echo before; exec sleep 60"), Duration::from_secs(2));
        assert!(said.contains("before"), "what it said is kept: {said}");
        assert!(end.unwrap_err().contains("was ended") && began.elapsed() < Duration::from_secs(40));
        assert!(left(CHANGE) < CASE, "a wait ends before the case does");
    }

    #[test]
    fn only_a_held_disk_is_tried_again() {
        assert!(held("WSL can't change the disk while your other Linux distros run: Ubuntu."));
        assert!(held("The operation could not be completed because the VHD is currently in use."));
        assert!(!held("1 volumes or images were missing on the fresh disk."));
    }

    #[test]
    fn a_vm_on_its_way_is_waited_for_and_a_refusal_is_not() {
        let said = |status, body: Value| Reply::from_panel("sandbox_vm_start", status, &body.to_string());
        assert!(on_its_way(&said(200, json!({"ok": true, "result": {"ok": false, "code": "setting_up", "error": "Setting up the sandbox VM"}}))));
        assert!(on_its_way(&said(504, json!({"ok": false, "error": "timed out after 30000 ms"}))));
        assert!(on_its_way(&said(200, json!({"ok": true, "result": {"ok": false, "code": "unknown", "error": "The Linux VM's disk is being changed; it starts again by itself in a few minutes."}}))));
        assert!(!on_its_way(&said(200, json!({"ok": true, "result": {"ok": false, "code": "unsupported", "error": "This PC needs WSL"}}))));
        assert!(!on_its_way(&said(500, json!({"ok": false, "error": "broken"}))));
    }

    #[test]
    fn a_change_has_ended_only_when_its_job_says_so() {
        assert_eq!(ended(&json!({"ok": true, "job": {"running": true, "error": null}})), Ok(false));
        assert_eq!(ended(&json!({"ok": true, "job": {"running": false, "error": null, "note": "Done"}})), Ok(true));
        // `sandbox_place("state")`'s job.
        assert_eq!(ended(&json!({"ok": true, "job": {"state": "running", "error": null}})), Ok(false));
        assert_eq!(ended(&json!({"ok": true, "job": {"state": "done", "error": null}})), Ok(true));
        assert_eq!(ended(&json!({"job": {"running": false, "error": "no room"}})), Err("no room".into()));
        assert!(ended(&json!({"job": {"state": "failed"}})).is_err());
    }
}
