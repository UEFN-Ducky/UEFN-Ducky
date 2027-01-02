//! The tools inside the machine and how a command reaches them.

use super::*;

// ---- the Mac's cluster VM: kind, kubectl and helm run inside it, as root ----
//
// The Mac has no Podman client, and the VM has no mounts, so nothing on the Mac can reach the
// VM's Podman the way kind's provider wants. Instead every tool runs inside `ducky-k8s`
// (`limactl shell … sudo`) against the rootful Podman of the VM's own template, and files cross
// with `limactl copy` (ssh), never a mount: a kind config or image archive in, a kubeconfig out.

/// Root's folder in the Mac's cluster VM: the Linux tools and every cluster's kubeconfig.
pub const GUEST_ROOT: &str = "/var/lib/ducky-k8s";
/// The guest user's staging folder for one call's files (`limactl copy` writes as that user).
pub const GUEST_STAGE: &str = "/tmp/ducky-k8s-stage";
/// What [`guest_tools_script`] prints when the three tools are in place.
pub const GUEST_TOOLS_OK: &str = "ducky-k8s-tools-ok";

pub(super) fn guest_rows(arch: Arch) -> Result<Vec<&'static runtimes::Manifest>, String> {
    kind::NAMES
        .iter()
        .map(|name| kind::TOOLS.iter().find(|row| row.name == *name && row.os == Os::Linux && row.arch == arch).ok_or_else(|| format!("{name} has no Linux build for this Mac's CPU")))
        .collect()
}

pub(super) fn guest_tool_path(row: &runtimes::Manifest) -> String {
    format!("{GUEST_ROOT}/tools/{}/{}", row.folder, row.check)
}

/// kind, kubectl and helm as the VM runs them: the pinned Linux builds for the Mac's CPU.
pub fn guest_tools(arch: Arch) -> Result<kind::Tools, String> {
    let rows = guest_rows(arch)?;
    Ok(kind::Tools { kind: guest_tool_path(rows[0]).into(), kubectl: guest_tool_path(rows[1]).into(), helm: guest_tool_path(rows[2]).into() })
}

/// Root script for the VM: each tool missing from [`GUEST_ROOT`] is downloaded from its pinned
/// URL, refused unless its SHA-256 is the pinned one, then unpacked; prints [`GUEST_TOOLS_OK`].
pub fn guest_tools_script(arch: Arch) -> Result<String, String> {
    let mut lines = vec!["set -e".to_string(), "umask 022".to_string()];
    for row in guest_rows(arch)? {
        let dir = wsl::quote(&format!("{GUEST_ROOT}/tools/{}", row.folder));
        let part = wsl::quote(&format!("{GUEST_ROOT}/tools/{}.part", row.folder));
        let check = wsl::quote(row.check);
        let unpack = match row.kind {
            runtimes::Kind::File => format!("install -m 755 {part}/dl {part}/{check}"),
            runtimes::Kind::Tar => format!("tar -xzf {part}/dl -C {part} && install -m 755 {part}/{}/{check} {part}/{check}", wsl::quote(row.strip)),
            runtimes::Kind::Zip => return Err(format!("{} {} is a zip; the Mac's cluster VM unpacks tarballs only", row.name, row.version)),
        };
        lines.push(format!(
            "if [ ! -x {dir}/{check} ]; then rm -rf {part}; mkdir -p {part}; curl -fsSL --retry 3 -o {part}/dl {url}; \
             echo {sum} | sha256sum -c - >/dev/null || {{ echo {bad} >&2; exit 1; }}; {unpack}; \
             rm -rf {dir}; mkdir -p {dir}; mv {part}/{check} {dir}/{check}; rm -rf {part}; fi",
            url = wsl::quote(row.url),
            sum = wsl::quote(&format!("{}  {GUEST_ROOT}/tools/{}.part/dl", row.sha256, row.folder)),
            bad = wsl::quote(&format!("{} {}: the download is not the pinned build", row.name, row.version)),
        ));
    }
    lines.push(format!("echo {GUEST_TOOLS_OK}"));
    Ok(lines.join("\n"))
}

/// `limactl shell` of `argv` in `instance`, from `/` (never the Mac's working folder), as root
/// when `root`. Lima quotes each word for the guest's shell itself.
pub fn lima_shell_args(instance: &str, root: bool, argv: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["shell".into(), "--workdir".into(), "/".into(), instance.into()];
    if root {
        args.push("sudo".into());
    }
    args.extend(argv.iter().cloned());
    args
}

/// One kind, kubectl or helm call as the VM runs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuestCall {
    /// The tool and its arguments, every Mac path swapped for its place in the VM.
    pub argv: Vec<String>,
    /// (Mac file or folder, VM folder it is copied into) before the call.
    pub inputs: Vec<(PathBuf, String)>,
    /// (VM file, staged copy the guest user may read, Mac file) after a call that worked.
    pub outputs: Vec<(String, String, PathBuf)>,
    /// VM files removed after a call that worked.
    pub removes: Vec<String>,
    /// (new VM folder helm writes into, the sandbox's folder its files come back to, whether a
    /// folder of the same name there stops them) after a call that worked.
    pub folders: Vec<(String, PathBuf, bool)>,
    /// This call's staging folder in the VM.
    pub stage: String,
}

