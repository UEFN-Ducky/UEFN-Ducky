//! Portable runtimes for sandboxes (`backend/sandbox/runtimes.py`): Node, uv (and Python
//! through it), Git, plus the engines adapter modules pin (WSL, Lima, Compose, cluster).
//! Each [`Manifest`] is one pinned build for one OS and CPU, checked against its publisher's
//! SHA-256 before it is unpacked into the one shared folder (`tools/sandbox`) every sandbox's
//! PATH includes. A failed setup or update never touches the engine already in use.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::{fetch, paths};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    Macos,
    Linux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X64,
    Arm64,
}

/// How the pinned download becomes a folder: `setup_zip`, `setup_tar` or `setup_file`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Zip,
    /// Any tar the OS `tar` reads (.tar, .tar.gz, .tar.xz).
    Tar,
    /// One file, saved as `check` inside the folder.
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub os: Os,
    pub arch: Arch,
}

impl Target {
    /// This PC, or None on an OS or CPU no manifest can serve.
    pub fn current() -> Option<Target> {
        let os = if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Macos
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            return None;
        };
        let arch = if cfg!(target_arch = "x86_64") {
            Arch::X64
        } else if cfg!(target_arch = "aarch64") {
            Arch::Arm64
        } else {
            return None;
        };
        Some(Target { os, arch })
    }
}

/// One pinned build of a runtime for one OS and CPU.
#[derive(Debug)]
pub struct Manifest {
    pub name: &'static str,
    pub version: &'static str,
    pub os: Os,
    pub arch: Arch,
    pub kind: Kind,
    pub url: &'static str,
    pub sha256: &'static str,
    /// Versioned folder under `tools/sandbox`, `<name>-<version>`: an update lands beside the
    /// active one, so a failed update leaves it selected.
    pub folder: &'static str,
    /// The one top folder to lift out of an archive ("" for none).
    pub strip: &'static str,
    /// The file that proves the folder is ready, relative to it.
    pub check: &'static str,
}

/// Hashes read 2026-12-16 from each publisher: Node's `SHASUMS256.txt`, uv's `<asset>.sha256`,
/// Git for Windows' release notes (the arm64 zip also hashed after download).
pub const PORTABLE: [Manifest; 6] = [
    Manifest {
        name: "node",
        version: "24.21.0",
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::Zip,
        url: "https://nodejs.org/dist/v24.21.0/node-v24.21.0-win-x64.zip",
        sha256: "158f7685b44de51f6c0df1d153526cbcd3e1bc739a8dfc607721cef75de9e541",
        folder: "node-24.21.0",
        strip: "node-v24.21.0-win-x64",
        check: "node.exe",
    },
    Manifest {
        name: "node",
        version: "24.21.0",
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::Zip,
        url: "https://nodejs.org/dist/v24.21.0/node-v24.21.0-win-arm64.zip",
        sha256: "8779b1bde1d39f8d420e3b57aa657b39891af434d3de44a919044cec06785921",
        folder: "node-24.21.0",
        strip: "node-v24.21.0-win-arm64",
        check: "node.exe",
    },
    Manifest {
        name: "uv",
        version: "0.12.23",
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::Zip,
        url: "https://github.com/astral-sh/uv/releases/download/0.12.23/uv-x86_64-pc-windows-msvc.zip",
        sha256: "75d05de6762778c31ee183398de7dd15093fad0ed90b1f236d8205ea5ec00c90",
        folder: "uv-0.12.23",
        strip: "",
        check: "uv.exe",
    },
    Manifest {
        name: "uv",
        version: "0.12.23",
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::Zip,
        url: "https://github.com/astral-sh/uv/releases/download/0.12.23/uv-aarch64-pc-windows-msvc.zip",
        sha256: "13294e232ececbe709c06b74e6ced06f2a225ea5591476685362f22be56a50d5",
        folder: "uv-0.12.23",
        strip: "",
        check: "uv.exe",
    },
    Manifest {
        name: "git",
        version: "2.56.0.2",
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::Zip,
        url: "https://github.com/git-for-windows/git/releases/download/v2.56.0.windows.2/MinGit-2.56.0.2-64-bit.zip",
        sha256: "da35e72aa21c005a5a0d298cfbae110bc1609a815730ea0dde84b01a1b3cd3be",
        folder: "git-2.56.0.2",
        strip: "",
        check: "cmd/git.exe",
    },
    Manifest {
        name: "git",
        version: "2.56.0.2",
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::Zip,
        url: "https://github.com/git-for-windows/git/releases/download/v2.56.0.windows.2/MinGit-2.56.0.2-arm64.zip",
        sha256: "38b33dc6024026e3315cf88ab2cfea65205bbd7bb3a8e824bd21c8ad4fe609a7",
        folder: "git-2.56.0.2",
        strip: "",
        check: "cmd/git.exe",
    },
];

/// The single integration point: `(folder under tools_root, manifests)` per adapter module
/// ("" = the shared folder every sandbox's PATH includes). Each adapter owns its
/// `pub const MANIFESTS` and gets one line here, nothing else. A name lives in one row only.
const ADAPTERS: &[(&str, &[Manifest])] = &[
    ("", &super::wsl::MANIFESTS),
    ("", &super::vm::macos::MANIFESTS),
    ("compose", &super::vm::compose::MANIFESTS),
    ("k8s", &super::vm::kind::TOOLS),
    ("sh", &SH),
    ("", &RUSTUP_INIT),
    ("", &LLVM_MINGW),
];

/// busybox-w32's `sh`, the POSIX shell of a walled Windows sandbox: Git Bash's msys2 runtime
/// dies at start inside the walls, busybox-w32 passed 7 of 7 console checks there. Windows
/// only (macOS and Linux have their own shells), downloaded on first use by
/// `setup_pinned("sh")`. Unicode builds made by Ducky (`.github/workflows/sandbox-sh.yml`) from
/// rmyorston/busybox-w32 at `5f09fb446adf81d005f0aad9dc47eca19ac3b74c` (FRP-6354) and served
/// from the Store's public files, the only source; hashed 2026-12-14. The folder is not the
/// publisher build's `sh-1.39.0`, so a PC that holds that file downloads this one.
pub const SH: [Manifest; 2] = [
    Manifest {
        name: "sh",
        version: "1.39.0",
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::File,
        url: "https://uefnducky.org/api/v1/files/01a27516-3040-7043-aaa2-6aaf674543bb/content",
        sha256: "addc086410fd451a3cc2223df5b45215bdbee2637775867246bd2511e5ec4343",
        folder: SH_FOLDER,
        strip: "",
        check: "busybox64.exe",
    },
    Manifest {
        name: "sh",
        version: "1.39.0",
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::File,
        url: "https://uefnducky.org/api/v1/files/01a27516-3657-7eb2-86da-d5aab4ee36d1/content",
        sha256: "2a25c9ae2c9e557c296e3fb90a967ad88eaebde14d6c4b95f605da0f48ff5619",
        folder: SH_FOLDER,
        strip: "",
        check: "busybox64.exe",
    },
];
const SH_FOLDER: &str = "sh-1.39.0-ducky1";
/// Ducky's own copies, tried before a manifest's own `url`: `(that url, the copy's url)`.
/// Empty: the walled `sh` is Ducky's own build and the Store is its only source, so there is
/// no publisher link to mirror. A copy is a file in the Store's public storage, served at
/// `https://uefnducky.org/api/v1/files/<id>/content`. Every source is checked against the
/// manifest's one pinned SHA-256: a copy can never serve other bytes.
const STORE_FIRST: &[(&str, &str)] = &[];

/// Where `spec`'s download is tried, in order: Ducky's own copies from `table`, then its `url`.
fn sources_in(table: &[(&'static str, &'static str)], spec: &Manifest) -> Vec<&'static str> {
    table.iter().filter(|(of, _)| *of == spec.url).map(|(_, copy)| *copy).chain([spec.url]).collect()
}

