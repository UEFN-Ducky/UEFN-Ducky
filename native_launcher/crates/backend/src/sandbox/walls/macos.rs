//! macOS walls (S4.1): the rules MXC's Seatbelt backend enforces with the kernel sandbox
//! on macOS 15+, no install and no admin.
//!
//! Seatbelt starts from deny-all and a denied path beats every grant under it, so these
//! rules deny no home folder (that would close the sandbox, which lives in
//! `~/Library/Application Support`); every file not granted here is already closed, which
//! is what keeps `~/.ssh` out. Unix sockets are the exception ([`SOCKET_FOLDERS`]). Pure
//! functions but [`mac_rules`]' look at which socket folders exist: the branch runs and is
//! tested on any OS.
//!
//! Left to others: Seatbelt does not kill a walled child whose caller died, so the helper
//! runs as two processes here and the second ends the run when the first is gone
//! (`helper::front_main`); `Program::stop` still ends an app's tree; terminals start the shell itself
//! (`terminals/shells.rs` `resolve_shell`), never the setuid `/usr/bin/login`; window
//! capture is Windows-only (`sandbox/capture.rs`).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::super::paths;
use super::{Loopback, Policy, POLICY_VERSION};

/// The reason native walls are missing below macOS 15; the VM takes over (S6.3).
pub const NEEDS_MACOS_15: &str = "The walls need macOS 15 or newer.";

/// S1.8's answer: with host loopback denied, Seatbelt can't tell which process listens, so
/// two walled programs can't reach each other either. CI on a real Mac re-checks it (S9.4).
pub const WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED: bool = false;

/// What every process needs to start (dyld, libc, `/etc`), read-only. MXC may add these
/// itself; listing them again is harmless.
const SYSTEM_RO: &[&str] =
    &["/System", "/usr", "/bin", "/sbin", "/private/etc", "/private/var/db/dyld", "/private/var/db/timezone", "/dev"];

/// Toolchains outside the person's home (S1.8 §4), read-only.
const TOOLCHAINS_RO: &[&str] =
    &["/Library/Developer/CommandLineTools", "/Applications/Xcode.app", "/var/db/xcode_select_link", "/opt/homebrew", "/usr/local"];

/// Toolchains inside the person's home (S1.8 §4), read-only. Only `~/.cargo/bin`, never
/// `~/.cargo` (its `credentials.toml` holds registry tokens; `CARGO_HOME` points into the
/// sandbox). Caches are not here: `sandbox_env` points them into the sandbox.
const HOME_TOOLCHAINS_RO: &[&str] = &[
    ".rustup",
    ".cargo/bin",
    ".nvm",
    ".volta",
    ".pyenv",
    ".local/bin",
    ".local/share/uv",
    ".local/state/fnm_multishells",
    "Library/Application Support/fnm",
];

/// Where programs outside keep their Unix sockets: the ssh agent, tmux and databases in
/// `/private/tmp`, editors' and apps' IPC in the per-user temp folder. Denied as a second
/// layer (MXC's deny names `network-outbound`). The first is the profile itself: Ducky builds
/// with a patched mxc-sdk (`vendor/mxc-sdk/PATCH.md`) whose outbound allow names network
/// addresses and the resolver's socket only, where 1.2.0 as published wrote a bare
/// `(allow network-outbound)` that let a walled program connect to any Unix socket on the Mac.
/// The profile test below fails if a build ever runs without that patch.
const SOCKET_FOLDERS: &[&str] = &["/private/tmp", "/private/var/tmp", "/private/var/folders"];

/// The same under the person's home: container engines' API sockets (as good as root on the
/// Mac), the gpg and ssh agents, and sandboxed apps' IPC (1Password's ssh agent, Docker).
const HOME_SOCKET_FOLDERS: &[&str] = &[
    ".docker/run",
    ".colima",
    ".lima",
    ".orbstack/run",
    ".rd",
    ".local/share/containers",
    ".gnupg",
    ".ssh",
    "Library/Containers",
    "Library/Group Containers",
];

