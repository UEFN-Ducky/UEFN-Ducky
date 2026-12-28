//! `sandbox_kube_apply` / `sandbox_kube_delete` (S7.8): a Kubernetes file run by
//! `podman kube play` in Ducky's Linux VM, without a cluster.
//!
//! The file must sit in the chat's sandbox. `kube_check::check_kube` makes the checked copy;
//! that copy is written to a private runtime file outside the sandbox (never logged: it can
//! hold Secrets) and is what Podman plays, on the chat's own network `ducky-<short>-kube`.
//! `kube down` runs on the same copy and never `--force`: persistent claims stay (S7.15).
//!
//! S1.9: a `hostPort` did not answer on a rootful WSL machine in no-firewall mode, so each
//! published port is tried once after play; a silent one is reported, never listed as open.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::build::short;
use super::paths::client_path;
use super::{Commands, JobSpec, OperationKey, OwnerKey, VmError};
use crate::sandbox::kube_check::{check_kube, prefix};
use crate::sandbox::paths;

pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
const PLAY_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const STEP_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub const NOT_A_CLUSTER: &str = "Not a cluster: one copy of each pod, no Service load balancing, no Ingress. \
For a real cluster use sandbox_k8s_start.";

/// The two tools, for the catalog and the contract.
pub const TOOLS: [(&str, &str); 2] = [
    (
        "sandbox_kube_apply",
        "Run a Kubernetes file from this sandbox with podman kube play (Pod, Deployment, ConfigMap, Secret, \
PersistentVolumeClaim). It is checked first: host network, PID, IPC, privileged, added capabilities and host \
folders outside the sandbox are refused; host ports open on 127.0.0.1 only. Not a cluster: one copy of each \
pod, no Service load balancing, no Ingress. For a real cluster use sandbox_k8s_start. \
file: a path from the sandbox folder, like work/k8s/web.yaml.",
    ),
    (
        "sandbox_kube_delete",
        "Stop and remove what sandbox_kube_apply started from this file. Persistent volume claims are kept. \
file: a path from the sandbox folder, like work/k8s/web.yaml.",
    ),
];

/// The chat's own network for its Kubernetes pods.
pub fn network(owner: &OwnerKey) -> String {
    format!("{}kube", prefix(owner))
}

/// The folder under Ducky's sandboxes folder that holds the checked copies on macOS and Linux. Not a
/// chat id, so no list takes it for a sandbox; a walled program sees only its own sandbox.
const CHECKED_IN_SANDBOXES: &str = ".ducky-kube-checked";

/// Where the checked copies live: outside every sandbox.
pub fn runtime_dir() -> PathBuf {
    runtime_dir_for(super::engine::Os::current(), &crate::app_data_dir(), &paths::root())
}

/// Where the Podman client that opens the copy (`kube play <file>`) sees it, at the same path.
/// Windows' Podman is a remote client that reads the file on the PC: Ducky's app data. macOS
/// and Linux run Podman inside Lima (`limactl shell … podman`), whose only mount is the
/// sandboxes folder, at its own path: a copy in app data was not there (`open
/// …/kube-checked/….yaml: no such file or directory`, every apply on the Mac).
fn runtime_dir_for(os: super::engine::Os, app_data: &Path, sandboxes: &Path) -> PathBuf {
    if os.lima() { sandboxes.join(CHECKED_IN_SANDBOXES) } else { app_data.join("kube-checked") }
}

/// Who played a checked copy: kube play labels nothing with the chat, so its pods' owner comes
/// from Ducky's own record beside the copy, never from a name.
fn owner_file(copy: &Path) -> PathBuf {
    copy.with_extension("owner")
}

/// Every pod a chat's played file made, as `(pod, chat)`: the checked copies in `runtime` with
/// their owner record. Reads files only.
pub fn pod_owners(runtime: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(runtime).into_iter().flatten().flatten() {
        let copy = entry.path();
        if copy.extension().is_none_or(|ext| ext != "yaml") {
            continue;
        }
        let (Ok(chat), Ok(text)) = (std::fs::read_to_string(owner_file(&copy)), std::fs::read_to_string(&copy)) else { continue };
        let chat = chat.trim().to_string();
        if chat.is_empty() {
            continue;
        }
        let docs: Vec<Value> = text.split("\n---\n").filter_map(|d| serde_json::from_str(d.trim()).ok()).collect();
        out.extend(pods_and_ports(&Value::Array(docs).to_string()).0.into_iter().map(|pod| (pod, chat.clone())));
    }
    out
}