/// `download` from the first of `sources` whose bytes hash to `sha256`. A source that fails,
/// or answers other bytes, is left and the next tried; when none is left the error names each
/// source and what it said. One source: `fetch`'s own answer, as before.
async fn fetch_first<F, Fut>(sources: &[&str], download: &Path, sha256: &str, fetch: F) -> Result<Value, String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    if let [only] = sources {
        return fetch(only.to_string()).await;
    }
    let mut failed = Vec::new();
    for url in sources {
        let said = match fetch(url.to_string()).await {
            Ok(got) => {
                let at = download.to_path_buf();
                match tokio::task::spawn_blocking(move || sha256_of(&at)).await.ok().flatten() {
                    Some(have) if have.eq_ignore_ascii_case(sha256) => return Ok(got),
                    have => format!("its SHA-256 is {}, not the pinned {sha256}", have.unwrap_or_else(|| "unreadable".into())),
                }
            }
            Err(error) => error,
        };
        let _ = tokio::fs::remove_file(download).await;
        let said = said.strip_prefix(&format!("{url}: ")).unwrap_or(&said);
        failed.push(format!("{url}: {said}"));
    }
    Err(format!("no source gave the pinned file ({})", failed.join("; ")))
}

/// For the app's third-party notices: busybox-w32's licence and the source of this exact build.
pub const SH_LICENSE: &str = "GPL-2.0-only";
pub const SH_SOURCE: &str = "https://uefnducky.org/api/v1/files/01a27516-3cb7-7843-977c-60440e4da6c1/content";

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn sha256_of(file: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(file).ok()?, &mut hasher).ok()?;
    Some(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The pinned shell for `target` under `base`, only when its bytes still hash to the pin.
fn walled_sh_in(list: &[Manifest], base: &Path, target: Option<Target>) -> Option<PathBuf> {
    let target = target?;
    let spec = list.iter().find(|spec| spec.os == target.os && spec.arch == target.arch)?;
    let exe = base.join(spec.folder).join(spec.check);
    (sha256_of(&exe)?.eq_ignore_ascii_case(spec.sha256)).then_some(exe)
}

/// The installed, hash-checked busybox-w32 for this CPU, or None. Never downloads (that is
/// `setup_pinned("sh")`) and never looks on PATH. Only run it inside the walls. Call from
/// `spawn_blocking`.
pub fn walled_sh() -> Option<PathBuf> {
    let (base, list) = group_of("sh")?;
    walled_sh_in(list, &base, Target::current())
}

/// rustup's installer, gnu-style host builds: the walls have no Visual Studio linker, so the
/// toolchain is one that brings its own (x64: gnu; arm64: gnullvm, the gnu-style arm64 host).
/// Hashes read from the published `rustup-init.exe.sha256` (x64 2026-12-13, arm64 2026-12-16).
pub const RUSTUP_INIT: [Manifest; 2] = [
    Manifest {
        name: "rustup-init",
        version: "1.29.3",
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::File,
        url: "https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-pc-windows-gnu/rustup-init.exe",
        sha256: "f6289656ce42e1099f3cbc6f10ef6321dfde54773faf599dd36fd3b1f07d9103",
        folder: "rustup-init-1.29.3",
        strip: "",
        check: "rustup-init.exe",
    },
    Manifest {
        name: "rustup-init",
        version: "1.29.3",
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::File,
        url: "https://static.rust-lang.org/rustup/archive/1.29.3/aarch64-pc-windows-gnullvm/rustup-init.exe",
        sha256: "6055a192e5e47e50d354f41d236163e463b1cd858e55dc86380c5090a47e4d19",
        folder: "rustup-init-1.29.3",
        strip: "",
        check: "rustup-init.exe",
    },
];

/// The arm64 toolchain's linker. `aarch64-pc-windows-gnullvm` links with
/// `aarch64-w64-mingw32-clang`, which rustup does not ship (S9.9 CI r13 ARM64 c04: "linker
/// `aarch64-w64-mingw32-clang` not found"); msvc instead would need Visual Studio's link.exe,
/// which a walled sandbox doesn't have. llvm-mingw brings clang, lld and the mingw-w64 libraries
/// in one zip. Hash read 2026-12-17 from the GitHub release's asset digest and checked after
/// download.
pub const LLVM_MINGW: [Manifest; 1] = [Manifest {
    name: "llvm-mingw",
    version: "20261215",
    os: Os::Windows,
    arch: Arch::Arm64,
    kind: Kind::Zip,
    url: "https://github.com/mstorsjo/llvm-mingw/releases/download/20261215/llvm-mingw-20261215-ucrt-aarch64.zip",
    sha256: "229e7ee3a76c1a8a1814691508bbd1671976262f7b63b9c260aeac3bad047bc6",
    folder: "llvm-mingw-20261215",
    strip: "llvm-mingw-20261215-ucrt-aarch64",
    check: "bin/aarch64-w64-mingw32-clang.exe",
}];

/// The linker download `arch`'s toolchain needs beside rustup's own files, if any.
pub fn rust_linker(arch: Arch) -> Option<&'static str> {
    (arch == Arch::Arm64).then_some(LLVM_MINGW[0].name)
}

/// The host rustup installs for `arch` (the [`RUSTUP_INIT`] build's own).
pub fn rust_host(arch: Arch) -> &'static str {
    match arch {
        Arch::X64 => "x86_64-pc-windows-gnu",
        Arch::Arm64 => "aarch64-pc-windows-gnullvm",
    }
}

/// The toolchain installed for `arch`, as its folder under `rustup/toolchains` is named.
pub fn rust_toolchain(arch: Arch) -> &'static str {
    match arch {
        Arch::X64 => "stable-x86_64-pc-windows-gnu",
        Arch::Arm64 => "stable-aarch64-pc-windows-gnullvm",
    }
}

/// This PC's CPU (x64 where it can't be told: the only other build).
pub fn this_arch() -> Arch {
    Target::current().map_or(Arch::X64, |target| target.arch)
}
/// rustup's proxies: one exe that acts as whichever tool its file name says.
const RUST_PROXIES: [&str; 3] = ["cargo.exe", "rustc.exe", "rustup.exe"];

/// `<tools_root>\rustup`: the `RUSTUP_HOME` every walled sandbox gets.
pub fn rustup_home(root: &Path) -> PathBuf {
    root.join("rustup")
}

/// `<tools_root>\cargo-bin`: `cargo.exe`, `rustc.exe`, `rustup.exe`, for PATH.
pub fn cargo_bin(root: &Path) -> PathBuf {
    root.join("cargo-bin")
}

/// One program to run: what, its arguments and the variables it gets on top of Ducky's own.
#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, PathBuf)>,
}

/// rustup-init installing into `staged` (`rustup` and `cargo` inside it), never the profile:
/// no PATH or registry change, no `~/.rustup` or `~/.cargo`. None off Windows: macOS and Linux
/// keep the PC's own toolchain, as before.
pub fn rust_install(os: Os, arch: Arch, init: &Path, staged: &Path) -> Option<Invocation> {
    (os == Os::Windows).then(|| Invocation {
        program: init.to_path_buf(),
        args: ["-y", "--no-modify-path", "--profile", "minimal", "--default-host", rust_host(arch), "--default-toolchain", rust_toolchain(arch)].map(String::from).to_vec(),
        env: vec![("RUSTUP_HOME".into(), staged.join("rustup")), ("CARGO_HOME".into(), staged.join("cargo"))],
    })
}

/// `cargo-bin` when the toolchain and all three proxies are in place under `root`.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn rust_ready_in(root: &Path) -> Option<PathBuf> {
    let bins = cargo_bin(root);
    let toolchain = rustup_home(root).join("toolchains").join(rust_toolchain(this_arch())).join("bin").join("rustc.exe");
    (toolchain.is_file() && RUST_PROXIES.iter().all(|proxy| bins.join(proxy).is_file())).then_some(bins)
}

/// After rustup-init filled `staged`: the proxies go to `cargo-bin` (three copies of
/// `rustup.exe`) and the toolchain to `rustup`, each through `.part`/`.old`.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn finish_rust(root: &Path, staged: &Path) -> Result<PathBuf, String> {
    let toolchain = staged.join("rustup").join("toolchains").join(rust_toolchain(this_arch())).join("bin").join("rustc.exe");
    let proxy = staged.join("cargo").join("bin").join("rustup.exe");
    if !toolchain.is_file() || !proxy.is_file() {
        return Err(format!("rustup-init finished without {}", rust_toolchain(this_arch())));
    }
    let bins = beside(&cargo_bin(root), ".part");
    let _ = std::fs::remove_dir_all(&bins);
    std::fs::create_dir_all(&bins).map_err(|error| error.to_string())?;
    let copied = RUST_PROXIES.iter().try_for_each(|name| std::fs::copy(&proxy, bins.join(name)).map(|_| ()).map_err(|error| error.to_string()));
    let done = copied.and_then(|()| swap_in(&staged.join("rustup"), &rustup_home(root))).and_then(|()| swap_in(&bins, &cargo_bin(root)));
    let _ = std::fs::remove_dir_all(&bins);
    done.map(|()| cargo_bin(root))
}