/// macOS's public CA bundle (`/etc/ssl/cert.pem`, spelled real): the roots Apple ships, in a
/// file every program may read ([`SYSTEM_RO`] grants `/private/etc`).
pub const CA_FILE: &str = "/private/etc/ssl/cert.pem";

/// The variables that point an HTTPS tool at a CA file. Inside the walls the keychain and its
/// trust service stay closed (E14), so a tool that would ask them can't check a certificate:
/// OpenSSL and LibreSSL programs and Python's `ssl` read `SSL_CERT_FILE`, curl
/// `CURL_CA_BUNDLE`, `requests` `REQUESTS_CA_BUNDLE`, pip `PIP_CERT`.
pub const CA_VARS: &[&str] = &["SSL_CERT_FILE", "CURL_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "PIP_CERT"];

/// [`CA_VARS`] for a walled program's environment: each one `set` does not hold yet (a value
/// the person set is kept), none when this Mac has no such file.
pub fn ca_env(set: impl Fn(&str) -> bool, has_file: bool) -> Vec<(&'static str, &'static str)> {
    if !has_file {
        return Vec::new();
    }
    CA_VARS.iter().filter(|name| !set(name)).map(|name| (*name, CA_FILE)).collect()
}

/// Said when a walled tool failed checking a certificate: some tools only ask the Mac's trust
/// service (pip 24.2 and newer, PowerShell, Swift and other Apple-framework programs).
pub const TRUST_HINT: &str = "Inside the walls the Mac's keychain and its certificate service are closed, so a tool that checks certificates through them fails. \
    Ducky points tools at the public CA file /etc/ssl/cert.pem (SSL_CERT_FILE, CURL_CA_BUNDLE, REQUESTS_CA_BUNDLE, PIP_CERT); pass that file to a tool that takes one. \
    For pip 24.2 or newer add --use-deprecated=legacy-certs, or install with uv.";

/// What a failed certificate check looks like in a tool's output (any case).
const TRUST_FAILURES: &[&str] = &[
    "osstatus -26276",
    "sslcertverificationerror",
    "certificate verify failed",
    "unable to get local issuer certificate",
    "ssl certificate problem",
    "remote certificate is invalid",
    "ssl connection could not be established",
];

/// [`TRUST_HINT`] when a walled run's `output` on a Mac failed on a certificate check, else ''.
pub fn trust_hint(mac: bool, output: &str) -> &'static str {
    let text = output.to_lowercase();
    if mac && TRUST_FAILURES.iter().any(|sign| text.contains(sign)) {
        TRUST_HINT
    } else {
        ""
    }
}

/// Said when a Chromium-based browser stopped at start inside the Mac's walls: it registers a
/// Mach service (`bootstrap_check_in` of its MachPortRendezvousServer), which the walls refuse
/// as they refuse every new Mach service.
pub const CHROMIUM_HINT: &str = "Chromium-based browsers (Chrome, Edge, Playwright's and Puppeteer's Chromium) can't start inside the Mac's walls: \
    they register a Mach service at start, and the walls refuse that. Run the browser in an image instead (sandbox_run with image), \
    or use Playwright's WebKit or Firefox here.";

/// [`CHROMIUM_HINT`] when a walled run's `output` on a Mac shows Chromium's refused Mach
/// registration, else ''.
pub fn chromium_hint(mac: bool, output: &str) -> &'static str {
    if mac && output.contains("bootstrap_check_in") && output.contains("MachPortRendezvousServer") {
        CHROMIUM_HINT
    } else {
        ""
    }
}

/// Where `xcode-select` keeps its choice of developer folder (Xcode or the Command Line Tools).
pub const DEVELOPER_DIR_LINKS: &[&str] = &["/private/var/db/xcode_select_link", "/private/var/select/developer_dir"];
/// The developer folder when nothing was chosen and only the Command Line Tools are installed.
pub const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";

