//! The real cluster's tools (S7.9 step 1): kind, kubectl and helm, pinned per OS and CPU
//! (S1.5; the SHA-256s are the publishers' own, read 2026-12-13) and downloaded into
//! `tools_root()/k8s` on first cluster use, never before. kind has no Windows-on-Arm build.

use std::path::{Path, PathBuf};

use super::super::runtimes::{self, Arch, Kind, Manifest, Os, Selection, Target};
use super::super::{fetch, paths};

pub const KIND_VERSION: &str = "0.33.0";
pub const KUBECTL_VERSION: &str = "1.37.4";
pub const HELM_VERSION: &str = "4.3.3";
/// The node image kind starts (943 MB, S1.5).
pub const NODE_IMAGE: &str = "kindest/node:v1.37.0";
/// The three tools, in the order [`ensure_tools`] sets them up.
pub const NAMES: [&str; 3] = ["kind", "kubectl", "helm"];

const MAX_BYTES: u64 = 300 * 1024 * 1024;

macro_rules! kind_row {
    ($os:expr, $arch:expr, $asset:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "kind",
            version: KIND_VERSION,
            os: $os,
            arch: $arch,
            kind: Kind::File,
            url: concat!("https://github.com/kubernetes-sigs/kind/releases/download/v0.33.0/", $asset),
            sha256: $sha,
            folder: "kind-0.33.0",
            strip: "",
            check: $check,
        }
    };
}

macro_rules! kubectl_row {
    ($os:expr, $arch:expr, $path:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "kubectl",
            version: KUBECTL_VERSION,
            os: $os,
            arch: $arch,
            kind: Kind::File,
            url: concat!("https://dl.k8s.io/release/v1.37.4/bin/", $path),
            sha256: $sha,
            folder: "kubectl-1.37.4",
            strip: "",
            check: $check,
        }
    };
}

macro_rules! helm_row {
    ($os:expr, $arch:expr, $kind:expr, $asset:literal, $strip:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "helm",
            version: HELM_VERSION,
            os: $os,
            arch: $arch,
            kind: $kind,
            url: concat!("https://get.helm.sh/", $asset),
            sha256: $sha,
            folder: "helm-4.3.3",
            strip: $strip,
            check: $check,
        }
    };
}

