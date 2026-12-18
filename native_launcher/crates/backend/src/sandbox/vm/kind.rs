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

// ---- sandbox_k8s commands (S7.10) ----

pub const KUBECTL_VERBS: [&str; 12] = ["get", "describe", "logs", "apply", "delete", "create", "rollout", "scale", "wait", "top", "exec", "version"];
pub const HELM_VERBS: [&str; 9] = ["install", "upgrade", "uninstall", "list", "status", "template", "repo", "pull", "version"];
/// Flags that would point a command at another cluster, user or credential. Ducky adds the
/// one `--kubeconfig` itself, last.
pub const REFUSED_FLAGS: [&str; 22] = [
    "--kubeconfig", "--context", "--server", "-s", "--token", "--as", "--as-group", "--as-uid", "--cluster", "--user",
    "--username", "--password", "--certificate-authority", "--client-certificate", "--client-key", "--insecure-skip-tls-verify",
    "--kube-context", "--kube-apiserver", "--kube-token", "--kube-as-user", "--kube-as-group", "--kube-ca-file",
];
/// Flags whose value is a local file or folder: it must be inside the sandbox.
const PATH_FLAGS: [&str; 8] = ["-f", "--filename", "-k", "--kustomize", "--values", "--set-file", "--ca-file", "--untardir"];
/// Kinds whose deletion destroys kept data (S7.15): a person deletes those from the Sandbox tab.
const DATA_KINDS: [&str; 6] = ["pvc", "persistentvolumeclaim", "persistentvolumeclaims", "pv", "persistentvolume", "persistentvolumes"];
pub const COMMAND_TIMEOUT_SECS: u64 = 120;

/// Split `line` like a shell (single and double quotes), without running one: no `;`, `|`,
/// `&`, redirects, `$` or backticks are accepted. A backslash escapes only a quote, a space or
/// another backslash, so Windows paths keep theirs.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word, mut started) = (Vec::new(), String::new(), false);
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        let escaped = c == '\\' && quote != Some('\'') && chars.peek().is_some_and(|n| matches!(n, '"' | '\'' | '\\' | ' ' | '\t'));
        if escaped {
            word.extend(chars.next());
            started = true;
            continue;
        }
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '$' | '`') => return Err("$ and ` are not expanded here; write the value out".into()),
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (None, ';' | '|' | '&' | '<' | '>' | '$' | '`' | '(' | ')') => {
                return Err(format!("`{c}` is shell syntax: sandbox_k8s runs one kubectl or helm command, without a shell"));
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, c) => (word, started) = (word + &c.to_string(), true),
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// `flag=value` or `flag value`: the flag's name.
fn flag_name(word: &str) -> &str {
    word.split_once('=').map_or(word, |(name, _)| name)
}

/// A local path given to the command must stay inside `sandbox` (relative paths resolve
/// there). Ok is the value to pass on: the full path, or an https link as given.
pub fn inside_sandbox(value: &str, sandbox: &Path) -> Result<String, String> {
    if value.starts_with("https://") || value == "-" {
        return Ok(value.to_string());
    }
    if value.contains("://") {
        return Err(format!("{value} is not a file in this sandbox (only https:// links are fetched)"));
    }
    let path = Path::new(value);
    let rooted = path.is_absolute() || value.starts_with('/') || value.starts_with('\\') || value.contains(':');
    // Relative paths resolve in the sandbox; links are followed by `paths::norm`, so a link
    // inside the sandbox that points out is refused too.
    let full = if rooted { path.to_path_buf() } else { sandbox.join(path) };
    if paths::is_inside(&full, sandbox) {
        Ok(full.to_string_lossy().into_owned())
    } else {
        Err(format!("{value} is outside this sandbox"))
    }
}

