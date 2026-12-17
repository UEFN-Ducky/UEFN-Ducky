//! The AppArmor rules that let the walls make user namespaces (S5.4). Ubuntu 23.10 and
//! newer refuse unprivileged user namespaces to any program no profile allows.
//!
//! Two programs need one: `bwrap`, and the `unshare` MXC starts every walled run's user
//! namespace with (the first `unshare` on its PATH). The system's `/usr/bin/unshare` never
//! gets a rule: that would reopen user namespaces for every program on the PC. Instead the
//! rule's installer copies the PC's own `unshare` to [`STARTER`], root-owned, and the rule
//! names that path only; the helper puts its folder first on MXC's PATH ([`starter_dir`]).
//!
//! The .deb and .rpm install `build/linux/apparmor/uefn-ducky-bwrap` for the system's
//! `/usr/bin/bwrap` themselves. The AppImage has no installer: [`allow`] (the panel's
//! `walls_allow_apparmor`, on the person's click only) copies the bundled bwrap to the fixed
//! path [`APPIMAGE_BWRAP`] and installs what [`plan`] finds missing with one `pkexec` call.
//! The caller clears the walls level cache after `Ok`, so the next sandbox call is walled.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::process::Command;

/// The profile's name and its file name under [`PROFILES`].
pub const NAME: &str = "uefn-ducky-bwrap";
/// The bwrap the .deb and .rpm use.
pub const SYSTEM_BWRAP: &str = "/usr/bin/bwrap";
/// Where [`allow`] puts the AppImage's bwrap: a profile must name a fixed path.
pub const APPIMAGE_BWRAP: &str = "/opt/uefn-ducky/bwrap";
/// The starter's profile name and its file name under [`PROFILES`].
pub const STARTER_NAME: &str = "uefn-ducky-unshare";
/// Ducky's copy of the PC's `unshare`, beside [`APPIMAGE_BWRAP`]: the only `unshare` with a rule.
pub const STARTER: &str = "/opt/uefn-ducky/unshare";
/// What the installer copies to [`STARTER`]. It never gets a rule of its own.
pub const SYSTEM_UNSHARE: &str = "/usr/bin/unshare";
pub const PROFILES: &str = "/etc/apparmor.d";
const RESTRICT: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

fn profile_for(name: &str, program: &str) -> String {
    format!(
        "abi <abi/4.0>,\ninclude <tunables/global>\n\nprofile {name} {program} flags=(unconfined) {{\n  userns,\n\n  include if exists <local/{name}>\n}}\n"
    )
}

/// The profile allowing `bwrap` to make user namespaces, and nothing else changed.
pub fn profile(bwrap: &str) -> String {
    profile_for(NAME, bwrap)
}

/// The same rule for [`STARTER`], and for no other path.
pub fn starter_profile() -> String {
    profile_for(STARTER_NAME, STARTER)
}

/// What the starter check reads from the disk about a file or folder.
#[derive(Debug, Clone, Copy)]
pub struct Owned {
    pub uid: u32,
    pub mode: u32,
    pub file: bool,
}

/// Only root can change it: root owns it, and neither its group nor others may write.
fn root_only(o: &Owned) -> bool {
    o.uid == 0 && o.mode & 0o022 == 0
}

/// The starter may go first on MXC's PATH: an executable file only root can change, in a
/// folder only root can change (nobody else can swap it or plant another tool beside it).
pub fn starter_trusted(file: Option<Owned>, dir: Option<Owned>) -> bool {
    file.is_some_and(|f| f.file && f.mode & 0o111 != 0 && root_only(&f)) && dir.is_some_and(|d| !d.file && root_only(&d))
}

/// A link is neither a file nor a folder here, so it is never trusted.
#[cfg(unix)]
fn owned(p: &Path) -> Option<Owned> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(p).ok()?;
    (m.is_file() || m.is_dir()).then(|| Owned { uid: m.uid(), mode: m.mode(), file: m.is_file() })
}

#[cfg(not(unix))]
fn owned(_: &Path) -> Option<Owned> {
    None
}

/// The folder the helper puts first on MXC's PATH: [`STARTER`]'s, when it can be trusted.
pub fn starter_dir() -> Option<PathBuf> {
    let starter = Path::new(STARTER);
    let dir = starter.parent()?;
    starter_trusted(owned(starter), owned(dir)).then(|| dir.to_path_buf())
}

/// The kernel blocks user namespaces for programs no profile allows (Ubuntu 23.10+).
pub fn restricted() -> bool {
    std::fs::read_to_string(RESTRICT).is_ok_and(|v| v.trim() == "1")
}