pub const TOOLS: [Manifest; 17] = [
    kind_row!(Os::Windows, Arch::X64, "kind-windows-amd64", "4b22adaa135368c5a465d56bbd8e520cbea87272a06ca00b6078e7b81515c9fc", "kind.exe"),
    kind_row!(Os::Macos, Arch::X64, "kind-darwin-amd64", "5a99f26f57246dc9319dd294803313197a0f34d33c525b3ea8b655db5916ece0", "kind"),
    kind_row!(Os::Macos, Arch::Arm64, "kind-darwin-arm64", "0c8c7dbe5e23594a198b786c4bc13dacc101fa6196b0cb0b23a1ca44e61f4b4f", "kind"),
    kind_row!(Os::Linux, Arch::X64, "kind-linux-amd64", "aee6151561422756b764a4ae28e7f44cda5af5a9eead3cc9985112b1de8d8e0d", "kind"),
    kind_row!(Os::Linux, Arch::Arm64, "kind-linux-arm64", "20022bee6cfcd5086cb7234d218e3454e6090022f2a8f55d1fa7fcf42c3867a2", "kind"),
    kubectl_row!(Os::Windows, Arch::X64, "windows/amd64/kubectl.exe", "f167b827e2592ab050128d6d73c6d369fad6e6092b89c27ef1c48b923688acee", "kubectl.exe"),
    kubectl_row!(Os::Windows, Arch::Arm64, "windows/arm64/kubectl.exe", "70169e0334a33371bd9581b30ccbc74fb74c862154c8695a3db13256c1608d17", "kubectl.exe"),
    kubectl_row!(Os::Macos, Arch::X64, "darwin/amd64/kubectl", "c05ca5243893c412800aae8f5fbec76408775bc4df5bff20c0d174cc8a51f410", "kubectl"),
    kubectl_row!(Os::Macos, Arch::Arm64, "darwin/arm64/kubectl", "8d1fa50cc2f7d4bce004a0fd91c3e4d25cb4f8af4ba72c0ca2f6087c594b4e70", "kubectl"),
    kubectl_row!(Os::Linux, Arch::X64, "linux/amd64/kubectl", "dbb78632a3ce9f64c5dbe98bf4200d3063ef67f806745cdf95caf0e1497f4ca8", "kubectl"),
    kubectl_row!(Os::Linux, Arch::Arm64, "linux/arm64/kubectl", "266da77a984d697e61062c7e37ddfee81b95804913ea7e564a9188a04784d871", "kubectl"),
    helm_row!(Os::Windows, Arch::X64, Kind::Zip, "helm-v4.3.3-windows-amd64.zip", "windows-amd64", "ba71dfd72058f833fdbda342c8679afe934e5685b453c8adb5eea32ed56b8d18", "helm.exe"),
    helm_row!(Os::Windows, Arch::Arm64, Kind::Zip, "helm-v4.3.3-windows-arm64.zip", "windows-arm64", "1ceedde39647d3ea2a06d1d2af3ef0e9133834400948339243c0032fb6b0a074", "helm.exe"),
    helm_row!(Os::Macos, Arch::X64, Kind::Tar, "helm-v4.3.3-darwin-amd64.tar.gz", "darwin-amd64", "5507653dc84c6df03802241446486777b421737ea15cf16f5bc59db8b31244fe", "helm"),
    helm_row!(Os::Macos, Arch::Arm64, Kind::Tar, "helm-v4.3.3-darwin-arm64.tar.gz", "darwin-arm64", "f9159afca8952e25e7fd4f9b74b07cb402b11a6c38c5366f930cfd2ef27f5462", "helm"),
    helm_row!(Os::Linux, Arch::X64, Kind::Tar, "helm-v4.3.3-linux-amd64.tar.gz", "linux-amd64", "6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656", "helm"),
    helm_row!(Os::Linux, Arch::Arm64, Kind::Tar, "helm-v4.3.3-linux-arm64.tar.gz", "linux-arm64", "4df87b2eb63600185b960efb3eb16524e4cc50a0165555943639fae4ca462637", "helm"),
];

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Where the cluster tools live: their own folder beside the portable runtimes.
pub fn k8s_root() -> PathBuf {
    paths::tools_root().join("k8s")
}

/// Why this PC can't have one of the tools (no build published for it), or None.
pub fn missing_build(target: Option<Target>) -> Option<String> {
    let Some(target) = target else {
        return Some("kind, kubectl and helm have no build for this PC's OS or CPU".into());
    };
    NAMES.iter().find(|name| !TOOLS.iter().any(|row| row.name == **name && row.os == target.os && row.arch == target.arch)).map(|name| match (target.os, target.arch) {
        (Os::Windows, Arch::Arm64) if *name == "kind" => "kind has no Windows on Arm build".to_string(),
        _ => format!("{name} has no build for this PC's OS and CPU"),
    })
}

/// The three tools, ready to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tools {
    pub kind: PathBuf,
    pub kubectl: PathBuf,
    pub helm: PathBuf,
}