/// Check one `sandbox_k8s` command: kubectl or helm, an allowed verb, no flag that picks
/// another cluster or identity, every file inside `sandbox`, and no delete of kept data or of
/// everything at once. Ok is the argv without Ducky's `--kubeconfig`, local paths made full
/// (the command doesn't run in the sandbox folder).
pub fn check_command(line: &str, sandbox: &Path) -> Result<Vec<String>, String> {
    let mut words = split_command(line)?;
    let (tool, verb) = match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some(tool @ ("kubectl" | "helm")), Some(verb)) => (tool.to_string(), verb.to_string()),
        (Some("kubectl" | "helm"), None) => return Err("name what to do, e.g. kubectl get pods".into()),
        _ => return Err("sandbox_k8s runs kubectl or helm: start the command with one of them".into()),
    };
    let allowed: &[&str] = if tool == "kubectl" { &KUBECTL_VERBS } else { &HELM_VERBS };
    if verb == "port-forward" || verb == "proxy" {
        return Err(format!("{tool} {verb} would open the cluster to this PC; use a Service and sandbox_http instead"));
    }
    if !allowed.contains(&verb.as_str()) {
        return Err(format!("{tool} {verb} is not allowed here. Allowed: {}", allowed.join(", ")));
    }
    let mut at = 2;
    while at < words.len() {
        let word = words[at].clone();
        let name = flag_name(&word);
        if REFUSED_FLAGS.contains(&name) {
            return Err(format!("{name} is not allowed: sandbox_k8s always talks to this sandbox's own cluster"));
        }
        if PATH_FLAGS.contains(&name) {
            match word.split_once('=') {
                Some((flag, value)) => words[at] = format!("{flag}={}", inside_sandbox(value, sandbox)?),
                None => {
                    at += 1;
                    let value = words.get(at).cloned().ok_or_else(|| format!("{name} needs a file"))?;
                    words[at] = inside_sandbox(&value, sandbox)?;
                }
            }
        }
        at += 1;
    }
    if tool == "kubectl" && verb == "delete" {
        let rest: Vec<String> = words[2..].iter().map(|w| w.to_lowercase()).collect();
        if rest.iter().any(|w| ["--all", "-a", "--all-namespaces"].contains(&flag_name(w))) {
            return Err("kubectl delete of everything at once is not allowed here; name what to delete".into());
        }
        let targets = rest.iter().filter(|w| !w.starts_with('-')).flat_map(|w| w.split([',', '/']).map(str::to_string).collect::<Vec<_>>());
        if let Some(kind) = targets.into_iter().find(|t| DATA_KINDS.contains(&t.as_str()) || t == "namespace" || t == "namespaces" || t == "ns") {
            return Err(format!("deleting {kind} would delete kept data; a person does that from the Sandbox tab"));
        }
    }
    if tool == "helm" {
        // A chart given as a local folder or archive (the first word after the release name).
        let positional: Vec<usize> = (2..words.len()).filter(|&i| !words[i].starts_with('-')).collect();
        let chart = match verb.as_str() {
            "install" | "upgrade" | "template" => positional.get(1),
            "pull" => positional.first(),
            _ => None,
        };
        if let Some(&i) = chart {
            let c = words[i].clone();
            let local = c.starts_with('.') || c.starts_with('/') || c.contains('\\') || c.ends_with(".tgz") || c.contains(':');
            if local && !c.starts_with("oci://") {
                words[i] = inside_sandbox(&c, sandbox)?;
            }
        }
    }
    Ok(words)
}