/// Run `command` hidden for at most `secs`; its last 800 characters of output when it fails.
async fn run_quiet(mut command: tokio::process::Command, secs: u64, what: &str) -> Result<(), String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let said = match tokio::time::timeout(Duration::from_secs(secs), command.output()).await {
        Ok(Ok(out)) if out.status.success() => return Ok(()),
        Ok(Ok(out)) => {
            let (err, out) = (String::from_utf8_lossy(&out.stderr).into_owned(), String::from_utf8_lossy(&out.stdout).into_owned());
            if !err.is_empty() { err } else if !out.is_empty() { out } else { format!("{what} failed") }
        }
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("{what} took longer than {secs} s"),
    };
    let said = said.trim();
    Err(said.chars().skip(said.chars().count().saturating_sub(800)).collect())
}

static RUST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Rust for walled Windows sandboxes, on first ask (about 1 GB, never at start-up), and on
/// arm64 the linker its toolchain calls ([`rust_linker`]).
async fn setup_rust() -> Value {
    let rust = setup_rust_toolchain().await;
    let Some(linker) = rust_linker(this_arch()).filter(|_| rust["ok"] == true) else { return rust };
    let linked = setup_pinned(linker).await;
    if linked["ok"] != true {
        return linked;
    }
    rust
}

async fn setup_rust_toolchain() -> Value {
    if !cfg!(windows) {
        return json!({"ok": false, "error": "Ducky sets up Rust for Windows sandboxes only; macOS and Linux use the PC's own toolchain."});
    }
    let _held = RUST_LOCK.lock().await;
    let root = paths::tools_root();
    let probe = root.clone();
    if let Some(bins) = tokio::task::spawn_blocking(move || rust_ready_in(&probe)).await.ok().flatten() {
        return json!({"ok": true, "runtime": "rust", "path": bins.to_string_lossy(), "version": rust_toolchain(this_arch()), "already": true});
    }
    let init = setup_pinned("rustup-init").await;
    if init["ok"] != true {
        return init;
    }
    let init_exe = Path::new(init["path"].as_str().unwrap_or_default()).join(RUSTUP_INIT[0].check);
    let staged = root.join("rust.part");
    let _ = tokio::fs::remove_dir_all(&staged).await;
    let Some(plan) = rust_install(Os::Windows, this_arch(), &init_exe, &staged) else {
        return json!({"ok": false, "error": "no Rust install for this OS"});
    };
    let mut command = tokio::process::Command::new(&plan.program);
    command.args(&plan.args).env_remove("RUSTUP_TOOLCHAIN");
    for (key, value) in &plan.env {
        command.env(key, value);
    }
    let ran = run_quiet(command, 1800, "rustup-init").await;
    let done = match ran {
        Ok(()) => {
            let (at, from) = (root.clone(), staged.clone());
            tokio::task::spawn_blocking(move || finish_rust(&at, &from)).await.map_err(|error| error.to_string()).and_then(|done| done)
        }
        Err(error) => Err(error),
    };
    let _ = tokio::fs::remove_dir_all(&staged).await;
    match done {
        Ok(bins) => json!({"ok": true, "runtime": "rust", "path": bins.to_string_lossy(), "version": rust_toolchain(this_arch())}),
        Err(error) => json!({"ok": false, "error": format!("Setting up rust failed: {error}")}),
    }
}

pub const PYTHON_VERSION: &str = "3.12";
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn groups() -> impl Iterator<Item = (&'static str, &'static [Manifest])> {
    std::iter::once(("", &PORTABLE[..])).chain(ADAPTERS.iter().copied())
}

fn under_root(under: &str) -> PathBuf {
    let root = paths::tools_root();
    if under.is_empty() { root } else { root.join(under) }
}

/// Every pinned manifest, portable runtimes first.
pub fn manifests() -> impl Iterator<Item = &'static Manifest> {
    groups().flat_map(|(_, list)| list.iter())
}

/// The folder `name`'s builds install under and its registered builds, or None.
pub fn group_of(name: &str) -> Option<(PathBuf, &'static [Manifest])> {
    groups().find(|(_, list)| list.iter().any(|spec| spec.name == name)).map(|(under, list)| (under_root(under), list))
}

/// What [`select`] decided for one runtime on this PC.
#[derive(Debug)]
pub enum Selection<'a> {
    /// The pinned build is ready at this folder.
    Installed(&'a Manifest, PathBuf),
    /// Nothing ready yet.
    Setup(&'a Manifest),
    /// An older build is active at `from`; it stays active until `to` is fully in place.
    Update { from: PathBuf, to: &'a Manifest },
}

/// A real pin: 64 hex characters over HTTPS. Anything else is an unverified download.
fn pinned(spec: &Manifest) -> bool {
    spec.url.starts_with("https://") && spec.sha256.len() == 64 && spec.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn label<T: std::fmt::Debug>(value: T) -> String {
    format!("{value:?}").to_lowercase()
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn ready(folder: &Path, check: &str) -> bool {
    folder.join(check).is_file()
}

/// The folder in use for `spec`'s runtime: its pinned build when ready, else the newest
/// older `<name>-*` build that is. `named` are all builds of that name: another platform's
/// pinned folder is never taken for an older build. Call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn active(spec: &Manifest, named: &[&Manifest], base: &Path) -> Option<PathBuf> {
    let pinned_at = base.join(spec.folder);
    if ready(&pinned_at, spec.check) {
        return Some(pinned_at);
    }
    let prefix = format!("{}-", spec.name);
    let mut older: Vec<PathBuf> = std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(&prefix)
                && !name.ends_with(".part")
                && !name.ends_with(".old")
                && !named.iter().any(|other| other.folder != spec.folder && other.folder == name)
        })
        .map(|entry| entry.path())
        .filter(|folder| ready(folder, spec.check))
        .collect();
    // ponytail: name order, so node-9 beats node-24; compare parsed versions if two old builds ever coexist
    older.sort();
    older.pop()
}

/// Pick `name`'s manifest for `target` from `list` and say what to do with it under `base`.
/// Refuses an unknown runtime, a missing OS or CPU build and an unpinned download.
pub fn select_in<'a>(list: impl IntoIterator<Item = &'a Manifest>, name: &str, target: Option<Target>, base: &Path) -> Result<Selection<'a>, String> {
    let named: Vec<&Manifest> = list.into_iter().filter(|spec| spec.name == name).collect();
    if named.is_empty() {
        return Err(format!("unknown runtime: {name}"));
    }
    let Some(target) = target else {
        return Err(format!("{name} is not built for this PC's OS or CPU"));
    };
    let for_os: Vec<&Manifest> = named.iter().copied().filter(|spec| spec.os == target.os).collect();
    if for_os.is_empty() {
        return Err(format!("{name} has no build for {}", label(target.os)));
    }
    let Some(spec) = for_os.into_iter().find(|spec| spec.arch == target.arch) else {
        return Err(format!("{name} has no {} build for {}", label(target.arch), label(target.os)));
    };
    if !pinned(spec) {
        return Err(format!("{name} {} has no pinned HTTPS download and SHA-256; refusing an unverified download", spec.version));
    }
    let pinned_at = base.join(spec.folder);
    Ok(match active(spec, &named, base) {
        Some(folder) if folder == pinned_at => Selection::Installed(spec, folder),
        Some(from) => Selection::Update { from, to: spec },
        None => Selection::Setup(spec),
    })
}

/// [`select_in`] over every manifest for this PC. Call from `spawn_blocking`.
pub fn select(name: &str) -> Result<Selection<'static>, String> {
    let Some((base, list)) = group_of(name) else {
        return Err(format!("unknown runtime: {name}"));
    };
    select_in(list, name, Target::current(), &base)
}