/// The Mac's compiler tools as real programs. `/usr/bin/cc`, `git`, `make` and friends are
/// small starters that look the real program up through `xcrun`, which keeps a cache in the
/// person's temp folder. Inside the walls that folder is closed, so every start searches again
/// (about 6 s each with Xcode, macOS CI Dec 14 2026) and prints "couldn't create cache file".
/// Naming the real folders and the SDK lets the tools start without that lookup; all of it lies
/// in folders the rules already grant read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DevTools {
    /// `DEVELOPER_DIR`.
    pub dir: PathBuf,
    /// The folders holding the real `cc`, `ld`, `git`, …: on PATH just before `/usr/bin`.
    pub bins: Vec<PathBuf>,
    /// `SDKROOT`, when the SDK is there.
    pub sdk: Option<PathBuf>,
}

/// [`DevTools`] of the developer folder `dir`; `None` when it holds no tools.
pub fn dev_tools(dir: &Path, is_dir: impl Fn(&Path) -> bool) -> Option<DevTools> {
    let bins: Vec<PathBuf> = ["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"].iter().map(|rel| dir.join(rel)).filter(|bin| is_dir(bin)).collect();
    if bins.is_empty() {
        return None;
    }
    let sdk = ["Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk", "SDKs/MacOSX.sdk"].iter().map(|rel| dir.join(rel)).find(|sdk| is_dir(sdk));
    Some(DevTools { dir: dir.to_path_buf(), bins, sdk })
}

/// `path` with `bins` just before `/usr/bin` (at the end when it has none): what the person put
/// ahead of the system's tools stays ahead, and only the `/usr/bin` starters are passed by.
pub fn path_with_dev_tools(path: &str, bins: &[PathBuf]) -> String {
    let mut parts: Vec<String> = path.split(':').filter(|part| !part.is_empty()).map(str::to_string).collect();
    let new: Vec<String> = bins.iter().map(|bin| bin.to_string_lossy().replace('\\', "/")).filter(|bin| !parts.contains(bin)).collect();
    let at = parts.iter().position(|part| part == "/usr/bin").unwrap_or(parts.len());
    parts.splice(at..at, new);
    parts.join(":")
}

/// The developer folder this Mac uses: `xcode-select`'s link, else the Command Line Tools.
#[allow(clippy::disallowed_methods)] // two link reads; callers are sync or in spawn_blocking
pub fn developer_dir() -> PathBuf {
    DEVELOPER_DIR_LINKS.iter().filter_map(|link| std::fs::read_link(link).ok()).find(|dir| dir.is_absolute()).unwrap_or_else(|| PathBuf::from(COMMAND_LINE_TOOLS))
}

/// macOS's fixed links spelled out: `/tmp`, `/var` and `/etc` are `/private/…`, and a rule on
/// one spelling does not cover the other.
pub(super) fn real(path: &Path) -> PathBuf {
    for link in ["tmp", "var", "etc"] {
        if let Ok(rest) = path.strip_prefix(Path::new("/").join(link)) {
            return Path::new("/private").join(link).join(rest);
        }
    }
    path.to_path_buf()
}

/// The socket folders to deny: those that are folders now (MXC refuses a profile whose path
/// runs through a dangling link, and the rules are rebuilt on every run).
fn socket_denies(home: &Path, is_dir: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let home_folders = HOME_SOCKET_FOLDERS.iter().map(|rel| home.join(rel));
    SOCKET_FOLDERS.iter().map(PathBuf::from).chain(home_folders).filter(|folder| is_dir(folder)).collect()
}

/// Drops every denied folder that holds a grant, in either spelling: the deny would close the
/// grant (a sandbox, a repo or a PATH folder under the temp folder). Called again once the git
/// grants are in (`walls::rules_in`).
pub fn keep_grants_open(policy: &mut Policy) {
    let grants: Vec<PathBuf> = policy.rw.iter().chain(&policy.ro).map(|g| real(g)).collect();
    policy.deny.retain(|deny| !grants.iter().any(|g| g.starts_with(real(deny))));
}