/// FNV-1a: stable across builds, so a delete after an update finds the copy.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// The checked copy of the person's `file`: `<short>-<hash>.yaml`.
pub fn runtime_file(runtime: &Path, owner: &OwnerKey, file: &Path) -> PathBuf {
    runtime.join(format!("{}-{:016x}.yaml", short(owner), fnv(&paths::norm(file).to_string_lossy())))
}

/// `file` (relative to the sandbox folder, as `sandbox_stack_up` and `sandbox_image_build`
/// read theirs, or absolute) if it is a file inside the sandbox.
fn in_sandbox(sandbox: &Path, file: &str) -> Result<PathBuf, String> {
    let given = Path::new(file);
    let full = if given.is_absolute() { given.to_path_buf() } else { sandbox.join(given) };
    if file.is_empty() || !paths::is_inside(&full, sandbox) {
        return Err(format!("The Kubernetes file must be in this sandbox: {file}"));
    }
    let meta = std::fs::metadata(&full).map_err(|_| format!("No such file in this sandbox: {file}"))?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(format!("Not a Kubernetes file of at most 1 MB: {file}"));
    }
    Ok(paths::norm(&full))
}

/// The checked JSON array as a multi-document file (JSON is YAML).
fn play_text(checked: &str) -> Result<String, String> {
    let docs: Vec<Value> = serde_json::from_str(checked).map_err(|e| e.to_string())?;
    Ok(docs.iter().map(Value::to_string).collect::<Vec<_>>().join("\n---\n") + "\n")
}

/// Owner-only file (it can hold Secrets).
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        let mut folder = std::fs::DirBuilder::new();
        folder.recursive(true);
        // Owner-only: on macOS the folder sits in the sandboxes folder the Lima machine mounts.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            folder.mode(0o700);
        }
        folder.create(dir).map_err(|e| format!("Could not save the checked copy: {e}"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(path).map_err(|e| format!("Could not save the checked copy: {e}"))?;
    out.write_all(text.as_bytes()).map_err(|e| format!("Could not save the checked copy: {e}"))
}

/// Pods Podman makes from the checked documents (a Deployment's is `<name>-pod`) and their host ports.
pub fn pods_and_ports(checked: &str) -> (Vec<String>, Vec<u16>) {
    let docs: Vec<Value> = serde_json::from_str(checked).unwrap_or_default();
    let (mut pods, mut ports) = (Vec::new(), Vec::new());
    for doc in &docs {
        let name = doc.pointer("/metadata/name").and_then(Value::as_str).unwrap_or_default();
        let spec = match doc["kind"].as_str() {
            Some("Pod") => {
                pods.push(name.to_string());
                &doc["spec"]
            }
            Some("Deployment") => {
                pods.push(format!("{name}-pod"));
                &doc["spec"]["template"]["spec"]
            }
            _ => continue,
        };
        for container in spec["containers"].as_array().into_iter().flatten() {
            for port in container["ports"].as_array().into_iter().flatten() {
                if let Some(p) = port["hostPort"].as_u64().and_then(|p| u16::try_from(p).ok()) {
                    ports.push(p);
                }
            }
        }
    }
    (pods, ports)
}

/// The plays one checked file becomes, each `(alias, documents)`. Ducky renames every pod
/// `ducky-<short>-<name>`, so a pod's own file name is given back as its network alias on the
/// chat's kube network: pods reach each other by the names in their files. An alias holds for
/// every pod of a play, so each workload (Pod, Deployment) gets a play of its own. The first
/// carries every other document (Secrets and claims are made once); later ones the ConfigMaps,
/// which Podman reads from the played file only.
fn plays(checked: &str, prefix: &str) -> Vec<(String, Vec<Value>)> {
    let docs: Vec<Value> = serde_json::from_str(checked).unwrap_or_default();
    let workload = |d: &Value| matches!(d["kind"].as_str(), Some("Pod" | "Deployment"));
    let alias = |d: &Value| {
        let name = d.pointer("/metadata/name").and_then(Value::as_str).unwrap_or_default();
        let own = name.strip_prefix(prefix).unwrap_or(name);
        // A Kubernetes name is DNS-safe; anything else (it can't pass the check) gets no alias.
        if !own.is_empty() && own.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.') { own.to_string() } else { String::new() }
    };
    let others: Vec<Value> = docs.iter().filter(|d| !workload(d)).cloned().collect();
    let config_maps: Vec<Value> = others.iter().filter(|d| d["kind"] == "ConfigMap").cloned().collect();
    let workloads: Vec<&Value> = docs.iter().filter(|d| workload(d)).collect();
    if workloads.len() <= 1 {
        return vec![(workloads.first().map(|d| alias(d)).unwrap_or_default(), docs)];
    }
    workloads
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            let mut play = if i == 0 { others.clone() } else { config_maps.clone() };
            play.push(d.clone());
            (alias(d), play)
        })
        .collect()
}

