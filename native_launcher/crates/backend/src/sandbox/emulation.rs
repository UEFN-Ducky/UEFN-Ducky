//! Emulation of the other processor inside Ducky's VM, for builds of another platform: ARM64 on
//! an Intel or AMD PC, x86-64 on an ARM one (a Mac with an M chip, Windows on ARM).
//!
//! A `RUN` step of such an image runs through QEMU, which the VM's kernel must know
//! (`binfmt_misc`). Podman's machine image on Windows brings QEMU and registers it at boot;
//! the Fedora in Lima (Linux and macOS) has neither, so the first use installs it there.
//!
//! Every WSL distro of the PC shares one kernel, so the entries here are the person's too:
//! - an entry that exists is never changed, not even one that can't serve a build;
//! - the package's install would run `systemd-binfmt`, which first drops EVERY entry of the
//!   kernel (WSL's own `.exe` one too). It runs where it can't see `binfmt_misc`, and its
//!   boot-time config goes, so a later boot doesn't do the same.
//!
//! The entries are gone after a VM start. [`ensure`] runs before each emulated build and
//! makes a missing one again, so nothing has to follow the VM's starts.
//!
//! Everything here blocks (it runs programs): call it from the build's own thread.

use std::time::Duration;

use super::vm::engine::{self, EngineCmd, Machine, Os, Paths};
use super::{platform_notice, slow_vm, wsl};

/// The first use downloads one package.
const LIMIT: Duration = Duration::from_secs(600);
const ARM64: &str = "linux/arm64";
const AMD64: &str = "linux/amd64";

/// What runs the programs of one processor on the other.
#[derive(Debug)]
struct Emulator {
    /// As people call the processor; it reads with "an" before it.
    name: &'static str,
    /// Fedora's package; its boot-time config goes after the install (`configs`).
    package: &'static str,
    configs: &'static str,
    qemu: &'static str,
    /// The end of the kernel's magic for its ELF programs: kind and machine.
    machine: &'static str,
    /// The kernel's rule for such a program, as QEMU's own `qemu-binfmt-conf.sh` has it. `F` opens
    /// QEMU now, so it also works in a container that has no QEMU file of its own.
    rule: &'static str,
}

static ARM64_ON_AMD64: Emulator = Emulator {
    name: "ARM64",
    package: "qemu-user-static-aarch64",
    configs: "/usr/lib/binfmt.d/qemu-aarch64-static.conf",
    qemu: "/usr/bin/qemu-aarch64-static",
    machine: "0200b700",
    rule: r":qemu-aarch64:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\xb7\x00:\xff\xff\xff\xff\xff\xff\xff\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/usr/bin/qemu-aarch64-static:F",
};

static AMD64_ON_ARM64: Emulator = Emulator {
    name: "x86-64",
    package: "qemu-user-static-x86",
    // The package brings the 32-bit ones too, and each would drop every entry at the next boot.
    configs: "/usr/lib/binfmt.d/qemu-x86_64-static.conf /usr/lib/binfmt.d/qemu-i386-static.conf /usr/lib/binfmt.d/qemu-i486-static.conf",
    qemu: "/usr/bin/qemu-x86_64-static",
    machine: "02003e00",
    rule: r":qemu-x86_64:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/usr/bin/qemu-x86_64-static:F",
};

/// The emulator a VM that runs `host` needs for programs of `other`; None: there is none.
fn emulator(host: &str, other: &str) -> Option<&'static Emulator> {
    match (host, other) {
        (AMD64, ARM64) => Some(&ARM64_ON_AMD64),
        (ARM64, AMD64) => Some(&AMD64_ON_ARM64),
        _ => None,
    }
}

/// What the person reads before an emulated build on a VM that runs `host`.
pub fn first_use(host: &str) -> String {
    let name = if host == ARM64 { AMD64_ON_ARM64.name } else { ARM64_ON_AMD64.name };
    format!("The first {name} build sets up QEMU's {name} emulator in Ducky's Linux VM. On Windows all WSL distros share one kernel, so your own distros can run {name} programs too until WSL restarts. An {name} entry that is already there is left as it is.")
}

/// How the VM's kernel came to run the other processor's programs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ready {
    /// The entry of this name was there and stays untouched.
    Kept(String),
    /// QEMU was there; the entry was made (after a VM start).
    Registered,
    /// QEMU was installed and the entry made.
    Installed,
}