/// The sandbox folders its programs write: every `paths::SUBDIRS` entry but `logs`.
fn work_folders(sandbox: &Path) -> Vec<PathBuf> {
    paths::SUBDIRS.iter().filter(|sub| **sub != "logs").map(|sub| sandbox.join(sub)).collect()
}

/// Loopback from the spike answer: closed only if walled programs still reach each other
/// (then Ducky relays, S3.6); else open, with ingress allowed so Seatbelt lets
/// `localhost` through, and S2.5 guards Ducky's own server.
pub fn mac_loopback(walled_reach_each_other: bool) -> Loopback {
    if walled_reach_each_other {
        Loopback::Closed
    } else {
        Loopback::Open
    }
}

/// One sandbox's macOS rules. `toolchains` is S2.8's `toolchains()` list.
pub fn mac_rules(sandbox: &Path, home: &Path, toolchains: &[PathBuf], container: &str) -> Policy {
    mac_rules_with(sandbox, home, toolchains, container, |folder| folder.is_dir())
}

/// [`mac_rules`] with the look at the disk given: `is_dir` says which socket folders exist.
fn mac_rules_with(sandbox: &Path, home: &Path, toolchains: &[PathBuf], container: &str, is_dir: impl Fn(&Path) -> bool) -> Policy {
    let mut rw = work_folders(sandbox);
    // S3.11: the shared target only for a sandbox holding a checked worktree (build output is code).
    rw.push(paths::build_folder(sandbox));
    rw.push("/dev/null".into());
    let mut ro = vec![sandbox.join("logs"), paths::tools_root()];
    ro.extend(toolchains.iter().cloned());
    ro.extend(SYSTEM_RO.iter().chain(TOOLCHAINS_RO).map(PathBuf::from));
    ro.extend(HOME_TOOLCHAINS_RO.iter().map(|rel| home.join(rel)));
    let loopback = mac_loopback(WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED);
    let mut policy = Policy {
        v: POLICY_VERSION,
        container: container.into(),
        rw,
        ro,
        // Never a denied home: deny-all already closes every file that isn't granted. Only
        // the folders whose sockets the bare network allow would open.
        deny: socket_denies(home, is_dir),
        list: vec![],
        egress: true,
        // Seatbelt's ingress is all-or-nothing: allowing it for loopback also lets the local
        // network reach a server on 0.0.0.0 (S8.1 tells the person).
        lan: loopback == Loopback::Open,
        loopback,
        deny_ports: vec![],
        windows: false,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    };
    keep_grants_open(&mut policy);
    policy
}

/// MXC's `seatbelt` block: a pty for nested shells, no keychain, no windows.
pub fn seatbelt() -> Value {
    json!({ "nestedPty": true, "keychainAccess": false, "guiAccess": false })
}