impl GuestCall {
    /// Inputs or outputs pass through [`Self::stage`], which goes after the call.
    pub fn staged(&self) -> bool {
        !self.inputs.is_empty() || !self.outputs.is_empty() || !self.folders.is_empty()
    }

    /// Root script: the call, then (only when it worked) its outputs staged for the guest user
    /// and its removals; exits with the tool's own status.
    pub fn script(&self) -> String {
        let quoted: Vec<String> = self.argv.iter().map(|word| wsl::quote(word)).collect();
        let helm = |sub: &str| wsl::quote(&format!("{GUEST_ROOT}/helm/{sub}"));
        let mut lines = vec![
            format!("mkdir -p {} {} {} {}", wsl::quote(&format!("{GUEST_ROOT}/kube")), helm("cache"), helm("config"), helm("data")),
            format!("export KIND_EXPERIMENTAL_PROVIDER=podman HELM_CACHE_HOME={} HELM_CONFIG_HOME={} HELM_DATA_HOME={}", helm("cache"), helm("config"), helm("data")),
            "cd /".to_string(),
        ];
        let mut after: Vec<String> = Vec::new();
        for (guest, ..) in &self.folders {
            let guest = wsl::quote(guest);
            lines.push(format!("mkdir -p {guest}"));
            // The guest user copies it out, and a link would bring the VM's own files along.
            after.push(format!("find {guest} -type l -delete; chown -R \"${{SUDO_UID:-0}}:${{SUDO_GID:-0}}\" {guest}; chmod -R u+rwX {guest}"));
        }
        lines.push(format!("{}; code=$?", quoted.join(" ")));
        if !self.outputs.is_empty() {
            after.push(format!("mkdir -p {}", wsl::quote(&format!("{}/out", self.stage))));
        }
        for (guest, staged, _) in &self.outputs {
            let (guest, staged) = (wsl::quote(guest), wsl::quote(staged));
            after.push(format!("cp {guest} {staged} && chown \"${{SUDO_UID:-0}}:${{SUDO_GID:-0}}\" {staged} && chmod 600 {staged}"));
        }
        for gone in &self.removes {
            after.push(format!("rm -f {}", wsl::quote(gone)));
        }
        if !after.is_empty() {
            lines.push(format!("if [ $code -eq 0 ]; then {}; fi", after.join("; ")));
        }
        lines.push("exit $code".to_string());
        lines.join("\n")
    }
}

/// `args` for `exe` (a VM path from [`guest_tools`]) as the VM runs them. A kubeconfig in
/// `kube_dir` lives in the VM ([`GUEST_ROOT`]`/kube`): kind's create and export copy it back to
/// the Mac, kind's delete removes it. Any other file in `kube_dir` (a kind config, an image
/// archive) or in `sandboxes` (a checked `-f` file, a chart) is copied in for this call only; a
/// folder of `sandboxes` that helm writes into is a new one in the VM, whose files come back.
/// A flag that lists files (`--from-file key=path,path`) has each of them copied in.
/// Everything else passes as given.
pub fn guest_call(exe: &Path, args: &[String], kube_dir: &Path, sandboxes: &Path, id: &str) -> GuestCall {
    let is_kind = exe.file_name().is_some_and(|name| name == "kind");
    let verb = |a: &str, b: &str| is_kind && args.len() >= 2 && args[0] == a && args[1] == b;
    let (writes, deletes) = (verb("create", "cluster") || verb("export", "kubeconfig"), verb("delete", "cluster"));
    let mut call = GuestCall { stage: format!("{GUEST_STAGE}/{id}"), ..GuestCall::default() };
    call.argv.push(exe.to_string_lossy().replace('\\', "/"));
    let helm = exe.file_name().is_some_and(|name| name == "helm").then(|| args.get(if args.first().is_some_and(|word| word == "--kubeconfig") { 2 } else { 0 })).flatten();
    for (at, arg) in args.iter().enumerate() {
        let (prefix, value) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with('-') => (format!("{flag}="), value),
            _ => (String::new(), arg.as_str()),
        };
        let path = Path::new(value);
        let in_kube = path.strip_prefix(kube_dir).ok().filter(|rel| !rel.as_os_str().is_empty());
        let in_sandbox = path.strip_prefix(sandboxes).ok().filter(|rel| !rel.as_os_str().is_empty());
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let flag = if prefix.is_empty() { at.checked_sub(1).map_or("", |before| args[before].as_str()) } else { prefix.trim_end_matches('=') };
        let made = in_sandbox.is_some() && helm.is_some_and(|verb| kind::makes_folder(verb, flag));
        let mapped = if made {
            let guest = format!("{}/made/{}", call.stage, call.folders.len());
            call.folders.push((guest.clone(), path.to_path_buf(), helm.is_some_and(|verb| verb == "pull")));
            guest
        } else if in_kube.is_some() && name.ends_with(".kubeconfig") {
            let guest = format!("{GUEST_ROOT}/kube/{name}");
            if writes {
                call.outputs.push((guest.clone(), format!("{}/out/{}", call.stage, call.outputs.len()), path.to_path_buf()));
            }
            if deletes {
                call.removes.push(guest.clone());
            }
            guest
        } else if let Some(keyed) = kind::lists_files(flag) {
            let parts = value.split(',').map(|part| {
                let (key, file) = part.split_once('=').filter(|_| keyed).map_or((String::new(), part), |(key, file)| (format!("{key}="), file));
                copied_in(&mut call, Path::new(file), [kube_dir, sandboxes]).map_or_else(|| part.to_string(), |guest| format!("{key}{guest}"))
            });
            parts.collect::<Vec<_>>().join(",")
        } else {
            copied_in(&mut call, path, [kube_dir, sandboxes]).unwrap_or_else(|| value.to_string())
        };
        call.argv.push(format!("{prefix}{mapped}"));
    }
    call
}