/// The newest uv-installed Python, or "". Call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn python_exe() -> String {
    let mut found: Vec<PathBuf> = std::fs::read_dir(paths::tools_root().join("uv-python"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("cpython-"))
        .map(|entry| entry.path().join("python.exe"))
        .filter(|exe| exe.is_file())
        .collect();
    found.sort();
    found.pop().map(|exe| exe.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Runtimes ready now on this PC: name to active folder. Call from `spawn_blocking`.
pub fn installed() -> Map<String, Value> {
    let mut out = Map::new();
    let here = Target::current();
    for (under, list) in groups() {
        let base = under_root(under);
        for spec in list.iter().filter(|spec| here == Some(Target { os: spec.os, arch: spec.arch })) {
            let named: Vec<&Manifest> = list.iter().filter(|other| other.name == spec.name).collect();
            if let Some(folder) = active(spec, &named, &base) {
                out.insert(spec.name.into(), json!(folder.to_string_lossy()));
            }
        }
    }
    let python = python_exe();
    if !python.is_empty() {
        out.insert("python".into(), json!(python));
    }
    if let Some(bins) = rust_ready_in(&paths::tools_root()) {
        out.insert("rust".into(), json!(bins.to_string_lossy()));
    }
    out
}

fn beside(dest: &Path, suffix: &str) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// An archive entry that would land outside its folder.
fn escapes(entry: &str) -> bool {
    Path::new(entry).components().any(|part| matches!(part, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn unzip_into(archive: &Path, staged: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut package = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    for at in 0..package.len() {
        let entry = package.by_index(at).map_err(|error| error.to_string())?;
        if entry.enclosed_name().is_none() {
            return Err(format!("unsafe path in the archive: {}", entry.name().unwrap_or_default()));
        }
    }
    package.extract(staged).map_err(|error| error.to_string())
}

/// The OS tar: Windows' own bsdtar by full path (a Git-for-Windows GNU tar on PATH reads
/// `C:` as a remote host), else `tar` from PATH.
fn tar_command() -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let mut command = std::process::Command::new(root.join("System32").join("tar.exe"));
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    }
    #[cfg(not(windows))]
    {
        // The system's own tar, never a `tar` some folder early on PATH puts first.
        let system = ["/usr/bin/tar", "/bin/tar"].into_iter().find(|path| Path::new(path).is_file()).unwrap_or("tar");
        std::process::Command::new(system)
    }
}

/// A link entry of a verbose tar listing (`tar -tvf`, GNU or bsdtar) that points outside the
/// folder: a symlink with an absolute target or one that climbs above the root, or a hard
/// link to such a path. A file written through it would land outside, though every name passes.
fn link_escapes(line: &str) -> bool {
    let kind = line.chars().next().unwrap_or(' ');
    if kind == 'h' || line.contains(" link to ") {
        return line.rsplit_once(" link to ").is_some_and(|(_, target)| escapes(target.trim()));
    }
    if kind != 'l' {
        return false;
    }
    let Some((left, target)) = line.rsplit_once(" -> ") else { return true };
    let target = target.trim();
    if target.starts_with('/') || target.starts_with('\\') || target.contains(':') {
        return true;
    }
    // Folders above the link's own place: the target may climb that many, never more.
    let entry = left.split_whitespace().last().unwrap_or_default().trim_end_matches('/');
    let mut depth = entry.split('/').filter(|p| !p.is_empty() && *p != ".").count() as i64 - 1;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

#[allow(clippy::disallowed_methods)] // sync: callers run it on a blocking thread
fn tar_run(args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let out = tar_command().args(args).stdin(Stdio::null()).output().map_err(|error| format!("tar: {error}"))?;
    if !out.status.success() {
        return Err(format!("tar failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Lists the tar first and refuses any entry outside the folder, like [`unzip_into`].
fn untar_into(archive: &Path, staged: &Path) -> Result<(), String> {
    let listing = tar_run(&["-tf".as_ref(), archive.as_os_str()])?;
    if let Some(bad) = listing.lines().find(|entry| escapes(entry)) {
        return Err(format!("unsafe path in the archive: {bad}"));
    }
    let verbose = tar_run(&["-tvf".as_ref(), archive.as_os_str()])?;
    if let Some(bad) = verbose.lines().find(|line| link_escapes(line)) {
        return Err(format!("unsafe link in the archive: {bad}"));
    }
    tar_run(&["-xf".as_ref(), archive.as_os_str(), "-C".as_ref(), staged.as_os_str()]).map(|_| ())
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn place_file(download: &Path, staged: &Path, check: &str) -> Result<(), String> {
    if check.is_empty() || escapes(check) {
        return Err(format!("a single-file runtime needs a plain check path, not {check:?}"));
    }
    let to = staged.join(check);
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::copy(download, &to).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Put `src` at `dest`; an old `dest` moves to `dest.old` and comes back if the move fails.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn swap_in(src: &Path, dest: &Path) -> Result<(), String> {
    let old = beside(dest, ".old");
    let _ = std::fs::remove_dir_all(&old);
    let had = dest.exists();
    if had {
        std::fs::rename(dest, &old).map_err(|error| format!("could not move the old {} aside: {error}", dest.display()))?;
    }
    if let Err(error) = std::fs::rename(src, dest) {
        if had {
            let _ = std::fs::rename(&old, dest);
        }
        return Err(error.to_string());
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Unpack `download` into `dest` through `dest.part`: the staged folder must hold `check`
/// ("" skips that) before it replaces `dest`, so a bad download never touches a ready one.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn install(download: &Path, dest: &Path, kind: Kind, strip: &str, check: &str) -> Result<(), String> {
    let staged = beside(dest, ".part");
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged).map_err(|error| error.to_string())?;
    let done = match kind {
        Kind::Zip => unzip_into(download, &staged),
        Kind::Tar => untar_into(download, &staged),
        Kind::File => place_file(download, &staged, check),
    }
    .and_then(|()| {
        let src = if strip.is_empty() || kind == Kind::File { staged.clone() } else { staged.join(strip) };
        if !check.is_empty() && !ready(&src, check) {
            return Err(format!("{check} is missing from the download"));
        }
        swap_in(&src, dest)
    });
    let _ = std::fs::remove_dir_all(&staged);
    done
}

/// [`install`] only when `download` still hashes to `spec`'s pin: a wrong file installs nothing.
pub fn install_checked(download: &Path, dest: &Path, spec: &Manifest) -> Result<(), String> {
    match sha256_of(download) {
        Some(got) if got.eq_ignore_ascii_case(spec.sha256) => install(download, dest, spec.kind, spec.strip, spec.check),
        got => Err(format!("{} {}: the download's SHA-256 is {}, not the pinned {}", spec.name, spec.version, got.unwrap_or_else(|| "unreadable".into()), spec.sha256)),
    }
}

/// Unpack a zip into `dest`, refusing any entry that would land outside it; `strip` is the
/// one top folder to lift out.
pub fn unzip(archive: &Path, dest: &Path, strip: &str) -> Result<(), String> {
    install(archive, dest, Kind::Zip, strip, "")
}

/// What a name that is no runtime is told: the Python backend's sentence, word for word (the
/// parity tests compare them). `rust` is set up too; Python has none, so it is not named.
const NOT_A_RUNTIME: &str = "runtime must be node, python, uv or git.";

/// Make `runtime` (node, uv, python, git, rust or an adapter's engine) ready; does nothing when
/// it already is.
pub async fn setup(runtime: &str) -> Value {
    let name = runtime.trim().to_lowercase();
    if name == "rust" {
        return setup_rust().await;
    }
    if name == "python" {
        let uv = setup_pinned("uv").await;
        if uv["ok"] != true {
            return uv;
        }
        let found = tokio::task::spawn_blocking(python_exe).await.unwrap_or_default();
        if !found.is_empty() {
            return json!({"ok": true, "runtime": "python", "path": found, "already": true});
        }
        let uv_exe = Path::new(uv["path"].as_str().unwrap_or_default()).join("uv.exe");
        let mut command = tokio::process::Command::new(uv_exe);
        command.args(["python", "install", PYTHON_VERSION]).env("UV_PYTHON_INSTALL_DIR", paths::tools_root().join("uv-python"));
        let ran = run_quiet(command, 900, "uv python install").await;
        let found = tokio::task::spawn_blocking(python_exe).await.unwrap_or_default();
        if ran.is_err() || found.is_empty() {
            return json!({"ok": false, "error": ran.err().unwrap_or_else(|| "uv python install failed".into())});
        }
        return json!({"ok": true, "runtime": "python", "path": found, "version": PYTHON_VERSION});
    }
    if group_of(&name).is_none() {
        return json!({"ok": false, "error": NOT_A_RUNTIME});
    }
    setup_pinned(&name).await
}

/// Set up or update one manifest runtime: download, verify, unpack beside the active build,
/// under its adapter's folder. Only Ducky's own `<name>-<version>` folders there are touched:
/// an engine the person installed themselves is never selected, updated or removed.
pub async fn setup_pinned(name: &str) -> Value {
    let _held = LOCK.lock().await;
    let asked = name.to_string();
    let chosen = tokio::task::spawn_blocking(move || select(&asked)).await.map_err(|error| error.to_string()).and_then(|chosen| chosen);
    let (spec, from) = match chosen {
        Err(error) => return json!({"ok": false, "error": error}),
        Ok(Selection::Installed(spec, folder)) => {
            return json!({"ok": true, "runtime": name, "path": folder.to_string_lossy(), "version": spec.version, "already": true});
        }
        Ok(Selection::Setup(spec)) => (spec, None),
        Ok(Selection::Update { from, to }) => (to, Some(from)),
    };
    let base = group_of(name).map(|(base, _)| base).unwrap_or_else(paths::tools_root);
    // The tools folder is under the sandbox base on Windows: that base is made private first.
    let under = base.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || paths::private_base_first(&under)).await.map_err(|error| error.to_string()).and_then(|made| made) {
        return json!({"ok": false, "error": error});
    }
    let _ = tokio::fs::create_dir_all(&base).await;
    let folder = base.join(spec.folder);
    let ext = match spec.kind {
        Kind::Zip => "zip",
        Kind::Tar => "tar",
        Kind::File => "download",
    };
    let download = base.join(format!("{}.{ext}", spec.folder));
    let (to, sha256) = (download.clone(), spec.sha256);
    let fetch_from = |url: String| {
        let to = to.clone();
        async move { fetch::download(&url, &to, 300 * 1024 * 1024, sha256, 1800.0).await }
    };
    let got = fetch_first(&sources_in(STORE_FIRST, spec), &download, spec.sha256, fetch_from).await;
    let (at, dest) = (download.clone(), folder.clone());
    let unpacked = match got {
        Ok(got) => tokio::task::spawn_blocking(move || install_checked(&at, &dest, spec))
            .await
            .map_err(|error| error.to_string())
            .and_then(|done| done)
            .map(|()| got),
        Err(error) => Err(error),
    };
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(download)).await;
    // ponytail: the replaced build stays on disk (a running sandbox may still use it); prune when disk matters
    match (unpacked, from) {
        (Ok(got), from) => json!({"ok": true, "runtime": name, "path": folder.to_string_lossy(), "version": spec.version, "sha256": got["sha256"], "replaced": from.map(|from| from.to_string_lossy().into_owned())}),
        (Err(error), Some(from)) => json!({"ok": false, "error": format!("Updating {name} failed: {error}"), "active": from.to_string_lossy()}),
        (Err(error), None) => json!({"ok": false, "error": format!("Setting up {name} failed: {error}")}),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_link_that_points_out_of_the_folder_is_refused() {
        // GNU tar and bsdtar listings.
        for safe in [
            "lrwxrwxrwx user/group 0 2026-01-01 00:00 node/bin/npm -> ../lib/node_modules/npm/bin/npm-cli.js",
            "lrwxr-xr-x  0 user group 0 Jan  1  2026 node/bin/npx -> ../lib/x.js",
            "-rw-r--r-- user/group 10 2026-01-01 00:00 node/README.md",
            "hrw-r--r-- user/group 0 2026-01-01 00:00 node/b link to node/a",
        ] {
            assert!(!link_escapes(safe), "{safe}");
        }
        for bad in [
            "lrwxrwxrwx user/group 0 2026-01-01 00:00 x -> /etc",
            "lrwxrwxrwx user/group 0 2026-01-01 00:00 node/x -> ../../outside",
            "lrwxrwxrwx user/group 0 2026-01-01 00:00 x -> C:\\Windows",
            "hrw-r--r-- user/group 0 2026-01-01 00:00 node/b link to ../../etc/passwd",
        ] {
            assert!(link_escapes(bad), "{bad}");
        }
    }

    const SHA: &str = "158f7685b44de51f6c0df1d153526cbcd3e1bc739a8dfc607721cef75de9e541";
    const WIN_X64: Option<Target> = Some(Target { os: Os::Windows, arch: Arch::X64 });

    fn tool(arch: Arch, sha256: &'static str) -> Manifest {
        Manifest { name: "tool", version: "2.0", os: Os::Windows, arch, kind: Kind::Zip, url: "https://example.test/tool.zip", sha256, folder: "tool-2.0", strip: "", check: "tool.exe" }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-runtimes-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn archive(dir: &Path, entries: &[&str]) -> PathBuf {
        let path = dir.join("a.zip");
        let mut out = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for name in entries {
            out.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            out.write_all(b"x").unwrap();
        }
        out.finish().unwrap();
        path
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_zip_unpacks_with_its_top_folder_lifted_and_never_outside() {
        let dir = scratch();
        let good = archive(&dir, &["top/bin/tool.exe"]);
        unzip(&good, &dir.join("tool"), "top").unwrap();
        assert!(dir.join("tool/bin/tool.exe").is_file());
        let bad = archive(&dir, &["../evil.txt"]);
        assert_eq!(unzip(&bad, &dir.join("bad"), "").unwrap_err(), "unsafe path in the archive: ../evil.txt");
        assert!(!dir.join("evil.txt").exists() && !dir.join("bad").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unknown_runtimes_are_refused() {
        for name in ["ruby", "", "  "] {
            assert_eq!(setup(name).await, json!({"ok": false, "error": "runtime must be node, python, uv or git."}), "{name:?}");
        }
        // Every runtime the sentence names is one this backend sets up.
        for name in ["node", "uv", "git"] {
            assert!(group_of(name).is_some(), "{name}");
        }
    }

    #[test]
    fn an_unsupported_architecture_or_os_is_refused() {
        let dir = scratch();
        let list = [tool(Arch::X64, SHA)];
        let arm = Some(Target { os: Os::Windows, arch: Arch::Arm64 });
        assert_eq!(select_in(&list, "tool", arm, &dir).unwrap_err(), "tool has no arm64 build for windows");
        let linux = Some(Target { os: Os::Linux, arch: Arch::X64 });
        assert_eq!(select_in(&list, "tool", linux, &dir).unwrap_err(), "tool has no build for linux");
        assert!(select_in(&list, "tool", None, &dir).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unpinned_checksum_is_refused_before_any_download() {
        let dir = scratch();
        for sha in ["", "abc", "zz5f7685b44de51f6c0df1d153526cbcd3e1bc739a8dfc607721cef75de9e541"] {
            let list = [tool(Arch::X64, sha)];
            assert!(select_in(&list, "tool", WIN_X64, &dir).unwrap_err().contains("unverified download"), "{sha:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_shipped_manifest_is_pinned() {
        for spec in manifests() {
            assert!(pinned(spec), "{} {}", spec.name, spec.version);
            assert!(spec.folder.starts_with(&format!("{}-", spec.name)), "{}", spec.folder);
        }
    }

    #[test]
    fn an_existing_install_is_selected_and_an_older_one_asks_for_an_update() {
        let dir = scratch();
        let list = [tool(Arch::X64, SHA)];
        assert!(matches!(select_in(&list, "tool", WIN_X64, &dir).unwrap(), Selection::Setup(_)));
        put(&dir.join("tool-1.0/tool.exe"), "old");
        match select_in(&list, "tool", WIN_X64, &dir).unwrap() {
            Selection::Update { from, to } => assert_eq!((from, to.version), (dir.join("tool-1.0"), "2.0")),
            other => panic!("{other:?}"),
        }
        put(&dir.join("tool-2.0/tool.exe"), "new");
        assert!(matches!(select_in(&list, "tool", WIN_X64, &dir).unwrap(), Selection::Installed(_, folder) if folder == dir.join("tool-2.0")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_upgrade_leaves_the_active_engine_selected() {
        let dir = scratch();
        let list = [tool(Arch::X64, SHA)];
        put(&dir.join("tool-1.0/tool.exe"), "old");
        let broken = archive(&dir, &["readme.txt"]);
        assert_eq!(install(&broken, &dir.join("tool-2.0"), Kind::Zip, "", "tool.exe").unwrap_err(), "tool.exe is missing from the download");
        assert!(!dir.join("tool-2.0").exists() && !dir.join("tool-2.0.part").exists());
        assert_eq!(active(&list[0], &[&list[0]], &dir), Some(dir.join("tool-1.0")));
        assert!(matches!(select_in(&list, "tool", WIN_X64, &dir).unwrap(), Selection::Update { .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_reinstall_keeps_the_ready_folder() {
        let dir = scratch();
        put(&dir.join("tool-2.0/tool.exe"), "ready");
        let broken = archive(&dir, &["readme.txt"]);
        assert!(install(&broken, &dir.join("tool-2.0"), Kind::Zip, "", "tool.exe").is_err());
        assert_eq!(std::fs::read_to_string(dir.join("tool-2.0/tool.exe")).unwrap(), "ready");
        let good = archive(&dir, &["tool.exe"]);
        install(&good, &dir.join("tool-2.0"), Kind::Zip, "", "tool.exe").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("tool-2.0/tool.exe")).unwrap(), "x");
        assert!(!dir.join("tool-2.0.old").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_single_file_runtime_lands_at_its_check_path() {
        let dir = scratch();
        put(&dir.join("dl"), "bin");
        install(&dir.join("dl"), &dir.join("kubectl-1.0"), Kind::File, "", "bin/kubectl.exe").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("kubectl-1.0/bin/kubectl.exe")).unwrap(), "bin");
        assert!(install(&dir.join("dl"), &dir.join("x-1.0"), Kind::File, "", "../x.exe").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tar_entries_outside_the_folder_are_spotted() {
        assert!(escapes("../evil") && escapes("/etc/passwd") && escapes("a/../../b"));
        assert!(!escapes("lima-1.0/bin/limactl") && !escapes("./bin/x"));
    }

    #[test]
    fn the_rust_install_keeps_rustup_and_cargo_under_the_tools_root() {
        let root = PathBuf::from(r"C:\tools\sandbox");
        let init = root.join(RUSTUP_INIT[0].folder).join(RUSTUP_INIT[0].check);
        let plan = rust_install(Os::Windows, Arch::X64, &init, &root.join("rust.part")).unwrap();
        assert_eq!(plan.program, init);
        let keys: Vec<&str> = plan.env.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["RUSTUP_HOME", "CARGO_HOME"], "nothing else, never HOME, USERPROFILE or PATH");
        assert!(plan.env.iter().all(|(_, value)| value.starts_with(&root)), "{:?}", plan.env);
        for arg in ["-y", "--no-modify-path", "minimal", "x86_64-pc-windows-gnu", "stable-x86_64-pc-windows-gnu"] {
            assert!(plan.args.iter().any(|have| have == arg), "{arg} in {:?}", plan.args);
        }
        assert!(pinned(&RUSTUP_INIT[0]) && RUSTUP_INIT[0].url.contains("/1.29.3/x86_64-pc-windows-gnu/"));
        // ARM64: the gnu-style host that brings its own linker, from its own rustup-init.
        let arm = rust_install(Os::Windows, Arch::Arm64, &init, &root.join("rust.part")).unwrap();
        for arg in ["aarch64-pc-windows-gnullvm", "stable-aarch64-pc-windows-gnullvm"] {
            assert!(arm.args.iter().any(|have| have == arg), "{arg} in {:?}", arm.args);
        }
        let arm_init = RUSTUP_INIT.iter().find(|spec| spec.arch == Arch::Arm64).unwrap();
        assert!(pinned(arm_init) && arm_init.url.contains(&format!("/1.29.3/{}/", rust_host(Arch::Arm64))));
        assert_eq!((rustup_home(&root), cargo_bin(&root)), (root.join("rustup"), root.join("cargo-bin")));
        // gnullvm links with `aarch64-w64-mingw32-clang`: arm64 sets up llvm-mingw, which ships it
        // in the bin folder the walled PATH lists; x64's gnu toolchain brings its own linker.
        assert_eq!((rust_linker(Arch::Arm64), rust_linker(Arch::X64)), (Some("llvm-mingw"), None));
        let linker = &LLVM_MINGW[0];
        assert!(pinned(linker) && linker.arch == Arch::Arm64 && linker.url.ends_with(&format!("{}.zip", linker.strip)));
        assert_eq!(linker.check, "bin/aarch64-w64-mingw32-clang.exe");
        assert!(group_of("llvm-mingw").is_some_and(|(base, _)| base == paths::tools_root()), "the shared tools folder, on every sandbox's PATH");
    }

    #[test]
    fn every_windows_tool_has_an_arm64_build_or_says_it_has_none() {
        // Windows ARM64 (CI's windows-11-arm): `sandbox_setup` answered "node has no arm64
        // build for windows" (and uv, rustup-init, git) though each publisher ships one.
        const NO_UPSTREAM_BUILD: [&str; 1] = ["kind"];
        // Only arm64's gnullvm toolchain needs it; x64's gnu toolchain brings its own linker.
        const ARM64_ONLY: [&str; 1] = ["llvm-mingw"];
        let dir = scratch();
        let arm = Some(Target { os: Os::Windows, arch: Arch::Arm64 });
        let mut names: Vec<&str> = manifests().filter(|spec| spec.os == Os::Windows).map(|spec| spec.name).collect();
        names.sort_unstable();
        names.dedup();
        for name in ["node", "uv", "git", "rustup-init", "sh", "podman", "compose", "kubectl", "helm"] {
            assert!(names.contains(&name), "{name} is a Windows tool");
        }
        for name in names {
            match select_in(manifests(), name, arm, &dir) {
                Ok(Selection::Setup(spec)) => {
                    assert!(!NO_UPSTREAM_BUILD.contains(&name) && spec.arch == Arch::Arm64 && spec.os == Os::Windows && pinned(spec), "{name}: {spec:?}");
                    if ARM64_ONLY.contains(&name) {
                        continue;
                    }
                    let x64 = manifests().find(|other| other.name == name && other.os == Os::Windows && other.arch == Arch::X64).unwrap();
                    assert_eq!((spec.version, spec.check), (x64.version, x64.check), "{name}: the same pin on both CPUs");
                    assert_ne!(spec.url, x64.url, "{name}");
                    assert_ne!(spec.sha256, x64.sha256, "{name}");
                }
                Ok(other) => panic!("{name}: {other:?} in an empty folder"),
                Err(why) => assert!(NO_UPSTREAM_BUILD.contains(&name) && why == format!("{name} has no arm64 build for windows"), "{name}: {why}"),
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_checksum_installs_nothing() {
        let dir = scratch();
        // sha256("x")
        let spec = Manifest { name: "rustup-init", version: "1.29.3", os: Os::Windows, arch: Arch::X64, kind: Kind::File, url: "https://example.test/r.exe", sha256: "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881", folder: "rustup-init-1.29.3", strip: "", check: "rustup-init.exe" };
        let (download, dest) = (dir.join("r.download"), dir.join("rustup-init-1.29.3"));
        put(&download, "y");
        assert!(install_checked(&download, &dest, &spec).unwrap_err().contains("not the pinned"));
        assert!(!dest.exists() && !dir.join("rustup-init-1.29.3.part").exists());
        assert!(install_checked(&dir.join("missing"), &dest, &spec).is_err() && !dest.exists());
        put(&download, "x");
        install_checked(&download, &dest, &spec).unwrap();
        assert!(dest.join("rustup-init.exe").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn macos_and_linux_build_the_same_commands_as_before() {
        let dir = scratch();
        for os in [Os::Macos, Os::Linux] {
            assert_eq!(rust_install(os, Arch::X64, &dir.join("rustup-init"), &dir), None);
            for arch in [Arch::X64, Arch::Arm64] {
                assert!(select_in(manifests(), "rustup-init", Some(Target { os, arch }), &dir).is_err());
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rust_is_ready_only_with_its_toolchain_and_all_three_proxies() {
        let dir = scratch();
        let (root, staged) = (dir.join("tools"), dir.join("tools/rust.part"));
        assert!(finish_rust(&root, &staged).is_err() && !cargo_bin(&root).exists());
        put(&staged.join("rustup/toolchains").join(rust_toolchain(this_arch())).join("bin/rustc.exe"), "rustc");
        put(&staged.join("cargo/bin/rustup.exe"), "proxy");
        assert_eq!(rust_ready_in(&root), None);
        assert_eq!(finish_rust(&root, &staged).unwrap(), cargo_bin(&root));
        for proxy in RUST_PROXIES {
            assert_eq!(std::fs::read_to_string(cargo_bin(&root).join(proxy)).unwrap(), "proxy");
        }
        assert!(rustup_home(&root).join("toolchains").join(rust_toolchain(this_arch())).join("bin/rustc.exe").is_file());
        assert_eq!(rust_ready_in(&root), Some(cargo_bin(&root)));
        std::fs::remove_file(cargo_bin(&root).join("rustc.exe")).unwrap();
        assert_eq!(rust_ready_in(&root), None);
        assert!(!beside(&cargo_bin(&root), ".part").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_notices_name_each_tool_ducky_downloads() {
        let notices = [
            include_str!("../../../../../THIRD_PARTY_NOTICES.md"),
            include_str!("../../../../../release/portable/THIRD_PARTY_NOTICES.txt"),
        ];
        let pin = |name: &str| PORTABLE.iter().find(|spec| spec.name == name).unwrap().version;
        for text in notices {
            let tools = [
                ("busybox-w32", SH[0].version),
                ("MinGit", pin("git")),
                ("rustup-init", RUSTUP_INIT[0].version),
                ("Node.js", pin("node")),
                ("uv", pin("uv")),
                ("CPython", PYTHON_VERSION),
            ];
            for (tool, version) in tools {
                assert!(text.contains(tool) && text.contains(version), "{tool} {version}: bump the notices with the pin");
            }
            assert!(text.contains(&format!("CPython {PYTHON_VERSION}")), "the Python version uv installs");
            assert!(text.contains(SH_SOURCE) && text.contains(SH_LICENSE));
        }
    }

    #[test]
    fn the_walled_shell_is_registered_for_windows_only() {
        let (base, list) = group_of("sh").unwrap();
        assert!(base.ends_with("sh"));
        assert_eq!(list.len(), 2);
        for spec in list {
            assert!(pinned(spec) && spec.kind == Kind::File && spec.os == Os::Windows && spec.check == "busybox64.exe", "{spec:?}");
            assert!(store_file(spec.url), "{}", spec.url);
            assert_eq!(spec.folder, SH_FOLDER);
            assert_ne!(spec.folder, "sh-1.39.0", "the publisher build's folder is never reused");
        }
        assert_ne!(list[0].url, list[1].url);
        assert!(store_file(SH_SOURCE) && SH.iter().all(|spec| spec.url != SH_SOURCE));
        assert!(list.iter().any(|spec| spec.arch == Arch::X64) && list.iter().any(|spec| spec.arch == Arch::Arm64));
        assert_ne!(list[0].sha256, list[1].sha256);
        let dir = scratch();
        for os in [Os::Macos, Os::Linux] {
            for arch in [Arch::X64, Arch::Arm64] {
                assert!(select_in(list, "sh", Some(Target { os, arch }), &dir).is_err());
                assert_eq!(walled_sh_in(list, &dir, Some(Target { os, arch })), None);
            }
        }
        assert_eq!((SH_LICENSE, SH_SOURCE.starts_with("https://")), ("GPL-2.0-only", true));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A file on the Store's public files route, with no query, user or fragment (no token).
    fn store_file(url: &str) -> bool {
        let id = url.strip_prefix("https://uefnducky.org/api/v1/files/").and_then(|rest| rest.strip_suffix("/content"));
        id.is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
    }

    /// sha256("x")
    const SHA_X: &str = "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881";
    const STORE: &str = "https://uefnducky.org/api/v1/files/f1/content";
    const PUBLISHER: &str = "https://example.test/sh.exe";

    /// A fetcher that writes `store` / `publisher` (None: fails with a status) and notes each url.
    async fn fetched(store: Option<&str>, publisher: Option<&str>) -> (Result<Value, String>, Vec<String>, Option<String>) {
        let dir = scratch();
        let download = dir.join("sh.download");
        let asked = std::sync::Mutex::new(Vec::new());
        let fetch = |url: String| {
            let bytes = if url == STORE { store } else { publisher }.map(str::to_string);
            // A copy left by the source before it is never what the next one is judged by.
            assert!(!download.exists(), "{url} started with an earlier source's file in place");
            asked.lock().unwrap().push(url.clone());
            let to = download.clone();
            async move {
                match bytes {
                    Some(bytes) => std::fs::write(&to, bytes).map(|()| json!({"url": url})).map_err(|error| error.to_string()),
                    None => Err(format!("{url}: HTTP 403")),
                }
            }
        };
        let got = fetch_first(&[STORE, PUBLISHER], &download, SHA_X, fetch).await;
        let left = std::fs::read_to_string(&download).ok();
        let _ = std::fs::remove_dir_all(dir);
        (got, asked.into_inner().unwrap(), left)
    }

    #[tokio::test]
    async fn a_failed_first_source_falls_back_to_the_second() {
        let (got, asked, left) = fetched(None, Some("x")).await;
        assert_eq!(got, Ok(json!({"url": PUBLISHER})));
        assert_eq!(asked, [STORE, PUBLISHER], "Ducky's own copy first");
        assert_eq!(left.as_deref(), Some("x"));
        // A first source that answers the pinned bytes is the only one asked.
        let (got, asked, _) = fetched(Some("x"), Some("x")).await;
        assert_eq!((got, asked), (Ok(json!({"url": STORE})), vec![STORE.to_string()]));
    }

    #[tokio::test]
    async fn a_first_source_with_other_bytes_is_refused_and_the_second_used() {
        let (got, asked, left) = fetched(Some("y"), Some("x")).await;
        assert_eq!(got, Ok(json!({"url": PUBLISHER})));
        assert_eq!(asked, [STORE, PUBLISHER]);
        assert_eq!(left.as_deref(), Some("x"), "the refused bytes are gone");
    }

    #[tokio::test]
    async fn when_every_source_fails_the_message_names_each_one() {
        let (got, asked, left) = fetched(Some("y"), None).await;
        let error = got.unwrap_err();
        assert_eq!(asked, [STORE, PUBLISHER]);
        assert_eq!(left, None, "nothing unverified stays on disk");
        let dir = scratch();
        put(&dir.join("y"), "y");
        let wrong = sha256_of(&dir.join("y")).unwrap();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(error, format!("no source gave the pinned file ({STORE}: its SHA-256 is {wrong}, not the pinned {SHA_X}; {PUBLISHER}: HTTP 403)"));
    }

    #[tokio::test]
    async fn one_source_is_fetched_exactly_as_before() {
        let dir = scratch();
        let download = dir.join("node.zip");
        let refused = fetch_first(&[PUBLISHER], &download, SHA_X, |url| async move { Err(format!("{url}: HTTP 500")) }).await;
        assert_eq!(refused, Err(format!("{PUBLISHER}: HTTP 500")), "the fetcher's own words, nothing added");
        let given = fetch_first(&[PUBLISHER], &download, SHA_X, |_| async { Ok(json!({"sha256": "s"})) }).await;
        assert_eq!(given, Ok(json!({"sha256": "s"})));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_walled_shell_has_a_copy_on_ducky_s_store() {
        // With a copy: it goes first, the publisher stays the fallback.
        let table = [(SH[0].url, STORE), ("https://example.test/other", "https://uefnducky.org/api/v1/files/f2/content")];
        assert_eq!(sources_in(&table, &SH[0]), [STORE, SH[0].url]);
        assert_eq!(sources_in(&table, &SH[1]), [SH[1].url], "another CPU's copy is never taken");
        // The shipped table is empty: the shell's own link is the Store, nothing is mirrored.
        assert!(STORE_FIRST.is_empty());
        for spec in &SH {
            assert!(store_file(spec.url) && !spec.url.contains(['?', '@', '#']), "{}", spec.url);
            assert_eq!(sources_in(STORE_FIRST, spec), [spec.url], "one source");
        }
        // node, uv, git and every other runtime keep their one publisher source.
        for spec in manifests().filter(|spec| spec.name != "sh") {
            assert_eq!(sources_in(STORE_FIRST, spec), [spec.url], "{}", spec.name);
        }
    }

    #[test]
    fn a_wrong_hash_is_never_the_walled_shell() {
        let dir = scratch();
        // sha256("x")
        let list = [Manifest { name: "sh", version: "1.39.0", os: Os::Windows, arch: Arch::X64, kind: Kind::File, url: "https://example.test/sh.exe", sha256: "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881", folder: "sh-1.39.0", strip: "", check: "busybox64.exe" }];
        let exe = dir.join("sh-1.39.0/busybox64.exe");
        put(&exe, "y");
        assert_eq!(walled_sh_in(&list, &dir, WIN_X64), None);
        put(&exe, "x");
        assert_eq!(walled_sh_in(&list, &dir, WIN_X64), Some(exe.clone()));
        let arm = Some(Target { os: Os::Windows, arch: Arch::Arm64 });
        assert_eq!(walled_sh_in(&list, &dir, arm), None, "another CPU's pin never matches");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn walled_sh_is_none_until_it_is_installed() {
        let dir = scratch();
        for target in [WIN_X64, Some(Target { os: Os::Windows, arch: Arch::Arm64 }), None] {
            assert_eq!(walled_sh_in(&SH, &dir, target), None);
        }
        put(&dir.join("busybox64.exe"), "on PATH somewhere");
        assert_eq!(walled_sh_in(&SH, &dir, WIN_X64), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    const TARGETS: [Target; 6] = [
        Target { os: Os::Windows, arch: Arch::X64 },
        Target { os: Os::Windows, arch: Arch::Arm64 },
        Target { os: Os::Macos, arch: Arch::X64 },
        Target { os: Os::Macos, arch: Arch::Arm64 },
        Target { os: Os::Linux, arch: Arch::X64 },
        Target { os: Os::Linux, arch: Arch::Arm64 },
    ];

    #[test]
    fn every_registered_build_is_picked_only_for_its_own_platform() {
        let dir = scratch();
        for (_, list) in groups() {
            for name in list.iter().map(|spec| spec.name) {
                for target in TARGETS {
                    let exists = list.iter().any(|spec| spec.name == name && spec.os == target.os && spec.arch == target.arch);
                    match select_in(list, name, Some(target), &dir) {
                        Ok(Selection::Setup(spec)) => assert!(exists && spec.os == target.os && spec.arch == target.arch, "{name} {target:?}"),
                        Ok(other) => panic!("{name} {target:?}: {other:?} in an empty folder"),
                        Err(error) => assert!(!exists && error.contains("build for"), "{name} {target:?}: {error}"),
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_runtime_name_is_registered_once_and_podman_is_in() {
        let mut seen = std::collections::HashMap::new();
        for (under, list) in groups() {
            for spec in list {
                assert_eq!(*seen.entry(spec.name).or_insert(under), under, "{} is in two adapter rows", spec.name);
            }
        }
        assert!(group_of("podman").is_some_and(|(_, list)| list.iter().all(|spec| spec.os == Os::Windows)));
        assert!(group_of("ruby").is_none());
    }

    #[test]
    fn a_mac_uses_the_matching_lima_build_without_windows_tools() {
        let dir = scratch();
        for arch in [Arch::Arm64, Arch::X64] {
            let mac = Some(Target { os: Os::Macos, arch });
            match select_in(manifests(), "lima", mac, &dir) {
                Ok(Selection::Setup(spec)) => {
                    assert!(spec.os == Os::Macos && spec.arch == arch && spec.kind == Kind::Tar, "{spec:?}");
                    assert!(spec.url.contains(if arch == Arch::X64 { "Darwin-x86_64" } else { "Darwin-arm64" }), "{}", spec.url);
                }
                other => panic!("{arch:?}: {other:?}"),
            }
            for windows_only in ["node", "uv", "git", "podman", "sh"] {
                assert_eq!(select_in(manifests(), windows_only, mac, &dir).unwrap_err(), format!("{windows_only} has no build for macos"));
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lima_compose_and_the_cluster_tools_are_registered() {
        let root = paths::tools_root();
        let (lima_at, lima) = group_of("lima").expect("lima");
        assert_eq!((lima_at, lima.len()), (root.clone(), super::super::vm::macos::MANIFESTS.len()));
        let (compose_at, compose) = group_of("compose").expect("compose");
        assert_eq!(compose_at, super::super::vm::compose::compose_root(), "same folder compose.rs uses");
        assert_eq!(compose.len(), super::super::vm::compose::MANIFESTS.len());
        for name in super::super::vm::kind::NAMES {
            let (at, tools) = group_of(name).expect(name);
            assert_eq!(at, super::super::vm::kind::k8s_root(), "{name}: same folder kind.rs uses");
            assert_eq!(tools.len(), super::super::vm::kind::TOOLS.len());
        }
        for spec in manifests() {
            assert!(pinned(spec), "{} {:?} {:?}", spec.name, spec.os, spec.arch);
        }
    }

    #[test]
    fn another_cpus_build_beside_it_is_never_the_active_one() {
        let dir = scratch();
        let row = |arch, folder| Manifest { name: "compose", version: "2.40.3", os: Os::Windows, arch, kind: Kind::File, url: "https://example.test/c.exe", sha256: SHA, folder, strip: "", check: "docker-compose.exe" };
        let list = [row(Arch::X64, "compose-2.40.3-windows-x64"), row(Arch::Arm64, "compose-2.40.3-windows-arm64")];
        put(&dir.join("compose-2.40.3-windows-arm64/docker-compose.exe"), "arm");
        assert!(matches!(select_in(&list, "compose", WIN_X64, &dir).unwrap(), Selection::Setup(spec) if spec.arch == Arch::X64));
        put(&dir.join("compose-2.40.0-windows-x64/docker-compose.exe"), "older");
        assert!(matches!(select_in(&list, "compose", WIN_X64, &dir).unwrap(), Selection::Update { from, .. } if from == dir.join("compose-2.40.0-windows-x64")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_interrupted_upgrade_is_never_taken_for_a_ready_one() {
        let dir = scratch();
        let list = [tool(Arch::X64, SHA)];
        put(&dir.join("tool-1.0/tool.exe"), "old");
        put(&dir.join("tool-2.0.part/tool.exe"), "half");
        put(&dir.join("tool-2.0.old/tool.exe"), "stale");
        assert!(matches!(select_in(&list, "tool", WIN_X64, &dir).unwrap(), Selection::Update { from, .. } if from == dir.join("tool-1.0")));
        let good = archive(&dir, &["tool.exe"]);
        install(&good, &dir.join("tool-2.0"), Kind::Zip, "", "tool.exe").unwrap();
        assert!(!dir.join("tool-2.0.part").exists() && !dir.join("tool-2.0.old").exists());
        assert!(matches!(select_in(&list, "tool", WIN_X64, &dir).unwrap(), Selection::Installed(_, folder) if folder == dir.join("tool-2.0")));
        assert_eq!(std::fs::read_to_string(dir.join("tool-1.0/tool.exe")).unwrap(), "old");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_user_managed_engine_is_never_selected_or_touched() {
        let dir = scratch();
        let list = [tool(Arch::X64, SHA)];
        let (tools, theirs) = (dir.join("tools"), dir.join("Program Files/tool"));
        put(&theirs.join("tool.exe"), "theirs");
        put(&tools.join("tool/tool.exe"), "unversioned");
        assert!(matches!(select_in(&list, "tool", WIN_X64, &tools).unwrap(), Selection::Setup(_)));
        let good = archive(&dir, &["tool.exe"]);
        install(&good, &tools.join("tool-2.0"), Kind::Zip, "", "tool.exe").unwrap();
        assert_eq!(std::fs::read_to_string(theirs.join("tool.exe")).unwrap(), "theirs");
        assert_eq!(std::fs::read_to_string(tools.join("tool/tool.exe")).unwrap(), "unversioned");
        let _ = std::fs::remove_dir_all(dir);
    }
}