/// Native walls need macOS 15+; `product_version` is `sw_vers -productVersion` ("15.1").
pub fn macos_supported(product_version: &str) -> Result<(), String> {
    match product_version.trim().split('.').next().and_then(|major| major.parse::<u32>().ok()) {
        Some(major) if major >= 15 => Ok(()),
        _ => Err(NEEDS_MACOS_15.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SBX: &str = "/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1";

    /// A Mac where every socket folder exists.
    fn rules() -> Policy {
        rules_at(SBX, &[PathBuf::from("/Users/p/.rustup/toolchains/stable")])
    }

    fn rules_at(sandbox: &str, toolchains: &[PathBuf]) -> Policy {
        mac_rules_with(Path::new(sandbox), Path::new("/Users/p"), toolchains, "ducky-sbx-c1", |_| true)
    }

    /// What MXC's deny closes: a socket at `path` is in a denied folder, in either spelling.
    fn socket_closed(p: &Policy, path: &str) -> bool {
        p.deny.iter().any(|deny| real(Path::new(path)).starts_with(real(deny)))
    }

    /// The profile MXC writes for `p` (its builder runs on every OS and reads no disk).
    fn profile(p: &Policy) -> String {
        use mxc_sdk::mxc_common::models::{ExecutionRequest, NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy};
        use mxc_sdk::seatbelt_common::profile_builder::{build_profile_with_proxy, ProfileInputs};
        let action = |allow: bool| if allow { NetworkAction::Allow } else { NetworkAction::Deny };
        let mut request = ExecutionRequest { script_code: "true".into(), ..Default::default() };
        request.policy.network_egress = Some(NetworkEgressPolicy { default: action(p.egress), ..Default::default() });
        request.policy.network_ingress = Some(NetworkIngressPolicy { default: action(p.lan), host_loopback: action(p.loopback == Loopback::Open) });
        let inputs = ProfileInputs { readonly_paths: texts(&p.ro), readwrite_paths: texts(&p.rw), denied_paths: texts(&p.deny), ..Default::default() };
        build_profile_with_proxy(&request, None, &inputs).expect("the profile builds")
    }

    /// Paths as a Mac spells them (a Windows test host joins with `\`).
    fn texts(paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect()
    }

    #[test]
    fn the_profile_allows_outbound_to_addresses_the_resolver_and_the_sandboxs_own_sockets_only() {
        let p = rules();
        let text = profile(&p);
        assert!(!text.lines().any(|l| l.trim() == "(allow network-outbound)"), "a bare allow covers every Unix socket on the Mac:\n{text}");
        // Every rule that allows outbound, by what it names.
        let allows: Vec<&str> = text.split("\n(").filter(|rule| rule.starts_with("allow ") && rule.lines().next().is_some_and(|head| head.contains("network-outbound"))).collect();
        let (mut addresses, mut resolver, mut own) = (0, 0, Vec::new());
        let writable = texts(&p.rw);
        for rule in &allows {
            let head = rule.lines().next().unwrap_or_default();
            if head == "allow network-outbound (remote ip \"*:*\"))" {
                addresses += 1;
            } else if head == "allow network-outbound (literal \"/private/var/run/mDNSResponder\"))" {
                resolver += 1;
            } else {
                // A read-write grant's own rule: every path it names is one of the sandbox's.
                assert_eq!(head, "allow file-read* file-write* network-bind network-outbound", "an outbound allow nobody named:\n({rule}");
                let named: Vec<&str> = rule.lines().filter_map(|l| l.trim().strip_prefix("(subpath \"")).filter_map(|l| l.split('"').next()).collect();
                assert!(!named.is_empty() && named.iter().all(|path| writable.iter().any(|w| w == path)), "outbound allowed outside the sandbox's grants:\n({rule}");
                own.extend(named);
            }
        }
        assert_eq!((addresses, resolver), (1, 1), "network addresses once, the resolver's socket once:\n{text}");
        assert!(own.contains(&format!("{SBX}/work").as_str()) && own.contains(&format!("{SBX}/temp").as_str()), "the sandbox's own sockets: {own:?}");
        // The second layer is in the profile too, after every allow.
        let deny = text.rfind("(deny file-read* file-read-metadata file-write* network-bind network-outbound").expect("the folder denies");
        assert!(text[deny..].contains("(subpath \"/private/tmp\")") && deny > text.rfind("(allow network-outbound").unwrap());
        // No internet: no outbound allow at all but the sandbox's own sockets.
        let offline = profile(&Policy { egress: false, lan: false, loopback: Loopback::Closed, ..p });
        assert!(!offline.contains("(allow network-outbound"), "{offline}");
    }

    #[test]
    fn sockets_made_outside_are_in_denied_folders() {
        let p = rules();
        // E9's socket, the launchd ssh agent, tmux, an editor's IPC, the engines' API sockets.
        for socket in [
            "/tmp/dwl-1-e09.sock",
            "/private/tmp/com.apple.launchd.x/Listeners",
            "/private/tmp/tmux-501/default",
            "/var/tmp/x.sock",
            "/var/folders/ab/cd/T/vscode-ipc-1.sock",
            "/private/var/folders/ab/cd/T/podman/podman-machine-default-api.sock",
            "/Users/p/.docker/run/docker.sock",
            "/Users/p/.colima/default/docker.sock",
            "/Users/p/.gnupg/S.gpg-agent",
            "/Users/p/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock",
            "/Users/p/Library/Containers/com.docker.docker/Data/docker.raw.sock",
        ] {
            assert!(socket_closed(&p, socket), "{socket} can be connected to");
        }
        // The resolver's socket stays reachable: without it no name lookup works (C8).
        assert!(!socket_closed(&p, "/private/var/run/mDNSResponder"));
        assert!(!socket_closed(&p, "/var/run/mDNSResponder"));
    }

    #[test]
    fn the_sandboxs_own_sockets_stay_open_and_no_deny_closes_a_grant() {
        let p = rules();
        assert!(!socket_closed(&p, &format!("{SBX}/temp/ipc.sock")));
        assert!(!socket_closed(&p, &format!("{SBX}/work/node_modules/.cache/pipe")));
        for grant in p.rw.iter().chain(&p.ro) {
            assert!(!p.deny.iter().any(|deny| real(grant).starts_with(real(deny))), "{grant:?} is under a denied folder");
        }
        // The sandbox, a home and its parents are never denied.
        for open in [SBX, "/Users/p", "/Users", "/private", "/private/var", "/"] {
            assert!(!p.deny.contains(&PathBuf::from(open)), "{open} is denied");
        }
    }

    #[test]
    fn a_grant_spelled_through_the_var_link_keeps_its_folder_open() {
        // A sandbox under the temp folder (the live tests' data root), spelled `/var/…`:
        // the deny on `/private/var/folders` would close it, so that deny alone is dropped.
        let p = rules_at("/var/folders/ab/cd/T/ducky-walls-live/c1", &[]);
        assert!(!p.deny.contains(&PathBuf::from("/private/var/folders")));
        assert!(p.deny.contains(&PathBuf::from("/private/tmp")) && p.deny.contains(&PathBuf::from("/Users/p/.docker/run")));
        // A PATH folder there (fnm's shims) does the same; one under a home socket folder too.
        let fnm = rules_at(SBX, &[PathBuf::from("/private/var/folders/ab/cd/T/fnm_multishells/1/bin")]);
        assert!(!fnm.deny.contains(&PathBuf::from("/private/var/folders")));
        let lima = rules_at(SBX, &[PathBuf::from("/Users/p/.lima/bin")]);
        assert!(!lima.deny.contains(&PathBuf::from("/Users/p/.lima")) && lima.deny.contains(&PathBuf::from("/Users/p/.colima")));
        // A git grant added later (`walls::rules_in`) is kept open the same way.
        let mut git = rules();
        git.rw.push("/tmp/repo/.git".into());
        keep_grants_open(&mut git);
        assert!(!git.deny.contains(&PathBuf::from("/private/tmp")));
        assert_eq!(real(Path::new("/tmp")), PathBuf::from("/private/tmp"));
        assert_eq!(real(Path::new("/etc/hosts")), PathBuf::from("/private/etc/hosts"));
        assert_eq!(real(Path::new("/tmpfoo/x")), PathBuf::from("/tmpfoo/x"), "a name that only starts like the link");
    }

    #[test]
    fn only_socket_folders_that_exist_are_denied() {
        // A missing folder, or a link to nowhere, is left out: MXC refuses such a path.
        let home = Path::new("/Users/p");
        let p = mac_rules_with(Path::new(SBX), home, &[], "c", |folder| folder == Path::new("/private/tmp") || folder == home.join(".gnupg"));
        assert_eq!(p.deny, [PathBuf::from("/private/tmp"), home.join(".gnupg")]);
        assert!(mac_rules_with(Path::new(SBX), home, &[], "c", |_| false).deny.is_empty());
    }

    #[test]
    fn mac_rules_grant_the_work_folders_and_deny_no_home() {
        let p = rules();
        let sbx = Path::new(SBX);
        for sub in ["work", "downloads", "home", "appdata/Local", "appdata/Roaming", "temp"] {
            assert!(p.rw.contains(&sbx.join(sub)), "{sub} not writable");
        }
        assert!(!p.rw.contains(&sbx.join("logs")));
        for ro in [sbx.join("logs"), paths::tools_root(), "/Users/p/.rustup/toolchains/stable".into()] {
            assert!(p.ro.contains(&ro), "{ro:?} not readable");
        }
        let home = Path::new("/Users/p");
        assert!(p.deny.iter().all(|deny| !home.starts_with(deny) && !sbx.starts_with(deny)), "the home or the sandbox is denied");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !home.starts_with(g)), "home or a parent of it is granted");
        assert!(p.rw.iter().chain(&p.ro).all(|g| !g.starts_with(home.join(".ssh"))));
        assert!(!p.ro.contains(&home.join(".cargo")));
        assert_eq!(p.check_version(), Ok(()));
    }

    #[test]
    fn a_mac_sandbox_without_a_worktree_gets_its_own_build_folder() {
        let p = rules();
        let sbx = Path::new("/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1");
        assert!(p.rw.contains(&sbx.join("temp").join("cargo-target")));
        assert!(!p.rw.contains(&paths::cargo_target_root()));
        assert!(!p.ro.contains(&paths::cargo_target_root()));
    }

    #[test]
    fn the_keychain_and_gui_stay_closed_on_macos() {
        assert_eq!(seatbelt(), json!({ "nestedPty": true, "keychainAccess": false, "guiAccess": false }));
        let p = rules();
        assert!(!p.windows);
        assert!(p.rw.iter().chain(&p.ro).all(|g| !g.ends_with("Library/Keychains")));
    }

    #[test]
    fn https_tools_are_pointed_at_the_public_ca_file_and_a_set_value_is_kept() {
        // The file is under a folder the rules already grant: nothing is opened for it.
        let p = rules();
        assert!(p.ro.iter().any(|g| Path::new(CA_FILE).starts_with(g)), "{CA_FILE} is not readable inside the walls");
        assert_eq!(real(Path::new("/etc/ssl/cert.pem")), PathBuf::from(CA_FILE));
        let all = ca_env(|_| false, true);
        assert_eq!(all.iter().map(|(name, _)| *name).collect::<Vec<_>>(), CA_VARS);
        assert!(all.iter().all(|(_, file)| *file == CA_FILE));
        for name in ["SSL_CERT_FILE", "CURL_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "PIP_CERT"] {
            assert!(CA_VARS.contains(&name), "{name}");
        }
        // The person's own bundle (a company proxy's) stays; the others are still set.
        let kept = ca_env(|name| name == "SSL_CERT_FILE", true);
        assert!(!kept.iter().any(|(name, _)| *name == "SSL_CERT_FILE") && kept.len() == CA_VARS.len() - 1);
        assert!(ca_env(|_| false, false).is_empty(), "no file on this Mac: no variable names it");
    }

    #[test]
    fn a_failed_certificate_check_on_a_mac_names_the_fix() {
        // The texts of macOS CI, Dec 14 2026: pip (through the trust service) and curl.
        let pip = "Could not fetch URL https://pypi.org/simple/requests/: There was a problem confirming the ssl certificate: ('OSStatus -26276',) - skipping";
        let curl = "curl: (60) SSL certificate problem: unable to get local issuer certificate";
        for said in [pip, curl, "ssl.SSLCertVerificationError: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed"] {
            assert_eq!(trust_hint(true, said), TRUST_HINT, "{said}");
            assert_eq!(trust_hint(false, said), "", "only a Mac's walls close the trust service");
        }
        assert_eq!(trust_hint(true, "requests-ok 2.32.0"), "");
        assert_eq!(trust_hint(true, ""), "");
        assert!(TRUST_HINT.contains("/etc/ssl/cert.pem") && TRUST_HINT.contains("--use-deprecated=legacy-certs"));
        // The hint opens nothing: the keychain stays closed.
        assert_eq!(seatbelt()["keychainAccess"], false);
    }

    #[test]
    fn the_compiler_tools_are_named_as_real_programs_before_the_usr_bin_starters() {
        let xcode = Path::new("/Applications/Xcode.app/Contents/Developer");
        let all = |_: &Path| true;
        let tools = dev_tools(xcode, all).expect("Xcode");
        assert_eq!(tools.dir, xcode);
        assert_eq!(tools.bins, [xcode.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"), xcode.join("usr/bin")]);
        assert_eq!(tools.sdk, Some(xcode.join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk")));
        // The Command Line Tools alone: one folder, their own SDK.
        let clt = Path::new(COMMAND_LINE_TOOLS);
        let only_clt = |x: &Path| x == clt.join("usr/bin") || x == clt.join("SDKs/MacOSX.sdk");
        let tools = dev_tools(clt, only_clt).expect("the Command Line Tools");
        assert_eq!((tools.bins, tools.sdk), (vec![clt.join("usr/bin")], Some(clt.join("SDKs/MacOSX.sdk"))));
        assert_eq!(dev_tools(clt, |_| false), None, "no developer tools on this Mac: nothing is named");
        // Every folder named lies under a folder the rules already grant read-only.
        let p = rules();
        for dir in [xcode.join("usr/bin"), clt.join("usr/bin"), clt.join("SDKs/MacOSX.sdk")] {
            assert!(p.ro.iter().any(|g| dir.starts_with(g)), "{dir:?} is not readable inside the walls");
        }
        // On PATH: after what the person put first (Homebrew), before the starters.
        let bins = [PathBuf::from("/X/tc/usr/bin"), PathBuf::from("/X/usr/bin")];
        assert_eq!(path_with_dev_tools("/opt/homebrew/bin:/usr/bin:/bin", &bins), "/opt/homebrew/bin:/X/tc/usr/bin:/X/usr/bin:/usr/bin:/bin");
        assert_eq!(path_with_dev_tools("/opt/homebrew/bin", &bins), "/opt/homebrew/bin:/X/tc/usr/bin:/X/usr/bin", "no /usr/bin: at the end");
        assert_eq!(path_with_dev_tools("/X/usr/bin:/usr/bin", &bins), "/X/usr/bin:/X/tc/usr/bin:/usr/bin", "a folder already there is not named twice");
        assert_eq!(path_with_dev_tools("", &[]), "");
    }

    #[test]
    fn mac_loopback_follows_the_spike_answer() {
        assert_eq!(mac_loopback(true), Loopback::Closed);
        assert_eq!(mac_loopback(false), Loopback::Open);
        let p = rules();
        assert_eq!(p.loopback, mac_loopback(WALLED_REACH_EACH_OTHER_WITH_LOOPBACK_CLOSED));
        // Open loopback means ingress is allowed, and that ingress includes the LAN.
        assert_eq!(p.lan, p.loopback == Loopback::Open);
    }

    #[test]
    fn below_macos_15_the_reason_names_the_version() {
        for old in ["14.7.1", "13.0", "", "garbage"] {
            assert_eq!(macos_supported(old), Err(NEEDS_MACOS_15.to_string()));
        }
        for ok in ["15.0", "15.2.1", "26.1"] {
            assert_eq!(macos_supported(ok), Ok(()));
        }
    }
}