/// Before a build for `platforms` (`linux/amd64`, `linux/arm64`) in `machine`, which runs `host`:
/// None when nothing of it is emulated, else how the emulator came to be there. An error is
/// the sentence for the person; the build must not start then.
pub fn ensure(machine: &Machine, platforms: &[String], host: &str) -> Result<Option<Ready>, String> {
    if platforms.iter().any(|p| p != host) {
        if let Some((why, fix)) = slow_vm::refuses(slow_vm::Heavy::OtherPlatform) {
            return Err(format!("{why}. {fix}"));
        }
    }
    ensure_with(platforms, host, &|script| run_in_vm(machine, script))
}

/// Runs a shell script as root in the VM: its stdout, or why it failed.
type Root<'a> = &'a dyn Fn(&str) -> Result<String, String>;

fn ensure_with(platforms: &[String], host: &str, root: Root) -> Result<Option<Ready>, String> {
    let Some(other) = platforms.iter().find(|p| *p != host) else { return Ok(None) };
    if let Some(later) = platform_notice::later_here("emulation") {
        return Err(later["error"].as_str().unwrap_or("Building for another platform isn't available on this PC yet.").to_string());
    }
    let Some(emulator) = emulator(host, other) else {
        return Err(format!("Ducky's Linux VM runs {host} here and can't build {other}."));
    };
    let said = root(&script(emulator)).map_err(|why| format!("The {} emulator couldn't be set up in Ducky's Linux VM: {why}", emulator.name))?;
    answer(&said, emulator.name).map(Some)
}

/// Reads the `ducky-emulation:<how>:<what>` line of [`script`]; `name` is the processor's.
fn answer(said: &str, name: &str) -> Result<Ready, String> {
    let line = said.lines().find_map(|line| line.trim().strip_prefix("ducky-emulation:"));
    let (how, what) = line.and_then(|line| line.split_once(':')).unwrap_or(("", ""));
    match how {
        "kept" => Ok(Ready::Kept(what.to_string())),
        "registered" => Ok(Ready::Registered),
        "installed" => Ok(Ready::Installed),
        "unusable" => Err(format!(
            "An {name} emulator named '{what}' is already registered, but it is switched off or can't be used inside containers (it lacks the 'F' flag). Ducky doesn't change it, since it may belong to another WSL distro. Remove it there, or restart WSL, then build again."
        )),
        "failed" => Err(format!("The {name} emulator couldn't be set up in Ducky's Linux VM: {what}.")),
        _ => Err(format!("The {name} emulator couldn't be set up in Ducky's Linux VM: it gave no answer.")),
    }
}

/// Root shell script, one line: finds an entry for the processor (by its magic, whatever its
/// name), else makes one, installing QEMU when it is missing, and reads it back. Prints one
/// `ducky-emulation:<kept|registered|installed|unusable|failed>:<name or reason>`.
fn script(emulator: &Emulator) -> String {
    let Emulator { package, configs, qemu, machine, rule, .. } = emulator;
    format!(
        "b=/proc/sys/fs/binfmt_misc; say() {{ echo \"ducky-emulation:$1:$2\"; }}; \
         exec 9>/run/ducky-emulation.lock; if command -v flock >/dev/null 2>&1; then flock -w 300 9; fi; \
         [ -e $b/register ] || mount -t binfmt_misc binfmt_misc $b 2>/dev/null; \
         [ -e $b/register ] || {{ say failed 'its kernel has no binfmt_misc'; exit 0; }}; \
         look() {{ bad=; for e in $b/*; do \
         grep -qE '^magic 7f454c460201[0-9a-f]*{machine}$' \"$e\" 2>/dev/null || continue; \
         if grep -qx enabled \"$e\" && grep -qE '^flags: .*F' \"$e\" && ! grep -qx disabled $b/status; then say \"$1\" \"${{e##*/}}\"; return 0; fi; \
         bad=${{e##*/}}; done; \
         if [ -n \"$bad\" ]; then say unusable \"$bad\"; return 0; fi; return 1; }}; \
         look kept && exit 0; \
         how=registered; \
         if [ ! -x {qemu} ]; then \
         command -v dnf >/dev/null 2>&1 || {{ say failed 'it has no dnf to install QEMU with'; exit 0; }}; \
         SYSTEMD_OFFLINE=1 unshare -m sh -c 'mount -t tmpfs tmpfs /proc/sys/fs/binfmt_misc && exec dnf -y install --setopt=install_weak_deps=False {package}' >&2 \
         || {{ say failed 'installing {package} failed (is the PC online?)'; exit 0; }}; \
         rm -f {configs}; how=installed; fi; \
         printf '%s' '{rule}' > $b/register || {{ say failed 'the kernel refused the entry'; exit 0; }}; \
         look $how || say failed 'the entry is not there after it was made'"
    )
}