/// Claims a file makes: `kube down` keeps them (S7.15).
fn claims(checked: &str) -> Vec<String> {
    let docs: Vec<Value> = serde_json::from_str(checked).unwrap_or_default();
    docs.iter().filter(|d| d["kind"] == "PersistentVolumeClaim").filter_map(|d| d.pointer("/metadata/name")?.as_str().map(String::from)).collect()
}

/// Does `127.0.0.1:port` take a connection within 2 s?
pub fn port_answers(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), PROBE_TIMEOUT).is_ok()
}

fn podman<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, args: &[&str], timeout: Duration) -> Result<i32, String> {
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout };
    // A fresh key each call: applying the same file again must run again.
    let op = OperationKey(format!("kube-{}-{}-{}", owner.chat, args[..2].join("-"), paths::now()));
    let shown = args[..2].join(" ");
    match engine.run(&op, owner, &job) {
        Ok(out) if out.exit_code == 0 || args[1] == "exists" => Ok(out.exit_code),
        // Podman's own words only, cut short: never the documents.
        Ok(out) => Err(format!("podman {shown} failed: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(400).collect::<String>())),
        Err(VmError::TimedOut { .. }) => Err(format!("podman {shown} timed out")),
        Err(error) => Err(error.to_string()),
    }
}

/// The checked copy as `podman kube play` / `kube down` is given it. Podman's client opens
/// the file itself and sends its text to the engine, so this is the path where the client
/// runs (`client_path`), and no folder of the PC has to be mounted in the machine for it.
fn played(copy: &Path) -> Result<String, String> {
    client_path(&copy.to_string_lossy()).ok_or_else(|| format!("Podman can't be given the checked copy: {}", copy.display()))
}

/// Gets an image into the VM's store under the project's rules and answers the name it has there;
/// None leaves the image to Podman.
pub type Ready<'a> = &'a dyn Fn(&str) -> Result<Option<String>, String>;

/// `checked` with each container's image made ready and named as it is in the store. `kube play`
/// would fetch it itself, asking no list and no registry rule, so it is told never to.
fn with_images(checked: &str, ready: Ready) -> Result<String, String> {
    let mut docs: Vec<Value> = serde_json::from_str(checked).map_err(|e| e.to_string())?;
    for doc in &mut docs {
        let at = match doc["kind"].as_str() {
            Some("Pod") => "/spec",
            Some("Deployment") => "/spec/template/spec",
            _ => continue,
        };
        let Some(spec) = doc.pointer_mut(at) else { continue };
        for key in ["initContainers", "containers"] {
            for container in spec.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
                let Some(image) = container.get("image").and_then(Value::as_str).map(String::from) else { continue };
                if let Some(name) = ready(&image)? {
                    container["image"] = json!(name);
                    container["imagePullPolicy"] = json!("Never");
                }
            }
        }
    }
    Ok(Value::Array(docs).to_string())
}