impl Tools {
    fn from(found: &[PathBuf]) -> Self {
        Tools { kind: found[0].clone(), kubectl: found[1].clone(), helm: found[2].clone() }
    }
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn make_runnable(file: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn make_runnable(_file: &Path) -> Result<(), String> {
    Ok(())
}

/// One tool under `base`: the pinned build when ready, else downloaded, checked and unpacked.
async fn ensure_one(name: &str, target: Option<Target>, base: &Path) -> Result<PathBuf, String> {
    let (asked, at) = (name.to_string(), base.to_path_buf());
    let chosen = tokio::task::spawn_blocking(move || runtimes::select_in(TOOLS.iter(), &asked, target, &at).map(|selection| match selection {
        Selection::Installed(spec, folder) => (spec, Some(folder)),
        Selection::Setup(spec) | Selection::Update { to: spec, .. } => (spec, None),
    }))
    .await
    .map_err(|error| error.to_string())??;
    let (spec, ready) = chosen;
    let folder = base.join(spec.folder);
    if ready.is_some() {
        return Ok(folder.join(spec.check));
    }
    let download = base.join(format!("{}.download", spec.folder));
    let got = fetch::download(spec.url, &download, MAX_BYTES, spec.sha256, 1800.0).await;
    let (from, dest) = (download.clone(), folder.clone());
    let done = match got {
        Ok(_) => tokio::task::spawn_blocking(move || {
            runtimes::install(&from, &dest, spec.kind, spec.strip, spec.check).and_then(|()| make_runnable(&dest.join(spec.check)))
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|done| done),
        Err(error) => Err(error),
    };
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(download)).await;
    done.map(|()| folder.join(spec.check)).map_err(|error| format!("Setting up {name} {} failed: {error}", spec.version))
}

/// kind, kubectl and helm for this PC, downloaded on first cluster use; one setup at a time.
pub async fn ensure_tools() -> Result<Tools, String> {
    let target = Target::current();
    if let Some(reason) = missing_build(target) {
        return Err(reason);
    }
    let _held = LOCK.lock().await;
    let base = k8s_root();
    let mut found = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        found.push(ensure_one(name, target, &base).await?);
    }
    Ok(Tools::from(&found))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const ALL: [(Os, Arch); 6] =
        [(Os::Windows, Arch::X64), (Os::Windows, Arch::Arm64), (Os::Macos, Arch::X64), (Os::Macos, Arch::Arm64), (Os::Linux, Arch::X64), (Os::Linux, Arch::Arm64)];

    #[test]
    fn each_k8s_tool_has_a_url_and_a_sha256_per_os_and_arch() {
        let base = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        for name in NAMES {
            for (os, arch) in ALL {
                let rows: Vec<_> = TOOLS.iter().filter(|row| row.name == name && row.os == os && row.arch == arch).collect();
                if (name, os, arch) == ("kind", Os::Windows, Arch::Arm64) {
                    assert!(rows.is_empty(), "kind publishes no windows-arm64 asset (S1.5)");
                    assert_eq!(missing_build(Some(Target { os, arch })).as_deref(), Some("kind has no Windows on Arm build"));
                    continue;
                }
                assert_eq!(rows.len(), 1, "{name} {os:?} {arch:?}");
                let row = rows[0];
                assert!(row.url.starts_with("https://") && row.url.contains(row.version), "{}", row.url);
                assert!(row.sha256.len() == 64 && row.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{name} {os:?} {arch:?}");
                assert_eq!(row.check.ends_with(".exe"), os == Os::Windows, "{name} {os:?}");
                assert_eq!(row.folder, format!("{name}-{}", row.version));
                assert!(matches!(runtimes::select_in(TOOLS.iter(), name, Some(Target { os, arch }), &base), Ok(Selection::Setup(_))));
            }
        }
        let shas: std::collections::HashSet<_> = TOOLS.iter().map(|row| row.sha256).collect();
        assert_eq!(shas.len(), TOOLS.len(), "every asset has its own checksum");
        for (os, arch) in ALL.into_iter().filter(|pair| *pair != (Os::Windows, Arch::Arm64)) {
            assert_eq!(missing_build(Some(Target { os, arch })), None);
        }
    }

    #[test]
    fn the_tools_live_in_their_own_folder() {
        assert_eq!(k8s_root(), paths::tools_root().join("k8s"));
        assert!(TOOLS.iter().all(|row| row.kind != Kind::File || row.strip.is_empty()));
    }

    #[test]
    fn a_ready_tool_is_used_without_a_download() {
        let base = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let target = Some(Target { os: Os::Linux, arch: Arch::X64 });
        std::fs::create_dir_all(base.join("kubectl-1.37.4")).unwrap();
        std::fs::write(base.join("kubectl-1.37.4").join("kubectl"), "").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let found = runtime.block_on(ensure_one("kubectl", target, &base)).unwrap();
        assert_eq!(found, base.join("kubectl-1.37.4").join("kubectl"));
        let _ = std::fs::remove_dir_all(base);
    }
}