/// The program and arguments that run `script` as root in Ducky's VM.
fn root_call(os: Os, paths: &Paths, machine: &str, script: &str) -> (EngineCmd, Vec<String>) {
    let words = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if os.lima() {
        return (engine::limactl(paths), words(&["shell", "--workdir", "/", machine, "sudo", "sh", "-c", script]));
    }
    let mut cmd = engine::podman(os, paths, machine);
    // `podman machine …` takes no connection.
    cmd.env.retain(|(name, _)| name != "CONTAINER_CONNECTION");
    // ssh joins its arguments into one remote command line: the script travels quoted.
    (cmd, words(&["machine", "ssh", machine, "sudo", "sh", "-c", &wsl::quote(script)]))
}

fn run_in_vm(machine: &Machine, script: &str) -> Result<String, String> {
    let vm = engine::engine_of(machine);
    let (cmd, args) = root_call(vm.os(), &Paths::of(machine), vm.machine(), script);
    let ran = engine::run_limited(cmd.command(&args), LIMIT).map_err(|error| error.to_string())?;
    if !ran.ok {
        let last = ran.stderr.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("no reason given");
        return Err(last.to_string());
    }
    Ok(ran.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    const HOST: &str = AMD64;
    const EMULATORS: [&Emulator; 2] = [&ARM64_ON_AMD64, &AMD64_ON_ARM64];

    fn both() -> Vec<String> {
        vec![AMD64.into(), ARM64.into()]
    }

    /// A VM's kernel entry and QEMU file, answering as [`script`] does.
    #[derive(Default)]
    struct Vm {
        entry: RefCell<Option<&'static str>>,
        qemu: RefCell<bool>,
        said: RefCell<Vec<String>>,
    }

    impl Vm {
        fn root(&self, _: &str) -> Result<String, String> {
            let answer = match (*self.entry.borrow(), *self.qemu.borrow()) {
                (Some(name), _) => format!("ducky-emulation:kept:{name}"),
                (None, true) => "ducky-emulation:registered:qemu-aarch64".into(),
                (None, false) => "ducky-emulation:installed:qemu-aarch64".into(),
            };
            self.entry.borrow_mut().get_or_insert("qemu-aarch64");
            *self.qemu.borrow_mut() = true;
            self.said.borrow_mut().push(answer.clone());
            Ok(answer + "\n")
        }
        fn ensure(&self) -> Result<Option<Ready>, String> {
            ensure_with(&both(), HOST, &|script| self.root(script))
        }
    }

    /// Whether this PC gets the feature later; then the VM is not even asked.
    fn later() -> bool {
        let Some(later) = platform_notice::on_this_pc::sentence("emulation") else { return false };
        assert_eq!(ensure_with(&both(), HOST, &|_| panic!("the VM was asked")), Err(later));
        true
    }

    #[test]
    fn an_existing_entry_is_kept() {
        if later() {
            return;
        }
        let vm = Vm { entry: RefCell::new(Some("the-persons-own")), ..Vm::default() };
        assert_eq!(vm.ensure(), Ok(Some(Ready::Kept("the-persons-own".into()))));
        // The script looks first and leaves; only what comes after it installs or registers.
        for script in EMULATORS.map(script) {
            let leaves = script.find("look kept && exit 0").expect("looks first");
            for change in ["dnf -y install", "> $b/register", "rm -f"] {
                assert!(script.find(change).expect(change) > leaves, "{change} only when no entry is there");
            }
            // No entry is ever removed or switched off (`-1` and `0` are the kernel's words for it).
            assert!(!script.contains("echo -1") && !script.contains("echo 0"), "{script}");
        }
        // One that can't serve a build is named, not replaced.
        let why = answer("ducky-emulation:unusable:old-arm", "ARM64").unwrap_err();
        assert!(why.starts_with("An ARM64 emulator named 'old-arm'") && why.contains("doesn't change it"), "{why}");
    }

    #[test]
    fn a_missing_entry_after_a_restart_is_made_again() {
        if later() {
            return;
        }
        let vm = Vm::default();
        assert_eq!(vm.ensure(), Ok(Some(Ready::Installed)), "first use");
        assert_eq!(vm.ensure(), Ok(Some(Ready::Kept("qemu-aarch64".into()))), "the next build finds it");
        *vm.entry.borrow_mut() = None; // the VM restarted: the kernel forgot, the disk didn't
        assert_eq!(vm.ensure(), Ok(Some(Ready::Registered)), "made again, nothing installed");
    }

    #[test]
    fn the_install_cannot_drop_the_other_distros_entries() {
        for emulator in EMULATORS {
            let script = script(emulator);
            let shield = script.find("mount -t tmpfs tmpfs /proc/sys/fs/binfmt_misc && exec dnf -y install").expect("dnf runs where the kernel's entries are hidden");
            assert!(script[..shield].contains("SYSTEMD_OFFLINE=1 unshare -m"), "in its own mount namespace, without systemd");
            assert!(script.contains(&format!("rm -f {};", emulator.configs)), "no flush at the next boot");
            assert!(emulator.configs.split(' ').all(|file| file.starts_with("/usr/lib/binfmt.d/qemu-") && file.ends_with("-static.conf")));
            assert!(emulator.rule.ends_with(&format!("{}:F", emulator.qemu)), "works in a container without a QEMU file");
            assert!(!script.contains('\n'));
        }
    }

    #[test]
    fn each_processor_gets_the_other_ones_emulator() {
        assert_eq!(emulator(AMD64, ARM64).unwrap().package, "qemu-user-static-aarch64");
        assert_eq!(emulator(ARM64, AMD64).unwrap().package, "qemu-user-static-x86");
        for (host, other) in [(ARM64, ARM64), (AMD64, "linux/riscv64"), ("linux/riscv64", AMD64), ("", ARM64)] {
            assert!(emulator(host, other).is_none(), "{host} {other}");
        }
        for emulator in EMULATORS {
            // `:name:M::magic:mask:interpreter:flags`. What the script looks for is what it makes.
            let parts: Vec<&str> = emulator.rule.split(':').collect();
            assert_eq!((parts.len(), parts[2]), (8, "M"), "{}", emulator.rule);
            let magic = parts[4].replace("\\x7fELF", "7f454c46").replace("\\x", "");
            assert!(magic.starts_with("7f454c460201") && magic.ends_with(emulator.machine), "{magic}");
            assert_eq!((magic.len(), parts[5].len()), (40, 80), "20 bytes and a mask for each");
            assert!(script(emulator).contains(&format!("[0-9a-f]*{}$'", emulator.machine)));
        }
        assert!(first_use(AMD64).contains("first ARM64 build") && first_use(ARM64).contains("first x86-64 build"));
    }

    #[test]
    fn an_arm_vm_builds_for_intel() {
        fn ask(root: Root) -> Result<Option<Ready>, String> {
            ensure_with(&both(), ARM64, root)
        }
        if let Some(later) = platform_notice::on_this_pc::sentence("emulation") {
            assert_eq!(ask(&|_| panic!("the VM was asked")), Err(later));
            return;
        }
        let installs = |script: &str| {
            assert!(script.contains("qemu-user-static-x86") && !script.contains("aarch64"), "{script}");
            Ok("ducky-emulation:installed:qemu-x86_64\n".to_string())
        };
        assert_eq!(ask(&installs), Ok(Some(Ready::Installed)));
        let why = ask(&|_| Err("no answer in time".into())).unwrap_err();
        assert_eq!(why, "The x86-64 emulator couldn't be set up in Ducky's Linux VM: no answer in time");
        assert!(ask(&|_| Ok("ducky-emulation:unusable:rosetta".into())).unwrap_err().starts_with("An x86-64 emulator named 'rosetta'"));
    }

    #[test]
    fn a_build_for_this_pc_asks_the_vm_nothing() {
        let never = |_: &str| -> Result<String, String> { panic!("the VM was asked") };
        assert_eq!(ensure_with(&[], HOST, &never), Ok(None));
        assert_eq!(ensure_with(&[HOST.to_string()], HOST, &never), Ok(None));
    }

    #[test]
    fn a_failure_is_a_sentence_and_never_a_ready() {
        if later() {
            return;
        }
        for (said, want) in [("ducky-emulation:failed:its kernel has no binfmt_misc", "no binfmt_misc"), ("", "no answer"), ("hello", "no answer")] {
            let why = ensure_with(&both(), HOST, &|_| Ok(said.to_string())).unwrap_err();
            assert!(why.contains(want), "{why}");
        }
    }

    #[test]
    fn the_script_runs_as_root_in_duckys_own_vm() {
        let paths = Paths { tools_root: PathBuf::from("/t"), app_data: PathBuf::from("/d"), lima_home: PathBuf::from("/h/.ducky-lima") };
        let (cmd, args) = root_call(Os::Windows, &paths, "uefn-ducky-1a2b", "echo 'hi'");
        assert_eq!(args, ["machine", "ssh", "uefn-ducky-1a2b", "sudo", "sh", "-c", r"'echo '\''hi'\'''"]);
        assert!(cmd.env.iter().all(|(name, _)| name != "CONTAINER_CONNECTION"));
        let (_, args) = root_call(Os::Linux, &paths, "ducky-1a2b", "echo 'hi'");
        assert_eq!(args, ["shell", "--workdir", "/", "ducky-1a2b", "sudo", "sh", "-c", "echo 'hi'"]);
    }
}