/// `sandbox_kube_apply(file)`. `ready` fetches its images before anything is made; `probe` tries
/// a host port once (`port_answers` in the app).
pub fn sandbox_kube_apply<E: Commands + ?Sized>(
    engine: &E,
    owner: &OwnerKey,
    sandbox: &Path,
    runtime: &Path,
    file: &str,
    ready: Ready,
    probe: &dyn Fn(u16) -> bool,
) -> Result<Value, String> {
    let source = in_sandbox(sandbox, file)?;
    let text = std::fs::read_to_string(&source).map_err(|e| format!("Could not read {file}: {e}"))?;
    let checked = with_images(&check_kube(&text, sandbox, owner)?, ready)?;
    let copy = runtime_file(runtime, owner, &source);
    write_private(&copy, &play_text(&checked)?)?;
    write_private(&owner_file(&copy), &owner.chat)?;
    let net = network(owner);
    if podman(engine, owner, &["network", "exists", &net], STEP_TIMEOUT)? != 0 {
        podman(engine, owner, &["network", "create", &net], STEP_TIMEOUT)?;
    }
    let groups = plays(&checked, &prefix(owner));
    for (i, (alias, docs)) in groups.iter().enumerate() {
        // One workload: the checked copy itself. More: a private part per workload, gone after.
        let file = if groups.len() == 1 { copy.clone() } else { copy.with_extension(format!("part{i}")) };
        if groups.len() > 1 {
            write_private(&file, &play_text(&Value::Array(docs.clone()).to_string())?)?;
        }
        let network = if alias.is_empty() { net.clone() } else { format!("{net}:alias={alias}") };
        let ran = podman(engine, owner, &["kube", "play", "--replace", "--network", &network, &played(&file)?], PLAY_TIMEOUT);
        if groups.len() > 1 {
            let _ = std::fs::remove_file(&file);
        }
        ran?;
    }
    let (pods, ports) = pods_and_ports(&checked);
    let (open, silent): (Vec<u16>, Vec<u16>) = ports.into_iter().partition(|p| probe(*p));
    Ok(json!({
        "ok": true,
        "pods": pods,
        "ports": open.iter().map(|p| json!({"port": p, "url": format!("http://127.0.0.1:{p}")})).collect::<Vec<_>>(),
        "unreachable": silent.iter().map(|p| format!("port {p} is not reachable on this PC")).collect::<Vec<_>>(),
        "network": net,
        "note": NOT_A_CLUSTER,
    }))
}

/// `kube down` on a checked copy, then the copy goes. Claims stay.
fn down<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, copy: &Path) -> Result<Value, String> {
    let checked_text = std::fs::read_to_string(copy).map_err(|e| e.to_string())?;
    podman(engine, owner, &["kube", "down", &played(copy)?], STEP_TIMEOUT)?;
    let _ = std::fs::remove_file(copy);
    let _ = std::fs::remove_file(owner_file(copy));
    // The copy is a multi-document file of JSON documents: read it back the same way.
    let docs: Vec<Value> = checked_text.split("\n---\n").filter_map(|d| serde_json::from_str(d.trim()).ok()).collect();
    let checked = Value::Array(docs).to_string();
    Ok(json!({"ok": true, "removed": pods_and_ports(&checked).0, "kept_claims": claims(&checked)}))
}

/// `sandbox_kube_delete(file)`: the checked copy of the last apply, or a fresh check of the file.
pub fn sandbox_kube_delete<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, sandbox: &Path, runtime: &Path, file: &str) -> Result<Value, String> {
    let source = in_sandbox(sandbox, file)?;
    let copy = runtime_file(runtime, owner, &source);
    if !copy.is_file() {
        let text = std::fs::read_to_string(&source).map_err(|e| format!("Could not read {file}: {e}"))?;
        write_private(&copy, &play_text(&check_kube(&text, sandbox, owner)?)?)?;
    }
    down(engine, owner, &copy)
}