/// `path`'s place in the VM, copied in for this call; None when it lies in none of `roots`.
pub(super) fn copied_in(call: &mut GuestCall, path: &Path, roots: [&Path; 2]) -> Option<String> {
    let inside = roots.iter().any(|root| path.strip_prefix(root).is_ok_and(|rel| !rel.as_os_str().is_empty()));
    let name = path.file_name().filter(|_| inside)?.to_string_lossy().into_owned();
    let folder = format!("{}/in/{}", call.stage, call.inputs.len());
    call.inputs.push((path.to_path_buf(), folder.clone()));
    Some(format!("{folder}/{name}"))
}

/// The files helm wrote, from `from` into the sandbox's folder `to`: an old file is replaced, and
/// no link there is followed. `fresh`: a folder that is there already stops all of it, as helm
/// itself refuses to unpack a chart over another.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub(super) fn bring_home(from: &Path, to: &Path, fresh: bool) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("{} could not be written: {error}", to.display());
    let entries = std::fs::read_dir(from).and_then(|entries| entries.collect::<Result<Vec<_>, _>>()).map_err(failed)?;
    let there = |entry: &std::fs::DirEntry| std::fs::symlink_metadata(to.join(entry.file_name())).ok();
    let folder = |entry: &std::fs::DirEntry| entry.file_type().is_ok_and(|kind| kind.is_dir());
    if let Some(entry) = entries.iter().find(|entry| folder(entry) && there(entry).is_some_and(|meta| fresh || !meta.is_dir())) {
        return Err(format!("{} is there already; nothing was written", to.join(entry.file_name()).display()));
    }
    std::fs::create_dir_all(to).map_err(failed)?;
    for entry in &entries {
        let target = to.join(entry.file_name());
        if folder(entry) {
            bring_home(&entry.path(), &target, false)?;
        } else if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            if there(entry).is_some_and(|meta| !meta.is_dir()) {
                std::fs::remove_file(&target).map_err(failed)?;
            }
            std::fs::copy(entry.path(), &target).map_err(failed)?;
        }
    }
    Ok(())
}

/// Prints the machine's mount table, [`LISTED`], then whatever `/mnt/c` and `/Users` hold;
/// [`drives_hidden`] judges it.
pub fn drive_check_script() -> String {
    format!("cat /proc/mounts; echo {LISTED}; for d in /mnt/c /Users; do ls -A \"$d\" 2>/dev/null; done; true")
}

/// True only when the check ran to its end, `/mnt/c` and `/Users` hold nothing, and no mount
/// shows the PC ([`shows_pc`]). A failed check is not a pass.
pub fn drives_hidden(check: &Result<String, String>) -> bool {
    let Ok(said) = check else { return false };
    let Some((mounts, listed)) = said.split_once(LISTED) else { return false };
    listed.trim().is_empty() && !mounts.lines().any(shows_pc)
}

/// One `/proc/mounts` line that shows the PC: anything at `/mnt/<letter>`, a Windows drive
/// (`drvfs`, or 9p with `aname=drvfs`), or any host share (9p, virtiofs, sshfs). The one
/// exception is WSL's own read-only GPU driver share (`drivers /usr/lib/wsl/drivers 9p
/// ro,…aname=drivers;`): every WSL 2 distro has it whatever wsl.conf says, it holds driver
/// files only, and refusing it refused every cluster machine (WSL 3.0.5).
pub(super) fn shows_pc(line: &str) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [_, at, kind, opts, ..] = fields[..] else { return false };
    let drive_letter = at.strip_prefix("/mnt/").is_some_and(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_lowercase());
    let wsl_drivers = at == "/usr/lib/wsl/drivers" && kind == "9p" && opts.split(',').any(|o| o == "ro") && opts.contains("aname=drivers;");
    drive_letter || opts.contains("aname=drvfs") || (matches!(kind, "drvfs" | "9p" | "virtiofs" | "fuse.sshfs") && !wsl_drivers)
}