/// The bwrap inside the running AppImage, if this is one.
pub fn bundled_bwrap() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("APPDIR")?).join("usr/bin/bwrap");
    path.is_file().then_some(path)
}

/// A profile in `dir` (ours or the distro's) that already attaches to `bwrap`.
pub fn existing_profile(dir: &Path, bwrap: &str) -> Option<PathBuf> {
    let attaches = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let path = if words.first() == Some(&"profile") { words.get(2) } else { words.first() };
        path.is_some_and(|p| p.trim_end_matches('{') == bwrap)
    };
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_file()).find(|p| {
        std::fs::read_to_string(p).is_ok_and(|text| text.lines().any(attaches))
    })
}

/// The one admin call. `bundled`: the AppImage's bwrap, copied to [`APPIMAGE_BWRAP`].
/// `bwrap_rule`: the profile file installed as [`NAME`]. `starter_rule`: the profile file
/// installed as [`STARTER_NAME`], after the PC's own `unshare` is copied to [`STARTER`]
/// (again on every install, so the copy follows the PC's updates). Each rule is loaded.
/// Paths go in as `$1`.., never into the script text.
pub fn install_command(bundled: Option<&Path>, bwrap_rule: Option<&Path>, starter_rule: Option<&Path>) -> (String, Vec<String>) {
    let mut script = String::from("set -e");
    let mut paths = Vec::new();
    let mut arg = |p: &Path| {
        paths.push(p.display().to_string());
        format!("\"${}\"", paths.len())
    };
    if let Some(bundled) = bundled {
        script += &format!("; install -Dm755 {} {APPIMAGE_BWRAP}", arg(bundled));
    }
    if let Some(rule) = bwrap_rule {
        let dst = format!("{PROFILES}/{NAME}");
        script += &format!("; install -Dm644 {} {dst}; apparmor_parser -r {dst}", arg(rule));
    }
    if let Some(rule) = starter_rule {
        let dst = format!("{PROFILES}/{STARTER_NAME}");
        let dir = Path::new(STARTER).parent().unwrap_or(Path::new("/")).display().to_string();
        script += &format!(
            "; install -d -o root -g root -m755 {dir}; install -o root -g root -m755 {SYSTEM_UNSHARE} {STARTER}; install -Dm644 {} {dst}; apparmor_parser -r {dst}",
            arg(rule)
        );
    }
    let args = ["/bin/sh", "-c", &script, "sh"].map(String::from).into_iter();
    ("pkexec".to_string(), args.chain(paths).collect())
}

/// What [`allow`] does on this PC.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// The kernel does not restrict user namespaces: no rule needed.
    NotNeeded,
    /// A profile allows this bwrap (ours or the distro's) and the starter has its rule.
    Already,
    /// What is missing. `starter` alone is a PC with the bwrap rule of an older Ducky: its
    /// walls still don't start, the rule needs updating.
    Install { bwrap: bool, starter: bool },
}

/// `starter_ready`: [`starter_dir`] found the starter and trusts it.
pub fn plan(restricted: bool, dir: &Path, bwrap: &str, starter_ready: bool) -> Plan {
    if !restricted {
        return Plan::NotNeeded;
    }
    let bwrap = existing_profile(dir, bwrap).is_none();
    let starter = !starter_ready || existing_profile(dir, STARTER).is_none();
    if bwrap || starter {
        Plan::Install { bwrap, starter }
    } else {
        Plan::Already
    }
}

/// The rule staged for `pkexec` to install as root: in a fresh folder only this user can
/// open, made new (never one a guessed `/tmp` name let another user plant first).
fn temp_rule(name: &str, text: String) -> Result<PathBuf, String> {
    use std::io::Write;
    let fail = |e: std::io::Error| format!("could not write the profile: {e}");
    let dir = std::env::temp_dir().join(format!("ducky-{name}-{}", crate::api::uuid4().replace('-', "")));
    #[cfg_attr(not(unix), allow(unused_mut))] // the mode is set on Unix only
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(&dir).map_err(fail)?;
    let temp = dir.join(name);
    std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).and_then(|mut f| f.write_all(text.as_bytes())).map_err(fail)?;
    Ok(temp)
}