/// `clear` (S7.3): every file this chat played goes down; claims stay (S7.15). Then the
/// chat's own network ([`network`], made by the first apply) goes too: it outlived the clear
/// (walls_live `files_stacks_clear_removes_them`). Never forced: Podman refuses while a
/// container still uses it. A chat that played nothing asks the engine nothing.
///
/// A copy is this chat's by its owner record ([`owner_file`]), never by its name: the name's
/// `<short>` is the chat id's first characters, which two chats can share, and a clear by
/// name downed the other chat's pods and deleted the copy it was about to play (walls_live on
/// the Mac: every case's chat starts `walls-li`). A copy without a record is no one's to clear.
pub fn clear<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, runtime: &Path) -> Result<Vec<String>, String> {
    let mine = format!("{}-", short(owner));
    let (mut removed, mut played) = (Vec::new(), false);
    for entry in std::fs::read_dir(runtime).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let owned = || std::fs::read_to_string(owner_file(&entry.path())).is_ok_and(|chat| chat.trim() == owner.chat);
        if name.starts_with(&mine) && name.ends_with(".yaml") && owned() {
            played = true;
            let answer = down(engine, owner, &entry.path())?;
            removed.extend(answer["removed"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(String::from)));
        }
    }
    if played {
        // ponytail: a network another chat with the same short id still uses stays (Podman refuses), unreported.
        let _ = podman(engine, owner, &["network", "rm", &network(owner)], STEP_TIMEOUT);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::super::{JobResult, VmResult};
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Vm {
        jobs: Mutex<Vec<Vec<String>>>,
    }

    impl Commands for Vm {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            self.jobs.lock().unwrap().push(job.args.clone());
            let code = i32::from(job.args[1] == "exists");
            Ok(JobResult { exit_code: code, stdout: Vec::new(), stderr: Vec::new() })
        }
    }

    impl Vm {
        fn jobs(&self) -> Vec<Vec<String>> {
            self.jobs.lock().unwrap().clone()
        }
    }

    struct Setup {
        root: PathBuf,
        sandbox: PathBuf,
        runtime: PathBuf,
        owner: OwnerKey,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn setup(yaml: &str) -> Setup {
        let root = std::env::temp_dir().join(format!("ducky-kube-play-{}", crate::api::uuid4()));
        let sandbox = root.join("sandbox");
        std::fs::create_dir_all(sandbox.join("work").join("kube")).unwrap();
        std::fs::write(sandbox.join("work").join("kube").join("web.yaml"), yaml).unwrap();
        Setup { runtime: root.join("runtime"), sandbox, root, owner: OwnerKey::new("abcdef0123456789", "box") }
    }

    const WEB: &str = "kind: Secret\nmetadata:\n  name: key\nstringData:\n  token: s3cret\n---\n\
kind: PersistentVolumeClaim\nmetadata:\n  name: orders\nspec: {}\n---\n\
kind: Deployment\nmetadata:\n  name: web\nspec:\n  template:\n    spec:\n      containers:\n      - name: web\n        image: nginx\n        ports:\n        - containerPort: 80\n          hostPort: 8080\n        - containerPort: 81\n          hostPort: 8081\n";

    /// An apply whose images are Podman's own matter: these tests are about the rest of it.
    fn sandbox_kube_apply(vm: &Vm, owner: &OwnerKey, sandbox: &Path, runtime: &Path, file: &str, probe: &dyn Fn(u16) -> bool) -> Result<Value, String> {
        super::sandbox_kube_apply(vm, owner, sandbox, runtime, file, &|_| Ok(None), probe)
    }

    #[test]
    fn a_files_images_are_fetched_by_the_projects_rules_never_by_the_play() {
        let s = setup(WEB);
        let apply = |vm: &Vm, ready: Ready| super::sandbox_kube_apply(vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", ready, &|_| true);
        let refused = Vm::default();
        let why = apply(&refused, &|image| Err(format!("{image} is not on the list."))).unwrap_err();
        assert_eq!(why, "nginx is not on the list.");
        assert!(refused.jobs().is_empty() && !s.runtime.exists(), "nothing was made and nothing downloaded");
        let vm = Vm::default();
        apply(&vm, &|image| Ok(Some(format!("docker.io/library/{image}")))).unwrap();
        let played = std::fs::read_to_string(&vm.jobs()[2][5]).unwrap();
        assert!(played.contains(r#""image":"docker.io/library/nginx""#) && played.contains(r#""imagePullPolicy":"Never""#), "{played}");
    }

    #[test]
    fn apply_plays_the_checked_copy_on_the_chats_network() {
        let s = setup(WEB);
        let vm = Vm::default();
        let answer = sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|p| p == 8080).unwrap();
        let p = prefix(&s.owner);
        let net = format!("{p}kube");
        let copy = runtime_file(&s.runtime, &s.owner, &s.sandbox.join("work").join("kube").join("web.yaml"));
        assert!(copy.is_file() && !paths::is_inside(&copy, &s.sandbox), "the copy lives outside the sandbox");
        let jobs = vm.jobs();
        assert_eq!(jobs[0], ["network", "exists", net.as_str()]);
        assert_eq!(jobs[1], ["network", "create", net.as_str()]);
        // The client opens the file: it gets the copy's own path on this PC, on every OS.
        // The pod keeps its file's name as its alias on the chat's network.
        assert_eq!(jobs[2], ["kube", "play", "--replace", "--network", format!("{net}:alias=web").as_str(), copy.to_string_lossy().as_ref()]);
        assert!(Path::new(&jobs[2][5]).is_file(), "the program that is given the path can open it");
        assert!(!jobs[2][5].starts_with("/mnt/") && !jobs[2][5].starts_with("/ducky/"), "{}", jobs[2][5]);
        assert_eq!(answer["pods"], json!([format!("{p}web-pod")]));
        assert_eq!(answer["network"], net);
        assert!(answer["note"].as_str().unwrap().contains("sandbox_k8s_start"));
        let played = std::fs::read_to_string(&copy).unwrap();
        assert!(played.contains("\"hostIP\":\"127.0.0.1\"") && played.contains(&format!("{p}orders")));
    }

    #[test]
    fn a_played_files_pods_belong_to_its_chat_until_it_goes_down() {
        let s = setup(WEB);
        let vm = Vm::default();
        assert!(pod_owners(&s.runtime).is_empty());
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let pod = format!("{}web-pod", prefix(&s.owner));
        assert_eq!(pod_owners(&s.runtime), [(pod, s.owner.chat.clone())], "from Ducky's own record beside the copy");
        sandbox_kube_delete(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml").unwrap();
        assert!(pod_owners(&s.runtime).is_empty(), "down takes the record with the copy");
        assert!(std::fs::read_dir(&s.runtime).unwrap().next().is_none(), "nothing left behind");
    }

    #[test]
    fn each_pod_of_a_file_is_played_with_its_own_name_as_alias() {
        let two = "kind: ConfigMap\nmetadata:\n  name: conf\ndata:\n  a: b\n---\n\
kind: Secret\nmetadata:\n  name: key\nstringData:\n  token: s3cret\n---\n\
kind: Pod\nmetadata:\n  name: l1kdb\nspec:\n  containers:\n  - name: db\n    image: busybox\n---\n\
kind: Pod\nmetadata:\n  name: l1kweb\nspec:\n  containers:\n  - name: web\n    image: busybox\n";
        let s = setup(two);
        let vm = Vm::default();
        let answer = sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let (p, net) = (prefix(&s.owner), network(&s.owner));
        assert_eq!(answer["pods"], json!([format!("{p}l1kdb"), format!("{p}l1kweb")]));
        let played: Vec<Vec<String>> = vm.jobs().into_iter().filter(|j| j[..2] == ["kube", "play"]).collect();
        assert_eq!(played.len(), 2, "one play per pod");
        assert_eq!((played[0][4].as_str(), played[1][4].as_str()), (format!("{net}:alias=l1kdb").as_str(), format!("{net}:alias=l1kweb").as_str()));
        // The parts are gone; the whole checked copy stays for delete.
        assert!(played.iter().all(|j| !Path::new(&j[5]).exists()), "{played:?}");
        assert!(runtime_file(&s.runtime, &s.owner, &s.sandbox.join("work").join("kube").join("web.yaml")).is_file());
        // What each part held: the Secret once, the ConfigMap with every pod.
        let checked = check_kube(two, &s.sandbox, &s.owner).unwrap();
        let groups = plays(&checked, &p);
        let kinds = |i: usize| groups[i].1.iter().map(|d| d["kind"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(kinds(0), ["ConfigMap", "Secret", "Pod"]);
        assert_eq!(kinds(1), ["ConfigMap", "Pod"]);
        // Never an alias that isn't a plain name.
        assert_eq!(plays(r#"[{"kind":"Pod","metadata":{"name":"a,b"}}]"#, "")[0].0, "");
    }

    #[test]
    fn what_podman_is_given_is_the_checked_copy_never_the_persons_file() {
        let s = setup(WEB);
        let vm = Vm::default();
        let original = s.sandbox.join("work").join("kube").join("web.yaml");
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let given = PathBuf::from(&vm.jobs()[2][5]);
        assert_ne!(paths::norm(&given), paths::norm(&original));
        assert!(!paths::is_inside(&given, &s.sandbox), "walled code can't change it after the check");
        let checked = check_kube(&std::fs::read_to_string(&original).unwrap(), &s.sandbox, &s.owner).unwrap();
        assert_eq!(std::fs::read(&given).unwrap(), play_text(&checked).unwrap().into_bytes(), "byte for byte the checked text");
        assert_ne!(std::fs::read(&given).unwrap(), std::fs::read(&original).unwrap());
        // The file changed after the apply: delete still downs the copy that ran.
        std::fs::write(&original, "kind: Pod\nmetadata:\n  name: other\nspec:\n  containers: []\n").unwrap();
        sandbox_kube_delete(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml").unwrap();
        assert_eq!(vm.jobs().last().unwrap(), &["kube", "down", given.to_string_lossy().as_ref()]);
    }

    #[test]
    fn clear_downs_every_played_file_then_removes_the_chats_network() {
        let s = setup(WEB);
        let vm = Vm::default();
        // Nothing played: the clear asks the engine nothing (a stopped VM stays asleep).
        assert!(clear(&vm, &s.owner, &s.runtime).unwrap().is_empty());
        assert!(vm.jobs().is_empty());
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let before = vm.jobs().len();
        let removed = clear(&vm, &s.owner, &s.runtime).unwrap();
        assert_eq!(removed, [format!("{}web-pod", prefix(&s.owner))]);
        let after: Vec<Vec<String>> = vm.jobs()[before..].to_vec();
        assert_eq!(after.len(), 2, "{after:?}");
        assert_eq!(after[0][..2], ["kube", "down"]);
        assert_eq!(after[1], ["network", "rm", network(&s.owner).as_str()], "after the pods, never forced");
    }

    #[test]
    fn a_silent_port_is_reported_not_listed() {
        let s = setup(WEB);
        let answer = sandbox_kube_apply(&Vm::default(), &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|p| p == 8080).unwrap();
        assert_eq!(answer["ports"], json!([{"port": 8080, "url": "http://127.0.0.1:8080"}]));
        assert_eq!(answer["unreachable"], json!(["port 8081 is not reachable on this PC"]));
    }

    #[test]
    fn a_file_outside_the_sandbox_or_refused_runs_nothing() {
        let s = setup("kind: Pod\nmetadata:\n  name: x\nspec:\n  hostNetwork: true\n  containers: []\n");
        let vm = Vm::default();
        let away = s.root.join("away.yaml");
        std::fs::write(&away, WEB).unwrap();
        // `kube/web.yaml` is the old base (from `work`): one base for every file tool now.
        for file in [away.to_string_lossy().into_owned(), "../away.yaml".into(), "".into(), "work/kube/missing.yaml".into(), "kube/web.yaml".into()] {
            assert!(sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, &file, &|_| true).is_err(), "{file}");
        }
        let err = sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap_err();
        assert!(err.starts_with("hostNetwork is not allowed"), "{err}");
        assert!(vm.jobs().is_empty(), "a refused file reached podman");
        assert!(!err.contains("s3cret"));
    }

    #[test]
    fn delete_downs_the_same_copy_and_keeps_claims() {
        let s = setup(WEB);
        let vm = Vm::default();
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let copy = runtime_file(&s.runtime, &s.owner, &s.sandbox.join("work").join("kube").join("web.yaml"));
        let guest_copy = copy.to_string_lossy().into_owned();
        let answer = sandbox_kube_delete(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml").unwrap();
        let p = prefix(&s.owner);
        assert_eq!(vm.jobs().last().unwrap(), &["kube", "down", guest_copy.as_str()], "no --force: claims stay");
        assert_eq!(answer["removed"], json!([format!("{p}web-pod")]));
        assert_eq!(answer["kept_claims"], json!([format!("{p}orders")]));
        assert!(!copy.exists());
        // Without a copy (Ducky restarted), the file is checked again and downed.
        sandbox_kube_delete(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml").unwrap();
        assert_eq!(vm.jobs().last().unwrap()[..2], ["kube", "down"]);
    }

    #[test]
    fn clear_downs_only_this_chats_files() {
        let s = setup(WEB);
        let vm = Vm::default();
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        std::fs::write(s.runtime.join("zzzzother-0000000000000000.yaml"), "{}").unwrap();
        let removed = clear(&vm, &s.owner, &s.runtime).unwrap();
        assert_eq!(removed, [format!("{}web-pod", prefix(&s.owner))]);
        assert!(s.runtime.join("zzzzother-0000000000000000.yaml").exists(), "another chat's copy stays");
    }

    #[test]
    fn clear_leaves_a_chat_with_the_same_short_id_alone() {
        let s = setup(WEB);
        let twin = OwnerKey::new("abcdef01-another-chat", "box");
        assert_eq!(short(&twin), short(&s.owner), "the names alone can't tell them apart");
        let other = s.root.join("other");
        std::fs::create_dir_all(other.join("work").join("kube")).unwrap();
        std::fs::write(other.join("work").join("kube").join("web.yaml"), WEB).unwrap();
        let vm = Vm::default();
        sandbox_kube_apply(&vm, &twin, &other, &s.runtime, "work/kube/web.yaml", &|_| true).unwrap();
        let theirs = runtime_file(&s.runtime, &twin, &other.join("work").join("kube").join("web.yaml"));
        // A copy with no owner record (as an older Ducky left it) is no one's to clear either.
        let unrecorded = s.runtime.join(format!("{}-0000000000000000.yaml", short(&s.owner)));
        std::fs::write(&unrecorded, "{}").unwrap();
        let before = vm.jobs().len();
        assert!(clear(&vm, &s.owner, &s.runtime).unwrap().is_empty());
        assert_eq!(vm.jobs().len(), before, "nothing of the other chat went down");
        assert!(theirs.is_file() && owner_file(&theirs).is_file() && unrecorded.is_file());
        // The other chat's own clear still takes its file.
        assert_eq!(clear(&vm, &twin, &s.runtime).unwrap(), [format!("{}web-pod", prefix(&twin))]);
        assert!(!theirs.exists());
    }

    #[test]
    fn the_checked_copy_is_where_the_podman_client_opens_it() {
        use super::super::engine::Os;
        let data = Path::new("/u/Library/Application Support/UEFN-Ducky");
        let sandboxes = data.join("sandboxes");
        // macOS: Lima mounts only the sandboxes folder, at its own path, so the path `kube play`
        // and `kube down` are given is there in the machine. The folder is never a chat's.
        let mac = runtime_dir_for(Os::MacOs, data, &sandboxes);
        assert_eq!(mac, sandboxes.join(CHECKED_IN_SANDBOXES));
        assert_eq!(runtime_dir_for(Os::Linux, data, &sandboxes), mac, "Linux's Lima VM mounts the same one folder");
        assert!(paths::is_inside(&mac, &sandboxes) && !mac.starts_with(data.join("kube-checked")));
        assert!(!CHECKED_IN_SANDBOXES.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "a dot name no sandbox list matches");
        // Windows (a remote client reading the file on the PC): app data.
        assert_eq!(runtime_dir_for(Os::Windows, data, &sandboxes), data.join("kube-checked"));
        // A play and its down name the copy in that folder, not the person's file, on every OS.
        let s = setup(WEB);
        let runtime = s.root.join("sandboxes").join(CHECKED_IN_SANDBOXES);
        let vm = Vm::default();
        sandbox_kube_apply(&vm, &s.owner, &s.sandbox, &runtime, "work/kube/web.yaml", &|_| true).unwrap();
        sandbox_kube_delete(&vm, &s.owner, &s.sandbox, &runtime, "work/kube/web.yaml").unwrap();
        let given: Vec<String> = vm.jobs().into_iter().filter(|j| j[0] == "kube").map(|j| j.last().unwrap().clone()).collect();
        assert_eq!(given.len(), 2, "one play, one down");
        assert!(given.iter().all(|g| paths::is_inside(Path::new(g), &runtime)), "{given:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777, 0o700, "owner-only folder");
        }
    }

    #[test]
    fn contract_and_catalog_list_both_tools() {
        let names: Vec<&str> = TOOLS.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["sandbox_kube_apply", "sandbox_kube_delete"]);
        assert!(TOOLS[0].1.contains("Not a cluster") && TOOLS[0].1.contains("sandbox_k8s_start"));
        assert!(TOOLS[1].1.contains("claims are kept"));
        assert!(NOT_A_CLUSTER.contains("no Ingress"));
    }
}