/// The argv to run: the checked command with Ducky's kubeconfig added last.
pub fn with_kubeconfig(mut argv: Vec<String>, kubeconfig: &Path) -> Vec<String> {
    // Right after the tool, before the verb: kubectl and helm read global flags there, and at
    // the end `kubectl exec pod -- sh` handed it to the pod's command, so kubectl itself read
    // the PC's own ~/.kube/config (Docker Desktop's cluster).
    argv.splice(1..1, ["--kubeconfig".to_string(), kubeconfig.to_string_lossy().into_owned()]);
    argv
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn sandbox() -> PathBuf {
        if cfg!(windows) { PathBuf::from(r"C:\sandboxes\chat-1\work") } else { PathBuf::from("/sandboxes/chat-1/work") }
    }

    #[test]
    fn permitted_verbs_only() {
        for verb in KUBECTL_VERBS {
            assert!(check_command(&format!("kubectl {verb} pods"), &sandbox()).is_ok(), "{verb}");
        }
        for verb in HELM_VERBS {
            assert!(check_command(&format!("helm {verb} x"), &sandbox()).is_ok(), "{verb}");
        }
        for bad in ["kubectl port-forward svc/web 8080:80", "kubectl proxy", "kubectl cp a b", "kubectl config view", "helm plugin install x", "podman ps", "sh -c ls", "kubectl"] {
            assert!(check_command(bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("kubectl port-forward svc/web 8080", &sandbox()).unwrap_err().contains("sandbox_http"));
    }

    #[test]
    fn commands_stay_in_their_own_context() {
        for bad in [
            "kubectl get pods --kubeconfig /tmp/other",
            "kubectl get pods --context=prod",
            "kubectl get pods --server https://10.0.0.1:6443",
            "kubectl get pods -s https://x",
            "kubectl get pods --token abc",
            "kubectl get pods --as=admin",
            "helm list --kube-context prod",
        ] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("is not allowed"), "{bad}");
        }
        let applied = check_command("kubectl apply -f k8s/app.yaml --filename=b.yaml", &sandbox()).unwrap();
        assert_eq!(Path::new(&applied[3]), sandbox().join("k8s").join("app.yaml"), "made full: kubectl doesn't run in the sandbox");
        assert!(applied[4].starts_with("--filename=") && applied[4].ends_with("b.yaml") && applied[4].len() > "--filename=b.yaml".len());
        let argv = with_kubeconfig(check_command("kubectl get pods -n web", &sandbox()).unwrap(), Path::new("K"));
        assert_eq!(argv, ["kubectl", "--kubeconfig", "K", "get", "pods", "-n", "web"]);
        assert_eq!(argv.iter().filter(|w| *w == "--kubeconfig").count(), 1);
    }

    #[test]
    fn every_verb_talks_to_the_sandboxs_cluster_only() {
        // The cluster's kubeconfig comes before the verb, so nothing after `--` (the pod's own
        // command) can take it and kubectl never falls back to the PC's ~/.kube/config.
        for line in ["kubectl get pods", "kubectl exec walls-mnt -- sh -c 'ls /host'", "kubectl logs walls-mnt --tail=5", "kubectl describe pod walls-mnt", "helm install web ./chart", "helm list"] {
            let argv = with_kubeconfig(check_command(line, &sandbox()).unwrap(), Path::new("K"));
            assert_eq!(&argv[1..3], ["--kubeconfig", "K"], "{line}: {argv:?}");
            let end = argv.iter().position(|w| w == "--").unwrap_or(argv.len());
            assert_eq!(argv[..end].iter().filter(|w| *w == "--kubeconfig").count(), 1, "{line}");
        }
        // Copying and forwarding stay refused, and so does pointing kubectl or helm elsewhere.
        for line in ["kubectl cp walls-mnt:/etc/hosts h", "kubectl port-forward pod/walls-mnt 8080:80"] {
            assert!(check_command(line, &sandbox()).is_err(), "{line}");
        }
        for flag in ["--kubeconfig /tmp/other", "--server https://127.0.0.1:6443", "--context docker-desktop"] {
            for line in [format!("kubectl get pods {flag}"), format!("kubectl exec walls-mnt {flag} -- ls"), format!("helm list {flag}")] {
                assert!(check_command(&line, &sandbox()).unwrap_err().contains("is not allowed"), "{line}");
            }
        }
    }

    #[test]
    fn files_outside_the_sandbox_are_refused() {
        let inside = sandbox().join("k8s").join("app.yaml");
        assert!(check_command(&format!("kubectl apply -f \"{}\"", inside.display()), &sandbox()).is_ok());
        assert!(check_command("kubectl apply -f k8s/app.yaml", &sandbox()).is_ok());
        assert!(check_command("kubectl apply -f https://example.test/app.yaml", &sandbox()).is_ok());
        let outside = if cfg!(windows) { r"C:\Users\me\.ssh\id_rsa" } else { "/home/me/.ssh/id_rsa" };
        for bad in [
            format!("kubectl apply -f \"{outside}\""),
            "kubectl apply -f ../../other/app.yaml".to_string(),
            "kubectl apply --filename=../x.yaml".to_string(),
            "kubectl apply -k ../base".to_string(),
            "kubectl apply -f file:///etc/passwd".to_string(),
            "helm install web ../charts/web".to_string(),
            format!("helm install web ./web --values \"{outside}\""),
        ] {
            assert!(check_command(&bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("helm install web ./charts/web --values values.yaml", &sandbox()).is_ok());
        assert!(check_command("helm install web oci://registry.example/charts/web", &sandbox()).is_ok());
    }

    #[test]
    fn kept_data_is_never_deleted_by_a_command() {
        for bad in [
            "kubectl delete pvc data-db-0",
            "kubectl delete persistentvolumeclaim/data",
            "kubectl delete pv,svc x",
            "kubectl delete namespace web",
            "kubectl delete pods --all",
            "kubectl delete deploy web -A",
        ] {
            assert!(check_command(bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("kubectl delete deploy web", &sandbox()).is_ok());
    }

    #[test]
    fn a_command_is_split_without_a_shell() {
        assert_eq!(split_command(r#"kubectl exec web -- echo "a b" 'c d' e\ f"#).unwrap(), ["kubectl", "exec", "web", "--", "echo", "a b", "c d", "e f"]);
        assert_eq!(split_command("kubectl  get   pods ''").unwrap(), ["kubectl", "get", "pods", ""]);
        assert_eq!(split_command(r#"kubectl apply -f "C:\sandboxes\a b\x.yaml" -f C:\s\y.yaml"#).unwrap()[3..], [r"C:\sandboxes\a b\x.yaml", "-f", r"C:\s\y.yaml"]);
        for bad in ["kubectl get pods; rm -rf /", "kubectl get pods | sh", "kubectl get $(x)", "kubectl get `x`", "kubectl get > f", "kubectl get \"unclosed"] {
            assert!(split_command(bad).is_err(), "{bad}");
        }
    }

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