/// `walls_allow_apparmor`: let this Ducky's bwrap and namespace starter make user
/// namespaces. `Ok` says what happened.
pub fn allow() -> Result<String, String> {
    if !cfg!(target_os = "linux") {
        return Err("the AppArmor rule is for Linux only".into());
    }
    // The AppImage runs its own bwrap from the fixed path; a package uses the system's.
    let bundled = bundled_bwrap();
    let bwrap = if bundled.is_some() { APPIMAGE_BWRAP } else { SYSTEM_BWRAP };
    let (need_bwrap, need_starter) = match plan(restricted(), Path::new(PROFILES), bwrap, starter_dir().is_some()) {
        Plan::NotNeeded => return Ok("this PC does not restrict user namespaces; no AppArmor rule is needed".into()),
        Plan::Already => return Ok(format!("the AppArmor rules already allow {bwrap} and {STARTER}")),
        Plan::Install { bwrap, starter } => (bwrap, starter),
    };
    let bwrap_rule = need_bwrap.then(|| temp_rule(NAME, profile(bwrap))).transpose()?;
    let starter_rule = need_starter.then(|| temp_rule(STARTER_NAME, starter_profile())).transpose();
    let status = starter_rule.as_ref().map_err(Clone::clone).map(|starter_rule| {
        let (program, args) = install_command(bundled.as_deref().filter(|_| need_bwrap), bwrap_rule.as_deref(), starter_rule.as_deref());
        Command::new(program).args(args).status()
    });
    for temp in bwrap_rule.iter().chain(starter_rule.iter().flatten()) {
        let _ = std::fs::remove_file(temp);
    }
    match status?.map_err(|e| format!("pkexec could not start: {e}"))?.code() {
        Some(0) if !need_bwrap => Ok(format!("updated Ducky's AppArmor rule: {STARTER_NAME} now allows {STARTER}")),
        Some(0) => Ok(format!("installed the AppArmor rules for {bwrap} and {STARTER}")),
        Some(126 | 127) => Err("the admin prompt was dismissed or refused; nothing changed".into()),
        code => Err(format!("installing the AppArmor rule failed (exit {code:?})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-apparmor-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_profile_names_its_path_and_userns() {
        let text = profile(APPIMAGE_BWRAP);
        assert!(text.starts_with("abi <abi/4.0>,"));
        assert!(text.contains("profile uefn-ducky-bwrap /opt/uefn-ducky/bwrap flags=(unconfined) {"));
        assert!(text.contains("\n  userns,\n"));
        // The packaged file is the same rule for the system's bwrap.
        let shipped = include_str!("../../../../../build/linux/apparmor/uefn-ducky-bwrap").replace("\r\n", "\n");
        assert_eq!(shipped, profile(SYSTEM_BWRAP));
    }

    #[test]
    fn the_starters_rule_names_ducky_s_copy_and_no_other_path() {
        let text = starter_profile();
        assert!(text.contains("profile uefn-ducky-unshare /opt/uefn-ducky/unshare flags=(unconfined) {"));
        assert!(text.contains("\n  userns,\n"));
        // One attachment, a plain path: no pattern that could match the system's unshare.
        assert_eq!(text.lines().filter(|l| l.starts_with("profile ")).count(), 1);
        assert!(!text.contains(SYSTEM_UNSHARE) && !text.contains(['*', '?', '[', '@']), "{text}");
        let shipped = include_str!("../../../../../build/linux/apparmor/uefn-ducky-unshare").replace("\r\n", "\n");
        assert_eq!(shipped, text);
        // The bwrap rule never names any unshare.
        assert!(!profile(SYSTEM_BWRAP).contains("unshare"));
    }

    #[test]
    fn the_install_is_one_pkexec_call() {
        let (program, args) =
            install_command(Some(Path::new("/tmp/.mount_x/usr/bin/bwrap")), Some(Path::new("/tmp/it's")), Some(Path::new("/tmp/starter rule")));
        assert_eq!(program, "pkexec");
        assert_eq!(&args[..2], ["/bin/sh", "-c"]);
        let script = &args[2];
        assert!(script.starts_with("set -e; "));
        assert_eq!(script.matches("apparmor_parser -r /etc/apparmor.d/uefn-ducky-bwrap").count(), 1);
        assert_eq!(script.matches("apparmor_parser -r /etc/apparmor.d/uefn-ducky-unshare").count(), 1);
        assert!(script.contains(r#"install -Dm755 "$1" /opt/uefn-ducky/bwrap"#));
        assert!(script.contains(r#"install -Dm644 "$2" /etc/apparmor.d/uefn-ducky-bwrap"#));
        // The starter is the PC's own unshare, root's, in a folder only root can change.
        assert!(script.contains("install -d -o root -g root -m755 /opt/uefn-ducky;"));
        assert!(script.contains("install -o root -g root -m755 /usr/bin/unshare /opt/uefn-ducky/unshare;"));
        assert!(script.contains(r#"install -Dm644 "$3" /etc/apparmor.d/uefn-ducky-unshare"#));
        assert!(!script.contains("it's") && !script.contains(".mount_x") && !script.contains("starter rule"), "paths are arguments, not script text");
        assert_eq!(&args[3..], ["sh", "/tmp/.mount_x/usr/bin/bwrap", "/tmp/it's", "/tmp/starter rule"]);
    }

    #[test]
    fn updating_an_older_rule_installs_the_starter_only() {
        let (_, args) = install_command(None, None, Some(Path::new("/tmp/s")));
        let script = &args[2];
        assert!(!script.contains("bwrap"), "{script}");
        assert!(script.contains(r#"install -Dm644 "$1" /etc/apparmor.d/uefn-ducky-unshare; apparmor_parser -r /etc/apparmor.d/uefn-ducky-unshare"#));
        assert_eq!(&args[3..], ["sh", "/tmp/s"]);
    }

    #[test]
    fn an_existing_distro_profile_is_left_alone() {
        let dir = temp_dir("distro");
        std::fs::write(dir.join("bwrap-userns-restrict"), "abi <abi/4.0>,\nprofile bwrap /opt/uefn-ducky/bwrap flags=(attach_disconnected) {\n  userns,\n}\n").unwrap();
        std::fs::write(dir.join("other"), "profile chrome /opt/google/chrome/chrome {\n}\n").unwrap();
        assert_eq!(plan(true, &dir, APPIMAGE_BWRAP, false), Plan::Install { bwrap: false, starter: true });
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, false), Plan::Install { bwrap: true, starter: true });
        assert_eq!(plan(false, &dir, SYSTEM_BWRAP, false), Plan::NotNeeded);
        // A bare attachment line (no `profile` keyword) counts too.
        std::fs::write(dir.join("bare"), "/usr/bin/bwrap{\n}\n").unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, false), Plan::Install { bwrap: false, starter: true });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_bwrap_rule_alone_asks_for_the_update() {
        let dir = temp_dir("both");
        // An older Ducky's state: the bwrap rule, no starter. Not fine: the rule needs updating.
        std::fs::write(dir.join(NAME), profile(SYSTEM_BWRAP)).unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, false), Plan::Install { bwrap: false, starter: true });
        // A rule for the system's unshare is not the starter's rule.
        std::fs::write(dir.join("someone-elses"), "profile x /usr/bin/unshare flags=(unconfined) {\n  userns,\n}\n").unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, true), Plan::Install { bwrap: false, starter: true });
        // Both rules and a trusted starter: detected, nothing to do.
        std::fs::write(dir.join(STARTER_NAME), starter_profile()).unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, true), Plan::Already);
        // The rule without a trusted starter file is not enough either.
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, false), Plan::Install { bwrap: false, starter: true });
        // The starter never stands in for the bwrap rule.
        std::fs::remove_file(dir.join(NAME)).unwrap();
        assert_eq!(plan(true, &dir, SYSTEM_BWRAP, true), Plan::Install { bwrap: true, starter: false });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_starter_anyone_but_root_can_change_is_refused() {
        let file = |uid, mode| Some(Owned { uid, mode, file: true });
        let dir = |uid, mode| Some(Owned { uid, mode, file: false });
        assert!(starter_trusted(file(0, 0o100755), dir(0, 0o40755)));
        for (what, f, d) in [
            ("the person owns it", file(1000, 0o100755), dir(0, 0o40755)),
            ("others can write it", file(0, 0o100757), dir(0, 0o40755)),
            ("its group can write it", file(0, 0o100775), dir(0, 0o40755)),
            ("it can't be run", file(0, 0o100644), dir(0, 0o40755)),
            ("the person owns its folder", file(0, 0o100755), dir(1000, 0o40755)),
            ("others can write its folder", file(0, 0o100755), dir(0, 0o40777)),
            ("it is a folder", dir(0, 0o40755), dir(0, 0o40755)),
            ("it is missing or a link", None, dir(0, 0o40755)),
            ("its folder is missing", file(0, 0o100755), None),
        ] {
            assert!(!starter_trusted(f, d), "{what}");
        }
        // No such root-owned file on a test PC: the folder never goes on the PATH.
        if !Path::new(STARTER).exists() {
            assert_eq!(starter_dir(), None);
        }
    }
}
